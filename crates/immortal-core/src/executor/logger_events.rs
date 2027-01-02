//! Broker events of the logger processes: start, readiness of the pipeline,
//! output drained, and end.
//!
//! An end that the supervisor asked for advances the shutdown of that logger
//! tier; any other one is recorded with its cause and schedules a restart.

use std::{io, time::Instant};

use tokio::time::Instant as TokioInstant;

use super::{
    BROKER_EVENT_TIMEOUT, BrokerTaskId, ChildEvent, ExecutionContext, ExecutorError,
    LoggerExecution, LoggerExecutionState, LoggerRestartConfig, ProcessBrokerClient,
    ProcessBrokerEvent, ServiceConfig, events::task_id, schedule_logger_restart,
};
use crate::status::{LoggerLastResult, SpawnDetail};

/// Record why a logger's process ended, unless its reap only completes a
/// failure already recorded.
///
/// A start that failed and left `task` to collect is reaped here; its cause
/// is the failure recorded then, not this exit. Any other task's reap is a
/// failure of its own.
fn record_logger_reap(
    logger: &mut LoggerExecution,
    failures: &mut u64,
    task: BrokerTaskId,
    event: ChildEvent,
) {
    if logger.reap_completes_failure(task) {
        return;
    }
    let result = match event {
        ChildEvent::Exited { code, .. } => LoggerLastResult::Exited(code),
        ChildEvent::Signaled { signal, .. } => LoggerLastResult::Signaled(signal),
        ChildEvent::Stopped { .. } | ChildEvent::Continued { .. } => return,
    };
    logger.record_failure(failures, result, None);
}

pub(super) fn handle_logger_event(
    client: &ProcessBrokerClient,
    event: ProcessBrokerEvent,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let Some(task) = task_id(&event) else {
        return Err(ExecutorError::UnexpectedBrokerEvent(event));
    };
    let position = execution
        .loggers
        .iter()
        .position(|logger| logger.state.task() == Some(task));
    let Some(position) = position else {
        return Err(ExecutorError::UnexpectedBrokerEvent(event));
    };
    let logger = execution
        .loggers
        .get_mut(position)
        .ok_or_else(|| io::Error::other("selected logger disappeared"))?;
    let adapter_restart = LoggerRestartConfig::default();
    let restart = if logger.logger.is_shared_logger() {
        &config.logging.restart
    } else {
        &adapter_restart
    };
    match event {
        ProcessBrokerEvent::TaskStarted { .. }
            if matches!(logger.state, LoggerExecutionState::Starting { .. }) =>
        {
            logger.state = LoggerExecutionState::Running {
                task,
                started_at: Instant::now(),
            };
            logger.last_failure = None;
            Ok(())
        }
        ProcessBrokerEvent::TaskStarted { .. }
            if matches!(logger.state, LoggerExecutionState::Killing { .. }) =>
        {
            Ok(())
        }
        ProcessBrokerEvent::TaskSpawnFailed {
            stage,
            failure,
            os_error,
            cleanup_pending,
            ..
        } if matches!(logger.state, LoggerExecutionState::Starting { .. }) => {
            logger.record_failure(
                &mut execution.logger_failures,
                LoggerLastResult::SpawnFailed(SpawnDetail {
                    stage,
                    failure,
                    os_error,
                }),
                cleanup_pending.map(|_| task),
            );
            if cleanup_pending.is_some() {
                logger.state = LoggerExecutionState::Killing {
                    task,
                    deadline: TokioInstant::now() + BROKER_EVENT_TIMEOUT,
                };
            } else if execution.logger_shutdown.permits_restart() {
                schedule_logger_restart(logger, client.process(), restart);
            } else {
                logger.state = LoggerExecutionState::Down;
            }
            Ok(())
        }
        ProcessBrokerEvent::TaskSpawnFailed {
            cleanup_pending, ..
        } if matches!(logger.state, LoggerExecutionState::Killing { .. }) => {
            // The start was already given up on, at its deadline or for
            // shutdown, before the broker reported that it failed. Whatever
            // was recorded then stands. With a child still to collect the
            // reap ends the kill as usual; without one nothing else will.
            if cleanup_pending.is_none() {
                if execution.logger_shutdown.permits_restart() {
                    schedule_logger_restart(logger, client.process(), restart);
                } else {
                    logger.state = LoggerExecutionState::Down;
                }
            }
            Ok(())
        }
        ProcessBrokerEvent::TaskChild { event, .. } if event.is_terminal() => {
            if execution.logger_shutdown.permits_restart() {
                record_logger_reap(logger, &mut execution.logger_failures, task, event);
                schedule_logger_restart(logger, client.process(), restart);
            } else {
                logger.state = LoggerExecutionState::Down;
            }
            Ok(())
        }
        ProcessBrokerEvent::TaskChild { .. } => Ok(()),
        // An owed acknowledgement never reaches this handler, so one that
        // does answers no signal this supervisor sent.
        event => Err(ExecutorError::UnexpectedBrokerEvent(event)),
    }
}
