//! Authenticated control commands and signal conversion.
//!
//! Control handling is serialized in the executor loop after the listener has
//! authenticated clients. Requests are preflighted against pending detach or
//! descriptor hooks, translated through the state-machine contract, and either
//! answered immediately or paired with a pending broker signal acknowledgement.
//! Descriptor-tracked services route stop and HUP through lifecycle hooks rather
//! than raw process signals.

use std::{collections::VecDeque, future::pending, io, time::Duration};

use tokio::{sync::mpsc, time::Instant as TokioInstant};

use super::{
    BROKER_EVENT_TIMEOUT, BrokerSignalScope, CHILD_STARTUP_TIMEOUT, ControlCommand, ControlEffect,
    DesiredState, ExecutionContext, ExecutorError, ExecutorEvent, Generation, LifecycleExecution,
    LifecycleHookKind, LifecycleHookState, LoggerExecutionState, Operation, PendingDetach,
    PendingSignal, PreparedExecution, ProcessBrokerClient, ProcessBrokerError, ProcessBrokerEvent,
    ProcessCommand, ProcessMode, ProcessSignal, Response, ResponseCode, RuntimeWatch,
    SERVICE_STOP_GRACE, ServiceConfig, Signal, SignalScope, StateMachine, StopCompletion,
    SupervisorState, TerminationSignals, TransitionError, allocate_task, cancel_auxiliary,
    decide_request, ending, start_down_loggers, status_message,
};
use crate::reconcile::is_managed;

pub(super) async fn next_executor_event(
    client: &mut ProcessBrokerClient,
    signals: &mut TerminationSignals,
    controls: &mut Option<&mut mpsc::Receiver<ControlCommand>>,
    runtime: &mut RuntimeWatch<'_>,
    deadline: Option<TokioInstant>,
) -> Result<ExecutorEvent, ExecutorError> {
    select_executor_event(
        client.next_event(),
        signals.recv(),
        receive_control(controls),
        runtime.lost(),
        wait_for_deadline(deadline),
    )
    .await
}

/// Take the first ready source, in a fixed order: broker, shutdown, control,
/// the loss of the runtime directory, then the deadline.
///
/// A broker answer that already arrived must win over a deadline that passed
/// meanwhile, or the timer would act on a wait the answer has already ended.
/// An unbiased choice let the deadline win about three times in four. Taking
/// the broker first could delay the other sources only while broker events
/// keep arriving; they are bounded by the processes the broker owns and by a
/// 32-event queue, so a burst ends and the other sources are polled again.
/// Every wait is cancellation-safe.
pub(super) async fn select_executor_event<B, S, C, L, T>(
    broker: B,
    shutdown: S,
    control: C,
    lost: L,
    timer: T,
) -> Result<ExecutorEvent, ExecutorError>
where
    B: Future<Output = Result<ProcessBrokerEvent, ProcessBrokerError>>,
    S: Future<Output = io::Result<()>>,
    C: Future<Output = Option<ControlCommand>>,
    L: Future<Output = ()>,
    T: Future<Output = ()>,
{
    tokio::select! {
        biased;
        event = broker => Ok(ExecutorEvent::Broker(event?)),
        shutdown = shutdown => {
            shutdown?;
            Ok(ExecutorEvent::Shutdown)
        }
        command = control => Ok(command.map_or(
            ExecutorEvent::ControlClosed,
            ExecutorEvent::Control,
        )),
        () = lost => Ok(ExecutorEvent::RuntimeLost),
        () = timer => Ok(ExecutorEvent::Timer),
    }
}

pub(super) async fn receive_control(
    controls: &mut Option<&mut mpsc::Receiver<ControlCommand>>,
) -> Option<ControlCommand> {
    match controls {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

pub(super) async fn wait_for_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => pending().await,
    }
}

pub(super) async fn begin_supervisor_shutdown(
    client: &mut ProcessBrokerClient,
    machine: &mut StateMachine,
    pending_stop: &mut Option<StopCompletion>,
    deadline: &mut Option<TokioInstant>,
    stop_kill_sent: &mut bool,
    pending_signals: &mut VecDeque<PendingSignal>,
) -> Result<(), ExecutorError> {
    machine.set_desired(DesiredState::Halt);
    match machine.state() {
        SupervisorState::Initializing
        | SupervisorState::WaitingCondition
        | SupervisorState::Backoff { .. } => {
            machine.cancel_pending()?;
            *deadline = None;
        }
        SupervisorState::Starting(generation)
        | SupervisorState::Running(generation)
        | SupervisorState::Ready(generation)
        | SupervisorState::Paused { generation, .. } => {
            machine.begin_stop(generation)?;
            begin_group_stop(
                client,
                generation,
                pending_stop,
                StopCompletion::Halt,
                deadline,
                stop_kill_sent,
                pending_signals,
            )
            .await?;
        }
        SupervisorState::Stopping(_) => {
            *pending_stop = Some(StopCompletion::Halt);
        }
        SupervisorState::Down
        | SupervisorState::Completed(_)
        | SupervisorState::Failed(_)
        | SupervisorState::Exited => {}
    }
    Ok(())
}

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
        ControlEffect::CancelPending { .. } => {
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
                begin_group_stop(
                    client,
                    generation,
                    &mut execution.pending_stop,
                    after,
                    &mut execution.deadline,
                    &mut execution.stop_kill_sent,
                    &mut execution.pending_signals,
                )
                .await?;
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
    if config.process_mode == ProcessMode::DescriptorTracking
        && execution.machine.state().live_generation().is_some()
    {
        if execution.lifecycle.is_some() {
            execution.shutdown_requested = true;
            return Ok(());
        }
        execution.shutdown_requested = false;
        execution.shutdown_retry = None;
        return begin_descriptor_shutdown(client, commands, config, execution).await;
    }
    begin_supervisor_shutdown(
        client,
        &mut execution.machine,
        &mut execution.pending_stop,
        &mut execution.deadline,
        &mut execution.stop_kill_sent,
        &mut execution.pending_signals,
    )
    .await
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

/// Carry out a shutdown that was requested while a lifecycle hook was running.
///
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
    if execution.machine.state().live_generation().is_some() {
        return begin_descriptor_shutdown(client, commands, config, execution).await;
    }
    begin_supervisor_shutdown(
        client,
        &mut execution.machine,
        &mut execution.pending_stop,
        &mut execution.deadline,
        &mut execution.stop_kill_sent,
        &mut execution.pending_signals,
    )
    .await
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

pub(super) fn control_preflight_rejection(
    command: &ControlCommand,
    execution: &ExecutionContext,
) -> Option<Response> {
    let operation = command.request().operation;
    // The client looked at the supervisor before this one. What it asked for
    // was meant for that one, whatever generation it names.
    if command
        .request()
        .expected_supervisor
        .is_some_and(|supervisor| supervisor != std::process::id())
    {
        return Some(Response {
            code: ResponseCode::Conflict,
            generation: execution.machine.state().generation(),
            message: "another supervisor has taken over this service; look at it and ask again"
                .to_owned(),
            status: None,
        });
    }
    if operation == Operation::Exit && !execution.loggers.is_empty() {
        return Some(Response {
            code: ResponseCode::Invalid,
            generation: execution.machine.state().generation(),
            message: "exit cannot detach a service with broker-owned logging pipelines".to_owned(),
            status: None,
        });
    }
    let state = execution.machine.state();
    if operation == Operation::Exit && matches!(state, SupervisorState::Stopping(_)) {
        return Some(Response {
            code: ResponseCode::Conflict,
            generation: state.generation(),
            message: "the service is stopping and cannot be left running; wait or use halt"
                .to_owned(),
            status: None,
        });
    }
    if operation == Operation::Exit
        && state.live_generation().is_some()
        && execution
            .service_directory
            .as_deref()
            .is_some_and(is_managed)
    {
        return Some(Response {
            code: ResponseCode::Invalid,
            generation: state.generation(),
            message: "immortaldir manages this service and would start it a second time beside \
                      the one left running; use stop to keep it down"
                .to_owned(),
            status: None,
        });
    }
    // A failed stop hook restores the goal, but not the shutdown it was run
    // for, which a reload hook would hold up.
    let reload = execution.shutdown_requested && command.request().signal == Some(Signal::Hangup);
    if reload
        || ending(&execution.machine, execution.shutdown_requested)
            && matches!(
                operation,
                Operation::Start
                    | Operation::Once
                    | Operation::Restart
                    | Operation::Stop
                    | Operation::Exit
            )
    {
        return Some(Response {
            code: ResponseCode::Conflict,
            generation: state.generation(),
            message: "the supervisor is already shutting down".to_owned(),
            status: None,
        });
    }
    if execution.pending_detach.is_some() && operation != Operation::Status {
        return Some(Response {
            code: ResponseCode::Conflict,
            generation: execution.machine.state().generation(),
            message: "a live-child detach operation is already pending".to_owned(),
            status: None,
        });
    }
    if execution.lifecycle.is_some() && operation != Operation::Status {
        return Some(Response {
            code: ResponseCode::Conflict,
            generation: execution.machine.state().generation(),
            message: "a descriptor lifecycle hook is already pending".to_owned(),
            status: None,
        });
    }
    None
}

pub(super) async fn begin_group_stop(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    pending_stop: &mut Option<StopCompletion>,
    after: StopCompletion,
    deadline: &mut Option<TokioInstant>,
    stop_kill_sent: &mut bool,
    pending_signals: &mut VecDeque<PendingSignal>,
) -> Result<(), ExecutorError> {
    request_group_stop(client, generation, pending_signals).await?;
    *pending_stop = Some(after);
    *stop_kill_sent = false;
    *deadline = Some(TokioInstant::now() + SERVICE_STOP_GRACE);
    Ok(())
}

pub(super) async fn request_group_stop(
    client: &mut ProcessBrokerClient,
    generation: Generation,
    pending_signals: &mut VecDeque<PendingSignal>,
) -> Result<(), ExecutorError> {
    client
        .signal(
            generation,
            BrokerSignalScope::Group,
            ProcessSignal::Terminate,
        )
        .await?;
    pending_signals.push_back(PendingSignal::Lifecycle);
    client
        .signal(
            generation,
            BrokerSignalScope::Group,
            ProcessSignal::Continue,
        )
        .await?;
    pending_signals.push_back(PendingSignal::Lifecycle);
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
