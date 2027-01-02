//! Direct process creation: fork, process-group ownership, and descriptors.
//!
//! `spawn`/`spawn_with_descriptors` prepare and execute one [`ProcessCommand`]
//! inside a brand-new process group through the canonical `fork` crate, and
//! [`spawn_with_descriptors_in_group`] joins an already-reserved group so the
//! broker can guard a spawn with [`ProcessGroupGuard`] before the workload can
//! run unsupervised. Armed-group signals cross that guard's helper, which owns
//! the anchor: an unobserved helper death must not enable direct numeric-ID
//! delivery. Only descriptors named in the explicit allow-list survive
//! `execve`; every other descriptor is closed by the `fork` boundary first.
//! Success means the child completed its startup handshake before the bounded
//! deadline. Any stage that fails after the child exists — a missing process
//! group from `fork`'s contract, a lost handshake — still reports the exact
//! child left for the broker to reap, so a failed spawn never leaks a process.
//!
//! This module is intended to run only inside Immortal's single-threaded
//! process broker; it must not be called from the multi-threaded supervisor
//! runtime. Immortal's broker retains waitable children (SIGCHLD not ignored
//! and `SA_NOCLDWAIT` unset) and serializes policy changes and collection.
//! Fork also permits guard/spawn creation under auto-reaping, but then refuses
//! unpinned owner-side cleanup signals: stopped helpers cannot be resumed or
//! killed, and failed-spawn children may be reported rather than terminated.
//! Returned cleanup PIDs are collection obligations, not independent signal
//! authority. Group IDs after disarm are observation-only and may be reused.

mod error;

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;

pub use self::error::{SpawnError, SpawnFailure, SpawnStage};
use self::error::{spawn_error_from_fork, specification_error};
use super::command::{ProcessCommand, SupplementaryGroups};
use super::identity::{ProcessGroupId, ProcessId};
use super::signal::ProcessSignal;

/// Successfully executed direct child and its dedicated generation group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnedProcess {
    process: ProcessId,
    group: ProcessGroupId,
}

/// Own the helper whose unreaped anchor reserves a generation's group.
/// Armed-group signals must cross this helper, not use the numeric ID directly.
#[derive(Debug)]
pub(crate) struct ProcessGroupGuard(fork::ProcessGroupGuard);

impl ProcessGroupGuard {
    /// Create a helper-owned anchor pin without changing the owner's policy.
    /// Auto-reaping does not prevent creation, but limits owner-side cleanup.
    pub(crate) fn new() -> io::Result<Self> {
        fork::ProcessGroupGuard::new().map(Self)
    }

    /// Observe the reserved group; armed delivery must still cross the helper.
    pub(crate) fn group(&self) -> io::Result<ProcessGroupId> {
        ProcessGroupId::new(self.0.process_group().get()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "fork returned an invalid guarded process group",
            )
        })
    }

    /// Identify the helper for reap correlation, not independent signal authority.
    pub(crate) fn process(&self) -> io::Result<ProcessId> {
        ProcessId::new(self.0.guard_process().get()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "fork returned an invalid process-group guard",
            )
        })
    }

    /// Record workload membership; activation does not release the anchor.
    pub(crate) fn activate(&mut self, timeout: Duration) -> io::Result<()> {
        self.0.activate(timeout)
    }

    /// Deliver through the helper while it holds the anchor, never directly.
    /// Returns timeout, helper-loss, or delivery errors; timeout does not cancel
    /// an already queued request, and helper loss must not trigger a direct retry.
    pub(crate) fn signal_group(&self, signal: ProcessSignal, timeout: Duration) -> io::Result<()> {
        self.0.signal_group(signal.into_fork(), timeout)
    }

    /// Release the pin after helper cleanup; its group is then observation-only.
    /// Returns cleanup/policy errors; final helper collection depends on kernel progress.
    pub(crate) fn disarm(self, timeout: Duration) -> io::Result<()> {
        self.0.disarm(timeout)
    }
}

/// One owned descriptor explicitly permitted to survive child execution.
///
/// Descriptors not present in this plan are closed by the canonical `fork`
/// boundary before `execve`. A descriptor may retain its current number or be
/// mapped to a deliberate child-facing number.
#[derive(Debug)]
pub struct ProcessDescriptor {
    source: OwnedFd,
    target: RawFd,
}

impl ProcessDescriptor {
    /// Preserve an owned descriptor at its current number in the child.
    #[must_use]
    pub fn inherit(source: OwnedFd) -> Self {
        let target = source.as_raw_fd();
        Self { source, target }
    }

    /// Map an owned descriptor to an explicit child-facing number.
    ///
    /// # Errors
    ///
    /// Returns `InvalidInput` when the requested descriptor number is negative.
    pub fn map(source: OwnedFd, target: RawFd) -> io::Result<Self> {
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child descriptor target must not be negative",
            ));
        }
        Ok(Self { source, target })
    }
}

impl SpawnedProcess {
    /// Describe a child for unit tests that must not spawn one.
    #[cfg(test)]
    pub(crate) const fn for_test(process: ProcessId, group: ProcessGroupId) -> Self {
        Self { process, group }
    }

    /// Return the main direct child.
    #[must_use]
    pub const fn process(self) -> ProcessId {
        self.process
    }

    /// Return the group observed at creation, not a permanent signal token.
    /// Delivery requires a retained guard pin or an owned unreaped leader PID.
    #[must_use]
    pub const fn group(self) -> ProcessGroupId {
        self.group
    }
}

/// Prepare and execute one command in a new process group.
///
/// This blocking mechanism is intended to run only inside Immortal's
/// single-threaded process broker. Success means `execve` completed before the
/// bounded startup deadline.
///
/// # Errors
///
/// Returns a stable preparation or fork failure while retaining any child that
/// still requires broker cleanup.
pub fn spawn(
    command: ProcessCommand,
    startup_timeout: Duration,
) -> Result<SpawnedProcess, SpawnError> {
    spawn_prepared(command, startup_timeout, [], fork::ProcessGroup::New)
}

/// Prepare and execute one command with an explicit descriptor allow-list.
///
/// Only standard input/output/error and the descriptors supplied here can
/// survive successful execution. Descriptor targets must be unique.
///
/// # Errors
///
/// Returns a stable preparation or fork failure while retaining any child that
/// still requires broker cleanup.
pub fn spawn_with_descriptors(
    command: ProcessCommand,
    startup_timeout: Duration,
    descriptors: impl IntoIterator<Item = ProcessDescriptor>,
) -> Result<SpawnedProcess, SpawnError> {
    spawn_prepared(
        command,
        startup_timeout,
        descriptors,
        fork::ProcessGroup::New,
    )
}

pub(super) fn spawn_with_descriptors_in_group(
    command: ProcessCommand,
    startup_timeout: Duration,
    descriptors: impl IntoIterator<Item = ProcessDescriptor>,
    group: ProcessGroupId,
) -> Result<SpawnedProcess, SpawnError> {
    let group = fork::ProcessGroupId::new(group.get()).ok_or(SpawnError {
        stage: SpawnStage::ProcessGroup,
        failure: SpawnFailure::InvalidForkContract,
        cleanup_pending: None,
        source: None,
    })?;
    spawn_prepared(
        command,
        startup_timeout,
        descriptors,
        fork::ProcessGroup::Join(group),
    )
}

fn spawn_prepared(
    command: ProcessCommand,
    startup_timeout: Duration,
    descriptors: impl IntoIterator<Item = ProcessDescriptor>,
    group: fork::ProcessGroup,
) -> Result<SpawnedProcess, SpawnError> {
    let mut prepared = fork::PreparedCommand::new(&command.program).map_err(specification_error)?;
    for argument in command.arguments {
        prepared.arg(argument).map_err(specification_error)?;
    }
    prepared.clear_environment();
    for (key, value) in command.environment {
        prepared
            .environment(key, value)
            .map_err(specification_error)?;
    }
    if let Some(directory) = command.working_directory {
        prepared
            .current_directory(directory)
            .map_err(specification_error)?;
    }
    if let Some(credentials) = command.credentials {
        let supplementary_groups = match credentials.supplementary_groups {
            SupplementaryGroups::Preserve => fork::SupplementaryGroups::Preserve,
            SupplementaryGroups::Set(groups) => fork::SupplementaryGroups::Set(groups),
        };
        prepared.credentials(fork::ProcessCredentials::new(
            credentials.user,
            credentials.group,
            supplementary_groups,
        ));
    }
    for descriptor in descriptors {
        prepared
            .map_descriptor(descriptor.source, descriptor.target)
            .map_err(specification_error)?;
    }
    prepared.process_group(group);
    let child = prepared
        .spawn(startup_timeout)
        .map_err(spawn_error_from_fork)?;
    let process = ProcessId(child.process().get());
    let Some(group) = child.process_group() else {
        let _ = fork::signal_process(child.process(), fork::Signal::KILL);
        let cleanup_pending = match fork::wait_event(child.process()) {
            Ok(_) => None,
            Err(_) => Some(process),
        };
        return Err(SpawnError {
            stage: SpawnStage::ProcessGroup,
            failure: SpawnFailure::InvalidForkContract,
            cleanup_pending,
            source: None,
        });
    };
    Ok(SpawnedProcess {
        process,
        group: ProcessGroupId(group.get()),
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use super::{ProcessCommand, SpawnFailure, SpawnStage, spawn};

    #[test]
    fn invalid_command_fails_before_fork() -> Result<(), Box<dyn std::error::Error>> {
        let Err(error) = spawn(ProcessCommand::new(""), Duration::from_secs(1)) else {
            return Err(io::Error::other("an empty executable unexpectedly spawned").into());
        };
        assert_eq!(error.stage(), SpawnStage::Specification);
        assert_eq!(error.failure(), SpawnFailure::OperatingSystem);
        assert!(error.cleanup_pending().is_none());
        Ok(())
    }
}
