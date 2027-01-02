//! A stop hook that was launched for a service which then failed to start.

use std::error::Error;

use super::{
    BrokerTaskId, ChildEvent, DesiredState, Fixture, LifecycleHookState, ProcessBrokerEvent,
    SpawnFailure, SpawnStage, SupervisorState, parse_str, process,
};
use crate::config::RestartPolicy;
use crate::executor::{
    DescriptorExecution, StopCompletion,
    test_support::{DESCRIPTOR, stop_hook},
};

/// Regression: the failed start ended the generation while the stop hook ran.
/// The hook's end then acted on a generation that was gone, which ended the
/// supervisor, or waited for a lifetime that could never close.
#[tokio::test]
async fn a_stop_hook_outlives_a_service_that_never_started() -> Result<(), Box<dyn Error>> {
    for (after, desired) in [
        (StopCompletion::Down, DesiredState::Down),
        (StopCompletion::Restart, DesiredState::Up),
    ] {
        for code in [0, 1] {
            let mut fixture = Fixture::new()?;
            fixture.config = parse_str(DESCRIPTOR)?;
            let machine = &mut fixture.execution.machine;
            machine.set_desired(DesiredState::Up);
            machine.begin_start()?;
            let generation = machine.preconditions_ready()?;
            machine.set_desired(desired);
            machine.begin_stop(generation)?;
            fixture.execution.descriptor = Some(DescriptorExecution::new(generation));
            let task = BrokerTaskId::new(80).ok_or("invalid test task")?;
            let mut hook = stop_hook(task, LifecycleHookState::Running);
            hook.after = Some(after);
            fixture.execution.lifecycle = Some(hook);

            fixture
                .dispatch(ProcessBrokerEvent::SpawnFailed {
                    generation,
                    stage: SpawnStage::Execute,
                    failure: SpawnFailure::OperatingSystem,
                    os_error: Some(2),
                    cleanup_pending: None,
                })
                .await?;
            assert_eq!(fixture.execution.machine.state(), SupervisorState::Down);
            assert!(
                fixture.execution.lifecycle.is_some(),
                "the hook is kept until its reap"
            );

            fixture
                .dispatch(ProcessBrokerEvent::TaskChild {
                    task,
                    event: ChildEvent::Exited {
                        pid: process()?,
                        code,
                    },
                })
                .await?;
            assert!(fixture.execution.lifecycle.is_none());
            assert_eq!(fixture.execution.machine.state(), SupervisorState::Down);
            assert_eq!(fixture.execution.machine.desired(), desired);
            assert!(fixture.execution.pending_stop.is_none());
        }
    }
    Ok(())
}

/// The hook may also have ended before the failed start is reported.
#[tokio::test]
async fn a_failed_start_ends_the_wait_for_its_lifetime() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    fixture.config = parse_str(DESCRIPTOR)?;
    let machine = &mut fixture.execution.machine;
    machine.set_desired(DesiredState::Up);
    machine.begin_start()?;
    let generation = machine.preconditions_ready()?;
    machine.set_desired(DesiredState::Down);
    machine.begin_stop(generation)?;
    fixture.execution.pending_stop = Some(StopCompletion::Down);
    let task = BrokerTaskId::new(81).ok_or("invalid test task")?;
    let mut hook = stop_hook(task, LifecycleHookState::WaitingLifetime);
    hook.after = Some(StopCompletion::Down);
    fixture.execution.lifecycle = Some(hook);

    fixture
        .dispatch(ProcessBrokerEvent::SpawnFailed {
            generation,
            stage: SpawnStage::Execute,
            failure: SpawnFailure::OperatingSystem,
            os_error: Some(2),
            cleanup_pending: None,
        })
        .await?;
    assert!(fixture.execution.lifecycle.is_none());
    assert_eq!(fixture.execution.machine.state(), SupervisorState::Down);
    Ok(())
}

/// Regression: a service whose program could not be run counted as finished
/// when 127, the status a shell would give it, was a success exit code.
#[tokio::test]
async fn a_failed_start_matches_no_success_exit_code() -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new()?;
    fixture.config.restart.policy = RestartPolicy::OnFailure;
    fixture.config.restart.success_exit_codes.insert(127);
    fixture.config.restart.exit_when_done = true;
    let machine = &mut fixture.execution.machine;
    machine.set_desired(DesiredState::Up);
    machine.begin_start()?;
    let generation = machine.preconditions_ready()?;

    fixture
        .dispatch(ProcessBrokerEvent::SpawnFailed {
            generation,
            stage: SpawnStage::Execute,
            failure: SpawnFailure::OperatingSystem,
            os_error: Some(2),
            cleanup_pending: None,
        })
        .await?;

    assert!(matches!(
        fixture.execution.machine.state(),
        SupervisorState::Backoff { .. }
    ));
    Ok(())
}

/// Regression: a failed stop of a service held by job control reported it as
/// running, although it was still stopped.
#[tokio::test]
async fn a_failed_stop_restores_the_pause() -> Result<(), Box<dyn Error>> {
    for (events, paused) in [(&["stopped"][..], true), (&["stopped", "continued"], false)] {
        for paused_before in [false, true] {
            let mut fixture = Fixture::new()?;
            let generation = fixture.descriptor_generation()?;
            fixture.execution.machine.begin_stop(generation)?;
            let task = BrokerTaskId::new(82).ok_or("invalid test task")?;
            let mut hook = stop_hook(task, LifecycleHookState::Running);
            hook.after = Some(StopCompletion::Down);
            hook.resume_paused = paused_before;
            fixture.execution.lifecycle = Some(hook);
            for event in events {
                let pid = process()?;
                let event = if *event == "stopped" {
                    ChildEvent::Stopped { pid, signal: 19 }
                } else {
                    ChildEvent::Continued { pid }
                };
                fixture
                    .dispatch(ProcessBrokerEvent::Child { generation, event })
                    .await?;
            }
            fixture
                .dispatch(ProcessBrokerEvent::TaskChild {
                    task,
                    event: ChildEvent::Exited {
                        pid: process()?,
                        code: 1,
                    },
                })
                .await?;
            assert_eq!(
                matches!(
                    fixture.execution.machine.state(),
                    SupervisorState::Paused { .. }
                ),
                paused
            );
        }
    }
    Ok(())
}
