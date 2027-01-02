//! Requests whose reply did not come in time.

use std::{
    error::Error,
    time::{Duration, Instant},
};

use immortal_core::{
    control::{ControlListener, Operation, Response, read_request},
    exit::ExitClass,
    status::ServiceState,
    supervisor::Generation,
};
use tokio::time::sleep;

use super::{
    super::{
        OutputRecord, contact, error_result,
        waiting::{Initial, unanswered},
    },
    TestDirectory, custom_service, respond_once, response_with_state,
};
use crate::cli::actions::{
    ActionError, ColorMode, ControlAction, OutputFormat, RuntimeDiscovery, Target,
};

const WAITED: Duration = Duration::from_secs(5);

/// What is reported when the last look shows `response`.
async fn reported(
    operation: Operation,
    response: Response,
) -> Result<(OutputRecord, Option<ExitClass>), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let socket = directory.path().join("immortal.sock");
    let listener = ControlListener::bind(&socket, 2)?;
    let service = custom_service("api", directory.path(), socket, listener.owner_uid());
    let initial = Initial {
        generation: Generation::new(1),
        starts: 1,
        running: true,
    };
    let (answered, reported) = tokio::join!(
        respond_once(&listener, response),
        unanswered(&service, operation, initial, WAITED)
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

/// A supervisor that is gone has carried out a halt, and nothing else.
#[tokio::test(flavor = "current_thread")]
async fn a_supervisor_gone_without_an_answer_was_halted() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let socket = directory.path().join("immortal.sock");
    let service = custom_service("api", directory.path(), socket, 0);
    let (record, class) = unanswered(&service, Operation::Halt, Initial::default(), WAITED).await?;
    assert_eq!((record.result.as_str(), class), ("ok", None));
    assert!(
        unanswered(&service, Operation::Stop, Initial::default(), WAITED)
            .await
            .is_err()
    );
    Ok(())
}

/// Regression: the last look had five seconds of its own, more than the
/// shutdown units count for one service.
#[tokio::test(flavor = "current_thread")]
async fn a_silent_supervisor_costs_the_timeout_and_one_look() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let socket = directory.path().join("immortal.sock");
    let listener = ControlListener::bind(&socket, 4)?;
    let service = custom_service("api", directory.path(), socket, listener.owner_uid());
    let action = ControlAction {
        discovery: RuntimeDiscovery::Custom(directory.path().to_owned()),
        output: OutputFormat::Table,
        color: ColorMode::Never,
        no_header: false,
        wait_timeout: Duration::from_secs(1),
        no_wait: false,
        target: Target::Service("api".to_owned()),
        scope: immortal_core::control::SignalScope::Main,
        signal: None,
    };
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
