//! Broker event loop: request dispatch, `SIGCHLD` reap sweep, and readiness
//! or lifetime observation delivery.
//!
//! [`run_broker`] is a single `tokio::select!` over the supervisor request
//! stream, the `SIGCHLD` signal (immediate reap), a low-frequency reap
//! interval (closes platform notification gaps and keeps pruning killed groups
//! which drain without signalling the broker), and the readiness/lifetime
//! observation channels populated by detached wait tasks. Supervisor EOF
//! routes to supervisor-loss cleanup instead of returning an error, since
//! losing the connection is an expected, handled transition rather than a
//! broker fault.
//!
//! Every arm of that `select!` must be cancellation-safe, because losing one
//! arm's progress every time a sibling arm wins is the normal case rather than
//! an exception. Frame decoding is not cancellation-safe — it reads a header
//! and then its payload with two separate `read_exact` calls — so the read half
//! is owned exclusively by the [`RequestStream`] reader task and reaches the
//! loop through a bounded channel. That task must not outlive `run_broker`: it
//! holds the only read half, so a lingering task would keep the socket open and
//! defeat supervisor-loss detection. [`RequestStream`]'s `Drop` aborts it on
//! every return path so no new exit can forget to.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::signal::unix::{Signal as ChildSignal, SignalKind, signal as listen_for_signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at, timeout_at};

use crate::readiness::ReadinessError;
use crate::supervisor::Generation;

use super::dispatch::handle_broker_request;
use super::error::{ProcessBrokerError, ProcessBrokerErrorKind};
use super::logging::BrokerLogging;
use super::reap::{collect_child_events, disarm_generation_guard, retire_completed_group};
use super::retiring::RetiringGroups;
use super::state::{
    BrokerGeneration, BrokerOwnedProcess, BrokerRuntimeState, LifetimeObservation, LifetimeState,
    READINESS_SETTLE, ReadinessObservation,
};
use super::supervisor_loss::cleanup_after_supervisor_loss;
use super::types::BrokerLifetimePlan;
use super::wire::{read_request, write_event};
use super::{BrokerEvent, BrokerRequest, ProcessId, ReadinessFailure};

const CHILD_REAP_INTERVAL: Duration = Duration::from_millis(250);
const READINESS_EVENT_CAPACITY: usize = 32;
const LIFETIME_EVENT_CAPACITY: usize = 32;
const REQUEST_CAPACITY: usize = 32;

/// Decoded supervisor requests, plus exclusive ownership of the task decoding them.
///
/// Frame decoding is not cancellation-safe, so it runs in a dedicated task
/// rather than inside the broker `select!`. `Drop` aborts that task, which is
/// what keeps the read half from outliving the loop on any return path.
struct RequestStream {
    requests: mpsc::Receiver<Result<BrokerRequest, ProcessBrokerError>>,
    task: JoinHandle<()>,
}

impl RequestStream {
    /// Take exclusive ownership of `reader` and start decoding requests into a bounded channel.
    fn spawn<R>(mut reader: R) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (sender, requests) = mpsc::channel(REQUEST_CAPACITY);
        let task = tokio::spawn(async move {
            loop {
                let request = read_request(&mut reader).await;
                let terminal = request.is_err();
                if sender.send(request).await.is_err() || terminal {
                    return;
                }
            }
        });
        Self { requests, task }
    }

    /// Await the next decoded request, or `None` once the reader task has finished.
    ///
    /// Cancellation-safe: a dropped call loses no buffered request, because the
    /// partially decoded frame lives in the reader task rather than here.
    async fn recv(&mut self) -> Option<Result<BrokerRequest, ProcessBrokerError>> {
        self.requests.recv().await
    }
}

impl Drop for RequestStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Mutable event sources and the write endpoint the broker loop owns.
///
/// Grouping them keeps the loop and the supervisor-loss path from passing the
/// same long parameter list, and makes it explicit that cleanup reuses the very
/// endpoints the loop was selecting over.
struct BrokerSession {
    child_reap: Interval,
    child_signal: ChildSignal,
    lifetime_events: mpsc::Receiver<LifetimeObservation>,
    readiness_events: mpsc::Receiver<ReadinessObservation>,
    requests: RequestStream,
    writer: OwnedWriteHalf,
}

pub(super) async fn run_broker(
    stream: UnixStream,
    logging: BrokerLogging,
    lifetime_cleanup: Option<BrokerLifetimePlan>,
    subreaper_active: bool,
) -> Result<(), ProcessBrokerError> {
    let (reader, mut writer) = stream.into_split();
    let child_signal = match listen_for_signal(SignalKind::child()) {
        Ok(signal) => signal,
        Err(error) => {
            let os_error = error.raw_os_error();
            write_event(&mut writer, &BrokerEvent::StartFailed { os_error }).await?;
            return Err(error.into());
        }
    };
    let (readiness_sender, readiness_events) = mpsc::channel(READINESS_EVENT_CAPACITY);
    let (lifetime_sender, lifetime_events) = mpsc::channel(LIFETIME_EVENT_CAPACITY);
    let mut child_reap = interval_at(Instant::now() + CHILD_REAP_INTERVAL, CHILD_REAP_INTERVAL);
    child_reap.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut session = BrokerSession {
        child_reap,
        child_signal,
        lifetime_events,
        readiness_events,
        requests: RequestStream::spawn(reader),
        writer,
    };
    let mut state = BrokerRuntimeState {
        signal_deadline: None,
        generations: BTreeMap::new(),
        logging,
        lifetime_cleanup,
        lifetime_sender,
        processes: BTreeMap::new(),
        detached: None,
        readiness_sender,
        awaiting_readiness: BTreeSet::new(),
        retiring: RetiringGroups::default(),
        subreaper_active,
    };

    // Supervisor loss is handled here rather than at each I/O site so no read,
    // write, or channel-close path can skip the cleanup that runs a
    // descriptor-tracked generation's configured stop command.
    let ended = match supervise_generations(&mut session, &mut state).await {
        Ok(()) => Ok(()),
        Err(error) if error.is_end_of_stream() => {
            cleanup_after_supervisor_loss(
                &mut session.child_signal,
                &mut session.lifetime_events,
                &mut state,
            )
            .await
        }
        Err(error) => Err(error),
    };
    state.logging.report_unread();
    ended
}

/// Serve the supervisor until it detaches, disconnects, or the broker fails.
///
/// Returns `Ok(())` only for an ordered shutdown the supervisor asked for. A
/// lost connection surfaces as an end-of-stream error so the single caller can
/// run cleanup.
async fn supervise_generations(
    session: &mut BrokerSession,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError> {
    write_event(&mut session.writer, &BrokerEvent::Ready).await?;

    loop {
        tokio::select! {
            request = session.requests.recv() => {
                let request = match request {
                    Some(Ok(request)) => request,
                    Some(Err(error)) => return Err(error),
                    // The reader task ended without queueing an error, which
                    // still means the supervisor connection is gone.
                    None => return Err(ProcessBrokerError::disconnected()),
                };
                if handle_broker_request(
                    request,
                    &mut session.child_signal,
                    &mut session.lifetime_events,
                    &mut session.writer,
                    state,
                ).await? {
                    return Ok(());
                }
            }
            signal = session.child_signal.recv() => {
                if signal.is_none() {
                    return Err(ProcessBrokerError(ProcessBrokerErrorKind::SignalStreamClosed));
                }
                forward_reaped_children(
                    &mut session.writer,
                    &mut session.readiness_events,
                    state,
                ).await?;
            }
            _ = session.child_reap.tick(), if !state.processes.is_empty()
                || state.subreaper_active
                || !state.retiring.is_empty() => {
                forward_reaped_children(
                    &mut session.writer,
                    &mut session.readiness_events,
                    state,
                ).await?;
            }
            Some(observation) = session.readiness_events.recv() => {
                forward_readiness(&observation, &mut session.writer, state).await?;
            }
            Some(observation) = session.lifetime_events.recv() => {
                handle_lifetime_observation(observation, &mut session.writer, state).await?;
            }
        }
    }
}

async fn forward_readiness<W>(
    observation: &ReadinessObservation,
    writer: &mut W,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    let generation = observation.generation;
    state.awaiting_readiness.remove(&generation);
    if !state.generations.contains_key(&generation) {
        return Ok(());
    }
    let event = match &observation.result {
        Ok(()) => BrokerEvent::GenerationReady { generation },
        Err(error) => BrokerEvent::ReadinessFailed {
            generation,
            failure: readiness_failure(error),
        },
    };
    write_event(writer, &event).await
}

/// Forward every pending reap, each after the readiness its generation declared.
///
/// A short service can write its token and exit before the token was read. Its
/// reap would then arrive first and look like an exit without readiness, so it
/// is held back for a moment until the outcome is known. Only a declaration is
/// forwarded: that a service ended without one is what its exit already says.
/// A generation that outlives its launcher is not waited for.
async fn forward_reaped_children<W>(
    writer: &mut W,
    readiness: &mut mpsc::Receiver<ReadinessObservation>,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    let events = collect_child_events(state)?;
    // Generations which ended in this batch and were not reported yet. All of
    // them are retired already, so each can only be told ready from here.
    let mut ended: BTreeSet<Generation> = events
        .iter()
        .filter_map(|event| match event {
            BrokerEvent::Child { generation, event }
                if event.is_terminal() && !state.generations.contains_key(generation) =>
            {
                Some(*generation)
            }
            _ => None,
        })
        .collect();
    let deadline = Instant::now() + READINESS_SETTLE;
    for event in events {
        if let BrokerEvent::Child { generation, event } = &event
            && event.is_terminal()
            && ended.contains(generation)
        {
            while state.awaiting_readiness.contains(generation) {
                let Ok(Some(observation)) = timeout_at(deadline, readiness.recv()).await else {
                    break;
                };
                let observed = observation.generation;
                if !ended.contains(&observed) {
                    forward_readiness(&observation, writer, state).await?;
                    continue;
                }
                state.awaiting_readiness.remove(&observed);
                if observation.result.is_ok() {
                    let ready = BrokerEvent::GenerationReady {
                        generation: observed,
                    };
                    write_event(writer, &ready).await?;
                }
            }
            state.awaiting_readiness.remove(generation);
            ended.remove(generation);
        }
        write_event(writer, &event).await?;
    }
    Ok(())
}

async fn handle_lifetime_observation<W>(
    observation: LifetimeObservation,
    writer: &mut W,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    if let Some(event) = record_lifetime_observation(
        &observation,
        &mut state.generations,
        &mut state.processes,
        &mut state.retiring,
    )? {
        write_event(writer, &event).await?;
    }
    Ok(())
}

/// Apply a lifetime observation and return the event to forward, if any.
///
/// A generation whose launcher was already reaped completes here. Completion
/// ends the service by its own contract, so its group is retired, never
/// signalled, for shutdown to await any member which closed the descriptor but
/// is still exiting; the guard is disarmed afterwards, releasing its pin.
///
/// # Errors
///
/// Returns a guard ownership or disarm failure.
pub(super) fn record_lifetime_observation(
    observation: &LifetimeObservation,
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
    retiring: &mut RetiringGroups,
) -> Result<Option<BrokerEvent>, ProcessBrokerError> {
    let Some(entry) = generations.get_mut(&observation.generation) else {
        return Ok(None);
    };
    if entry.lifetime != LifetimeState::Tracking {
        return Ok(None);
    }
    let event = if observation.result.is_ok() {
        entry.lifetime = LifetimeState::Closed;
        BrokerEvent::LifetimeClosed {
            generation: observation.generation,
        }
    } else {
        entry.lifetime = LifetimeState::Failed;
        BrokerEvent::LifetimeFailed {
            generation: observation.generation,
        }
    };
    let generation_finished = entry.child.is_none();
    let (group, armed) = (entry.group, entry.guard.is_some());
    if generation_finished {
        // An armed guard's anchor still pins the group here, so no other
        // generation can hold its ID; a guard which already exited retired it.
        retire_completed_group(group, armed, retiring);
        disarm_generation_guard(observation.generation, generations, processes)?;
        generations.remove(&observation.generation);
    }
    Ok(Some(event))
}

fn readiness_failure(error: &ReadinessError) -> ReadinessFailure {
    match error {
        ReadinessError::Timeout => ReadinessFailure::Timeout,
        ReadinessError::Io(_) => ReadinessFailure::Descriptor,
        ReadinessError::InvalidToken => ReadinessFailure::InvalidToken,
    }
}

#[cfg(test)]
mod tests;
