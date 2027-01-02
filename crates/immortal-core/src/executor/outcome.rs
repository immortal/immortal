//! Public executor result types.
//!
//! These small value types are the stable observation boundary for foreground
//! and daemon execution. They remain in a private child so the facade can keep
//! `immortal_core::executor::*` as the only reachable public path.

use std::fmt::{self, Display, Formatter};

use super::{ChildResult, FailureReason, SupervisorState};

/// Final observation returned by the foreground executor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupervisionOutcome {
    /// Terminal supervisor state reached by this foreground invocation.
    pub state: SupervisorState,
    /// Restart-limit failure which requested terminal cleanup instead of persistent failure.
    pub terminal_failure: Option<FailureReason>,
    /// Last reaped generation result, absent when shutdown preceded the first start.
    pub last_result: Option<ChildResult>,
    /// Whether the last recorded result represents a failed exec handshake.
    pub last_start_failed: bool,
    /// Whether the last generation failed its descriptor readiness contract.
    pub last_readiness_failed: bool,
    /// Number of generation attempts, including failed exec handshakes.
    pub starts: u64,
}

/// One sentence for an operator: why supervision ended, and how the service did.
impl Display for SupervisionOutcome {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "supervision ended after {} start(s)",
            self.starts
        )?;
        if let Some(reason) = self.terminal_failure {
            write!(formatter, " because {}", reason.description())?;
        }
        if self.last_start_failed {
            return formatter.write_str("; the program could not be executed");
        }
        if self.last_readiness_failed {
            return formatter.write_str("; the service did not become ready in time");
        }
        match self.last_result {
            Some(ChildResult::Exited(code)) => {
                write!(formatter, "; the service last exited with status {code}")
            }
            Some(ChildResult::Signaled(signal)) => {
                write!(formatter, "; signal {signal} last ended the service")
            }
            Some(ChildResult::LifetimeClosed) => {
                formatter.write_str("; the service closed its lifetime descriptor")
            }
            Some(ChildResult::LifetimeFailed) => {
                formatter.write_str("; the service misused its lifetime descriptor")
            }
            None => Ok(()),
        }
    }
}

/// Result observed by a process which participates in checked daemon startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DaemonRunOutcome {
    /// The original invoking process may return success to its caller.
    Parent,
    /// The detached supervisor eventually completed its lifecycle.
    Daemon(SupervisionOutcome),
}

#[cfg(test)]
mod tests {
    use super::{ChildResult, FailureReason, SupervisionOutcome, SupervisorState};

    /// Regression: the message showed Rust debug values such as
    /// `Some(Exited(127))`.
    #[test]
    fn an_outcome_reads_as_a_sentence() {
        let mut outcome = SupervisionOutcome {
            state: SupervisorState::Down,
            terminal_failure: Some(FailureReason::RetryLimit),
            last_result: Some(ChildResult::Exited(127)),
            last_start_failed: false,
            last_readiness_failed: false,
            starts: 3,
        };
        assert_eq!(
            outcome.to_string(),
            "supervision ended after 3 start(s) because the retry limit was reached; \
             the service last exited with status 127"
        );
        outcome.terminal_failure = None;
        outcome.last_start_failed = true;
        assert_eq!(
            outcome.to_string(),
            "supervision ended after 3 start(s); the program could not be executed"
        );
    }
}
