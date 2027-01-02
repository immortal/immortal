//! How a service, its start, and a logger last ended.

use std::io;

use crate::process::{SpawnFailure, SpawnStage};

/// Last terminal generation outcome retained for diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LastResult {
    /// Main child exited with a status code.
    Exited(u8),
    /// Main child was terminated by a signal.
    Signaled(u8),
    /// Child creation or exec failed.
    SpawnFailed,
    /// Child failed to become ready before its deadline.
    ReadinessTimeout,
    /// A descriptor-tracked generation ended when its lifetime capability closed.
    LifetimeClosed,
    /// A descriptor-tracked generation violated its lifetime capability contract.
    LifetimeFailed,
}

impl LastResult {
    /// Stable display value.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Exited(code) => format!("exit:{code}"),
            Self::Signaled(signal) => format!("signal:{signal}"),
            Self::SpawnFailed => "spawn-failed".to_owned(),
            Self::ReadinessTimeout => "readiness-timeout".to_owned(),
            Self::LifetimeClosed => "lifetime-closed".to_owned(),
            Self::LifetimeFailed => "lifetime-failed".to_owned(),
        }
    }

    pub(crate) const fn code(self) -> (u8, u8) {
        match self {
            Self::Exited(value) => (1, value),
            Self::Signaled(value) => (2, value),
            Self::SpawnFailed => (3, 0),
            Self::ReadinessTimeout => (4, 0),
            Self::LifetimeClosed => (5, 0),
            Self::LifetimeFailed => (6, 0),
        }
    }

    pub(crate) const fn from_code(kind: u8, value: u8) -> Option<Self> {
        match kind {
            1 => Some(Self::Exited(value)),
            2 => Some(Self::Signaled(value)),
            3 if value == 0 => Some(Self::SpawnFailed),
            4 if value == 0 => Some(Self::ReadinessTimeout),
            5 if value == 0 => Some(Self::LifetimeClosed),
            6 if value == 0 => Some(Self::LifetimeFailed),
            _ => None,
        }
    }
}

/// Why a process could not be created: the stage that failed and its cause.
///
/// Status alone must answer why a service or logger is not running, because a
/// daemonized supervisor has nowhere else to report it. The value is three
/// fixed fields, so it needs no truncation or escaping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnDetail {
    /// Stage of process creation that failed.
    pub stage: SpawnStage,
    /// Classification of the failure.
    pub failure: SpawnFailure,
    /// Operating-system error number, when the failure carried one.
    pub os_error: Option<i32>,
}

impl SpawnDetail {
    /// Stable machine-readable value, such as `execute:os-error:2`.
    #[must_use]
    pub fn name(self) -> String {
        match self.os_error {
            Some(error) => format!("{}:{}:{error}", self.stage.name(), self.failure.name()),
            None => format!("{}:{}", self.stage.name(), self.failure.name()),
        }
    }

    /// Human-readable sentence fragment, such as
    /// `execution failed: No such file or directory (os error 2)`.
    #[must_use]
    pub fn describe(self) -> String {
        match (self.failure, self.os_error) {
            (SpawnFailure::OperatingSystem, Some(error)) => {
                format!(
                    "{} failed: {}",
                    self.stage,
                    io::Error::from_raw_os_error(error)
                )
            }
            (SpawnFailure::OperatingSystem, None) => format!("{} failed", self.stage),
            (SpawnFailure::TimedOut, _) => format!("{} timed out", self.stage),
            (SpawnFailure::InvalidHandshake, _) => {
                format!("{} returned an invalid record", self.stage)
            }
            (SpawnFailure::InvalidForkContract, _) => {
                format!("{} violated the fork contract", self.stage)
            }
        }
    }
}

/// Most recent failure of a logger stage, retained until loggers are healthy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggerLastResult {
    /// The logger process could not be created.
    SpawnFailed(SpawnDetail),
    /// The logger exited with a status code.
    Exited(u8),
    /// The logger was terminated by a signal.
    Signaled(u8),
}

impl LoggerLastResult {
    /// Stable machine-readable value.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::SpawnFailed(detail) => format!("spawn-failed:{}", detail.name()),
            Self::Exited(code) => format!("exit:{code}"),
            Self::Signaled(signal) => format!("signal:{signal}"),
        }
    }

    /// Human-readable sentence fragment naming the logger's failure.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::SpawnFailed(detail) => detail.describe(),
            Self::Exited(code) => format!("exited with status {code}"),
            Self::Signaled(signal) => format!("terminated by signal {signal}"),
        }
    }
}
