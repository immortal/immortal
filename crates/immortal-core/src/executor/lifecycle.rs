//! Stop and reload hooks of a descriptor-tracked service, from their start to
//! the answer of the request that caused them.
//!
//! A hook runs as a broker task of its own. Its result decides whether the
//! requested change takes place: a failed stop hook leaves the service running
//! and is reported, and a stop that outlived its generation is settled without
//! a service.

use std::{io, time::Duration};

use tokio::time::Instant as TokioInstant;

use super::events::readiness_deadline;
use super::{
    BROKER_EVENT_TIMEOUT, CHILD_STARTUP_TIMEOUT, ChildEvent, ControlCommand, DesiredState,
    ExecutionContext, ExecutorError, Generation, LifecycleExecution, LifecycleHookKind,
    LifecycleHookState, PreparedExecution, ProcessBrokerClient, ProcessBrokerEvent, ProcessCommand,
    ReadinessMode, Response, ResponseCode, SERVICE_STOP_GRACE, ServiceConfig, StateMachine,
    StopCompletion, SupervisorState, act_on_recorded_readiness_failure, allocate_task,
    begin_group_stop, finish_descriptor_generation,
};

pub(super) struct LifecycleHookRequest {
    pub(super) after: Option<StopCompletion>,
    pub(super) command: Option<ControlCommand>,
    pub(super) generation: Generation,
    pub(super) kind: LifecycleHookKind,
    pub(super) previous_desired: DesiredState,
    pub(super) response: Option<Response>,
    pub(super) resume_paused: bool,
    pub(super) resume_ready: bool,
}

pub(super) async fn begin_lifecycle_hook(
    client: &mut ProcessBrokerClient,
    template: Option<&ProcessCommand>,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
    request: LifecycleHookRequest,
) -> Result<(), ExecutorError> {
    if execution.lifecycle.is_some() {
        return Err(ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a descriptor lifecycle hook is already running",
        )));
    }
    let tracking = config.descriptor_tracking.as_ref().ok_or_else(|| {
        ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "descriptor lifecycle configuration is absent",
        ))
    })?;
    let template = template.ok_or_else(|| {
        ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "prepared descriptor lifecycle command is absent",
        ))
    })?;
    let timeout_seconds = match request.kind {
        LifecycleHookKind::Reload => tracking.reload.timeout_seconds,
        LifecycleHookKind::Stop => tracking.stop.timeout_seconds,
    };
    let task = allocate_task(execution)?;
    client
        .spawn_task(task, template.clone(), CHILD_STARTUP_TIMEOUT)
        .await?;
    execution.lifecycle = Some(LifecycleExecution {
        after: request.after,
        command: request.command,
        deadline: Some(TokioInstant::now() + CHILD_STARTUP_TIMEOUT + BROKER_EVENT_TIMEOUT),
        generation: request.generation,
        kind: request.kind,
        previous_desired: request.previous_desired,
        response: request.response,
        resume_paused: request.resume_paused,
        resume_ready: request.resume_ready,
        state: LifecycleHookState::Starting,
        task,
        timeout: Duration::from_secs(timeout_seconds),
    });
    // A stop hook replaces the group stop, so no generation deadline may
    // escalate to a group kill behind its back; a reload leaves the live
    // generation's deadline alone.
    if request.kind == LifecycleHookKind::Stop {
        execution.deadline = None;
    }
    Ok(())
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
        begin_group_stop(client, generation, execution).await?;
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
            begin_group_stop(client, generation, execution).await?;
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
pub(super) fn settle_stop_without_a_service(
    generation: Generation,
    execution: &mut ExecutionContext,
) {
    let Some(lifecycle) = execution
        .lifecycle
        .as_mut()
        .filter(|lifecycle| lifecycle.is_stop_of(generation))
    else {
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
