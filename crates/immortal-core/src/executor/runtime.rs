//! Main broker-driven supervision loop.
//!
//! The runtime child owns the single-threaded Tokio executor after broker
//! startup has completed. It waits for broker readiness, installs termination
//! signal handling, optionally binds the authenticated control server, then
//! serializes timers, broker events, operator requests, and shutdown into one
//! lifecycle state machine. Every exit path asks the broker to shut down and is
//! followed by a blocking broker reap in the caller.

use std::{io, sync::Arc};

use tokio::{
    runtime::Builder,
    sync::{mpsc, watch},
    time::{Instant as TokioInstant, timeout, timeout_at},
};

use super::{
    BROKER_EVENT_TIMEOUT, BrokerLoggerId, ControlCommand, ControlListener, ControlSetup,
    DEFAULT_MAX_CONTROL_CLIENTS, DesiredState, ExecutionContext, ExecutorError, ExecutorEvent,
    OwnedPidFile, PreparedExecution, PreparedLaunch, ProcessBrokerClient, ProcessBrokerEvent,
    RuntimeWatch, ServiceConfig, StartupReporter, StateMachine, SupervisionOutcome,
    SupervisorState, TerminationSignals, advance_childless_state, advance_logger_shutdown,
    apply_control_command, begin_lost_runtime_shutdown, begin_requested_shutdown,
    begin_termination, broker_lifetime_plan, broker_start_error,
    fail_childless_start_on_logger_exhaustion, handle_broker_event, handle_due_logger_timers,
    handle_executor_timer, handle_lifecycle_timer, is_due, next_executor_event, outcome,
    reap_broker, run_control_server, shutdown_broker, start_down_loggers,
    start_process_broker_with_logging, unless_lost,
};

pub(super) fn run_prepared(
    config: &ServiceConfig,
    control: Option<ControlSetup>,
    prepared: PreparedLaunch,
    startup: &mut StartupReporter,
) -> Result<SupervisionOutcome, ExecutorError> {
    let _supervisor_pid_file = config
        .pid_files
        .supervisor
        .as_deref()
        .map(|path| OwnedPidFile::publish(path, std::process::id()))
        .transpose()?;
    let lifetime_cleanup = broker_lifetime_plan(config, &prepared.execution)?;
    let endpoint = start_process_broker_with_logging(prepared.logging, lifetime_cleanup)?;
    let commands = prepared.execution;
    let loggers = prepared.loggers;
    let broker_process = endpoint.process();
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let execution = runtime.block_on(async {
        let mut client = endpoint.connect()?;
        wait_for_ready(&mut client).await?;
        let mut signals = TerminationSignals::new()?;
        let outcome = if let Some(setup) = control {
            drive_controlled_service(
                &mut client,
                commands,
                loggers,
                config,
                &mut signals,
                setup,
                startup,
            )
            .await
        } else {
            startup.notify_ready()?;
            drive_service(
                &mut client,
                commands,
                loggers,
                config,
                &mut signals,
                None,
                None,
            )
            .await
        };
        let shutdown = shutdown_broker(&mut client).await;
        match (outcome, shutdown) {
            (Ok(outcome), Ok(())) => Ok(outcome),
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        }
    });
    drop(runtime);
    let broker_exit = reap_broker(broker_process);
    match (execution, broker_exit) {
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
    }
}
pub(super) async fn drive_controlled_service(
    client: &mut ProcessBrokerClient,
    commands: PreparedExecution,
    loggers: Vec<BrokerLoggerId>,
    config: &ServiceConfig,
    signals: &mut TerminationSignals,
    setup: ControlSetup,
    startup: &mut StartupReporter,
) -> Result<SupervisionOutcome, ExecutorError> {
    let listener = Arc::new(ControlListener::bind(
        setup.owner.socket(),
        DEFAULT_MAX_CONTROL_CLIENTS,
    )?);
    let (command_sender, mut control_commands) = mpsc::channel(DEFAULT_MAX_CONTROL_CLIENTS);
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let server_listener = Arc::clone(&listener);
    let server = tokio::spawn(run_control_server(
        server_listener,
        command_sender,
        shutdown_receiver,
    ));
    startup.notify_ready()?;
    let outcome = drive_service(
        client,
        commands,
        loggers,
        config,
        signals,
        Some(&mut control_commands),
        Some(&setup),
    )
    .await;
    let _ = shutdown_sender.send(true);
    let server_result = server
        .await
        .map_err(|error| io::Error::other(format!("control server task failed: {error}")))?;
    drop(listener);
    drop(setup.owner);
    match (outcome, server_result) {
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(io::Error::other(error).into()),
    }
}

pub(super) async fn wait_for_ready(client: &mut ProcessBrokerClient) -> Result<(), ExecutorError> {
    match timeout(BROKER_EVENT_TIMEOUT, client.next_event()).await {
        Ok(Ok(ProcessBrokerEvent::Ready)) => Ok(()),
        Ok(Ok(ProcessBrokerEvent::StartFailed { os_error })) => {
            Err(broker_start_error(os_error).into())
        }
        Ok(Ok(event)) => Err(ExecutorError::UnexpectedBrokerEvent(event)),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(ExecutorError::BrokerTimedOut("startup")),
    }
}

/// Only a service with a control socket can wait for its loggers.
fn begin_execution(
    config: &ServiceConfig,
    loggers: Vec<BrokerLoggerId>,
    setup: Option<&ControlSetup>,
) -> ExecutionContext {
    let mut execution = ExecutionContext::new(config, loggers, setup.is_some());
    execution.service_directory = setup.map(|setup| setup.owner.directory().to_owned());
    if let Some(setup) = setup {
        execution.status.ownership = setup.origin.into();
    }
    execution
}

pub(super) async fn drive_service(
    client: &mut ProcessBrokerClient,
    commands: PreparedExecution,
    loggers: Vec<BrokerLoggerId>,
    config: &ServiceConfig,
    signals: &mut TerminationSignals,
    mut controls: Option<&mut mpsc::Receiver<ControlCommand>>,
    setup: Option<&ControlSetup>,
) -> Result<SupervisionOutcome, ExecutorError> {
    let mut execution = begin_execution(config, loggers, setup);
    let mut runtime = RuntimeWatch::new(setup.map(|setup| &setup.owner));
    start_down_loggers(client, &mut execution).await?;

    loop {
        if execution.shutdown_is_due() {
            execution.shutdown_requested = false;
            execution.shutdown_retry = None;
            begin_requested_shutdown(client, &commands, config, &mut execution).await?;
            continue;
        }
        if execution.machine.state() == SupervisorState::Initializing && execution.loggers_ready() {
            execution.machine.initialized()?;
            continue;
        }
        if fail_childless_start_on_logger_exhaustion(client, &mut execution).await? {
            continue;
        }
        if execution.auxiliary.is_idle()
            && !execution.request_under_way()
            && (execution.loggers_ready()
                || matches!(
                    execution.machine.desired(),
                    DesiredState::Halt | DesiredState::Exit
                ))
            && advance_childless_state(
                &mut execution.machine,
                &mut execution.first_start,
                config.start_delay_seconds,
                &mut execution.deadline,
            )?
        {
            continue;
        }
        let lifecycle_finished = supervision_finished(
            &execution.machine,
            controls.is_some(),
            execution.first_start,
        ) && !execution.request_under_way();
        if let Some(outcome) = finish_supervision(
            client,
            &commands,
            config,
            &mut execution,
            lifecycle_finished,
        )
        .await?
        {
            return Ok(outcome);
        }

        let deadline = execution.next_deadline();
        match next_executor_event(client, signals, &mut controls, &mut runtime, deadline).await? {
            ExecutorEvent::Timer => {
                handle_due_logger_timers(client, &mut execution).await?;
                // A lifecycle hook and the generation keep separate deadlines,
                // and each is handled only when its own has passed.
                if execution.lifecycle_deadline_due() {
                    handle_lifecycle_timer(client, &commands, config, &mut execution).await?;
                }
                if is_due(execution.deadline) {
                    handle_executor_timer(client, &commands, config, &mut execution).await?;
                }
            }
            ExecutorEvent::Shutdown => {
                begin_termination(client, &commands, config, &mut execution).await?;
            }
            ExecutorEvent::RuntimeLost => {
                begin_lost_runtime_shutdown(client, &commands, config, &mut execution).await?;
            }
            ExecutorEvent::Control(command) => {
                let setup = setup.ok_or(ExecutorError::ControlServerStopped)?;
                let name = &setup.service_name;
                apply_control_command(client, name, command, &commands, config, &mut execution)
                    .await?;
            }
            ExecutorEvent::ControlClosed => return Err(ExecutorError::ControlServerStopped),
            ExecutorEvent::Broker(event) => {
                handle_broker_event(client, event, &commands, config, &mut execution).await?;
            }
        }
    }
}
/// Decide whether the supervision loop may return, and with which outcome.
///
/// A finished lifecycle first drains every signal acknowledgement still owed,
/// then advances logger shutdown in the same pass, yielding the outcome once it
/// completes. `None` always means the loop must wait for its next event, so a
/// drain must never end the pass early: with the acknowledgement consumed and
/// logger shutdown never started, no event or deadline would remain to wake it.
/// An unfinished lifecycle keeps its in-flight acknowledgements for the main
/// event loop.
///
/// # Errors
///
/// Returns a drain or logger-shutdown failure, or that the runtime directory
/// was lost when supervision ended for that.
pub(super) async fn finish_supervision(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
    lifecycle_finished: bool,
) -> Result<Option<SupervisionOutcome>, ExecutorError> {
    if lifecycle_finished && !execution.pending_signals.is_empty() {
        drain_signal_acknowledgements(client, commands, config, execution).await?;
    }
    if !advance_logger_shutdown(client, lifecycle_finished, execution).await? {
        return Ok(None);
    }
    let outcome = outcome(
        &execution.machine,
        &execution.tracker,
        &execution.status,
        execution.terminal_failure,
    );
    unless_lost(outcome, execution.lost_directory.take()).map(Some)
}

/// Consume every signal acknowledgement still owed once supervision has finished.
///
/// A group stop sends TERM and CONT as separate requests, so the broker can reap
/// the service between them and acknowledge CONT only after the `Child` event
/// which finished supervision. Left unread, that acknowledgement would reach
/// broker shutdown as an unexpected event. The broker acknowledges every signal
/// request synchronously, so the whole drain shares one [`BROKER_EVENT_TIMEOUT`]
/// deadline which unrelated events cannot extend; only broker events are read,
/// so a repeated termination signal or control request cannot act on the
/// finished lifecycle meanwhile.
///
/// # Errors
///
/// Returns a broker read failure, a broker event the dispatch rejects, or
/// [`ExecutorError::BrokerTimedOut`] when an owed acknowledgement never arrives.
async fn drain_signal_acknowledgements(
    client: &mut ProcessBrokerClient,
    commands: &PreparedExecution,
    config: &ServiceConfig,
    execution: &mut ExecutionContext,
) -> Result<(), ExecutorError> {
    let deadline = TokioInstant::now() + BROKER_EVENT_TIMEOUT;
    while !execution.pending_signals.is_empty() {
        let Ok(event) = timeout_at(deadline, client.next_event()).await else {
            return Err(ExecutorError::BrokerTimedOut("signal acknowledgement"));
        };
        handle_broker_event(client, event?, commands, config, execution).await?;
    }
    Ok(())
}

pub(super) fn supervision_finished(
    machine: &StateMachine,
    controlled: bool,
    first_start: bool,
) -> bool {
    machine.state() == SupervisorState::Exited
        || (!controlled
            && (matches!(machine.state(), SupervisorState::Failed(_))
                || (!first_start
                    && machine.state() == SupervisorState::Down
                    && !matches!(machine.desired(), DesiredState::Up | DesiredState::Once))))
}
