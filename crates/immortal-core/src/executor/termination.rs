//! The ways a supervisor is told to end: a halt, a termination signal, and the
//! loss of its runtime directory.
//!
//! Each one stops the service first, by its stop hook if the definition has one
//! that can still run, and by signals to its group otherwise. What was still
//! pending is answered or cancelled before.

use super::{
    DesiredState, ExecutionContext, ExecutorError, LifecycleHookKind, PreparedExecution,
    ProcessBrokerClient, ProcessMode, ServiceConfig, StopCompletion, SupervisorState,
    TransitionError, cancel_auxiliary,
    control::{begin_group_stop, generation_is_ready, is_paused},
    ending,
    lifecycle::{LifecycleHookRequest, begin_lifecycle_hook},
};

pub(super) async fn begin_supervisor_shutdown(
    client: &mut ProcessBrokerClient,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    execution.machine.set_desired(DesiredState::Halt);
    match execution.machine.state() {
        SupervisorState::Initializing
        | SupervisorState::WaitingCondition
        | SupervisorState::Backoff { .. } => {
            execution.machine.cancel_pending()?;
            execution.deadline = None;
        }
        SupervisorState::Starting(generation)
        | SupervisorState::Running(generation)
        | SupervisorState::Ready(generation)
        | SupervisorState::Paused { generation, .. } => {
            execution.machine.begin_stop(generation)?;
            begin_group_stop(client, generation, execution).await?;
            execution.pending_stop = Some(StopCompletion::Halt);
        }
        SupervisorState::Stopping(_) => {
            execution.pending_stop = Some(StopCompletion::Halt);
        }
        SupervisorState::Down
        | SupervisorState::Completed(_)
        | SupervisorState::Failed(_)
        | SupervisorState::Exited => {}
    }
    Ok(())
}

/// Act on a TERM or INT to the supervisor: stop the service and end.
///
/// # Errors
///
/// Returns the failure of the shutdown it begins.
pub(super) async fn begin_termination(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    cancel_auxiliary(client, execution).await?;
    // A detach already sent either ends supervision by itself or fails, and
    // only then is there a service to stop.
    if execution.pending_detach.is_some() {
        execution.shutdown_requested = true;
        return Ok(());
    }
    if stops_with_a_hook(config, execution) {
        if execution.lifecycle.is_some() {
            execution.shutdown_requested = true;
            return Ok(());
        }
        execution.shutdown_requested = false;
        execution.shutdown_retry = None;
    }
    begin_requested_shutdown(client, commands, config, execution).await
}

/// Whether a stop hook, rather than a signal, ends the live service.
fn stops_with_a_hook(config: &ServiceConfig, execution: &ExecutionContext) -> bool {
    config.process_mode == ProcessMode::DescriptorTracking
        && execution.machine.state().live_generation().is_some()
}

/// End a supervisor whose runtime directory was lost as TERM would.
///
/// One that is ending already goes on as it is, and so does a detach: the
/// operator asked to leave the service running. The loss is seen again each
/// second, so a detach that fails does not leave it unnoticed.
///
/// # Errors
///
/// Returns the failure of the shutdown it begins.
pub(super) async fn begin_lost_runtime_shutdown(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if execution.lost_directory.is_some()
        || execution.pending_detach.is_some()
        || ending(&execution.machine, execution.shutdown_requested)
    {
        return Ok(());
    }
    let Some(directory) = execution.service_directory.clone() else {
        return Ok(());
    };
    crate::diagnostic::report(format_args!(
        "immortal supervisor: the runtime directory {} was removed or moved; stopping the service",
        directory.display()
    ));
    execution.lost_directory = Some(directory);
    begin_termination(client, commands, config, execution).await
}

/// Stop the service the way its process mode asks for, and end.
///
/// A shutdown that waited for a lifecycle hook or a detach comes here later.
/// The hook may have ended the generation meanwhile, as a finished stop does;
/// nothing is left to stop then, and the shutdown is the plain one.
///
/// # Errors
///
/// Returns the failure of the shutdown it begins.
pub(super) async fn begin_requested_shutdown(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if stops_with_a_hook(config, execution) {
        return begin_descriptor_shutdown(client, commands, config, execution).await;
    }
    begin_supervisor_shutdown(client, execution).await
}

pub(super) async fn begin_descriptor_shutdown(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if execution.lifecycle.is_some() {
        return Ok(());
    }
    let generation = execution.machine.state().live_generation().ok_or_else(|| {
        ExecutorError::Transition(TransitionError::Invalid {
            state: execution.machine.state(),
            event: "descriptor_shutdown",
        })
    })?;
    let previous_desired = execution.machine.desired();
    let resume_ready = generation_is_ready(execution.machine.state(), generation);
    let resume_paused = is_paused(execution.machine.state());
    execution.machine.set_desired(DesiredState::Halt);
    if matches!(execution.machine.state(), SupervisorState::Stopping(_)) {
        execution.pending_stop = Some(StopCompletion::Halt);
        return Ok(());
    }
    execution.machine.begin_stop(generation)?;
    begin_lifecycle_hook(
        client,
        commands.descriptor_stop.as_ref(),
        config,
        execution,
        LifecycleHookRequest {
            after: Some(StopCompletion::Halt),
            command: None,
            generation,
            kind: LifecycleHookKind::Stop,
            previous_desired,
            response: None,
            resume_paused,
            resume_ready,
        },
    )
    .await
}

#[cfg(test)]
mod tests;
