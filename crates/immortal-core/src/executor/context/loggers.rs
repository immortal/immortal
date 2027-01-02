//! State of each supervised logger, and of their ordered shutdown.

use std::time::Instant;

use tokio::time::Instant as TokioInstant;

use super::super::{BrokerLoggerId, BrokerTaskId};
use crate::status::LoggerLastResult;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::executor) enum LoggerShutdownTier {
    FileAdapters,
    SharedLogger,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::executor) enum LoggerShutdownState {
    Running,
    Preparing {
        deadline: TokioInstant,
    },
    ClosingInputs {
        deadline: TokioInstant,
    },
    Draining {
        deadline: TokioInstant,
        tier: LoggerShutdownTier,
    },
    Terminating {
        deadline: TokioInstant,
        kill_sent: bool,
        tier: LoggerShutdownTier,
    },
    Complete,
}

impl LoggerShutdownState {
    pub(in crate::executor) const fn deadline(self) -> Option<TokioInstant> {
        match self {
            Self::Preparing { deadline }
            | Self::ClosingInputs { deadline }
            | Self::Draining { deadline, .. }
            | Self::Terminating { deadline, .. } => Some(deadline),
            Self::Running | Self::Complete => None,
        }
    }

    pub(in crate::executor) const fn permits_restart(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// One logger's most recent failure and where it falls among all of them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::executor) struct LoggerFailure {
    pub(in crate::executor) result: LoggerLastResult,
    /// Position in the supervisor-wide order of logger failures; a later
    /// failure has a larger value.
    pub(in crate::executor) order: u64,
    /// Task still awaiting collection after this failure. Its reap is cleanup
    /// of the failed start, so it must not replace the recorded cause; a reap
    /// of any other task is a new failure.
    pub(in crate::executor) cleanup: Option<BrokerTaskId>,
}

pub(in crate::executor) struct LoggerExecution {
    pub(in crate::executor) failure_streak: u32,
    /// Most recent failure, kept until this logger runs again so status can
    /// say why it is not healthy.
    pub(in crate::executor) last_failure: Option<LoggerFailure>,
    pub(in crate::executor) logger: BrokerLoggerId,
    pub(in crate::executor) state: LoggerExecutionState,
}

impl LoggerExecution {
    pub(in crate::executor) const fn new(logger: BrokerLoggerId) -> Self {
        Self {
            failure_streak: 0,
            last_failure: None,
            logger,
            state: LoggerExecutionState::Down,
        }
    }

    /// Record this logger's newest failure and advance the shared `failures`
    /// count that orders it after every earlier one.
    ///
    /// `cleanup` names the task whose later reap belongs to this failure.
    pub(in crate::executor) const fn record_failure(
        &mut self,
        failures: &mut u64,
        result: LoggerLastResult,
        cleanup: Option<BrokerTaskId>,
    ) {
        *failures = failures.saturating_add(1);
        self.last_failure = Some(LoggerFailure {
            result,
            order: *failures,
            cleanup,
        });
    }

    /// Whether reaping `task` only completes the failure already recorded.
    pub(in crate::executor) fn reap_completes_failure(&self, task: BrokerTaskId) -> bool {
        self.last_failure
            .is_some_and(|failure| failure.cleanup == Some(task))
    }
}

/// The most recent failure among loggers which have not run again since.
pub(in crate::executor) fn latest_logger_failure(
    loggers: &[LoggerExecution],
) -> Option<LoggerLastResult> {
    loggers
        .iter()
        .filter_map(|logger| logger.last_failure)
        .max_by_key(|failure| failure.order)
        .map(|failure| failure.result)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::executor) enum LoggerExecutionState {
    Down,
    Starting {
        task: BrokerTaskId,
        deadline: TokioInstant,
    },
    Running {
        task: BrokerTaskId,
        started_at: Instant,
    },
    Backoff {
        deadline: TokioInstant,
    },
    Failed,
    Killing {
        task: BrokerTaskId,
        deadline: TokioInstant,
    },
}

impl LoggerExecutionState {
    pub(in crate::executor) const fn task(self) -> Option<BrokerTaskId> {
        match self {
            Self::Starting { task, .. }
            | Self::Running { task, .. }
            | Self::Killing { task, .. } => Some(task),
            Self::Down | Self::Backoff { .. } | Self::Failed => None,
        }
    }

    pub(in crate::executor) const fn deadline(self) -> Option<TokioInstant> {
        match self {
            Self::Starting { deadline, .. }
            | Self::Backoff { deadline }
            | Self::Killing { deadline, .. } => Some(deadline),
            Self::Down | Self::Running { .. } | Self::Failed => None,
        }
    }
}
