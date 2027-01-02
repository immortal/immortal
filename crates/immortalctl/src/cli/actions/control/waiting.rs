//! Waiting for the goal of a lifecycle operation, and reporting how it ended.
//!
//! An answered request is polled until its goal is reached, can no longer be
//! reached, or the time is up. An unanswered one gets a single last look, which
//! is judged by the same rules but promises nothing: nobody knows whether the
//! supervisor accepted it.

use std::{io, time::Duration};

use immortal_core::{
    control::{
        CONTROL_IO_TIMEOUT, GenerationMatch, Operation, Response, ResponseCode, SignalScope,
        TransportError,
    },
    exit::ExitClass,
    runtime::RuntimeService,
    status::{ServiceState, StartEnd, StatusSnapshot},
    supervisor::Generation,
};
use tokio::time::sleep;

use super::{FINAL_LOOK, OutputRecord, ScopedService, exchange, record};
use crate::cli::actions::ActionError;

const LIFECYCLE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SUPERVISOR_EXITED: &str = "supervisor exited";

/// What the status probe before a mutation showed.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Initial {
    pub(super) generation: Option<Generation>,
    pub(super) starts: u64,
    /// A generation was running, and not already being stopped.
    pub(super) running: bool,
}

pub(super) async fn wait_for_completion(
    service: &RuntimeService,
    operation: Operation,
    initial: Initial,
    accepted: Response,
    last: &mut Option<Response>,
) -> Result<(Response, WaitOutcome), ActionError> {
    loop {
        sleep(LIFECYCLE_POLL_INTERVAL).await;
        let response = match exchange(
            service,
            Operation::Status,
            GenerationMatch::Any,
            SignalScope::Main,
            None,
            CONTROL_IO_TIMEOUT,
        )
        .await
        {
            Ok(response) => response,
            Err(error)
                if matches!(operation, Operation::Exit | Operation::Halt)
                    && supervisor_has_gone(&error) =>
            {
                return Ok((
                    Response {
                        message: SUPERVISOR_EXITED.to_owned(),
                        ..accepted
                    },
                    WaitOutcome::Completed,
                ));
            }
            Err(error) => return Err(error),
        };
        if !response.code.is_success() {
            return Ok((response, WaitOutcome::Completed));
        }
        let status = response
            .status
            .as_ref()
            .ok_or(ActionError::StatusUnavailable)?;
        let outcome = operation_outcome(operation, initial, response.generation, status);
        if outcome != WaitOutcome::Pending {
            return Ok((response, outcome));
        }
        *last = Some(response);
    }
}

/// Whether a failed poll shows that an ending supervisor has ended.
///
/// Its socket disappears or refuses the connection. A poll it had accepted
/// but not answered is cut off instead.
pub(super) fn supervisor_has_gone(error: &ActionError) -> bool {
    let (ActionError::Connect(error) | ActionError::Transport(TransportError::Io(error))) = error
    else {
        return false;
    };
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

/// Report a request whose reply is withheld until the work is done and did not
/// come in time, by what one last look shows.
///
/// A goal that is reached by then counts, as it does for an answered request.
/// Otherwise nobody knows what became of the request: a stop hook can have
/// failed meanwhile, so the report promises nothing.
pub(super) async fn unanswered(
    service: &ScopedService,
    operation: Operation,
    initial: Initial,
    waited: Duration,
) -> Result<(OutputRecord, Option<ExitClass>), ActionError> {
    let look = exchange(
        &service.service,
        Operation::Status,
        GenerationMatch::Any,
        SignalScope::Main,
        None,
        FINAL_LOOK,
    )
    .await;
    let response = match look {
        Ok(response) => response,
        Err(error)
            if matches!(operation, Operation::Exit | Operation::Halt)
                && supervisor_has_gone(&error) =>
        {
            let response = Response {
                code: ResponseCode::Ok,
                generation: None,
                message: SUPERVISOR_EXITED.to_owned(),
                status: None,
            };
            return Ok((record(service, response), None));
        }
        Err(_) => return Err(ActionError::LifecycleTimeout),
    };
    // A signal has no goal to look for.
    let outcome = match &response.status {
        Some(status) if operation != Operation::Signal => {
            operation_outcome(operation, initial, response.generation, status)
        }
        _ => WaitOutcome::Pending,
    };
    Ok(match outcome {
        WaitOutcome::Completed => (record(service, response), None),
        WaitOutcome::Abandoned => abandoned(service, response),
        WaitOutcome::Pending => {
            let message = format!(
                "no answer within {} s; the service is now `{}`, and the request may still be \
                 carried out",
                waited.as_secs(),
                state_name(&response)
            );
            out_of_time(service, response, message)
        }
    })
}

/// Report an accepted operation that did not finish in time, with the status
/// last seen: it usually says what the service is waiting for.
pub(super) fn timed_out(
    service: &ScopedService,
    response: Response,
    waited: Duration,
) -> (OutputRecord, Option<ExitClass>) {
    let message = format!(
        "accepted, but still `{}` after {} s; the supervisor goes on with it",
        state_name(&response),
        waited.as_secs()
    );
    out_of_time(service, response, message)
}

fn out_of_time(
    service: &ScopedService,
    mut response: Response,
    message: String,
) -> (OutputRecord, Option<ExitClass>) {
    response.message = message;
    let mut record = record(service, response);
    "timeout".clone_into(&mut record.result);
    (record, Some(ActionError::LifecycleTimeout.exit_class()))
}

fn state_name(response: &Response) -> &'static str {
    response
        .status
        .as_ref()
        .map_or("unknown", |status| status.state.name())
}

/// Report a goal that can no longer be reached together with the status that
/// showed it, so the output says why the service is not running.
pub(super) fn abandoned(
    service: &ScopedService,
    mut response: Response,
) -> (OutputRecord, Option<ExitClass>) {
    let state = state_name(&response);
    let main = response.status.as_ref().and_then(|status| status.main_pid);
    response.message = if state == ServiceState::Paused.name() {
        // The status does not tell the process mode.
        let tracked = main.map_or_else(String::new, |main| {
            format!(", or with `kill -CONT {main}` if it is descriptor-tracked")
        });
        format!(
            "the service is paused by a stop signal; continue it with `immortalctl signal cont \
             {}`{tracked}",
            service.service.name
        )
    } else {
        format!("supervisor settled in `{state}`; the goal cannot be reached")
    };
    let mut record = record(service, response);
    "unavailable".clone_into(&mut record.result);
    (record, Some(ExitClass::Unavailable))
}

/// What one status observation says about the operation being awaited.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WaitOutcome {
    /// The operation reached its goal.
    Completed,
    /// The supervisor settled somewhere the goal can no longer be reached.
    Abandoned,
    /// Nothing is decided yet.
    Pending,
}

/// Classify one status observation for the operation being awaited.
///
/// `Failed` and `Exited` are settled: a supervisor which stopped restarting, or
/// which is shutting down, will not reach a start goal on its own. Waiting out
/// the full deadline there reported a retryable temporary failure for a
/// permanent condition, so those states resolve immediately instead. A stop
/// goal is already satisfied by both, because neither state runs a child.
///
/// A short job can start and finish between two polls. The start counter shows
/// that it did, so its end completes the operation although no poll saw it run.
///
/// A paused service stays so until someone continues it, so a start ends there.
pub(super) fn operation_outcome(
    operation: Operation,
    initial: Initial,
    current_generation: Option<Generation>,
    status: &StatusSnapshot,
) -> WaitOutcome {
    let settled = matches!(status.state, ServiceState::Failed | ServiceState::Exited);
    let ended = status.start_ended(initial.starts);
    let ran = ended == Some(StartEnd::Ran);
    let settled = settled || ended == Some(StartEnd::NeverStarted);
    match operation {
        Operation::Start => outcome(
            status.state == ServiceState::Ready || ran,
            settled || status.state == ServiceState::Paused,
        ),
        Operation::Stop => outcome(status.state == ServiceState::Down || settled, false),
        Operation::Restart => outcome(
            ran || (status.state == ServiceState::Ready
                && current_generation != initial.generation),
            settled,
        ),
        // A service that already ran finishes without a new start. Any other
        // goes down by running once more, or not at all.
        Operation::Once => outcome(
            ran || (initial.running && status.state == ServiceState::Down && !settled),
            settled,
        ),
        Operation::Exit | Operation::Halt => WaitOutcome::Pending,
        Operation::Status | Operation::Signal => WaitOutcome::Completed,
    }
}

const fn outcome(completed: bool, settled: bool) -> WaitOutcome {
    if completed {
        WaitOutcome::Completed
    } else if settled {
        WaitOutcome::Abandoned
    } else {
        WaitOutcome::Pending
    }
}
