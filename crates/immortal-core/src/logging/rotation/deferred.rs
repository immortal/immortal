//! A step of a rotation that failed while the sink went on writing, and when it
//! is tried and reported again.

use std::{
    io,
    time::{Duration, Instant},
};

/// Delay before a failed rotation is tried, and reported, again.
pub(super) const ROTATION_RETRY: Duration = Duration::from_secs(30);

/// A step which failed while the sink went on writing.
pub(super) struct Deferred {
    pub(super) step: Step,
    pub(super) kind: io::ErrorKind,
    pub(super) message: String,
    pub(super) reported: bool,
    pub(super) retry_at: Instant,
}

/// What failed, and so what waits for the next attempt.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Step {
    /// The live file is still the old one.
    Rotation,
    /// The new file is in place; its directory entry or old archives are left.
    Cleanup,
}

impl Deferred {
    pub(super) fn error(&self) -> io::Error {
        let message = format!("{}: {}", self.step.failed(), self.message);
        io::Error::new(self.kind, message)
    }

    pub(super) fn warning(&self) -> io::Error {
        let what = self.step.failed();
        let message = format!("{what} and will be retried: {}", self.message);
        io::Error::new(self.kind, message)
    }

    pub(super) fn is_waiting(&self) -> bool {
        Instant::now() < self.retry_at
    }
}

impl Step {
    pub(super) const fn failed(self) -> &'static str {
        match self {
            Self::Rotation => "log rotation failed",
            Self::Cleanup => "log cleanup after a rotation failed",
        }
    }
}

/// A failed step of [`RotatingFile::rotate`].
pub(super) struct StepError(pub(super) Step, pub(super) io::Error);

impl From<io::Error> for StepError {
    fn from(error: io::Error) -> Self {
        Self(Step::Rotation, error)
    }
}
