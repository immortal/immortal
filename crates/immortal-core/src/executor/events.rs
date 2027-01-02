//! Broker event routing for service, logger, and lifecycle tasks.
//!
//! Broker events arrive after the broker has applied its ownership checks. This
//! module classifies containment failures first, advances logger-input shutdown,
//! then routes task events to lifecycle hooks, logger pipelines, or auxiliary
//! condition/post-exit handlers before handling service-generation events. Each
//! branch preserves the original event ordering and error precedence.

use std::{
    io,
    time::{Duration, Instant},
};

use tokio::time::Instant as TokioInstant;

use super::{
    BROKER_EVENT_TIMEOUT, BrokerTaskId, ChildEvent, ChildResult, ExecutionContext, ExecutorError,
    Generation, LOGGER_DRAIN_GRACE, LifecycleExecution, LifecycleHookKind, LifecycleHookRequest,
    LifecycleHookState, LifetimeResult, LoggerExecution, LoggerExecutionState, LoggerRestartConfig,
    LoggerShutdownState, LoggerShutdownTier, PreparedExecution, ProcessBrokerClient,
    ProcessBrokerEvent, ProcessGroupId, ProcessId, ProcessMode, ReadinessMode, ResponseCode,
    SERVICE_STOP_GRACE, SPAWN_FAILURE_EXIT, ServiceConfig, StateMachine, StopCompletion,
    SupervisorState, act_on_recorded_readiness_failure, begin_lifecycle_hook, complete_generation,
    finish_descriptor_generation, finish_detach, finish_signal_request, handle_auxiliary_event,
    handle_lifetime_event, handle_service_child_event, logger_tier_is_down, publish_readiness,
    request_group_stop, schedule_logger_restart,
};
use crate::status::{LoggerLastResult, SpawnDetail};

pub(super) async fn handle_broker_event(
    client: &mut ProcessBrokerClient,
    event: ProcessBrokerEvent,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if matches!(
        event,
        ProcessBrokerEvent::ContainmentFailed { .. }
            | ProcessBrokerEvent::TaskContainmentFailed { .. }
    ) {
        return Err(ExecutorError::ContainmentFailed(event));
    }
    if matches!(event, ProcessBrokerEvent::LoggerInputsClosed)
        && matches!(
            execution.logger_shutdown,
            LoggerShutdownState::ClosingInputs { .. }
        )
    {
        let tier = if logger_tier_is_down(&execution.loggers, LoggerShutdownTier::FileAdapters) {
            LoggerShutdownTier::SharedLogger
        } else {
            LoggerShutdownTier::FileAdapters
        };
        execution.logger_shutdown = LoggerShutdownState::Draining {
            deadline: TokioInstant::now() + LOGGER_DRAIN_GRACE,
            tier,
        };
        return Ok(());
    }
    // An acknowledgement is retired wherever it is routed. The state which
    // names its task still gets to act on it; one that outlived that state,
    // because the reap or a start failure arrived first, ends here.
    let owed = execution.task_signals.retire(&event);
    if !owed
        && matches!(
            event,
            ProcessBrokerEvent::TaskSignalDelivered { .. }
                | ProcessBrokerEvent::TaskSignalFailed { .. }
        )
    {
        // It answers no signal this supervisor sent.
        return Err(ExecutorError::UnexpectedBrokerEvent(event));
    }
    if task_id(&event).is_some_and(|task| {
        execution
            .lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.task == task)
    }) {
        return handle_lifecycle_event(client, event, commands, config, execution).await;
    }
    if let Some(task) = task_id(&event) {
        if execution
            .loggers
            .iter()
            .any(|logger| logger.state.task() == Some(task))
        {
            // A logger has nothing to do on an acknowledgement.
            return if owed {
                Ok(())
            } else {
                handle_logger_event(client, event, config, execution)
            };
        }
        if owed && execution.auxiliary.task() != Some(task) {
            return Ok(());
        }
        return handle_auxiliary_event(client, event, config, execution);
    }
    handle_service_broker_event(client, event, commands, config, execution).await
}

pub(super) async fn handle_lifecycle_event(
    client: &mut ProcessBrokerClient,
    event: ProcessBrokerEvent,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let (task, state) = execution
        .lifecycle
        .as_ref()
        .map(|lifecycle| (lifecycle.task, lifecycle.state))
        .ok_or_else(|| ExecutorError::UnexpectedBrokerEvent(event.clone()))?;
    match event {
        ProcessBrokerEvent::TaskStarted { task: current, .. }
            if current == task && state == LifecycleHookState::Starting =>
        {
            let lifecycle = execution.lifecycle.as_mut().ok_or_else(|| {
                ExecutorError::OperatingSystem(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "started descriptor lifecycle hook is absent",
                ))
            })?;
            lifecycle.state = LifecycleHookState::Running;
            lifecycle.deadline = Some(TokioInstant::now() + lifecycle.timeout);
            Ok(())
        }
        ProcessBrokerEvent::TaskStarted { task: current, .. }
            if current == task && state == LifecycleHookState::Killing =>
        {
            Ok(())
        }
        ProcessBrokerEvent::TaskSpawnFailed {
            task: current,
            cleanup_pending: Some(_),
            ..
        } if current == task => {
            // The failed start left a child to collect. The hook is kept
            // until that reap, which ends it as a failure, so no other hook
            // can start beside the leftover process.
            if let Some(lifecycle) = execution.lifecycle.as_mut()
                && lifecycle.state != LifecycleHookState::Killing
            {
                lifecycle.state = LifecycleHookState::Killing;
                lifecycle.deadline = Some(TokioInstant::now() + BROKER_EVENT_TIMEOUT);
            }
            Ok(())
        }
        ProcessBrokerEvent::TaskSpawnFailed { task: current, .. } if current == task => {
            finish_lifecycle_failure(
                client,
                commands,
                config,
                execution,
                "descriptor lifecycle hook could not be started",
            )
            .await
        }
        ProcessBrokerEvent::TaskChild {
            task: current,
            event: child,
        } if current == task && child.is_terminal() => {
            let successful = matches!(child, ChildEvent::Exited { code: 0, .. });
            if state == LifecycleHookState::Killing || !successful {
                return finish_lifecycle_failure(
                    client,
                    commands,
                    config,
                    execution,
                    "descriptor lifecycle hook did not complete successfully",
                )
                .await;
            }
            finish_lifecycle_success(client, commands, config, execution).await
        }
        // A stop or continue the hook's own job control queued ahead of its
        // reap is no change of state, also while it is being killed.
        ProcessBrokerEvent::TaskChild { task: current, .. }
            if current == task
                && matches!(
                    state,
                    LifecycleHookState::Running | LifecycleHookState::Killing
                ) =>
        {
            Ok(())
        }
        // A kill the broker could not confirm does not prove the hook is
        // gone: a slow guard helper can still deliver it. Either way the hook
        // is kept until its reap, bounded by the cleanup deadline armed when
        // the kill was sent.
        ProcessBrokerEvent::TaskSignalDelivered { task: current }
        | ProcessBrokerEvent::TaskSignalFailed { task: current, .. }
            if current == task && state == LifecycleHookState::Killing =>
        {
            Ok(())
        }
        event => Err(ExecutorError::UnexpectedBrokerEvent(event)),
    }
}

pub(super) async fn finish_lifecycle_success(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let Some(lifecycle) = execution.lifecycle.as_mut() else {
        return Err(ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "completed descriptor lifecycle hook is absent",
        )));
    };
    if stop_outlived_its_generation(&execution.machine, lifecycle) {
        respond_lifecycle(execution.lifecycle.take(), ResponseCode::Ok, None);
        return Ok(());
    }
    if lifecycle.kind == LifecycleHookKind::Reload {
        respond_lifecycle(execution.lifecycle.take(), ResponseCode::Ok, None);
        return act_on_recorded_readiness_failure(client, commands, config, execution).await;
    }
    lifecycle.state = LifecycleHookState::WaitingLifetime;
    execution.pending_stop = lifecycle.after;
    let tracking = config.descriptor_tracking.as_ref().ok_or_else(|| {
        ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "descriptor lifecycle configuration is absent",
        ))
    })?;
    let generation = lifecycle.generation;
    let lifetime_closed = execution.descriptor.is_some_and(|descriptor| {
        descriptor.generation == generation
            && descriptor.lifetime_result.is_some()
            && descriptor.launcher_result.is_none()
    });
    if lifetime_closed {
        // The lifetime closed while the hook ran, which skipped the group
        // stop, and only the launcher is left: stop it now rather than wait
        // for a closure that already happened and then fail the stop.
        lifecycle.deadline = None;
        request_group_stop(client, generation, &mut execution.pending_signals).await?;
        execution.stop_kill_sent = false;
        execution.deadline = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
    } else {
        lifecycle.deadline =
            Some(TokioInstant::now() + Duration::from_secs(tracking.lifetime_timeout_seconds));
    }
    finish_descriptor_generation(
        client,
        generation,
        commands.post_exit.as_ref(),
        config,
        execution,
    )
    .await
}

pub(super) async fn finish_lifecycle_failure(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
    message: &str,
) -> Result<(), ExecutorError> {
    let lifecycle = execution.lifecycle.take().ok_or_else(|| {
        ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "failed descriptor lifecycle hook is absent",
        ))
    })?;
    if stop_outlived_its_generation(&execution.machine, &lifecycle) {
        respond_lifecycle(Some(lifecycle), ResponseCode::Ok, None);
        return Ok(());
    }
    let generation = lifecycle.generation;
    let reload = lifecycle.kind == LifecycleHookKind::Reload;
    let ended = execution
        .descriptor
        .filter(|descriptor| {
            descriptor.generation == generation && descriptor.lifetime_result.is_some()
        })
        .map(|descriptor| descriptor.launcher_result.is_none());
    if let (LifecycleHookKind::Stop, Some(launcher_running)) = (lifecycle.kind, ended) {
        // The service's lifetime ended while the hook ran, so there is no live
        // generation to restore and the stop goes on: a launcher still left is
        // stopped as after a successful hook, and the generation completes as
        // the stop asked. The hook's failure is still reported.
        execution.pending_stop = lifecycle.after;
        if launcher_running {
            request_group_stop(client, generation, &mut execution.pending_signals).await?;
            execution.stop_kill_sent = false;
            execution.deadline = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
        }
    } else if lifecycle.kind == LifecycleHookKind::Stop {
        execution.machine.abort_stop(
            lifecycle.generation,
            lifecycle.resume_ready,
            lifecycle.previous_desired,
        )?;
        execution.pending_stop = None;
        // The generation is live again and the stop hook had cleared its
        // deadline. One whose readiness failed is stopped again after the
        // stop grace, so a hook that keeps failing is retried at a bounded
        // pace; one still awaiting readiness gets its backstop back.
        execution.deadline = match execution.machine.state() {
            SupervisorState::Running(_) if execution.status.readiness_failed => {
                Some(TokioInstant::now() + SERVICE_STOP_GRACE)
            }
            SupervisorState::Running(_) if config.readiness.mode == ReadinessMode::NotifyFd => {
                Some(readiness_deadline(config))
            }
            _ => None,
        };
        if lifecycle.resume_paused {
            execution.machine.child_paused(generation)?;
        }
        // Nobody is told that a TERM or INT failed, so it stays in force and
        // the hook is tried again, at the same bounded pace.
        if lifecycle.command.is_none() && lifecycle.after == Some(StopCompletion::Halt) {
            crate::diagnostic::report(format_args!(
                "immortal supervisor: {message}; the shutdown tries again in {} s",
                SERVICE_STOP_GRACE.as_secs()
            ));
            execution.shutdown_requested = true;
            execution.shutdown_retry = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
            execution.deadline = None;
        }
    }
    respond_lifecycle(Some(lifecycle), ResponseCode::Internal, Some(message));
    finish_descriptor_generation(
        client,
        generation,
        commands.post_exit.as_ref(),
        config,
        execution,
    )
    .await?;
    if reload {
        act_on_recorded_readiness_failure(client, commands, config, execution).await?;
    }
    Ok(())
}

/// Whether a stop hook still runs for a generation that already ended, because
/// its program could not be started. Its result then decides nothing.
fn stop_outlived_its_generation(machine: &StateMachine, lifecycle: &LifecycleExecution) -> bool {
    lifecycle.kind == LifecycleHookKind::Stop
        && machine.state() != SupervisorState::Stopping(lifecycle.generation)
}

/// Carry out a stop whose generation never started while its hook was running.
///
/// There is no lifetime to wait for, so the stop has reached its goal and the
/// client is answered. The hook itself is kept until its reap.
fn settle_stop_without_a_service(generation: Generation, execution: &mut ExecutionContext) {
    let Some(lifecycle) = execution.lifecycle.as_mut().filter(|lifecycle| {
        lifecycle.generation == generation && lifecycle.kind == LifecycleHookKind::Stop
    }) else {
        return;
    };
    if lifecycle.after.is_some() {
        execution.pending_stop = lifecycle.after;
    }
    answer_lifecycle(lifecycle, ResponseCode::Ok, None);
    if lifecycle.state == LifecycleHookState::WaitingLifetime {
        execution.lifecycle = None;
    }
}

pub(super) fn respond_lifecycle(
    lifecycle: Option<LifecycleExecution>,
    code: ResponseCode,
    message: Option<&str>,
) {
    if let Some(mut lifecycle) = lifecycle {
        answer_lifecycle(&mut lifecycle, code, message);
    }
}

/// Answer the client that asked for a hook, unless it was answered before.
fn answer_lifecycle(lifecycle: &mut LifecycleExecution, code: ResponseCode, message: Option<&str>) {
    let (Some(command), Some(mut response)) = (lifecycle.command.take(), lifecycle.response.take())
    else {
        return;
    };
    response.code = code;
    if let Some(message) = message {
        message.clone_into(&mut response.message);
    }
    let _ = command.respond(response);
}

/// The stage and cause a failed service spawn reported, for status.
const fn service_spawn_detail(event: &ProcessBrokerEvent) -> Option<SpawnDetail> {
    match *event {
        ProcessBrokerEvent::SpawnFailed {
            stage,
            failure,
            os_error,
            ..
        } => Some(SpawnDetail {
            stage,
            failure,
            os_error,
        }),
        _ => None,
    }
}

/// Retire a generation whose child never started.
///
/// Drops the descriptor lease before completion so a failed start cannot leak
/// it into the next generation.
///
/// # Errors
///
/// Returns an error when completing the generation fails.
async fn handle_service_spawn_failure(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    detail: Option<SpawnDetail>,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    execution.descriptor = None;
    settle_stop_without_a_service(generation, execution);
    execution.status.last_spawn_failure = detail;
    complete_generation(
        client,
        config,
        generation,
        ChildResult::Exited(SPAWN_FAILURE_EXIT),
        true,
        commands.post_exit.as_ref(),
        execution,
    )
    .await
}

pub(super) async fn handle_service_broker_event(
    client: &mut ProcessBrokerClient,
    event: ProcessBrokerEvent,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let detail = service_spawn_detail(&event);
    match event {
        ProcessBrokerEvent::Started {
            generation,
            process,
            group,
        } => handle_service_started(generation, process, group, config, execution),
        ProcessBrokerEvent::SpawnFailed { generation, .. }
            if execution.machine.state().live_generation() == Some(generation) =>
        {
            handle_service_spawn_failure(client, generation, detail, commands, config, execution)
                .await
        }
        ProcessBrokerEvent::Child { generation, event }
            if execution.machine.state().live_generation() == Some(generation) =>
        {
            handle_live_child_event(client, generation, event, commands, config, execution).await
        }
        // A spawn that fails after forking leaves a process the broker still
        // has to reap, so its `Child` event arrives once the supervisor has
        // already handled `SpawnFailed` and moved to backoff, failure, or a
        // newer generation. That reap reports a lifecycle this supervisor
        // already decided, so it is stale bookkeeping rather than a protocol
        // fault. Only a generation this supervisor never issued is a fault.
        ProcessBrokerEvent::Child { generation, .. }
            if execution.machine.issued_generation(generation) =>
        {
            Ok(())
        }
        ProcessBrokerEvent::SignalDelivered { generation } => {
            finish_signal_request(&mut execution.pending_signals, generation, Ok(()))
        }
        ProcessBrokerEvent::SignalFailed {
            generation,
            os_error,
        } => finish_signal_request(&mut execution.pending_signals, generation, Err(os_error)),
        ProcessBrokerEvent::GenerationReady { generation }
            if owns_generation(execution, generation) =>
        {
            handle_generation_ready(generation, execution)
        }
        ProcessBrokerEvent::ReadinessFailed { generation, .. }
            if execution.machine.state() == SupervisorState::Running(generation) =>
        {
            handle_readiness_failure(client, generation, commands, config, execution).await
        }
        ProcessBrokerEvent::ReadinessFailed { generation, .. }
            if owns_generation(execution, generation) =>
        {
            // The generation is stopping, completed, or paused, so the failure
            // is recorded: a stop or completion already decides what comes
            // next, and a paused generation acts on it when it continues. Its
            // readiness is settled, so a paused one waits for nothing more.
            execution.status.readiness_failed = true;
            if matches!(execution.machine.state(), SupervisorState::Paused { .. }) {
                execution.deadline = None;
            }
            Ok(())
        }
        ProcessBrokerEvent::LifetimeClosed { generation } => {
            handle_lifetime_event(
                client,
                generation,
                LifetimeResult::Closed,
                commands.post_exit.as_ref(),
                config,
                execution,
            )
            .await
        }
        ProcessBrokerEvent::LifetimeFailed { generation } => {
            handle_lifetime_event(
                client,
                generation,
                LifetimeResult::Failed,
                commands.post_exit.as_ref(),
                config,
                execution,
            )
            .await
        }
        ProcessBrokerEvent::Detached { generation } => finish_detach(
            generation,
            true,
            &mut execution.machine,
            &mut execution.status,
            &mut execution.pending_detach,
        ),
        ProcessBrokerEvent::DetachFailed { generation } => finish_detach(
            generation,
            false,
            &mut execution.machine,
            &mut execution.status,
            &mut execution.pending_detach,
        ),
        event => Err(ExecutorError::UnexpectedBrokerEvent(event)),
    }
}

/// Apply a state change of the live generation's main child.
///
/// A readiness failure that arrived while the child was paused is acted on as
/// soon as the child runs again.
async fn handle_live_child_event(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    event: ChildEvent,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    handle_service_child_event(
        client,
        generation,
        event,
        commands.post_exit.as_ref(),
        config,
        execution,
    )
    .await?;
    if matches!(event, ChildEvent::Continued { .. }) {
        act_on_recorded_readiness_failure(client, commands, config, execution).await?;
    }
    Ok(())
}

/// Return whether the supervisor still owns `generation`.
///
/// Readiness observations are handled for every owned generation, including one
/// the supervisor has already decided to stop, pause, back off, or complete.
/// Only a generation it does not own at all is a protocol fault.
pub(super) fn owns_generation(execution: &ExecutionContext, generation: Generation) -> bool {
    execution.machine.state().generation() == Some(generation)
}

/// Apply a readiness observation which may arrive after the supervisor moved on.
///
/// The broker's readiness watcher is independent of supervisor state and
/// forwards on generation membership alone, so `stop`, `restart`, or a
/// job-control `stop` during startup races a completed readiness check. A
/// paused generation records readiness in place so continuation resumes ready;
/// any other owned generation already has a lifecycle decision and drops it.
pub(super) fn handle_generation_ready(
    generation: Generation,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if matches!(
        execution.machine.state(),
        SupervisorState::Running(_) | SupervisorState::Paused { ready: false, .. }
    ) {
        return publish_readiness(&mut execution.machine, generation, &mut execution.deadline);
    }
    keep_readiness_for_a_failed_stop(generation, execution);
    Ok(())
}

/// Remember readiness reached while a descriptor stop hook runs.
///
/// The broker sends each readiness outcome once. Should the stop hook fail,
/// the generation is live again and must come back ready, or it would wait
/// for an outcome that never arrives again.
fn keep_readiness_for_a_failed_stop(generation: Generation, execution: &mut ExecutionContext) {
    if execution.machine.state() != SupervisorState::Stopping(generation) {
        return;
    }
    if let Some(lifecycle) = execution.lifecycle.as_mut().filter(|lifecycle| {
        lifecycle.generation == generation && lifecycle.kind == LifecycleHookKind::Stop
    }) {
        lifecycle.resume_ready = true;
    }
}

/// When a generation awaiting readiness must be treated as having timed out.
///
/// The broker allowance is added on top of the configured wait so a declaration
/// arriving right at the limit is not lost to event delivery.
pub(super) fn readiness_deadline(config: &ServiceConfig) -> TokioInstant {
    TokioInstant::now()
        + Duration::from_secs(config.readiness.timeout_seconds)
        + BROKER_EVENT_TIMEOUT
}

pub(super) fn handle_service_started(
    generation: Generation,
    process: ProcessId,
    group: ProcessGroupId,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if execution.machine.state() == SupervisorState::Starting(generation) {
        execution.machine.child_started(generation)?;
        execution.status.publish_main_pid(process)?;
        if config.readiness.mode == ReadinessMode::Immediate {
            execution.machine.child_ready(generation)?;
            execution.deadline = None;
        } else {
            execution.deadline = Some(readiness_deadline(config));
        }
        return Ok(());
    }
    if execution.machine.state() == SupervisorState::Stopping(generation) {
        execution.status.publish_main_pid(process)?;
        if config.readiness.mode == ReadinessMode::Immediate {
            keep_readiness_for_a_failed_stop(generation, execution);
        }
        return Ok(());
    }
    Err(ExecutorError::UnexpectedBrokerEvent(
        ProcessBrokerEvent::Started {
            generation,
            process,
            group,
        },
    ))
}

pub(super) async fn handle_readiness_failure(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    execution.status.readiness_failed = true;
    // No stop may start beside a running lifecycle hook; the hook's end acts
    // on the recorded failure instead.
    if execution.lifecycle.is_some() {
        return Ok(());
    }
    let previous_desired = execution.machine.desired();
    execution.machine.begin_stop(generation)?;
    if config.process_mode == ProcessMode::DescriptorTracking {
        begin_lifecycle_hook(
            client,
            commands.descriptor_stop.as_ref(),
            config,
            execution,
            LifecycleHookRequest {
                after: None,
                command: None,
                generation,
                kind: LifecycleHookKind::Stop,
                previous_desired,
                response: None,
                resume_paused: false,
                resume_ready: false,
            },
        )
        .await
    } else {
        request_group_stop(client, generation, &mut execution.pending_signals).await?;
        execution.stop_kill_sent = false;
        execution.deadline = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
        Ok(())
    }
}

pub(super) const fn task_id(event: &ProcessBrokerEvent) -> Option<BrokerTaskId> {
    match event {
        ProcessBrokerEvent::TaskStarted { task, .. }
        | ProcessBrokerEvent::TaskSpawnFailed { task, .. }
        | ProcessBrokerEvent::TaskChild { task, .. }
        | ProcessBrokerEvent::TaskSignalDelivered { task }
        | ProcessBrokerEvent::TaskSignalFailed { task, .. }
        | ProcessBrokerEvent::TaskContainmentFailed { task } => Some(*task),
        ProcessBrokerEvent::Ready
        | ProcessBrokerEvent::Started { .. }
        | ProcessBrokerEvent::SpawnFailed { .. }
        | ProcessBrokerEvent::Child { .. }
        | ProcessBrokerEvent::SignalDelivered { .. }
        | ProcessBrokerEvent::SignalFailed { .. }
        | ProcessBrokerEvent::Detached { .. }
        | ProcessBrokerEvent::DetachFailed { .. }
        | ProcessBrokerEvent::GenerationReady { .. }
        | ProcessBrokerEvent::ReadinessFailed { .. }
        | ProcessBrokerEvent::LifetimeClosed { .. }
        | ProcessBrokerEvent::LifetimeFailed { .. }
        | ProcessBrokerEvent::ContainmentFailed { .. }
        | ProcessBrokerEvent::LoggerInputsClosed
        | ProcessBrokerEvent::ShutdownComplete
        | ProcessBrokerEvent::ShutdownFailed { .. } => None,
    }
}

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

#[cfg(test)]
mod tests;
