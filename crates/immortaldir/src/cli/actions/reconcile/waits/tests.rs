//! Deciding a start and a requirement from one published status.

use std::{
    error::Error, fs, os::unix::fs::PermissionsExt, path::PathBuf, sync::atomic::AtomicBool,
};

use immortal_core::{
    runtime::RuntimeOwner,
    status::{LastResult, ServiceState, StatusSnapshot},
    supervisor::{DesiredState, StateMachine},
};
use tokio::time::{Duration, Instant, timeout};

use super::{
    super::errors::{MutationError, ServiceFailureKind},
    confirm_started, is_stopped, requirement_met, start_outcome, wait_for_down,
};
use crate::test_directory::TestDirectory;

fn status(state: ServiceState, starts: u64, last_result: Option<LastResult>) -> StatusSnapshot {
    let mut status = StatusSnapshot::from_machine(&StateMachine::default());
    status.state = state;
    status.starts = starts;
    status.last_result = last_result;
    status
}

/// Regression: a job that finished before the first poll was reported as
/// `lifecycle deadline exceeded` although it had run.
#[test]
fn a_finished_job_is_a_successful_start() {
    let finished = status(ServiceState::Down, 1, Some(LastResult::Exited(0)));
    assert!(matches!(start_outcome(&finished, None), Some(Ok(()))));
    let not_started = status(ServiceState::Down, 0, None);
    assert!(start_outcome(&not_started, None).is_none());
    let restarting = status(ServiceState::Backoff, 1, Some(LastResult::Exited(1)));
    assert!(start_outcome(&restarting, None).is_none());
}

/// Regression: a service that was stopped before it was ready was waited for
/// until the deadline, and every other change with it.
#[test]
fn a_start_that_was_stopped_is_reported_without_waiting() {
    let mut stopped = status(ServiceState::Down, 0, None);
    stopped.desired = DesiredState::Down;
    assert!(matches!(
        start_outcome(&stopped, None),
        Some(Err(ServiceFailureKind::StartAbandoned { .. }))
    ));
    stopped.state = ServiceState::Stopping;
    assert!(start_outcome(&stopped, None).is_none());
}

#[test]
fn a_start_that_was_given_up_is_reported_without_waiting() {
    for (given_up, expected) in [
        (
            status(ServiceState::Failed, 3, Some(LastResult::Exited(1))),
            "service settled in `failed` after exit:1",
        ),
        (
            status(ServiceState::Down, 1, Some(LastResult::ReadinessTimeout)),
            "service settled in `down` after readiness-timeout",
        ),
    ] {
        let message = match start_outcome(&given_up, None) {
            Some(Err(error)) => error.to_string(),
            outcome => format!("{outcome:?}"),
        };
        assert_eq!(message, expected);
    }
}

#[test]
fn a_requirement_is_met_by_ready_or_a_completed_job() {
    assert!(requirement_met(&status(ServiceState::Ready, 1, None)));
    let mut job = status(ServiceState::Down, 1, Some(LastResult::Exited(0)));
    assert!(!requirement_met(&job), "stopped by an operator");
    job.completed = true;
    assert!(requirement_met(&job));
    assert!(!requirement_met(&status(ServiceState::Running, 1, None)));
    assert!(!requirement_met(&status(ServiceState::Failed, 1, None)));
}

/// Regression: disabling a service that had given up waited out the whole
/// lifecycle deadline at every scan, because it never reports `down`.
#[test]
fn a_service_that_gave_up_counts_as_stopped() {
    for stopped in [
        ServiceState::Down,
        ServiceState::Failed,
        ServiceState::Exited,
    ] {
        assert!(is_stopped(stopped));
    }
    for running in [
        ServiceState::Stopping,
        ServiceState::Ready,
        ServiceState::Backoff,
    ] {
        assert!(!is_stopped(running));
    }
}

/// Regression: each service of a batch got a deadline of its own, one after the
/// other, and a manager told to end waited for all of them.
#[tokio::test]
async fn a_start_wait_ends_at_the_shared_deadline_or_when_the_manager_ends()
-> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(format!(
        "/var/tmp/immortaldir-start-wait-{}",
        std::process::id()
    ));
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let canonical = fs::canonicalize(&root)?;
    let ending = AtomicBool::new(true);
    let running = AtomicBool::new(false);
    let later = Instant::now() + Duration::from_hours(1);
    let bound = Duration::from_secs(10);
    let supervisor = RuntimeOwner::acquire(&canonical.join("api"))?;

    let past = timeout(
        bound,
        confirm_started(&canonical, "api", Instant::now(), &running),
    )
    .await;
    let ended = timeout(bound, confirm_started(&canonical, "api", later, &ending)).await;
    // Regression: a supervisor that had ended was waited for until the deadline.
    drop(supervisor);
    let gone = timeout(bound, confirm_started(&canonical, "api", later, &running)).await;
    fs::remove_dir_all(&root)?;

    assert!(matches!(
        past?,
        Err(MutationError::Isolated(
            ServiceFailureKind::LifecycleTimeout(None)
        ))
    ));
    assert!(matches!(ended?, Ok(())));
    assert!(matches!(
        gone?,
        Err(MutationError::Isolated(ServiceFailureKind::SupervisorEnded))
    ));
    Ok(())
}

/// Regression: a supervisor whose socket disappeared while it was stopping its
/// service counted as gone, and the stop as done.
#[tokio::test]
async fn a_stop_wait_outlasts_a_lost_socket() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("reconcile")?;
    let supervisor = RuntimeOwner::acquire(&root.path().join("api"))?;
    let held = timeout(
        Duration::from_millis(300),
        wait_for_down(root.path(), "api"),
    )
    .await;
    assert!(held.is_err(), "its supervisor still holds the lock");
    drop(supervisor);
    let ended = timeout(Duration::from_secs(10), wait_for_down(root.path(), "api")).await?;
    assert!(matches!(ended, Ok(())));
    Ok(())
}
