//! Mutable supervision context and lifecycle state types.
//!
//! The executor loop owns all mutable policy state in one context: service
//! generation, restart tracking, deadline selection, logger phase, descriptor
//! lifetime, pending operator responses, PID-file publication, and status
//! snapshots. Child modules may mutate these fields only while handling one
//! serialized executor event, so no process or descriptor ownership crosses a
//! concurrent boundary.

mod loggers;
mod runtime_status;

use std::{
    collections::VecDeque,
    path::PathBuf,
    time::{Duration, Instant},
};

use tokio::time::Instant as TokioInstant;

pub(super) use self::{
    loggers::{LoggerExecution, LoggerExecutionState, LoggerShutdownState, LoggerShutdownTier},
    runtime_status::RuntimeStatus,
};
use super::{
    BrokerLoggerId, BrokerSignalScope, BrokerTaskId, ChildResult, ConditionTracker, ControlCommand,
    DesiredState, FailureReason, Generation, OverdueReports, ProcessBrokerClient,
    ProcessBrokerError, ProcessBrokerEvent, ProcessSignal, Response, RestartTracker, ServiceConfig,
    StateMachine, StopCompletion,
};

pub(super) enum ExecutorEvent {
    Broker(ProcessBrokerEvent),
    Shutdown,
    RuntimeLost,
    Control(ControlCommand),
    ControlClosed,
    Timer,
}

pub(super) enum PendingSignal {
    Lifecycle,
    Control {
        command: ControlCommand,
        success: Box<Response>,
    },
}

pub(super) struct ExecutionContext {
    pub(super) auxiliary: AuxiliaryExecution,
    pub(super) condition_tracker: ConditionTracker,
    pub(super) deadline: Option<TokioInstant>,
    pub(super) descriptor: Option<DescriptorExecution>,
    pub(super) epoch: Instant,
    pub(super) first_start: bool,
    /// Counts accepted operator requests that change what the supervisor
    /// wants, so a completion can tell whether one arrived while it was
    /// pending.
    pub(super) goal_revision: u64,
    /// Number of logger failures recorded so far, which orders them across
    /// loggers so status reports the most recent one.
    pub(super) logger_failures: u64,
    pub(super) task_signals: OwedTaskAcknowledgements,
    pub(super) logger_shutdown: LoggerShutdownState,
    pub(super) lifecycle: Option<LifecycleExecution>,
    pub(super) loggers: Vec<LoggerExecution>,
    pub(super) machine: StateMachine,
    pub(super) next_task: u64,
    /// Rate limit for reports of broker answers that are late.
    pub(super) overdue: OverdueReports,
    pub(super) pending_completion: Option<PendingCompletion>,
    pub(super) pending_detach: Option<PendingDetach>,
    pub(super) pending_signals: VecDeque<PendingSignal>,
    pub(super) pending_stop: Option<StopCompletion>,
    /// The runtime directory of a service with a control socket.
    pub(super) service_directory: Option<PathBuf>,
    /// The runtime directory, once it was lost and supervision ends for it.
    pub(super) lost_directory: Option<PathBuf>,
    pub(super) status: RuntimeStatus,
    pub(super) stop_kill_sent: bool,
    /// A shutdown waits for a hook, a detach, or the next attempt to stop.
    pub(super) shutdown_requested: bool,
    /// When a shutdown whose stop hook failed is attempted again.
    pub(super) shutdown_retry: Option<TokioInstant>,
    pub(super) tracker: RestartTracker,
    pub(super) terminal_failure: Option<FailureReason>,
}

impl ExecutionContext {
    pub(super) fn new(
        config: &ServiceConfig,
        loggers: Vec<BrokerLoggerId>,
        initializing: bool,
    ) -> Self {
        Self {
            auxiliary: AuxiliaryExecution::Idle,
            condition_tracker: ConditionTracker::default(),
            deadline: None,
            descriptor: None,
            epoch: Instant::now(),
            first_start: true,
            goal_revision: 0,
            logger_failures: 0,
            task_signals: OwedTaskAcknowledgements::default(),
            logger_shutdown: LoggerShutdownState::Running,
            lifecycle: None,
            loggers: loggers.into_iter().map(LoggerExecution::new).collect(),
            machine: if initializing {
                StateMachine::initializing(DesiredState::Up)
            } else {
                StateMachine::default()
            },
            next_task: 1,
            overdue: OverdueReports::default(),
            pending_completion: None,
            pending_detach: None,
            pending_signals: VecDeque::new(),
            pending_stop: None,
            service_directory: None,
            lost_directory: None,
            status: RuntimeStatus::new(config),
            stop_kill_sent: false,
            shutdown_requested: false,
            shutdown_retry: None,
            tracker: RestartTracker::default(),
            terminal_failure: None,
        }
    }

    pub(super) fn loggers_ready(&self) -> bool {
        self.loggers
            .iter()
            .all(|logger| matches!(logger.state, LoggerExecutionState::Running { .. }))
    }

    pub(super) fn loggers_failed(&self) -> bool {
        self.loggers
            .iter()
            .any(|logger| matches!(logger.state, LoggerExecutionState::Failed))
    }

    pub(super) fn next_deadline(&self) -> Option<TokioInstant> {
        // While loggers shut down only the shutdown state's own deadline is
        // acted on; an elapsed per-logger deadline would wake the loop at
        // once, again and again, until that deadline passes.
        let loggers: &[LoggerExecution] = if self.logger_shutdown.permits_restart() {
            &self.loggers
        } else {
            &[]
        };
        let supervision = earliest(
            self.deadline,
            self.lifecycle
                .as_ref()
                .and_then(|lifecycle| lifecycle.deadline),
        );
        let supervision = earliest(supervision, self.shutdown_retry);
        loggers
            .iter()
            .filter_map(|logger| logger.state.deadline())
            .fold(
                self.logger_shutdown.deadline().or(supervision),
                |current, deadline| earliest(current, Some(deadline)),
            )
    }

    /// Whether a requested shutdown can begin: nothing it must not run beside
    /// is under way, and a failed stop hook has had its pause. Without a live
    /// service no hook is needed, so nothing is waited for.
    pub(super) fn shutdown_is_due(&self) -> bool {
        self.shutdown_requested
            && self.lifecycle.is_none()
            && self.pending_detach.is_none()
            && (self.shutdown_retry.is_none_or(|retry| is_due(Some(retry)))
                || self.machine.state().live_generation().is_none())
    }

    /// Whether a hook or a detach is still to be answered. Nothing new starts
    /// and supervision does not end before: a stop hook can outlive a failed
    /// start, and a service can end before the broker releases it.
    pub(super) const fn request_under_way(&self) -> bool {
        self.lifecycle.is_some() || self.pending_detach.is_some()
    }

    /// Whether the lifecycle hook's own deadline has passed.
    pub(super) fn lifecycle_deadline_due(&self) -> bool {
        is_due(
            self.lifecycle
                .as_ref()
                .and_then(|lifecycle| lifecycle.deadline),
        )
    }
}

/// The earlier of two optional deadlines.
fn earliest(first: Option<TokioInstant>, second: Option<TokioInstant>) -> Option<TokioInstant> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}

/// Whether `deadline` is set and has passed.
pub(super) fn is_due(deadline: Option<TokioInstant>) -> bool {
    deadline.is_some_and(|deadline| deadline <= TokioInstant::now())
}

/// Signal acknowledgements the broker still owes for broker tasks.
///
/// The broker answers every signal request, also for a task whose start
/// failed or whose process it already reaped. A logger, hook, or condition
/// can therefore leave the state that names its task before the answer
/// arrives, so what is owed is tracked apart from that state: one entry per
/// signal sent, retired when its answer arrives. Task identifiers are never
/// reused, so an entry cannot match another task's answer.
#[derive(Default)]
pub(super) struct OwedTaskAcknowledgements {
    tasks: Vec<BrokerTaskId>,
}

impl OwedTaskAcknowledgements {
    /// Signal one task's process group and note the acknowledgement owed.
    pub(super) async fn signal(
        &mut self,
        client: &mut ProcessBrokerClient,
        task: BrokerTaskId,
        signal: ProcessSignal,
    ) -> Result<(), ProcessBrokerError> {
        client
            .signal_task(task, BrokerSignalScope::Group, signal)
            .await?;
        self.tasks.push(task);
        Ok(())
    }

    /// Retire the entry `event` answers, if it is an owed acknowledgement.
    pub(super) fn retire(&mut self, event: &ProcessBrokerEvent) -> bool {
        let (ProcessBrokerEvent::TaskSignalDelivered { task }
        | ProcessBrokerEvent::TaskSignalFailed { task, .. }) = event
        else {
            return false;
        };
        let Some(position) = self.tasks.iter().position(|owed| owed == task) else {
            return false;
        };
        self.tasks.swap_remove(position);
        true
    }

    /// Whether an answer to a signal sent to `task` is still owed.
    pub(super) fn owes(&self, task: BrokerTaskId) -> bool {
        self.tasks.contains(&task)
    }

    /// Number of acknowledgements still owed.
    #[cfg(test)]
    pub(super) const fn len(&self) -> usize {
        self.tasks.len()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LifecycleHookKind {
    Reload,
    Stop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LifecycleHookState {
    Starting,
    Running,
    Killing,
    WaitingLifetime,
}

/// One descriptor lifecycle hook and the deadline only it owns.
///
/// The hook keeps its own deadline beside the generation's: a reload runs while
/// the service stays live, so readiness, job control, completion, and backoff
/// keep driving the generation's deadline meanwhile, and neither may overwrite
/// or clear the other's.
pub(super) struct LifecycleExecution {
    pub(super) after: Option<StopCompletion>,
    pub(super) command: Option<ControlCommand>,
    pub(super) deadline: Option<TokioInstant>,
    pub(super) generation: Generation,
    pub(super) kind: LifecycleHookKind,
    pub(super) previous_desired: DesiredState,
    pub(super) response: Option<Response>,
    /// Job control holds the launcher, as it was last reported.
    pub(super) resume_paused: bool,
    pub(super) resume_ready: bool,
    pub(super) state: LifecycleHookState,
    pub(super) task: BrokerTaskId,
    pub(super) timeout: Duration,
}

impl LifecycleExecution {
    /// Whether this is the stop hook of `generation`.
    pub(super) fn is_stop_of(&self, generation: Generation) -> bool {
        self.generation == generation && self.kind == LifecycleHookKind::Stop
    }

    /// Whether the stop hook of `generation` has not succeeded yet.
    pub(super) fn is_running_stop_of(&self, generation: Generation) -> bool {
        self.is_stop_of(generation) && self.state != LifecycleHookState::WaitingLifetime
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DescriptorExecution {
    pub(super) generation: Generation,
    pub(super) launcher_result: Option<ChildResult>,
    pub(super) lifetime_preceded_launcher: bool,
    pub(super) lifetime_result: Option<ChildResult>,
}

impl DescriptorExecution {
    pub(super) const fn new(generation: Generation) -> Self {
        Self {
            generation,
            launcher_result: None,
            lifetime_preceded_launcher: false,
            lifetime_result: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum AuxiliaryExecution {
    #[default]
    Idle,
    Starting(BrokerTaskId),
    Running(BrokerTaskId),
    Killing {
        task: BrokerTaskId,
        retry: bool,
    },
    Passed,
    HookStarting(BrokerTaskId),
    HookRunning(BrokerTaskId),
    HookKilling(BrokerTaskId),
}

impl AuxiliaryExecution {
    /// Task this state names, if any.
    pub(super) const fn task(self) -> Option<BrokerTaskId> {
        match self {
            Self::Starting(task)
            | Self::Running(task)
            | Self::Killing { task, .. }
            | Self::HookStarting(task)
            | Self::HookRunning(task)
            | Self::HookKilling(task) => Some(task),
            Self::Idle | Self::Passed => None,
        }
    }

    pub(super) const fn is_idle(self) -> bool {
        matches!(self, Self::Idle | Self::Passed)
    }

    pub(super) const fn is_hook(self) -> bool {
        matches!(
            self,
            Self::HookStarting(_) | Self::HookRunning(_) | Self::HookKilling(_)
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingCompletion {
    pub(super) generation: Generation,
    /// The program succeeded and nobody but its policy, or the one run asked
    /// for, leaves the service down.
    pub(super) finished: bool,
    /// The operator goal revision when the generation completed.
    pub(super) goal_revision: u64,
    pub(super) policy_result: ChildResult,
    pub(super) runtime_seconds: u64,
    pub(super) stop: Option<StopCompletion>,
}
pub(super) struct PendingDetach {
    pub(super) generation: Generation,
    pub(super) command: ControlCommand,
    pub(super) success: Response,
}
