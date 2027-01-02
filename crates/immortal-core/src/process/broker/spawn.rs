//! Service and logger spawn preparation, group containment, and readiness or
//! lifetime descriptor wiring.
//!
//! [`handle_spawn`] and [`handle_logger_spawn`] are the two entry points
//! dispatch calls into. Each spawn first reserves a process group with an
//! out-of-group guard helper, whose unreaped anchor keeps the group and its ID
//! reserved while the guard is armed, joins the workload process into it, then
//! activates the guard: a helper event with the workload still owned is a
//! containment failure, not an ordinary exit, and the broker kills the
//! affected group. A spawn which fails once the group is reserved drops the
//! guard, which kills the group while the anchor still pins it, and retires
//! the group so shutdown awaits any member still exiting. Readiness and
//! lifetime tracking each materialize one dedicated socket pair mapped into
//! the child before it forks.
//!
//! Registering a generation also releases any retiring entry for its group
//! ID, before the `Started` acknowledgement is written: a new group can lead
//! an ID only after the old group drained, and a write failure must not leave
//! a stale entry that makes a kill path skip the new live group.

use std::collections::BTreeMap;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::net::UnixStream;

use crate::readiness::wait_for_ready as wait_for_readiness;
use crate::supervisor::Generation;

use super::error::ProcessBrokerError;
use super::logging::{BrokerLoggerId, BrokerLogging};
use super::reap::collect_closed_helper;
use super::retiring::RetiringGroups;
use super::state::{
    BrokerGeneration, BrokerOwnedProcess, BrokerRuntimeState, LifetimeObservation, LifetimeState,
    ReadinessObservation,
};
use super::wire::write_event;
use super::{
    BrokerEvent, ProcessCommand, ProcessDescriptor, ProcessGroupGuard, ProcessGroupId, ProcessId,
    SpawnError, SpawnFailure, SpawnStage, SpawnedProcess, spawn_with_descriptors_in_group,
};

pub(super) const GROUP_GUARD_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);
const READINESS_DESCRIPTOR: i32 = 3;
const LIFETIME_DESCRIPTOR: i32 = 4;

pub(super) async fn handle_spawn<W>(
    generation: Generation,
    command: ProcessCommand,
    startup_timeout: Duration,
    readiness_timeout: Option<Duration>,
    lifetime_tracking: bool,
    writer: &mut W,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    if state.generations.contains_key(&generation) {
        return write_event(writer, &refused_spawn(generation)).await;
    }
    let prepared = match prepare_service_spawn(
        command,
        readiness_timeout,
        lifetime_tracking,
        &state.logging,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            return write_event(writer, &unprepared_spawn(generation, &error)).await;
        }
    };
    let PreparedServiceSpawn {
        command,
        descriptors,
        lifetime_waiter,
        readiness_waiter,
    } = prepared;
    match spawn_guarded(command, startup_timeout, descriptors, &mut state.retiring) {
        Ok(guarded) => {
            let event = register_spawned_service(
                generation,
                guarded,
                lifetime_waiter,
                lifetime_tracking,
                readiness_waiter,
                state,
            );
            write_event(writer, &event).await
        }
        Err(failure) => {
            let event = account_failed_spawn(generation, &failure, &mut state.processes)?;
            write_event(writer, &event).await
        }
    }
}

fn register_spawned_service(
    generation: Generation,
    guarded: GuardedSpawn,
    lifetime_waiter: Option<UnixStream>,
    lifetime_tracking: bool,
    readiness_waiter: Option<(UnixStream, Duration)>,
    state: &mut BrokerRuntimeState,
) -> BrokerEvent {
    if let Some((mut broker_stream, timeout)) = readiness_waiter {
        let sender = state.readiness_sender.clone();
        state.awaiting_readiness.insert(generation);
        tokio::spawn(async move {
            let result = wait_for_readiness(&mut broker_stream, timeout).await;
            let _ = sender
                .send(ReadinessObservation { generation, result })
                .await;
        });
    }
    if let Some(mut broker_stream) = lifetime_waiter {
        let sender = state.lifetime_sender.clone();
        tokio::spawn(async move {
            let result = wait_for_lifetime_close(&mut broker_stream).await;
            let _ = sender
                .send(LifetimeObservation { generation, result })
                .await;
        });
    }
    let lifetime = if lifetime_tracking {
        LifetimeState::Tracking
    } else {
        LifetimeState::Foreground
    };
    register_guarded(generation, guarded, lifetime, state)
}

/// Record a guarded spawn, its child, and its helper as owned.
fn register_guarded(
    generation: Generation,
    guarded: GuardedSpawn,
    lifetime: LifetimeState,
    state: &mut BrokerRuntimeState,
) -> BrokerEvent {
    let GuardedSpawn {
        child,
        guard,
        guard_process,
    } = guarded;
    state
        .processes
        .insert(child.process(), BrokerOwnedProcess::Generation(generation));
    state
        .processes
        .insert(guard_process, BrokerOwnedProcess::Guard(generation));
    register_generation(
        &mut state.generations,
        &mut state.retiring,
        generation,
        BrokerGeneration {
            child: Some(child),
            group: child.group(),
            guard: Some(guard),
            lifetime,
        },
    );
    BrokerEvent::Started {
        generation,
        process: child.process(),
        group: child.group(),
    }
}

/// Record a newly spawned generation as owned.
///
/// A new group can lead its ID only after every member of an older group with
/// that ID was reaped, so any retiring entry for the ID is already satisfied.
/// It is forgotten here, before any fallible acknowledgement I/O, so no kill
/// path can mistake the new live group for the drained one.
fn register_generation(
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    retiring: &mut RetiringGroups,
    generation: Generation,
    entry: BrokerGeneration,
) {
    retiring.forget(entry.group);
    generations.insert(generation, entry);
}

/// Keep what a failed start left behind, until it is reaped, and report it.
///
/// # Errors
///
/// Returns a failure to collect the helper of the dropped guard.
fn account_failed_spawn(
    generation: Generation,
    failure: &GuardedSpawnFailure,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
) -> Result<BrokerEvent, ProcessBrokerError> {
    if let Some(helper) = failure.helper {
        collect_closed_helper(generation, helper, processes)?;
    }
    let error = &failure.error;
    if let Some(process) = error.cleanup_pending() {
        processes.insert(process, BrokerOwnedProcess::Generation(generation));
    }
    Ok(BrokerEvent::SpawnFailed {
        generation,
        stage: error.stage(),
        failure: error.failure(),
        os_error: error.raw_os_error(),
        cleanup_pending: error.cleanup_pending(),
    })
}

/// A request that the broker's own state rules out.
const fn refused_spawn(generation: Generation) -> BrokerEvent {
    BrokerEvent::SpawnFailed {
        generation,
        stage: SpawnStage::Specification,
        failure: SpawnFailure::InvalidForkContract,
        os_error: None,
        cleanup_pending: None,
    }
}

/// A start that failed before a group was reserved for it.
fn unprepared_spawn(generation: Generation, error: &io::Error) -> BrokerEvent {
    BrokerEvent::SpawnFailed {
        generation,
        stage: SpawnStage::DescriptorMapping,
        failure: SpawnFailure::OperatingSystem,
        os_error: error.raw_os_error(),
        cleanup_pending: None,
    }
}

struct PreparedServiceSpawn {
    command: ProcessCommand,
    descriptors: Vec<ProcessDescriptor>,
    lifetime_waiter: Option<UnixStream>,
    readiness_waiter: Option<(UnixStream, Duration)>,
}

struct GuardedSpawn {
    child: SpawnedProcess,
    guard: ProcessGroupGuard,
    guard_process: ProcessId,
}

/// Spawn `command` into a freshly reserved group under an armed guard.
///
/// A failure once the group is reserved drops the guard, whose helper kills
/// the group while its anchor still pins the ID, so the group is retired for
/// shutdown to await any member which is still exiting. A failure to reserve
/// leaves no group to retire.
///
/// # Errors
///
/// Returns the reservation, spawn, or activation failure, naming the child
/// left for the broker to reap when one exists.
fn spawn_guarded(
    command: ProcessCommand,
    startup_timeout: Duration,
    descriptors: impl IntoIterator<Item = ProcessDescriptor>,
    retiring: &mut RetiringGroups,
) -> Result<GuardedSpawn, GuardedSpawnFailure> {
    let guard = ProcessGroupGuard::new().map_err(|error| GuardedSpawnFailure {
        error: guard_spawn_error(error, None),
        helper: None,
    })?;
    let helper = guard.process().ok();
    let failed = |error| GuardedSpawnFailure { error, helper };
    let group = guard
        .group()
        .map_err(|error| failed(guard_spawn_error(error, None)))?;
    let joined =
        join_guarded_group(command, startup_timeout, descriptors, guard, group).map_err(failed);
    if joined.is_err() {
        retiring.retire(group);
    }
    joined
}

/// A guarded spawn that failed after its guard was reserved.
///
/// The dropped guard closed its owner socket and cleaned up its helper within
/// fork's deadline; `helper` names that helper so the caller can probe it and
/// track one that is still not collected.
struct GuardedSpawnFailure {
    error: SpawnError,
    helper: Option<ProcessId>,
}

fn join_guarded_group(
    command: ProcessCommand,
    startup_timeout: Duration,
    descriptors: impl IntoIterator<Item = ProcessDescriptor>,
    mut guard: ProcessGroupGuard,
    group: ProcessGroupId,
) -> Result<GuardedSpawn, SpawnError> {
    let child = spawn_with_descriptors_in_group(command, startup_timeout, descriptors, group)?;
    guard
        .activate(GROUP_GUARD_CLEANUP_TIMEOUT)
        .map_err(|error| guard_spawn_error(error, Some(child.process())))?;
    let guard_process = guard
        .process()
        .map_err(|error| guard_spawn_error(error, Some(child.process())))?;
    Ok(GuardedSpawn {
        child,
        guard,
        guard_process,
    })
}

fn guard_spawn_error(error: io::Error, cleanup_pending: Option<ProcessId>) -> SpawnError {
    SpawnError {
        stage: SpawnStage::ProcessGroup,
        failure: SpawnFailure::OperatingSystem,
        cleanup_pending,
        source: Some(error),
    }
}

fn prepare_service_spawn(
    command: ProcessCommand,
    readiness_timeout: Option<Duration>,
    lifetime_tracking: bool,
    logging: &BrokerLogging,
) -> io::Result<PreparedServiceSpawn> {
    let mut descriptors = logging.service_descriptors()?;
    let (command, readiness_waiter) = match prepare_readiness(command, readiness_timeout)? {
        PreparedReadiness::Immediate(command) => (command, None),
        PreparedReadiness::Descriptor {
            command,
            child_descriptor,
            broker_stream,
            timeout,
        } => {
            descriptors.push(child_descriptor);
            (command, Some((broker_stream, timeout)))
        }
    };
    let (command, lifetime_waiter) =
        prepare_lifetime(command, lifetime_tracking, &mut descriptors)?;
    Ok(PreparedServiceSpawn {
        command,
        descriptors,
        lifetime_waiter,
        readiness_waiter,
    })
}

pub(super) async fn handle_logger_spawn<W>(
    generation: Generation,
    logger: BrokerLoggerId,
    startup_timeout: Duration,
    writer: &mut W,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    if state.generations.contains_key(&generation)
        || !state.logging.is_available(logger, generation)
    {
        return write_event(writer, &refused_spawn(generation)).await;
    }
    let (command, descriptors) = match state.logging.logger_command(logger) {
        Ok(prepared) => prepared,
        Err(error) => {
            return write_event(writer, &unprepared_spawn(generation, &error)).await;
        }
    };
    let event = match spawn_guarded(command, startup_timeout, descriptors, &mut state.retiring) {
        Ok(guarded) => {
            state.logging.register(logger, generation)?;
            register_guarded(generation, guarded, LifetimeState::Foreground, state)
        }
        Err(failure) => account_failed_spawn(generation, &failure, &mut state.processes)?,
    };
    write_event(writer, &event).await
}

/// Start the stop hook of supervisor-loss cleanup in a guarded group.
///
/// Nobody is left to receive events, so a failed start is only returned as
/// `false`. A child it left is registered, to be awaited like the hook itself.
///
/// # Errors
///
/// Returns a failure to collect the helper of a failed start.
pub(super) fn spawn_guarded_hook(
    generation: Generation,
    command: ProcessCommand,
    startup_timeout: Duration,
    state: &mut BrokerRuntimeState,
) -> Result<bool, ProcessBrokerError> {
    match spawn_guarded(command, startup_timeout, [], &mut state.retiring) {
        Ok(guarded) => {
            register_guarded(generation, guarded, LifetimeState::Foreground, state);
            Ok(true)
        }
        Err(failure) => {
            account_failed_spawn(generation, &failure, &mut state.processes)?;
            Ok(false)
        }
    }
}

enum PreparedReadiness {
    Immediate(ProcessCommand),
    Descriptor {
        command: ProcessCommand,
        child_descriptor: ProcessDescriptor,
        broker_stream: UnixStream,
        timeout: Duration,
    },
}

fn prepare_readiness(
    mut command: ProcessCommand,
    timeout: Option<Duration>,
) -> io::Result<PreparedReadiness> {
    let Some(timeout) = timeout else {
        return Ok(PreparedReadiness::Immediate(command));
    };
    command.environment_variable("IMMORTAL_READY_FD", READINESS_DESCRIPTOR.to_string());
    let pair = fork::socket_pair_cloexec()?;
    let (broker_descriptor, child_descriptor) = pair.into_parts();
    let child_descriptor = ProcessDescriptor::map(child_descriptor, READINESS_DESCRIPTOR)?;
    let stream = StdUnixStream::from(broker_descriptor);
    stream.set_nonblocking(true)?;
    let broker_stream = UnixStream::from_std(stream)?;
    Ok(PreparedReadiness::Descriptor {
        command,
        child_descriptor,
        broker_stream,
        timeout,
    })
}

fn prepare_lifetime(
    mut command: ProcessCommand,
    enabled: bool,
    descriptors: &mut Vec<ProcessDescriptor>,
) -> io::Result<(ProcessCommand, Option<UnixStream>)> {
    if !enabled {
        return Ok((command, None));
    }
    command.environment_variable("IMMORTAL_LIFETIME_FD", LIFETIME_DESCRIPTOR.to_string());
    let pair = fork::socket_pair_cloexec()?;
    let (broker_descriptor, child_descriptor) = pair.into_parts();
    descriptors.push(ProcessDescriptor::map(
        child_descriptor,
        LIFETIME_DESCRIPTOR,
    )?);
    let stream = StdUnixStream::from(broker_descriptor);
    stream.shutdown(Shutdown::Write)?;
    stream.set_nonblocking(true)?;
    Ok((command, Some(UnixStream::from_std(stream)?)))
}

async fn wait_for_lifetime_close(stream: &mut UnixStream) -> io::Result<()> {
    let mut unexpected = [0_u8; 1];
    match stream.read(&mut unexpected).await? {
        0 => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lifetime descriptor received data before closing",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;

    use crate::supervisor::Generation;

    use super::super::ProcessGroupId;
    use super::{BrokerGeneration, LifetimeState, RetiringGroups, register_generation};

    /// Registration itself releases a stale retiring entry for the new group's
    /// ID, so no later failure can leave a kill path skipping the live group.
    #[test]
    fn registering_a_generation_releases_a_stale_retiring_entry() -> Result<(), Box<dyn Error>> {
        let generation = Generation::new(1).ok_or("invalid test generation")?;
        let reused = ProcessGroupId::try_from(4_242)?;
        let unrelated = ProcessGroupId::try_from(4_343)?;
        let mut generations = BTreeMap::new();
        let mut retiring = RetiringGroups::default();
        retiring.retire(reused);
        retiring.retire(unrelated);

        register_generation(
            &mut generations,
            &mut retiring,
            generation,
            BrokerGeneration {
                child: None,
                guard: None,
                group: reused,
                lifetime: LifetimeState::Foreground,
            },
        );
        assert!(generations.contains_key(&generation));
        assert!(!retiring.contains(reused));
        assert!(
            retiring.contains(unrelated),
            "only the reused ID is released"
        );
        Ok(())
    }
}
