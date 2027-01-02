//! Why a process could not be started, and at which step.
//!
//! The stage and the kind of failure have stable names for the status and
//! stable codes for the broker protocol.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
};

use super::super::identity::ProcessId;

/// Stable stage at which direct process creation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnStage {
    Specification,
    Fork,
    ProcessGroup,
    CurrentDirectory,
    DescriptorMapping,
    Execute,
    StartupHandshake,
    Identity,
    SignalState,
}

impl Display for SpawnStage {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Specification => "command specification",
            Self::Fork => "fork",
            Self::ProcessGroup => "process-group setup",
            Self::CurrentDirectory => "working-directory change",
            Self::DescriptorMapping => "descriptor mapping",
            Self::Execute => "execution",
            Self::StartupHandshake => "startup handshake",
            Self::Identity => "identity transition",
            Self::SignalState => "signal-state reset",
        })
    }
}

impl SpawnStage {
    /// Stable lowercase name used in status output.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Specification => "specification",
            Self::Fork => "fork",
            Self::ProcessGroup => "process-group",
            Self::CurrentDirectory => "working-directory",
            Self::DescriptorMapping => "descriptors",
            Self::Execute => "execute",
            Self::StartupHandshake => "handshake",
            Self::Identity => "identity",
            Self::SignalState => "signals",
        }
    }

    /// Stable wire code shared by the broker and control protocols.
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Specification => 1,
            Self::Fork => 2,
            Self::ProcessGroup => 3,
            Self::CurrentDirectory => 4,
            Self::DescriptorMapping => 5,
            Self::Execute => 6,
            Self::StartupHandshake => 7,
            Self::Identity => 8,
            Self::SignalState => 9,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Specification),
            2 => Some(Self::Fork),
            3 => Some(Self::ProcessGroup),
            4 => Some(Self::CurrentDirectory),
            5 => Some(Self::DescriptorMapping),
            6 => Some(Self::Execute),
            7 => Some(Self::StartupHandshake),
            8 => Some(Self::Identity),
            9 => Some(Self::SignalState),
            _ => None,
        }
    }
}

/// Stable classification for a failed process creation attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnFailure {
    OperatingSystem,
    TimedOut,
    InvalidHandshake,
    InvalidForkContract,
}

impl SpawnFailure {
    /// Stable lowercase name used in status output.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OperatingSystem => "os-error",
            Self::TimedOut => "timed-out",
            Self::InvalidHandshake => "invalid-handshake",
            Self::InvalidForkContract => "invalid-fork-contract",
        }
    }

    /// Stable wire code shared by the broker and control protocols.
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::OperatingSystem => 1,
            Self::TimedOut => 2,
            Self::InvalidHandshake => 3,
            Self::InvalidForkContract => 4,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::OperatingSystem),
            2 => Some(Self::TimedOut),
            3 => Some(Self::InvalidHandshake),
            4 => Some(Self::InvalidForkContract),
            _ => None,
        }
    }
}

/// Failure to prepare, fork, or execute one process generation.
#[derive(Debug)]
pub struct SpawnError {
    pub(in crate::process) stage: SpawnStage,
    pub(in crate::process) failure: SpawnFailure,
    pub(in crate::process) cleanup_pending: Option<ProcessId>,
    pub(in crate::process) source: Option<io::Error>,
}

impl SpawnError {
    /// Return the stable failure stage.
    #[must_use]
    pub const fn stage(&self) -> SpawnStage {
        self.stage
    }

    /// Return the stable failure classification.
    #[must_use]
    pub const fn failure(&self) -> SpawnFailure {
        self.failure
    }

    /// Return a child retained as a collection obligation, not signal authority.
    /// The owner must retain waitable ownership and serialize its collection.
    #[must_use]
    pub const fn cleanup_pending(&self) -> Option<ProcessId> {
        self.cleanup_pending
    }

    /// Return the operating-system error number when one was reported.
    #[must_use]
    pub fn raw_os_error(&self) -> Option<i32> {
        self.source.as_ref().and_then(io::Error::raw_os_error)
    }
}

impl Display for SpawnError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match (&self.failure, &self.source) {
            (SpawnFailure::OperatingSystem, Some(error)) => {
                write!(formatter, "child {} failed: {error}", self.stage)
            }
            (SpawnFailure::TimedOut, _) => {
                write!(formatter, "child {} timed out", self.stage)
            }
            (SpawnFailure::InvalidHandshake, _) => {
                formatter.write_str("child returned an invalid startup handshake")
            }
            (SpawnFailure::InvalidForkContract, _) => {
                formatter.write_str("fork returned a child without its requested process group")
            }
            (SpawnFailure::OperatingSystem, None) => {
                write!(formatter, "child {} failed", self.stage)
            }
        }
    }
}

impl Error for SpawnError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_ref()
            .map(|error| error as &(dyn Error + 'static))
    }
}

pub(super) fn specification_error(error: io::Error) -> SpawnError {
    SpawnError {
        stage: SpawnStage::Specification,
        failure: SpawnFailure::OperatingSystem,
        cleanup_pending: None,
        source: Some(error),
    }
}

pub(super) fn spawn_error_from_fork(error: fork::SpawnError) -> SpawnError {
    let cleanup_pending = error
        .cleanup_pending()
        .map(|process| ProcessId(process.get()));
    match error {
        fork::SpawnError::OperatingSystem { stage, error, .. } => SpawnError {
            stage: spawn_stage_from_fork(stage),
            failure: SpawnFailure::OperatingSystem,
            cleanup_pending,
            source: Some(error),
        },
        fork::SpawnError::TimedOut { .. } => SpawnError {
            stage: SpawnStage::StartupHandshake,
            failure: SpawnFailure::TimedOut,
            cleanup_pending,
            source: None,
        },
        fork::SpawnError::InvalidHandshake { .. } => SpawnError {
            stage: SpawnStage::StartupHandshake,
            failure: SpawnFailure::InvalidHandshake,
            cleanup_pending,
            source: None,
        },
    }
}

const fn spawn_stage_from_fork(stage: fork::SpawnStage) -> SpawnStage {
    match stage {
        fork::SpawnStage::Fork => SpawnStage::Fork,
        fork::SpawnStage::ProcessGroup => SpawnStage::ProcessGroup,
        fork::SpawnStage::CurrentDirectory => SpawnStage::CurrentDirectory,
        fork::SpawnStage::DescriptorDuplication => SpawnStage::DescriptorMapping,
        fork::SpawnStage::Execute => SpawnStage::Execute,
        fork::SpawnStage::StartupHandshake => SpawnStage::StartupHandshake,
        fork::SpawnStage::Identity => SpawnStage::Identity,
        fork::SpawnStage::SignalState => SpawnStage::SignalState,
    }
}
