//! Requests that arrive while a generation, or the supervisor, is ending.

use std::error::Error;

use tokio::time::Instant as TokioInstant;

use super::super::{
    AuxiliaryExecution, DesiredState, LoggerExecutionState, RestartDecision, SupervisorState,
    apply_control_command,
    completion::finish_detach,
    prepare::prepare_execution,
    runtime::supervision_finished,
    termination::{
        begin_descriptor_shutdown, begin_lost_runtime_shutdown, begin_requested_shutdown,
        begin_termination,
    },
    test_support::Fixture,
};
use crate::{
    config::parse_str,
    control::{
        ControlCommand, GenerationMatch, Operation, Request, ResponseCode, Signal, SignalScope,
        StopCompletion,
    },
    status::{Ownership, desired_state_name},
    supervisor::Generation,
};

const SIMPLE: &str = "version: 2\ncommand: [/bin/true]\n";
/// No command in these tests reaches a broker that answers, so every reply
/// that is not immediate would hang; those cases do not await one.
async fn request(
    fixture: &mut Fixture,
    operation: Operation,
) -> Result<tokio::sync::oneshot::Receiver<crate::control::Response>, Box<dyn Error>> {
    let prepared = prepare_execution(&fixture.config, true)?;
    let expected_generation = fixture
        .execution
        .machine
        .state()
        .generation()
        .map_or(GenerationMatch::NoChild, GenerationMatch::Exact);
    let (command, response) = ControlCommand::for_test(Request {
        operation,
        service: "api".to_owned(),
        expected_supervisor: Some(std::process::id()),
        expected_generation,
        scope: SignalScope::Main,
        signal: (operation == Operation::Signal).then_some(Signal::Hangup),
    });
    apply_control_command(
        &mut fixture.client,
        "api",
        command,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;
    Ok(response)
}

/// Regression: each supervisor counts generations from one, so a halt meant for
/// one that had just ended was carried out by the one that took its place.
#[tokio::test]
async fn a_request_for_another_supervisor_changes_nothing() -> Result<(), Box<dyn Error>> {
    for operation in [
        Operation::Start,
        Operation::Stop,
        Operation::Restart,
        Operation::Once,
        Operation::Exit,
        Operation::Halt,
        Operation::Signal,
    ] {
        let (mut fixture, generation) = stopping(None)?;
        let prepared = prepare_execution(&fixture.config, true)?;
        let (state, desired) = (
            fixture.execution.machine.state(),
            fixture.execution.machine.desired(),
        );
        let (command, response) = ControlCommand::for_test(Request {
            operation,
            service: "api".to_owned(),
            expected_supervisor: std::process::id().checked_add(1),
            expected_generation: GenerationMatch::Exact(generation),
            scope: SignalScope::Main,
            signal: (operation == Operation::Signal).then_some(Signal::Hangup),
        });
        apply_control_command(
            &mut fixture.client,
            "api",
            command,
            &prepared.execution,
            &fixture.config,
            &mut fixture.execution,
        )
        .await?;
        let response = response.await?;
        assert_eq!(response.code, ResponseCode::Conflict, "{operation:?}");
        assert!(response.message.starts_with("another supervisor"));
        assert_eq!(fixture.execution.machine.state(), state);
        assert_eq!(fixture.execution.machine.desired(), desired);
        assert_eq!(fixture.execution.pending_stop, None);
    }
    Ok(())
}

async fn answer(
    fixture: &mut Fixture,
    operation: Operation,
) -> Result<ResponseCode, Box<dyn Error>> {
    Ok(request(fixture, operation).await?.await?.code)
}

/// A plain service whose generation is being stopped for `after`.
fn stopping(after: Option<StopCompletion>) -> Result<(Fixture, Generation), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    fixture.config = parse_str(SIMPLE)?;
    fixture.execution.machine.set_desired(DesiredState::Up);
    fixture.execution.machine.begin_start()?;
    let generation = fixture.execution.machine.preconditions_ready()?;
    fixture.execution.machine.child_started(generation)?;
    fixture.execution.machine.begin_stop(generation)?;
    fixture.execution.pending_stop = after;
    Ok((fixture, generation))
}

/// Regression: a descriptor-tracked generation whose lifetime had closed was
/// already stopping without a hook. A stop, restart, halt, or TERM then ended
/// the supervisor with an invalid transition.
#[tokio::test]
async fn a_tracked_service_already_stopping_accepts_what_follows() -> Result<(), Box<dyn Error>> {
    for (operation, after) in [
        (Operation::Stop, StopCompletion::Down),
        (Operation::Restart, StopCompletion::Restart),
        (Operation::Halt, StopCompletion::Halt),
    ] {
        let mut fixture = Fixture::new()?;
        let generation = fixture.descriptor_generation()?;
        fixture.execution.machine.begin_stop(generation)?;
        fixture.execution.loggers.clear();
        assert_eq!(answer(&mut fixture, operation).await?, ResponseCode::Ok);
        assert_eq!(fixture.execution.pending_stop, Some(after), "{operation:?}");
        assert!(fixture.execution.lifecycle.is_none());
    }

    let mut fixture = Fixture::new()?;
    let generation = fixture.descriptor_generation()?;
    fixture.execution.machine.begin_stop(generation)?;
    let prepared = prepare_execution(&fixture.config, true)?;
    begin_descriptor_shutdown(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;
    assert_eq!(fixture.execution.pending_stop, Some(StopCompletion::Halt));
    assert_eq!(fixture.execution.machine.desired(), DesiredState::Halt);
    Ok(())
}

/// Regression: `exit` during a stop ended the supervisor with an error and left
/// the service running, its stop forgotten.
#[tokio::test]
async fn a_stopping_service_cannot_be_detached() -> Result<(), Box<dyn Error>> {
    let (mut fixture, _) = stopping(Some(StopCompletion::Down))?;
    fixture.execution.loggers.clear();
    assert_eq!(
        answer(&mut fixture, Operation::Exit).await?,
        ResponseCode::Conflict
    );
    assert!(fixture.execution.pending_detach.is_none());
    assert_eq!(fixture.execution.pending_stop, Some(StopCompletion::Down));
    Ok(())
}

/// Regression: `exit` left a service of `immortaldir` running without a
/// supervisor, and the next scan started it a second time.
#[tokio::test]
async fn a_managed_service_cannot_be_detached() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("immortal-managed-{}", std::process::id()));
    let records = root.join(".definitions");
    std::fs::create_dir_all(&records)?;
    let mut codes = Vec::new();
    for record in [None, Some("other.applied.yml"), Some("api.applied.yml")] {
        if let Some(record) = record {
            std::fs::write(records.join(record), "")?;
        }
        let mut fixture = Fixture::new()?;
        fixture.notify_generation()?;
        fixture.execution.loggers.clear();
        fixture.execution.service_directory = Some(root.join("api"));
        let refused = request(&mut fixture, Operation::Exit).await?.try_recv();
        assert_eq!(fixture.execution.pending_detach.is_some(), refused.is_err());
        codes.push(refused.ok().map(|response| response.code));
    }
    std::fs::remove_dir_all(&root)?;
    assert_eq!(codes, [None, None, Some(ResponseCode::Invalid)]);

    // One whose launch could not be recorded still knows who launched it.
    let mut fixture = Fixture::new()?;
    fixture.notify_generation()?;
    fixture.execution.loggers.clear();
    fixture.execution.status.ownership = Ownership::Manager;
    let refused = request(&mut fixture, Operation::Exit).await?.try_recv();
    assert!(fixture.execution.pending_detach.is_none());
    assert_eq!(refused?.code, ResponseCode::Invalid);
    Ok(())
}

/// Regression: a retried disable, decided before an operator started the service
/// again, stopped that run: a tracked service keeps its generation.
#[tokio::test]
async fn a_disable_that_comes_too_late_changes_nothing() -> Result<(), Box<dyn Error>> {
    for (ownership, expected) in [
        (Ownership::Operator, ResponseCode::Conflict),
        (Ownership::Released, ResponseCode::Conflict),
        (Ownership::Manager, ResponseCode::Ok),
        (Ownership::Disabled, ResponseCode::Ok),
    ] {
        let mut fixture = Fixture::new()?;
        fixture.config = parse_str(SIMPLE)?;
        fixture.notify_generation()?;
        fixture.execution.machine.set_desired(DesiredState::Up);
        fixture.execution.status.ownership = ownership;
        assert_eq!(answer(&mut fixture, Operation::Disable).await?, expected);
        let (desired, after) = if expected == ResponseCode::Ok {
            (DesiredState::Down, Ownership::Disabled)
        } else {
            (DesiredState::Up, ownership)
        };
        assert_eq!(fixture.execution.machine.desired(), desired);
        assert_eq!(fixture.execution.status.ownership, after);
    }
    Ok(())
}

/// Regression: a stop or restart sent after a halt or TERM cancelled it, so a
/// supervisor told to end by its init system stayed.
#[tokio::test]
async fn a_shutdown_under_way_is_not_taken_back() -> Result<(), Box<dyn Error>> {
    for operation in [
        Operation::Start,
        Operation::Once,
        Operation::Restart,
        Operation::Stop,
    ] {
        let (mut fixture, _) = stopping(Some(StopCompletion::Halt))?;
        fixture.execution.machine.set_desired(DesiredState::Halt);
        assert_eq!(
            answer(&mut fixture, operation).await?,
            ResponseCode::Conflict,
            "{operation:?}"
        );
        assert_eq!(fixture.execution.pending_stop, Some(StopCompletion::Halt));
        assert_eq!(fixture.execution.machine.desired(), DesiredState::Halt);
        assert_eq!(
            answer(&mut fixture, Operation::Halt).await?,
            ResponseCode::Ok
        );
    }
    Ok(())
}

/// A start asked for while the supervisor itself stops a failed generation is
/// newer than that failure, and has its own restart budget.
#[tokio::test]
async fn a_start_during_a_stop_means_the_next_generation() -> Result<(), Box<dyn Error>> {
    for (operation, wanted) in [
        (Operation::Start, DesiredState::Up),
        (Operation::Once, DesiredState::Once),
    ] {
        let (mut fixture, _) = stopping(None)?;
        assert_eq!(answer(&mut fixture, operation).await?, ResponseCode::Ok);
        assert_eq!(
            fixture.execution.pending_stop,
            Some(StopCompletion::Restart)
        );
        assert_eq!(fixture.execution.machine.desired(), wanted);
    }
    Ok(())
}

/// Regression: a stop just after the condition passed left the pass behind,
/// and the next start used it instead of checking again.
#[tokio::test]
async fn a_cancelled_start_does_not_leave_its_passed_condition() -> Result<(), Box<dyn Error>> {
    for operation in [Operation::Stop, Operation::Halt] {
        let mut fixture = Fixture::new()?;
        fixture.config = parse_str(SIMPLE)?;
        fixture.execution.machine.set_desired(DesiredState::Up);
        fixture.execution.machine.begin_start()?;
        fixture.execution.auxiliary = AuxiliaryExecution::Passed;
        assert_eq!(answer(&mut fixture, operation).await?, ResponseCode::Ok);
        assert_eq!(fixture.execution.auxiliary, AuxiliaryExecution::Idle);
    }
    Ok(())
}

/// Regression: a detach that failed because the service had just ended put back
/// the goal from before, and a finished job ran a second time.
#[tokio::test]
async fn a_failed_detach_keeps_the_newer_goal() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let generation = fixture.notify_generation()?;
    fixture.execution.loggers.clear();
    let _response = request(&mut fixture, Operation::Exit).await?;
    assert!(fixture.execution.pending_detach.is_some());
    assert_eq!(fixture.execution.machine.desired(), DesiredState::Up);
    // Losing the runtime directory does not take back what was asked for.
    fixture.execution.service_directory = Some("/run/immortal/api".into());
    let prepared = prepare_execution(&fixture.config, true)?;
    begin_lost_runtime_shutdown(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;
    assert!(fixture.execution.lost_directory.is_none() && !fixture.execution.shutdown_requested);
    fixture.execution.machine.set_desired(DesiredState::Down);

    finish_detach(
        &mut fixture.client,
        generation,
        false,
        &mut fixture.execution,
    )
    .await?;
    assert_eq!(fixture.execution.machine.desired(), DesiredState::Down);
    Ok(())
}

/// Regression: a TERM during a detach that then failed took the stop of a
/// descriptor-tracked service, which an ordinary one does not have, and ended
/// supervision with an error.
#[tokio::test]
async fn a_termination_after_a_failed_detach_stops_an_ordinary_service()
-> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let generation = fixture.notify_generation()?;
    fixture.execution.loggers.clear();
    fixture.execution.stop_kill_sent = true;
    let _response = request(&mut fixture, Operation::Exit).await?;
    let prepared = prepare_execution(&fixture.config, true)?;
    begin_termination(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;
    finish_detach(
        &mut fixture.client,
        generation,
        false,
        &mut fixture.execution,
    )
    .await?;
    assert!(fixture.execution.shutdown_is_due());

    begin_requested_shutdown(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;
    assert_eq!(
        fixture.execution.machine.state(),
        SupervisorState::Stopping(generation)
    );
    assert_eq!(fixture.execution.machine.desired(), DesiredState::Halt);
    assert_eq!(fixture.execution.pending_stop, Some(StopCompletion::Halt));
    assert!(
        !fixture.execution.stop_kill_sent,
        "each stop may kill the group once its own grace has passed"
    );
    Ok(())
}

/// Regression: while a TERM waited behind an exit, one status named two goals,
/// and neither was the exit that was being carried out.
#[tokio::test]
async fn a_status_names_the_goal_being_carried_out() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    fixture.notify_generation()?;
    fixture.execution.loggers.clear();
    let _response = request(&mut fixture, Operation::Exit).await?;
    fixture.execution.shutdown_requested = true;
    for goal in [DesiredState::Exit, DesiredState::Halt] {
        let status = request(&mut fixture, Operation::Status).await?.await?;
        assert_eq!(status.status.map(|status| status.desired), Some(goal));
        let named = format!("desired={} ", desired_state_name(goal));
        assert!(status.message.starts_with(&named), "{}", status.message);
        fixture.execution.pending_detach = None;
    }
    Ok(())
}

/// Regression: an exit that met the end of its service was answered with an
/// internal error, and the supervisor stayed.
#[tokio::test]
async fn an_exit_whose_service_just_ended_ends_the_supervisor() -> Result<(), Box<dyn Error>> {
    for decision in [
        RestartDecision::StayDown,
        RestartDecision::ExitSupervisor,
        RestartDecision::Restart {
            base_delay_seconds: 60,
            jitter_percent: 0,
        },
    ] {
        let mut fixture = Fixture::new()?;
        let generation = fixture.notify_generation()?;
        fixture.execution.loggers.clear();
        let response = request(&mut fixture, Operation::Exit).await?;
        fixture
            .execution
            .machine
            .child_reaped(generation, decision)?;

        finish_detach(
            &mut fixture.client,
            generation,
            false,
            &mut fixture.execution,
        )
        .await?;
        assert_eq!(response.await?.code, ResponseCode::Ok);
        assert_eq!(fixture.execution.machine.desired(), DesiredState::Exit);
        assert!(!fixture.execution.request_under_way());
        assert!(!fixture.execution.machine.state().awaits_start());
    }
    Ok(())
}

/// Regression: a start did not retry a logger that waited out a long backoff,
/// so the service waited with it although the cause had been repaired.
#[tokio::test]
async fn a_start_retries_a_waiting_logger_at_once() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    fixture.config = parse_str(SIMPLE)?;
    for logger in &mut fixture.execution.loggers {
        logger.state = LoggerExecutionState::Backoff {
            deadline: TokioInstant::now() + std::time::Duration::from_mins(10),
        };
    }
    assert_eq!(
        answer(&mut fixture, Operation::Start).await?,
        ResponseCode::Ok
    );
    assert!(
        fixture
            .execution
            .loggers
            .iter()
            .all(|logger| matches!(logger.state, LoggerExecutionState::Starting { .. }))
    );
    Ok(())
}

/// Regression: without a control socket, a restart whose backoff ended while
/// its logger was down was taken for the end of supervision.
#[test]
fn an_uncontrolled_service_that_is_still_wanted_is_not_finished() {
    let mut machine = crate::supervisor::StateMachine::default();
    assert_eq!(machine.state(), SupervisorState::Down);
    assert!(!supervision_finished(&machine, false, false));
    machine.set_desired(DesiredState::Down);
    assert!(supervision_finished(&machine, false, false));
}

/// Regression: after a failed stop hook the shutdown waited for its next
/// attempt, and meanwhile `once` was accepted and the status said `up`.
#[tokio::test]
async fn a_shutdown_waiting_for_its_next_attempt_is_still_one() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let generation = fixture.descriptor_generation()?;
    fixture.execution.machine.child_ready(generation)?;
    fixture.execution.loggers.clear();
    fixture.execution.shutdown_requested = true;
    for operation in [
        Operation::Once,
        Operation::Stop,
        Operation::Restart,
        Operation::Signal,
    ] {
        assert_eq!(
            answer(&mut fixture, operation).await?,
            ResponseCode::Conflict
        );
    }
    let status = request(&mut fixture, Operation::Status)
        .await?
        .await?
        .status;
    assert_eq!(
        status.map(|status| status.desired),
        Some(DesiredState::Halt)
    );
    Ok(())
}
