//! Requests to the supervisors of one runtime root.
//!
//! A change is bound to the supervisor and the generation that its status just
//! named, so it can never reach a successor.

use immortal_core::{
    control::{
        GenerationMatch, Operation, Request, Response, SignalScope, exchange,
        exchange_with_response_timeout,
    },
    runtime::RuntimeService,
};

use super::{LIFECYCLE_TIMEOUT, errors::ServiceFailureKind};

pub(super) async fn status(service: &RuntimeService) -> Result<Response, ServiceFailureKind> {
    let request = Request {
        operation: Operation::Status,
        service: service.name.clone(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let response = exchange(&service.socket, &request).await?;
    require_success(response)
}

pub(super) async fn mutate(
    service: &RuntimeService,
    operation: Operation,
) -> Result<Response, ServiceFailureKind> {
    let current = status(service).await?;
    mutate_seen(service, operation, &current).await
}

/// The same for a supervisor whose status was read already, as a decision
/// taken from that status must not reach the one after it.
pub(super) async fn mutate_seen(
    service: &RuntimeService,
    operation: Operation,
    current: &Response,
) -> Result<Response, ServiceFailureKind> {
    let request = Request {
        operation,
        service: service.name.clone(),
        expected_supervisor: current
            .status
            .as_ref()
            .and_then(|status| status.supervisor_pid),
        expected_generation: current
            .generation
            .map_or(GenerationMatch::NoChild, GenerationMatch::Exact),
        scope: SignalScope::Group,
        signal: None,
    };
    // A descriptor-tracked service answers only after its hook and lifetime
    // wait, so the reply is awaited for the lifecycle budget.
    let response =
        exchange_with_response_timeout(&service.socket, &request, LIFECYCLE_TIMEOUT).await?;
    require_success(response)
}

fn require_success(response: Response) -> Result<Response, ServiceFailureKind> {
    if response.code.is_success() {
        Ok(response)
    } else {
        Err(ServiceFailureKind::Remote(response.code))
    }
}
