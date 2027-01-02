//! Waiting for jobs that start and finish between two status polls, and
//! discovery for a user without a home.

use std::{io, time::Duration};

use immortal_core::{
    control::{Operation, Response, ResponseCode, TransportError},
    exit::ExitClass,
    runtime::RuntimeService,
    status::{LastResult, ServiceState, StatusSnapshot},
    supervisor::{Generation, StateMachine},
};

use super::super::{
    ActionError, Initial, RuntimeDiscovery, RuntimeOrigin, RuntimeScope, ScopedService,
    WaitOutcome, discovery_roots_with, timed_out,
    waiting::{operation_outcome, supervisor_has_gone},
};

fn down_after(starts: u64, last_result: LastResult) -> StatusSnapshot {
    let mut status = StatusSnapshot::from_machine(&StateMachine::default());
    assert_eq!(status.state, ServiceState::Down);
    status.starts = starts;
    status.last_result = Some(last_result);
    status
}

/// What one poll says when the probe before the mutation counted `before`
/// starts and no poll ever saw the service running.
fn polled(operation: Operation, before: u64, status: &StatusSnapshot) -> WaitOutcome {
    let initial = Initial {
        generation: None,
        starts: before,
        running: false,
        ..Initial::default()
    };
    operation_outcome(operation, initial, None, status)
}

/// Regression: `once` on a job faster than the poll interval waited for the
/// whole timeout and reported a temporary failure, although the job had run.
#[test]
fn a_job_no_poll_saw_running_completes_the_operation() {
    for operation in [Operation::Start, Operation::Restart, Operation::Once] {
        let ran = down_after(3, LastResult::Exited(0));
        assert_eq!(polled(operation, 2, &ran), WaitOutcome::Completed);
        assert_eq!(
            polled(operation, 3, &ran),
            WaitOutcome::Pending,
            "{operation:?} must not take an earlier run for its own"
        );
    }
}

#[test]
fn a_start_that_never_ran_is_not_a_success() {
    for operation in [Operation::Start, Operation::Restart, Operation::Once] {
        let status = down_after(3, LastResult::SpawnFailed);
        assert_eq!(polled(operation, 2, &status), WaitOutcome::Abandoned);
    }
}

/// Regression: `once` sent while the service was stopping was lost, and the
/// client took the end of that stop for the end of the run.
#[test]
fn the_end_of_an_earlier_generation_is_not_the_run_asked_for() {
    let down = down_after(1, LastResult::Signaled(9));
    assert_eq!(polled(Operation::Once, 1, &down), WaitOutcome::Pending);
    let running = Initial {
        generation: Some(Generation::FIRST),
        starts: 1,
        running: true,
        ..Initial::default()
    };
    assert_eq!(
        operation_outcome(Operation::Once, running, None, &down),
        WaitOutcome::Completed,
        "a running service only had to finish"
    );
}

/// Regression: starting a service that a stop signal had paused waited for the
/// whole timeout and did not say why.
#[test]
fn a_paused_service_ends_the_wait_for_its_start() {
    let mut paused = down_after(1, LastResult::Exited(0));
    paused.state = ServiceState::Paused;
    assert_eq!(polled(Operation::Start, 1, &paused), WaitOutcome::Abandoned);
}

/// Regression: a halt reported an I/O failure when the supervisor ended with a
/// status poll still unanswered.
#[test]
fn a_poll_cut_off_by_the_end_is_the_end() {
    for kind in [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::BrokenPipe,
    ] {
        let error = ActionError::Transport(TransportError::Io(kind.into()));
        assert!(supervisor_has_gone(&error), "{kind:?}");
    }
    assert!(!supervisor_has_gone(&ActionError::Transport(
        TransportError::Timeout
    )));
    assert!(!supervisor_has_gone(&ActionError::Connect(
        io::ErrorKind::PermissionDenied.into()
    )));
}

/// Regression: a timeout hid the status it had just read, and blamed the
/// supervisor for rejecting what it had accepted.
#[test]
fn a_timeout_shows_the_last_status() {
    let mut status = down_after(4, LastResult::Exited(7));
    status.state = ServiceState::Backoff;
    let service = ScopedService {
        origin: RuntimeOrigin::User,
        service: RuntimeService {
            name: "api".to_owned(),
            directory: "/tmp/api".into(),
            socket: "/tmp/api/immortal.sock".into(),
            owner_uid: 1,
        },
    };
    let response = Response {
        code: ResponseCode::Ok,
        generation: None,
        message: String::new(),
        status: Some(status),
    };
    let (record, class) = timed_out(&service, response, Duration::from_secs(30));
    assert_eq!(class, Some(ExitClass::TemporaryFailure));
    assert_eq!(record.result, "timeout");
    assert_eq!(record.last_result.as_deref(), Some("exit:7"));
    assert!(record.message.contains("still `backoff` after 30 s"));
}

/// Regression: an account whose home does not exist has no user services, but
/// every command it ran ended with the partial-failure status.
#[test]
fn a_missing_home_is_an_empty_user_root() {
    let discovery = RuntimeDiscovery::Automatic(RuntimeScope::All);
    let (roots, error) = discovery_roots_with(&discovery, || Err(io::ErrorKind::NotFound.into()));
    assert_eq!(roots.len(), 1, "the system root remains");
    assert!(error.is_none());

    let (_, error) =
        discovery_roots_with(&discovery, || Err(io::ErrorKind::PermissionDenied.into()));
    assert!(error.is_some(), "an unsafe home is still reported");
}
