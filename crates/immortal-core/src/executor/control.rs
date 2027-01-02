//! Authenticated control commands and signal conversion.
//!
//! Control handling is serialized in the executor loop after the listener has
//! authenticated clients. Requests are preflighted against pending detach or
//! descriptor hooks, translated through the state-machine contract, and either
//! answered immediately or paired with a pending broker signal acknowledgement.
//! Descriptor-tracked services route stop and HUP through lifecycle hooks rather
//! than raw process signals.

use tokio::time::Instant as TokioInstant;

use super::lifecycle::{LifecycleHookRequest, begin_lifecycle_hook};
use super::{
    BrokerSignalScope, ControlCommand, ControlEffect, DesiredState, ExecutionContext,
    ExecutorError, Generation, LifecycleHookKind, LoggerExecutionState, Operation, PendingDetach,
    PendingSignal, PreparedExecution, ProcessBrokerClient, ProcessMode, ProcessSignal, Response,
    ResponseCode, SERVICE_STOP_GRACE, ServiceConfig, Signal, SignalScope, StopCompletion,
    SupervisorState, TransitionError, cancel_auxiliary, decide_request, ending, start_down_loggers,
    status_message,
};
use crate::{reconcile::is_managed, status::Ownership};

pub(super) async fn apply_control_command(
    client: &mut ProcessBrokerClient,
    service_name: &str,
    command: ControlCommand,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    if let Some(response) = control_preflight_rejection(&command, execution) {
        let _ = command.respond(response);
        return Ok(());
    }

    let previous_desired = execution.machine.desired();
    let operation = command.request().operation;
    // A generation that is stopping cannot satisfy a start; the next one can.
    let was_stopping = matches!(execution.machine.state(), SupervisorState::Stopping(_));
    let was_running = !was_stopping && execution.machine.state().live_generation().is_some();
    let decision = decide_request(service_name, &mut execution.machine, command.request());
    let mut response = decision.response;
    if response.code == ResponseCode::Ok
        && !matches!(operation, Operation::Status | Operation::Signal)
    {
        execution.goal_revision = execution.goal_revision.wrapping_add(1);
        execution.status.ownership = execution.status.ownership.after(operation);
    }
    // A start of a service that already runs changes nothing, its budget
    // included.
    if response.code == ResponseCode::Ok
        && (operation == Operation::Restart
            || (!was_running && matches!(operation, Operation::Start | Operation::Once)))
    {
        execution.tracker.renew();
    }
    // A generation being stopped for its own failure would end in the restart
    // policy's decision, which is older than this request.
    if response.code == ResponseCode::Ok
        && was_stopping
        && matches!(operation, Operation::Start | Operation::Once)
        && execution.pending_stop.is_none()
    {
        execution.pending_stop = Some(StopCompletion::Restart);
    }
    if operation == Operation::Status && response.code == ResponseCode::Ok {
        let mut status = execution.status.snapshot(
            &execution.machine,
            &execution.tracker,
            execution.deadline,
            &execution.loggers,
        );
        // A detach under way comes first: once it succeeds, the supervisor
        // can no longer stop the service, whatever was requested meanwhile.
        if execution.pending_detach.is_some() {
            status.desired = DesiredState::Exit;
        } else if execution.shutdown_requested {
            status.desired = DesiredState::Halt;
        }
        response.message = status_message(status.desired, execution.machine.state());
        response.status = Some(status);
    }
    if response.code == ResponseCode::Ok
        && matches!(
            operation,
            Operation::Start | Operation::Once | Operation::Restart
        )
        && reset_waiting_loggers(execution)
    {
        start_down_loggers(client, execution).await?;
    }
    let accepted = AcceptedControl {
        command,
        effect: decision.effect,
        previous_desired,
        response,
    };
    let Some(accepted) =
        apply_descriptor_control(client, accepted, commands, config, execution).await?
    else {
        return Ok(());
    };
    apply_standard_control(client, accepted, execution).await
}

pub(super) async fn apply_standard_control(
    client: &mut ProcessBrokerClient,
    accepted: AcceptedControl,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let AcceptedControl {
        command,
        effect,
        previous_desired,
        response,
    } = accepted;
    match effect {
        ControlEffect::None | ControlEffect::BeginStart => {}
        ControlEffect::CancelPending => {
            cancel_auxiliary(client, execution).await?;
            execution.machine.cancel_pending()?;
            if execution.auxiliary.is_idle() {
                execution.deadline = None;
            }
        }
        ControlEffect::StopGroup { generation, after } => {
            if matches!(execution.machine.state(), SupervisorState::Stopping(_)) {
                execution.pending_stop = Some(after);
            } else {
                execution.machine.begin_stop(generation)?;
                begin_group_stop(client, generation, execution).await?;
                execution.pending_stop = Some(after);
            }
        }
        ControlEffect::ExitSupervisor { leave_child: false } => {
            cancel_pending_work(client, execution).await?;
        }
        ControlEffect::ExitSupervisor { leave_child: true } => {
            let Some(generation) = execution.machine.state().live_generation() else {
                return Err(ExecutorError::Transition(TransitionError::Invalid {
                    state: execution.machine.state(),
                    event: "begin_detach",
                }));
            };
            execution.machine.set_desired(previous_desired);
            client.detach(generation).await?;
            execution.pending_detach = Some(PendingDetach {
                generation,
                command,
                success: response,
            });
            return Ok(());
        }
        ControlEffect::DeliverSignal {
            generation,
            scope,
            signal,
        } => {
            client
                .signal(generation, broker_scope(scope), process_signal(signal))
                .await?;
            execution.pending_signals.push_back(PendingSignal::Control {
                command,
                success: Box::new(response),
            });
            return Ok(());
        }
    }
    let _ = command.respond(response);
    Ok(())
}

/// Drop what a supervisor without a live service still waits for or runs, so
/// that it can exit.
///
/// # Errors
///
/// Returns a broker or transition failure.
pub(super) async fn cancel_pending_work(
    client: &mut ProcessBrokerClient,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    cancel_auxiliary(client, execution).await?;
    if execution.machine.state().awaits_start() {
        execution.machine.cancel_pending()?;
        if execution.auxiliary.is_idle() {
            execution.deadline = None;
        }
    }
    Ok(())
}

pub(super) struct AcceptedControl {
    command: ControlCommand,
    effect: ControlEffect,
    previous_desired: DesiredState,
    response: Response,
}

pub(super) async fn apply_descriptor_control(
    client: &mut ProcessBrokerClient,
    accepted: AcceptedControl,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<Option<AcceptedControl>, ExecutorError> {
    if config.process_mode != ProcessMode::DescriptorTracking {
        return Ok(Some(accepted));
    }
    let AcceptedControl {
        command,
        effect,
        previous_desired,
        mut response,
    } = accepted;
    let request = match effect {
        // The launcher of a generation whose lifetime ended is already being
        // stopped, without a hook; only what follows that stop changes.
        ControlEffect::StopGroup { after, .. }
            if matches!(execution.machine.state(), SupervisorState::Stopping(_)) =>
        {
            execution.pending_stop = Some(after);
            let _ = command.respond(response);
            return Ok(None);
        }
        ControlEffect::StopGroup { generation, after } => {
            let resume_ready = generation_is_ready(execution.machine.state(), generation);
            let resume_paused = is_paused(execution.machine.state());
            execution.machine.begin_stop(generation)?;
            LifecycleHookRequest {
                after: Some(after),
                command: Some(command),
                generation,
                kind: LifecycleHookKind::Stop,
                previous_desired,
                response: Some(response),
                resume_paused,
                resume_ready,
            }
        }
        ControlEffect::DeliverSignal {
            generation,
            signal: Signal::Hangup,
            ..
        } => LifecycleHookRequest {
            after: None,
            command: Some(command),
            generation,
            kind: LifecycleHookKind::Reload,
            previous_desired,
            response: Some(response),
            resume_paused: false,
            resume_ready: true,
        },
        ControlEffect::ExitSupervisor { leave_child: true } => {
            execution.machine.set_desired(previous_desired);
            response.code = ResponseCode::Invalid;
            "descriptor-tracked services cannot be detached from their supervisor"
                .clone_into(&mut response.message);
            let _ = command.respond(response);
            return Ok(None);
        }
        ControlEffect::DeliverSignal { .. } => {
            response.code = ResponseCode::Invalid;
            "descriptor-tracked services reject raw signals; use stop, restart, halt, or HUP reload"
                .clone_into(&mut response.message);
            let _ = command.respond(response);
            return Ok(None);
        }
        effect => {
            return Ok(Some(AcceptedControl {
                command,
                effect,
                previous_desired,
                response,
            }));
        }
    };
    let template = match request.kind {
        LifecycleHookKind::Reload => commands.descriptor_reload.as_ref(),
        LifecycleHookKind::Stop => commands.descriptor_stop.as_ref(),
    };
    begin_lifecycle_hook(client, template, config, execution, request).await?;
    Ok(None)
}

pub(super) const fn is_paused(state: SupervisorState) -> bool {
    matches!(state, SupervisorState::Paused { .. })
}

pub(super) fn generation_is_ready(state: SupervisorState, generation: Generation) -> bool {
    matches!(
        state,
        SupervisorState::Ready(current) if current == generation
    ) || matches!(
        state,
        SupervisorState::Paused {
            generation: current,
            ready: true,
        } if current == generation
    )
}

/// Let an operator start retry every logger that failed or waits to be retried.
pub(super) fn reset_waiting_loggers(execution: &mut ExecutionContext) -> bool {
    let mut reset = false;
    for logger in &mut execution.loggers {
        if matches!(
            logger.state,
            LoggerExecutionState::Failed | LoggerExecutionState::Backoff { .. }
        ) {
            logger.failure_streak = 0;
            logger.state = LoggerExecutionState::Down;
            reset = true;
        }
    }
    reset
}

/// Refuse a request that what the supervisor is doing rules out.
///
/// The order of the checks decides which reason the client is told.
pub(super) fn control_preflight_rejection(
    command: &ControlCommand,
    execution: &ExecutionContext,
) -> Option<Response> {
    let (code, message) = preflight_reason(command, execution)?;
    let generation = execution.machine.state().generation();
    Some(Response::rejected(code, generation, message))
}

fn preflight_reason(
    command: &ControlCommand,
    execution: &ExecutionContext,
) -> Option<(ResponseCode, &'static str)> {
    let request = command.request();
    let operation = request.operation;
    let state = execution.machine.state();
    // The client looked at the supervisor before this one. What it asked for
    // was meant for that one, whatever generation it names.
    if request
        .expected_supervisor
        .is_some_and(|supervisor| supervisor != std::process::id())
    {
        return Some((
            ResponseCode::Conflict,
            "another supervisor has taken over this service; look at it and ask again",
        ));
    }
    // Decided here, in the turn that changes the goal: the client may have asked
    // before an operator started the service, which keeps its generation.
    if operation == Operation::Disable
        && matches!(
            execution.status.ownership,
            Ownership::Operator | Ownership::Released
        )
    {
        return Some((
            ResponseCode::Conflict,
            "an operator runs this service on purpose; use stop",
        ));
    }
    if operation == Operation::Exit {
        if !execution.loggers.is_empty() {
            return Some((
                ResponseCode::Invalid,
                "exit cannot detach a service with broker-owned logging pipelines",
            ));
        }
        if matches!(state, SupervisorState::Stopping(_)) {
            return Some((
                ResponseCode::Conflict,
                "the service is stopping and cannot be left running; wait or use halt",
            ));
        }
        if state.live_generation().is_some()
            && (execution.status.ownership != Ownership::Operator
                || execution
                    .service_directory
                    .as_deref()
                    .is_some_and(is_managed))
        {
            return Some((
                ResponseCode::Invalid,
                "immortaldir manages this service and would start it a second time beside \
                 the one left running; use stop to keep it down",
            ));
        }
    }
    // A failed stop hook restores the goal, but not the shutdown it was run
    // for, which a reload hook would hold up.
    let reload = execution.shutdown_requested && request.signal == Some(Signal::Hangup);
    let changes_the_goal = matches!(
        operation,
        Operation::Start
            | Operation::Once
            | Operation::Restart
            | Operation::Stop
            | Operation::Disable
            | Operation::Exit
    );
    if reload || (changes_the_goal && ending(&execution.machine, execution.shutdown_requested)) {
        return Some((
            ResponseCode::Conflict,
            "the supervisor is already shutting down",
        ));
    }
    if operation == Operation::Status {
        return None;
    }
    if execution.pending_detach.is_some() {
        return Some((
            ResponseCode::Conflict,
            "a live-child detach operation is already pending",
        ));
    }
    execution.lifecycle.as_ref().map(|_| {
        (
            ResponseCode::Conflict,
            "a descriptor lifecycle hook is already pending",
        )
    })
}

/// Ask the group of `generation` to end, and give it the stop grace.
///
/// CONT follows TERM, so that a stopped group can act on it. When the grace has
/// passed, the timer kills the group, once for each stop that begins here.
pub(super) async fn begin_group_stop(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    for signal in [ProcessSignal::Terminate, ProcessSignal::Continue] {
        client
            .signal(generation, BrokerSignalScope::Group, signal)
            .await?;
        execution
            .pending_signals
            .push_back(PendingSignal::Lifecycle);
    }
    execution.stop_kill_sent = false;
    execution.deadline = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
    Ok(())
}

pub(super) const fn broker_scope(scope: SignalScope) -> BrokerSignalScope {
    match scope {
        SignalScope::Main => BrokerSignalScope::Process,
        SignalScope::Group => BrokerSignalScope::Group,
    }
}

pub(super) const fn process_signal(signal: Signal) -> ProcessSignal {
    match signal {
        Signal::User1 => ProcessSignal::User1,
        Signal::User2 => ProcessSignal::User2,
        Signal::Alarm => ProcessSignal::Alarm,
        Signal::Continue => ProcessSignal::Continue,
        Signal::Hangup => ProcessSignal::Hangup,
        Signal::Interrupt => ProcessSignal::Interrupt,
        Signal::Kill => ProcessSignal::Kill,
        Signal::TerminalInput => ProcessSignal::TerminalInput,
        Signal::TerminalOutput => ProcessSignal::TerminalOutput,
        Signal::Quit => ProcessSignal::Quit,
        Signal::Stop => ProcessSignal::Stop,
        Signal::Terminate => ProcessSignal::Terminate,
        Signal::WindowChange => ProcessSignal::WindowChange,
    }
}

#[cfg(test)]
mod tests;
