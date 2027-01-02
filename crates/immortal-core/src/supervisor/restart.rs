//! Restart decision and rate-limit policy.
//!
//! These types decide whether a reaped child should restart, stay down, or
//! fail permanently, and enforce the configured retry, elapsed-time, and burst
//! limits together with start-condition backoff. The policy is pure: it maps
//! child results and clock readings onto a [`RestartDecision`] without I/O.

use std::collections::VecDeque;

use crate::config::{BackoffConfig, RestartConfig, RestartPolicy, StartConditionConfig};

use super::{ChildResult, DesiredState, FailureReason};

/// Policy outcome after a child has been reaped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestartDecision {
    /// Schedule another generation after applying bounded jitter to the base delay.
    Restart {
        /// Deterministic exponential delay before jitter.
        base_delay_seconds: u64,
        /// Maximum configured jitter percentage.
        jitter_percent: u8,
    },
    /// Keep the supervisor alive without a child.
    StayDown,
    /// Finish the supervisor after cleanup.
    ExitSupervisor,
    /// Finish after cleanup while preserving the exhausted restart limit as failure.
    ExitFailure(FailureReason),
    /// Enter a configured failure state until reset by an operator.
    Fail(FailureReason),
}
/// Independent retry outcome for a failed pre-start condition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConditionRetry {
    /// Deterministic exponential delay before jitter.
    pub base_delay_seconds: u64,
    /// Maximum configured jitter percentage.
    pub jitter_percent: u8,
}

/// Failure streak for a pre-start condition, separate from service attempts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConditionTracker {
    failure_streak: u32,
}

impl ConditionTracker {
    /// Record a failed evaluation and select its independent retry delay.
    #[must_use]
    pub fn failed(&mut self, condition: &StartConditionConfig) -> ConditionRetry {
        self.failure_streak = self.failure_streak.saturating_add(1);
        ConditionRetry {
            base_delay_seconds: backoff_seconds(
                self.failure_streak,
                condition.backoff.initial_seconds,
                condition.backoff.multiplier,
                condition.backoff.max_seconds,
            ),
            jitter_percent: condition.backoff.jitter_percent,
        }
    }

    /// Reset condition backoff after one successful evaluation.
    pub const fn passed(&mut self) {
        self.failure_streak = 0;
    }

    /// Number of consecutive condition failures.
    #[must_use]
    pub const fn failure_streak(&self) -> u32 {
        self.failure_streak
    }
}

/// Deterministic history used to enforce restart limits.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestartTracker {
    first_start_seconds: Option<u64>,
    total_starts: u64,
    restarts: u64,
    short_run_streak: u32,
    recent_starts: VecDeque<u64>,
}

impl RestartTracker {
    /// Total service generations recorded, excluding condition evaluations.
    #[must_use]
    pub const fn total_starts(&self) -> u64 {
        self.total_starts
    }

    /// Begin a fresh restart budget because an operator asked for a start.
    ///
    /// The limits bound what the supervisor does on its own. Without this, a
    /// service an operator started again after it exhausted a limit failed for
    /// good at its next exit. The published start total is kept.
    pub fn renew(&mut self) {
        self.first_start_seconds = None;
        self.restarts = 0;
        self.short_run_streak = 0;
        self.recent_starts.clear();
    }

    /// Record a child start using a monotonic timestamp in seconds.
    ///
    /// Retains only the history the configured burst limit can still consult:
    /// nothing when no burst limit is set, and at most `burst.starts` recent
    /// timestamps otherwise. Without that bound a service restarting under the
    /// default policy grew this history for the supervisor's whole lifetime.
    pub fn record_start(&mut self, now_seconds: u64, restart: &RestartConfig) {
        self.first_start_seconds.get_or_insert(now_seconds);
        self.total_starts = self.total_starts.saturating_add(1);
        let Some(burst) = &restart.limits.burst else {
            self.recent_starts.clear();
            return;
        };
        self.prune_recent_starts(now_seconds, burst.window_seconds);
        self.recent_starts.push_back(now_seconds);
        // Only the newest `starts` entries can satisfy the burst comparison, so
        // anything older is unreachable history.
        while self.recent_starts.len() > burst.starts as usize {
            self.recent_starts.pop_front();
        }
    }

    /// Drop every recorded start that has aged out of the rolling window.
    fn prune_recent_starts(&mut self, now_seconds: u64, window_seconds: u64) {
        while self
            .recent_starts
            .front()
            .is_some_and(|started| now_seconds.saturating_sub(*started) >= window_seconds)
        {
            self.recent_starts.pop_front();
        }
    }

    /// Number of retained start timestamps.
    ///
    /// Internal invariant probe: the history must stay bounded by what the
    /// configured burst limit can still consult.
    #[cfg(test)]
    pub(super) fn recent_start_count(&self) -> usize {
        self.recent_starts.len()
    }

    /// Decide what follows a reaped generation.
    ///
    /// `runtime_seconds` is the duration of the generation and `now_seconds` is
    /// monotonic time. Wall-clock changes therefore do not affect supervision.
    #[must_use]
    pub fn decide(
        &mut self,
        result: ChildResult,
        runtime_seconds: u64,
        now_seconds: u64,
        desired: DesiredState,
        restart: &RestartConfig,
    ) -> RestartDecision {
        if matches!(desired, DesiredState::Halt | DesiredState::Exit) {
            return RestartDecision::ExitSupervisor;
        }
        if matches!(desired, DesiredState::Down | DesiredState::Once) {
            return RestartDecision::StayDown;
        }

        let successful = result.is_success(restart);
        let should_restart = match restart.policy {
            RestartPolicy::Always => true,
            RestartPolicy::OnFailure => !successful,
            RestartPolicy::Never => false,
        };
        if !should_restart {
            return if restart.exit_when_done {
                RestartDecision::ExitSupervisor
            } else {
                RestartDecision::StayDown
            };
        }

        if let Some(reason) = self.exhausted_limit(now_seconds, restart) {
            return if restart.exit_when_done {
                RestartDecision::ExitFailure(reason)
            } else {
                RestartDecision::Fail(reason)
            };
        }

        if runtime_seconds >= restart.backoff.reset_after_seconds {
            self.short_run_streak = 0;
        }
        self.short_run_streak = self.short_run_streak.saturating_add(1);
        self.restarts = self.restarts.saturating_add(1);
        RestartDecision::Restart {
            base_delay_seconds: restart.backoff.delay_seconds(self.short_run_streak),
            jitter_percent: restart.backoff.jitter_percent,
        }
    }

    fn exhausted_limit(
        &mut self,
        now_seconds: u64,
        restart: &RestartConfig,
    ) -> Option<FailureReason> {
        if restart
            .limits
            .max_retries
            .is_some_and(|limit| self.restarts >= u64::from(limit))
        {
            return Some(FailureReason::RetryLimit);
        }
        if restart.limits.max_elapsed_seconds.is_some_and(|limit| {
            self.first_start_seconds
                .is_some_and(|started| now_seconds.saturating_sub(started) >= limit)
        }) {
            return Some(FailureReason::ElapsedTimeLimit);
        }
        if let Some(burst) = &restart.limits.burst {
            self.prune_recent_starts(now_seconds, burst.window_seconds);
            if self.recent_starts.len() >= burst.starts as usize {
                return Some(FailureReason::BurstLimit);
            }
        }
        None
    }
}

/// Delay before the next attempt after `streak` failures, without jitter.
fn backoff_seconds(streak: u32, initial: u64, multiplier: u32, max: u64) -> u64 {
    let factor = u64::from(multiplier).saturating_pow(streak.saturating_sub(1));
    initial.saturating_mul(factor).min(max)
}

impl BackoffConfig {
    /// Delay before the next attempt after `streak` failures, without jitter.
    pub(crate) fn delay_seconds(&self, streak: u32) -> u64 {
        backoff_seconds(
            streak,
            self.initial_seconds,
            self.multiplier,
            self.max_seconds,
        )
    }
}
