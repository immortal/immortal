//! Requests to the supervisors under test, and bounded waits for what they
//! report.

use std::{error::Error, path::Path, time::Duration};

use immortal_core::{
    control::{GenerationMatch, Operation, Request, SignalScope, exchange},
    runtime::discover,
};
use tokio::time::sleep;

use super::DEADLINE;

pub(super) async fn wait_for_ready_command(
    runtime: &Path,
    name: &str,
    argument: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if let Ok((_service, response)) = service_status(runtime, name).await
            && response.status.as_ref().is_some_and(|status| {
                status.state == immortal_core::status::ServiceState::Ready
                    && status.command.get(1).map(String::as_str) == Some(argument)
            })
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("service `{name}` did not become Ready with `{argument}`").into());
        }
        sleep(Duration::from_millis(20)).await;
    }
}

pub(super) async fn service_status(
    runtime: &Path,
    name: &str,
) -> Result<
    (
        immortal_core::runtime::RuntimeService,
        immortal_core::control::Response,
    ),
    Box<dyn Error>,
> {
    let service = discover(runtime)?
        .services
        .get(name)
        .cloned()
        .ok_or("requested supervisor is absent")?;
    let status = exchange(
        &service.socket,
        &Request {
            operation: Operation::Status,
            service: service.name.clone(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Any,
            scope: SignalScope::Main,
            signal: None,
        },
    )
    .await?;
    Ok((service, status))
}

pub(super) async fn set_desired_state(
    runtime: &Path,
    name: &str,
    operation: Operation,
) -> Result<(), Box<dyn Error>> {
    let (service, status) = service_status(runtime, name).await?;
    let response = exchange(
        &service.socket,
        &Request {
            operation,
            service: service.name,
            expected_supervisor: None,
            expected_generation: status
                .generation
                .map_or(GenerationMatch::NoChild, GenerationMatch::Exact),
            scope: SignalScope::Group,
            signal: None,
        },
    )
    .await?;
    if !response.code.is_success() {
        return Err(format!("{operation:?} was rejected").into());
    }
    Ok(())
}

pub(super) async fn halt_if_present(runtime: &Path, name: &str) -> Result<(), Box<dyn Error>> {
    if !discover(runtime)?.services.contains_key(name) {
        return Ok(());
    }
    set_desired_state(runtime, name, Operation::Halt).await?;
    wait_for_service_absence(runtime, name).await
}

pub(super) async fn wait_for_service_state(
    runtime: &Path,
    name: &str,
    expected: immortal_core::status::ServiceState,
) -> Result<(), Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if let Ok((_service, response)) = service_status(runtime, name).await
            && response
                .status
                .as_ref()
                .is_some_and(|status| status.state == expected)
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("service `{name}` did not reach {expected:?}").into());
        }
        sleep(Duration::from_millis(20)).await;
    }
}

pub(super) async fn wait_for_service_absence(
    runtime: &Path,
    name: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if !discover(runtime)?.services.contains_key(name)
            && !immortal_core::runtime::supervisor_is_active(&runtime.join(name))?
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("service `{name}` did not disappear").into());
        }
        sleep(Duration::from_millis(20)).await;
    }
}
