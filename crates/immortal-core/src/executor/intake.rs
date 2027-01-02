//! Choice of the next event that the executor loop handles.
//!
//! All sources are awaited together, and a broker answer that has arrived is
//! taken before a deadline that has passed: a timer must not act on a wait that
//! the answer already ended.

use std::{future::pending, io};

use tokio::{sync::mpsc, time::Instant as TokioInstant};

use super::{
    ControlCommand, ExecutorError, ExecutorEvent, ProcessBrokerClient, ProcessBrokerError,
    ProcessBrokerEvent, RuntimeWatch, TerminationSignals,
};

pub(super) async fn next_executor_event(
    client: &mut ProcessBrokerClient,
    signals: &mut TerminationSignals,
    controls: &mut Option<&mut mpsc::Receiver<ControlCommand>>,
    runtime: &mut RuntimeWatch<'_>,
    deadline: Option<TokioInstant>,
) -> Result<ExecutorEvent, ExecutorError> {
    select_executor_event(
        client.next_event(),
        signals.recv(),
        receive_control(controls),
        runtime.lost(),
        wait_for_deadline(deadline),
    )
    .await
}

/// Take the first ready source, in a fixed order: broker, shutdown, control,
/// the loss of the runtime directory, then the deadline.
///
/// A broker answer that already arrived must win over a deadline that passed
/// meanwhile, or the timer would act on a wait the answer has already ended.
/// An unbiased choice let the deadline win about three times in four. Taking
/// the broker first could delay the other sources only while broker events
/// keep arriving; they are bounded by the processes the broker owns and by a
/// 32-event queue, so a burst ends and the other sources are polled again.
/// Every wait is cancellation-safe.
pub(super) async fn select_executor_event<B, S, C, L, T>(
    broker: B,
    shutdown: S,
    control: C,
    lost: L,
    timer: T,
) -> Result<ExecutorEvent, ExecutorError>
where
    B: Future<Output = Result<ProcessBrokerEvent, ProcessBrokerError>>,
    S: Future<Output = io::Result<()>>,
    C: Future<Output = Option<ControlCommand>>,
    L: Future<Output = ()>,
    T: Future<Output = ()>,
{
    tokio::select! {
        biased;
        event = broker => Ok(ExecutorEvent::Broker(event?)),
        shutdown = shutdown => {
            shutdown?;
            Ok(ExecutorEvent::Shutdown)
        }
        command = control => Ok(command.map_or(
            ExecutorEvent::ControlClosed,
            ExecutorEvent::Control,
        )),
        () = lost => Ok(ExecutorEvent::RuntimeLost),
        () = timer => Ok(ExecutorEvent::Timer),
    }
}

pub(super) async fn receive_control(
    controls: &mut Option<&mut mpsc::Receiver<ControlCommand>>,
) -> Option<ControlCommand> {
    match controls {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

pub(super) async fn wait_for_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests;
