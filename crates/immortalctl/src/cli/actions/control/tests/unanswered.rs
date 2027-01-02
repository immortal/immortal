//! Requests whose reply did not come in time.

use std::{
    error::Error,
    path::Path,
    time::{Duration, Instant},
};

use immortal_core::{
    control::{ControlListener, Operation, Response, read_request, write_response},
    exit::ExitClass,
    runtime::{RuntimeOwner, SUPERVISOR_LOCK_NAME, SupervisorLock},
    status::ServiceState,
    supervisor::Generation,
};
use tokio::time::sleep;

use super::{
    super::{
        OutputRecord, contact, error_result,
        waiting::{Initial, WaitOutcome, unanswered, wait_for_completion},
    },
    TestDirectory, custom_service, respond_once, response_with_state,
};
use crate::cli::actions::{
    ActionError, ColorMode, ControlAction, OutputFormat, RuntimeDiscovery, Target,
};

const WAITED: Duration = Duration::from_secs(5);

/// The lock of a supervisor that has ended.
fn freed_lock(root: &Path) -> Result<SupervisorLock, Box<dyn Error>> {
    let directory = root.join("ended");
    let owner = RuntimeOwner::acquire(&directory)?;
    let lock = SupervisorLock::open(&directory)?.ok_or("the lock was not found")?;
    drop(owner);
    Ok(lock)
}

/// What is reported when the last look shows `response`.
async fn reported(
    operation: Operation,
    response: Response,
) -> Result<(OutputRecord, Option<ExitClass>), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let socket = directory.path().join("immortal.sock");
    let listener = ControlListener::bind(&socket, 2)?;
    let service = custom_service("api", directory.path(), socket, listener.owner_uid());
    let initial = Initial {
        generation: Generation::new(1),
        starts: 1,
        supervisor: Some(1),
        running: true,
    };
    let freed = freed_lock(directory.path())?;
    let (answered, reported) = tokio::join!(
        respond_once(&listener, response),
        unanswered(&service, operation, initial, Some(&freed), WAITED)
    );
    answered?;
    Ok(reported?)
}

/// Regressions: such a request was reported as `transport-error` without a
/// status; then as accepted and going on, also after its stop hook had failed
/// and the supervisor had given it up; and a goal reached by then was ignored.
#[tokio::test(flavor = "current_thread")]
async fn an_unanswered_request_is_judged_by_the_last_look() -> Result<(), Box<dyn Error>> {
    let first = Generation::new(1);
    for (operation, state, result) in [
        (Operation::Stop, ServiceState::Stopping, "timeout"),
        (Operation::Stop, ServiceState::Ready, "timeout"),
        (Operation::Stop, ServiceState::Down, "ok"),
        (Operation::Halt, ServiceState::Down, "timeout"),
        (Operation::Restart, ServiceState::Ready, "timeout"),
        (Operation::Restart, ServiceState::Failed, "unavailable"),
        (Operation::Signal, ServiceState::Ready, "timeout"),
    ] {
        let (record, class) = reported(operation, response_with_state(first, state)).await?;
        assert_eq!(record.result, result, "{operation:?} {state:?}");
        assert_eq!(class.is_none(), result == "ok");
        if result == "timeout" {
            assert_eq!(class, Some(ActionError::LifecycleTimeout.exit_class()));
            assert!(record.message.contains("no answer within 5 s"));
            assert!(record.message.contains(state.name()));
            assert!(!record.message.contains("accepted"));
        }
    }
    assert_eq!(error_result(&ActionError::LifecycleTimeout), "timeout");
    Ok(())
}

/// Regression: `immortaldir` started the next supervisor before the client looked
/// again, and a halt that had been carried out was reported as timed out.
#[tokio::test(flavor = "current_thread")]
async fn another_supervisor_shows_that_the_asked_one_ended() -> Result<(), Box<dyn Error>> {
    let first = Generation::new(1);
    for (supervisor, result) in [(1, "timeout"), (2, "ok")] {
        let mut response = response_with_state(first, ServiceState::Ready);
        response
            .status
            .as_mut()
            .ok_or("missing status")?
            .supervisor_pid = Some(supervisor);
        let (record, _) = reported(Operation::Halt, response.clone()).await?;
        assert_eq!(record.result, result);
        // Its first generation is not the one that was to be replaced.
        let (record, _) = reported(Operation::Restart, response.clone()).await?;
        assert_eq!(record.result, result);

        let directory = TestDirectory::new("control")?;
        let socket = directory.path().join("immortal.sock");
        let listener = ControlListener::bind(&socket, 2)?;
        let service = custom_service("api", directory.path(), socket, listener.owner_uid());
        let initial = Initial {
            supervisor: Some(1),
            ..Initial::default()
        };
        let accepted = response_with_state(None, ServiceState::Down);
        let freed = freed_lock(directory.path())?;
        let mut last = None;
        let (answered, waited) = tokio::join!(
            respond_once(&listener, response),
            tokio::time::timeout(
                Duration::from_millis(500),
                wait_for_completion(
                    &service.service,
                    Operation::Halt,
                    initial,
                    Some(&freed),
                    accepted,
                    &mut last
                )
            )
        );
        answered?;
        assert_eq!(waited.is_ok(), result == "ok");
        if let Ok(waited) = waited {
            assert_eq!(waited?.1, WaitOutcome::Completed);
        }
    }
    Ok(())
}

/// Regression: with its directory moved away, a supervisor that still stopped its
/// service was reported as gone, because another one answered at its path or
/// nobody did.
#[tokio::test(flavor = "current_thread")]
async fn a_moved_supervisor_has_ended_only_with_its_lock() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("control")?;
    let directory = root.path().join("api");
    let owner = RuntimeOwner::acquire(&directory)?;
    let lock = SupervisorLock::open(&directory)?;
    std::fs::rename(&directory, root.path().join("moved"))?;
    let successor = RuntimeOwner::acquire(&directory)?;
    let service = custom_service(
        "api",
        &directory,
        successor.socket().to_owned(),
        std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&directory)?),
    );
    let initial = Initial {
        supervisor: Some(1),
        ..Initial::default()
    };
    let report = || unanswered(&service, Operation::Halt, initial, lock.as_ref(), WAITED);
    let poll = async || {
        let mut last = None;
        let accepted = response_with_state(None, ServiceState::Down);
        let wait = wait_for_completion(
            &service.service,
            Operation::Halt,
            initial,
            lock.as_ref(),
            accepted,
            &mut last,
        );
        tokio::time::timeout(Duration::from_millis(500), wait).await
    };
    let mut response = response_with_state(None, ServiceState::Ready);
    if let Some(status) = &mut response.status {
        status.supervisor_pid = Some(2);
    }

    // Nobody answers, then the successor does.
    assert!(matches!(report().await, Err(ActionError::LifecycleTimeout)));
    assert!(poll().await.is_err());
    let listener = ControlListener::bind(successor.socket(), 2)?;
    let (answered, reported) = tokio::join!(respond_once(&listener, response.clone()), report());
    answered?;
    assert_eq!(reported?.0.result, "timeout");

    drop(owner);
    let (answered, reported) = tokio::join!(respond_once(&listener, response.clone()), report());
    answered?;
    assert_eq!(reported?.0.result, "ok");
    let (answered, polled) = tokio::join!(respond_once(&listener, response), poll());
    answered?;
    assert_eq!(polled??.1, WaitOutcome::Completed);
    Ok(())
}

/// The lock is opened before the halt is sent, so that a directory that goes
/// right after it does not pass for the end of the supervisor.
#[tokio::test(flavor = "current_thread")]
async fn a_halt_follows_a_supervisor_whose_directory_goes() -> Result<(), Box<dyn Error>> {
    follow_a_halt(false).await?;
    // Regression: a lock file put in place of the held one is free, which passed
    // for the end of the supervisor.
    follow_a_halt(true).await
}

async fn follow_a_halt(replaced: bool) -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("control")?;
    let directory = root.path().join("api");
    let owner = RuntimeOwner::acquire(&directory)?;
    if replaced {
        let path = directory.join(SUPERVISOR_LOCK_NAME);
        std::fs::remove_file(&path)?;
        drop(RuntimeOwner::acquire(&directory)?);
    }
    let listener = ControlListener::bind(owner.socket(), 2)?;
    let service = custom_service(
        "api",
        &directory,
        owner.socket().to_owned(),
        listener.owner_uid(),
    );
    let action = halt_within(root.path(), Duration::from_millis(500));
    let answers = async {
        for _request in 0..2 {
            let mut connection = listener.accept().await?;
            read_request(connection.stream_mut()).await?;
            let response = response_with_state(None, ServiceState::Down);
            write_response(connection.stream_mut(), &response).await?;
        }
        std::fs::rename(&directory, root.path().join("moved"))?;
        Ok::<(), Box<dyn Error>>(())
    };
    let (answered, halted) = tokio::join!(answers, contact(&service, &action, Operation::Halt));
    answered?;
    assert!(matches!(halted, Err(ActionError::LifecycleTimeout)));
    drop(owner);
    Ok(())
}

/// The supervisor to compare with is the one that showed its status first.
#[tokio::test(flavor = "current_thread")]
async fn a_halt_remembers_which_supervisor_it_asked() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    // The successor holds the same lock, which the one before must have freed.
    let owner = RuntimeOwner::acquire(&directory.path().join("api"))?;
    let listener = ControlListener::bind(owner.socket(), 4)?;
    let service = custom_service(
        "api",
        owner.directory(),
        owner.socket().to_owned(),
        listener.owner_uid(),
    );
    let action = halt_within(directory.path(), Duration::from_secs(2));
    let answers = async {
        // The probe and the halt itself reach one supervisor, the next poll another.
        for supervisor in [1, 1, 2] {
            let mut response = response_with_state(None, ServiceState::Down);
            if let Some(status) = &mut response.status {
                status.supervisor_pid = Some(supervisor);
            }
            let mut connection = listener.accept().await?;
            read_request(connection.stream_mut()).await?;
            write_response(connection.stream_mut(), &response).await?;
        }
        Ok::<(), Box<dyn Error>>(())
    };
    let (answered, halted) = tokio::join!(answers, contact(&service, &action, Operation::Halt));
    answered?;
    let (record, class) = halted?;
    assert_eq!((record.result.as_str(), class), ("ok", None));
    Ok(())
}

fn halt_within(directory: &Path, wait_timeout: Duration) -> ControlAction {
    ControlAction {
        discovery: RuntimeDiscovery::Custom(directory.to_owned()),
        output: OutputFormat::Table,
        color: ColorMode::Never,
        no_header: false,
        wait_timeout,
        no_wait: false,
        target: Target::Service("api".to_owned()),
        scope: immortal_core::control::SignalScope::Main,
        signal: None,
    }
}

/// A supervisor that is gone has carried out a halt, and nothing else.
#[tokio::test(flavor = "current_thread")]
async fn a_supervisor_gone_without_an_answer_was_halted() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let socket = directory.path().join("immortal.sock");
    let service = custom_service("api", directory.path(), socket, 0);
    let (record, class) = unanswered(
        &service,
        Operation::Halt,
        Initial::default(),
        Some(&freed_lock(directory.path())?),
        WAITED,
    )
    .await?;
    assert_eq!((record.result.as_str(), class), ("ok", None));
    assert!(
        unanswered(&service, Operation::Stop, Initial::default(), None, WAITED)
            .await
            .is_err()
    );
    Ok(())
}

/// Regression: the last look had five seconds of its own, more than the
/// shutdown units count for one service.
#[tokio::test(flavor = "current_thread")]
async fn a_silent_supervisor_costs_the_timeout_and_one_look() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let socket = directory.path().join("immortal.sock");
    let listener = ControlListener::bind(&socket, 4)?;
    let service = custom_service("api", directory.path(), socket, listener.owner_uid());
    let action = halt_within(directory.path(), Duration::from_secs(1));
    let server = async {
        respond_once(&listener, response_with_state(None, ServiceState::Ready)).await?;
        let mut mutation = listener.accept().await?;
        assert_eq!(
            read_request(mutation.stream_mut()).await?.operation,
            Operation::Halt
        );
        // Neither the request nor the look after it is ever answered.
        // An accept gives up after five seconds, just when the look comes.
        let _look = match listener.accept().await {
            Err(_idle) => listener.accept().await?,
            Ok(look) => look,
        };
        sleep(Duration::from_mins(1)).await;
        Ok::<(), Box<dyn Error>>(())
    };
    let started = Instant::now();
    tokio::select! {
        ended = server => ended?,
        result = contact(&service, &action, Operation::Halt) => {
            assert!(matches!(result, Err(ActionError::LifecycleTimeout)));
        }
    }
    let took = started.elapsed();
    assert!(took >= WAITED, "{took:?}");
    assert!(took < WAITED + Duration::from_secs(3), "{took:?}");
    Ok(())
}
