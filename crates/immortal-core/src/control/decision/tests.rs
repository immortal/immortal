//! Every lifecycle state against every operation that asks it to end.

use std::error::Error;

use super::{ControlEffect, StopCompletion, decide_request};
use crate::{
    control::{GenerationMatch, Operation, Request, ResponseCode, SignalScope},
    supervisor::{DesiredState, FailureReason, RestartDecision, StateMachine, SupervisorState},
};

/// One machine in each state a supervisor can be asked to end from.
fn every_state() -> Result<Vec<StateMachine>, Box<dyn Error>> {
    let initializing = StateMachine::initializing(DesiredState::Up);
    let down = StateMachine::default();
    let mut waiting = down.clone();
    waiting.begin_start()?;
    let mut starting = waiting.clone();
    let generation = starting.preconditions_ready()?;
    let mut running = starting.clone();
    running.child_started(generation)?;
    let mut ready = running.clone();
    ready.child_ready(generation)?;
    let mut paused = ready.clone();
    paused.child_paused(generation)?;
    let mut backoff = ready.clone();
    backoff.child_reaped(
        generation,
        RestartDecision::Restart {
            base_delay_seconds: 1,
            jitter_percent: 0,
        },
    )?;
    let mut failed = ready.clone();
    failed.child_reaped(generation, RestartDecision::Fail(FailureReason::RetryLimit))?;
    Ok(vec![
        initializing,
        down,
        waiting,
        starting,
        running,
        ready,
        paused,
        backoff,
        failed,
    ])
}

fn decide(machine: &mut StateMachine, operation: Operation) -> ControlEffect {
    let request = Request {
        operation,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let request = Request {
        expected_supervisor: None,
        expected_generation: machine
            .state()
            .generation()
            .map_or(GenerationMatch::NoChild, GenerationMatch::Exact),
        ..request
    };
    let decision = decide_request("api", machine, &request);
    assert_eq!(decision.response.code, ResponseCode::Ok);
    decision.effect
}

/// Regression: stop in `Initializing` selected no work at all, so the
/// supervisor answered "accepted" and then never acted on it.
#[test]
fn stop_selects_work_in_every_state_that_still_has_some() -> Result<(), Box<dyn Error>> {
    for mut machine in every_state()? {
        let state = machine.state();
        let expected = match (state.live_generation(), state) {
            (Some(generation), _) => ControlEffect::StopGroup {
                generation,
                after: StopCompletion::Down,
            },
            (None, SupervisorState::Down | SupervisorState::Failed(_)) => ControlEffect::None,
            (None, _) => ControlEffect::CancelPending { start: false },
        };
        assert_eq!(decide(&mut machine, Operation::Stop), expected, "{state:?}");
        assert_eq!(machine.desired(), DesiredState::Down);
    }
    Ok(())
}

/// A childless supervisor told to halt or exit must be able to reach `Exited`
/// with the transitions its executor has, whatever it was waiting for.
#[test]
fn a_childless_supervisor_can_end_from_every_state() -> Result<(), Box<dyn Error>> {
    for operation in [Operation::Halt, Operation::Exit] {
        for mut machine in every_state()? {
            let state = machine.state();
            if state.live_generation().is_some() {
                continue;
            }
            assert_eq!(
                decide(&mut machine, operation),
                ControlEffect::ExitSupervisor { leave_child: false },
                "{state:?}"
            );
            if state.awaits_start() {
                machine.cancel_pending()?;
            } else {
                machine.exit_without_child()?;
            }
            assert_eq!(machine.state(), SupervisorState::Exited, "{state:?}");
        }
    }
    Ok(())
}
