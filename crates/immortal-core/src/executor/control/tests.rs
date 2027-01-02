//! Tests for the executor's control and shutdown helpers.

mod while_ending;

use std::{error::Error, future::pending};

use super::super::{
    DesiredState, ExecutorEvent, SupervisorState, prepare::prepare_execution, test_support::Fixture,
};
use super::{begin_lost_runtime_shutdown, begin_requested_shutdown, select_executor_event};
use crate::{process::ProcessBrokerEvent, supervisor::StateMachine};

/// Regression: a shutdown requested while a stop hook ran was carried out
/// as a descriptor shutdown even when that hook had ended the generation, and
/// failed because there was no generation left to stop. It ended supervision
/// with an error where a plain, clean shutdown was due.
#[tokio::test]
async fn a_shutdown_requested_during_a_hook_that_ended_the_generation_is_the_plain_one()
-> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let prepared = prepare_execution(&fixture.config, false)?;
    assert_eq!(fixture.execution.machine.state(), SupervisorState::Down);
    assert_eq!(fixture.execution.machine.desired(), DesiredState::Up);

    begin_requested_shutdown(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;

    assert_eq!(fixture.execution.machine.desired(), DesiredState::Halt);
    Ok(())
}

/// Regression: with a broker answer already queued and the deadline passed,
/// an unbiased choice let the deadline win about three times in four, so the
/// timer acted on a wait the answer had already ended.
#[tokio::test]
async fn a_queued_broker_event_is_handled_before_an_expired_deadline() -> Result<(), Box<dyn Error>>
{
    for _ in 0..64 {
        let event = select_executor_event(
            async { Ok(ProcessBrokerEvent::Ready) },
            pending(),
            pending(),
            async {},
            async {},
        )
        .await?;
        assert!(matches!(
            event,
            ExecutorEvent::Broker(ProcessBrokerEvent::Ready)
        ));
    }
    Ok(())
}

/// The loss is seen every second, so acting on it must happen once, and not at
/// all when the supervisor was ending for another reason.
#[tokio::test]
async fn a_lost_runtime_directory_ends_supervision_once() -> Result<(), Box<dyn Error>> {
    for (desired, lost) in [(DesiredState::Up, true), (DesiredState::Halt, false)] {
        let mut fixture = Fixture::new()?;
        let prepared = prepare_execution(&fixture.config, false)?;
        fixture.execution.machine.set_desired(desired);
        fixture.execution.service_directory = Some("/run/immortal/api".into());
        for _ in 0..2 {
            begin_lost_runtime_shutdown(
                &mut fixture.client,
                &prepared.execution,
                &fixture.config,
                &mut fixture.execution,
            )
            .await?;
            assert_eq!(fixture.execution.machine.desired(), DesiredState::Halt);
            assert_eq!(fixture.execution.lost_directory.is_some(), lost);
        }
    }
    Ok(())
}

/// Regression: TERM while loggers were still starting ended supervision with
/// an invalid-transition error instead of a clean shutdown.
#[tokio::test]
async fn a_shutdown_while_initializing_is_clean() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    let prepared = prepare_execution(&fixture.config, false)?;
    fixture.execution.machine = StateMachine::initializing(DesiredState::Up);

    begin_requested_shutdown(
        &mut fixture.client,
        &prepared.execution,
        &fixture.config,
        &mut fixture.execution,
    )
    .await?;

    assert_eq!(fixture.execution.machine.state(), SupervisorState::Exited);
    Ok(())
}
