//! What the supervisor records about its service to answer a status request.

use std::{io, path::PathBuf, time::Instant};

use tokio::time::Instant as TokioInstant;

use super::super::{
    ChildResult, Generation, LastResult, OwnedPidFile, ProcessId, RestartTracker, ServiceConfig,
    StateMachine, StatusSnapshot, SupervisorOrigin, SupervisorState, elapsed_seconds,
    logger_status, reported_command,
};
use super::loggers::{LoggerExecution, latest_logger_failure};
use crate::{
    diagnostic::report,
    status::{LoggerStatus, SpawnDetail},
};

pub(in crate::executor) struct RuntimeStatus {
    pub(in crate::executor) command: Vec<String>,
    pub(in crate::executor) down_since: Option<Instant>,
    pub(in crate::executor) failures: u64,
    /// Generation which succeeded and was left down by its restart policy.
    pub(in crate::executor) completed: Option<Generation>,
    pub(in crate::executor) last_result: Option<ChildResult>,
    pub(in crate::executor) last_readiness_failed: bool,
    pub(in crate::executor) last_start_failed: bool,
    /// Stage and cause of the most recent failed start, published only while
    /// `last_start_failed` holds.
    pub(in crate::executor) last_spawn_failure: Option<SpawnDetail>,
    pub(in crate::executor) main_pid: Option<u32>,
    pub(in crate::executor) origin: SupervisorOrigin,
    pub(in crate::executor) main_pid_file: Option<OwnedPidFile>,
    pub(in crate::executor) main_pid_path: Option<PathBuf>,
    pub(in crate::executor) readiness_failed: bool,
    pub(in crate::executor) started_at: Option<Instant>,
}

impl RuntimeStatus {
    pub(in crate::executor) fn new(config: &ServiceConfig) -> Self {
        Self {
            command: reported_command(&config.command),
            down_since: None,
            failures: 0,
            completed: None,
            last_result: None,
            last_readiness_failed: false,
            last_start_failed: false,
            last_spawn_failure: None,
            main_pid: None,
            origin: SupervisorOrigin::Operator,
            main_pid_file: None,
            main_pid_path: config.pid_files.main.clone(),
            readiness_failed: false,
            started_at: None,
        }
    }

    /// Record the running process and publish its PID file.
    ///
    /// The file only informs others. One that cannot be written, because its
    /// directory is gone or the disk is full, is reported and never ends a
    /// service that runs.
    pub(in crate::executor) fn publish_main_pid(&mut self, process: ProcessId) -> io::Result<()> {
        let process = u32::try_from(process.get())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "child PID is outside u32"))?;
        self.main_pid = Some(process);
        self.main_pid_file = self.main_pid_path.as_deref().and_then(|path| {
            OwnedPidFile::publish(path, process)
                .inspect_err(|error| {
                    report(format_args!(
                        "immortal: unable to write PID file {}: {error}",
                        path.display()
                    ));
                })
                .ok()
        });
        Ok(())
    }

    pub(in crate::executor) fn clear_main_pid(&mut self) {
        self.main_pid = None;
        self.main_pid_file = None;
    }

    pub(in crate::executor) fn snapshot(
        &self,
        machine: &StateMachine,
        tracker: &RestartTracker,
        deadline: Option<TokioInstant>,
        loggers: &[LoggerExecution],
    ) -> StatusSnapshot {
        let mut snapshot = StatusSnapshot::from_machine(machine);
        snapshot.supervisor_pid = Some(std::process::id());
        snapshot.main_pid = self.main_pid;
        snapshot.managed = self.origin == SupervisorOrigin::Manager;
        snapshot.uptime_seconds = self.started_at.map(elapsed_seconds);
        snapshot.down_seconds = self.down_since.map(elapsed_seconds);
        snapshot.starts = tracker.total_starts();
        snapshot.failures = self.failures;
        snapshot.completed = self.completed.is_some();
        snapshot.last_result = self.last_result.map(|result| {
            if self.last_readiness_failed {
                LastResult::ReadinessTimeout
            } else if self.last_start_failed {
                LastResult::SpawnFailed
            } else {
                match result {
                    ChildResult::Exited(code) => LastResult::Exited(code),
                    ChildResult::Signaled(signal) => LastResult::Signaled(signal),
                    ChildResult::LifetimeClosed => LastResult::LifetimeClosed,
                    ChildResult::LifetimeFailed => LastResult::LifetimeFailed,
                }
            }
        });
        snapshot.backoff_seconds = if matches!(machine.state(), SupervisorState::Backoff { .. }) {
            deadline.map(|deadline| {
                deadline
                    .saturating_duration_since(TokioInstant::now())
                    .as_secs()
            })
        } else {
            None
        };
        snapshot.last_spawn_failure = if snapshot.last_result == Some(LastResult::SpawnFailed) {
            self.last_spawn_failure
        } else {
            None
        };
        snapshot.logger = logger_status(loggers);
        // A failure is published only as the reason a stage is not running.
        snapshot.logger_last_result = match snapshot.logger {
            LoggerStatus::Starting | LoggerStatus::Backoff | LoggerStatus::Failed => {
                latest_logger_failure(loggers)
            }
            LoggerStatus::NotConfigured | LoggerStatus::Ready => None,
        };
        snapshot.command.clone_from(&self.command);
        snapshot
    }
}
