//! Shared runtime discovery, bounded control requests, and stable client output.

mod output;
mod waiting;

use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

use immortal_core::{
    control::{
        CONTROL_IO_TIMEOUT, GenerationMatch, Operation, Request, Response, ResponseCode,
        SignalScope, TransportError, read_response_with_timeout, write_request,
    },
    exit::ExitClass,
    runtime::{
        MAX_RUNTIME_SERVICES, RuntimeRootError, RuntimeService, SupervisorLock, discover,
        discover_user, supervisor_is_active, system_runtime_root, user_runtime_root,
    },
    status::{LoggerLastResult, StatusSnapshot, desired_state_name},
    supervisor::Generation,
};
use serde::Serialize;
use tokio::{net::UnixStream, runtime::Builder, time::timeout};

use self::{
    output::write_output,
    waiting::{Initial, WaitOutcome, abandoned, timed_out, unanswered, wait_for_completion},
};
use super::{ActionError, ControlAction, RuntimeDiscovery, RuntimeScope, Target};

/// An operation that used up its time before it was answered may be complete,
/// so its outcome is still looked at once.
const FINAL_LOOK: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum RuntimeOrigin {
    System,
    User,
    Custom,
}

impl RuntimeOrigin {
    const fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Custom => "custom",
        }
    }
}

struct ScopedService {
    origin: RuntimeOrigin,
    service: RuntimeService,
}

struct DiscoveryRoot {
    origin: RuntimeOrigin,
    path: PathBuf,
    user_owned: bool,
    optional: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct OutputRecord {
    scope: RuntimeOrigin,
    service: String,
    result: String,
    supervisor_pid: Option<u32>,
    main_pid: Option<u32>,
    generation: Option<u64>,
    desired: Option<String>,
    state: Option<String>,
    readiness: Option<String>,
    uptime_seconds: Option<u64>,
    down_seconds: Option<u64>,
    starts: Option<u64>,
    failures: Option<u64>,
    last_result: Option<String>,
    completed: Option<bool>,
    backoff_seconds: Option<u64>,
    logger: Option<String>,
    logger_last_result: Option<String>,
    command: Option<Vec<String>>,
    message: String,
}

pub(super) fn execute(action: &ControlAction, operation: Operation) -> Result<(), ActionError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ActionError::RuntimeInitialization)?;
    runtime.block_on(run(action, operation))
}

async fn run(action: &ControlAction, operation: Operation) -> Result<(), ActionError> {
    let mut diagnostics = io::stderr().lock();
    let (services, discovery_failed) = discover_selected(action, &mut diagnostics)?;
    let targets = select_targets(services, &action.target, discovery_failed)?;
    if targets.is_empty() && operation != Operation::Status {
        return Err(ActionError::NothingSupervised);
    }

    let mut records = Vec::with_capacity(targets.len());
    let target_count = targets.len();
    let mut failure_class = discovery_failed.then_some(ExitClass::PartialFailure);
    for service in targets {
        match contact(&service, action, operation).await {
            Ok((record, failure)) => {
                if let Some(class) = failure {
                    failure_class = Some(class);
                }
                records.push(record);
            }
            Err(error) => {
                failure_class = Some(error.exit_class());
                let message = explained_error(&error, &service.service);
                records.push(OutputRecord {
                    scope: service.origin,
                    service: service.service.name,
                    result: error_result(&error).to_owned(),
                    supervisor_pid: None,
                    main_pid: None,
                    generation: None,
                    desired: None,
                    state: None,
                    readiness: None,
                    uptime_seconds: None,
                    down_seconds: None,
                    starts: None,
                    failures: None,
                    last_result: None,
                    completed: None,
                    backoff_seconds: None,
                    logger: None,
                    logger_last_result: None,
                    command: None,
                    message,
                });
            }
        }
    }
    write_output(&records, action)?;
    if discovery_failed || (failure_class.is_some() && target_count > 1) {
        Err(ActionError::PartialFailure)
    } else if let Some(class) = failure_class {
        Err(ActionError::Remote(class))
    } else {
        Ok(())
    }
}

fn discover_selected(
    action: &ControlAction,
    diagnostics: &mut impl Write,
) -> Result<(Vec<ScopedService>, bool), ActionError> {
    let (roots, user_error) = discovery_roots(&action.discovery);
    let user_failed = user_error.is_some();
    if let Some(error) = user_error {
        writeln!(diagnostics, "ignored user runtime root: {error}").map_err(ActionError::Output)?;
    }
    let (services, discovery_failed) = discover_from_roots(roots, diagnostics)?;
    Ok((services, user_failed || discovery_failed))
}

fn discover_from_roots(
    roots: Vec<DiscoveryRoot>,
    diagnostics: &mut impl Write,
) -> Result<(Vec<ScopedService>, bool), ActionError> {
    let mut services = Vec::new();
    let mut failed = false;
    for root in roots {
        let discovery = if root.user_owned {
            discover_user(&root.path)
        } else {
            discover(&root.path)
        };
        let discovery = match discovery {
            Ok(discovery) => discovery,
            Err(error) if root.optional && runtime_root_missing(&error) => continue,
            Err(error) if root.optional => {
                writeln!(
                    diagnostics,
                    "{}: ignored {} runtime root: {error}",
                    root.path.display(),
                    root.origin.name()
                )
                .map_err(ActionError::Output)?;
                failed = true;
                continue;
            }
            Err(error) => return Err(ActionError::Runtime(error)),
        };
        for problem in discovery.problems {
            writeln!(
                diagnostics,
                "{}: ignored {} runtime entry: {}",
                problem.path.display(),
                root.origin.name(),
                problem.kind
            )
            .map_err(ActionError::Output)?;
        }
        let remaining = MAX_RUNTIME_SERVICES.saturating_sub(services.len());
        if discovery.services.len() > remaining {
            return Err(ActionError::ServiceLimit);
        }
        services.extend(
            discovery
                .services
                .into_values()
                .map(|service| ScopedService {
                    origin: root.origin,
                    service,
                }),
        );
    }
    Ok((services, failed))
}

fn discovery_roots(discovery: &RuntimeDiscovery) -> (Vec<DiscoveryRoot>, Option<io::Error>) {
    discovery_roots_with(discovery, user_runtime_root)
}

fn discovery_roots_with(
    discovery: &RuntimeDiscovery,
    resolve_user_root: impl FnOnce() -> io::Result<PathBuf>,
) -> (Vec<DiscoveryRoot>, Option<io::Error>) {
    match discovery {
        RuntimeDiscovery::Custom(path) => (
            vec![DiscoveryRoot {
                origin: RuntimeOrigin::Custom,
                path: path.clone(),
                user_owned: false,
                optional: false,
            }],
            None,
        ),
        RuntimeDiscovery::Automatic(scope) => {
            let mut roots = Vec::with_capacity(2);
            if matches!(scope, RuntimeScope::All | RuntimeScope::System) {
                roots.push(DiscoveryRoot {
                    origin: RuntimeOrigin::System,
                    path: system_runtime_root().to_owned(),
                    user_owned: false,
                    optional: true,
                });
            }
            let mut user_error = None;
            if matches!(scope, RuntimeScope::All | RuntimeScope::User) {
                match resolve_user_root() {
                    Ok(path) => roots.push(DiscoveryRoot {
                        origin: RuntimeOrigin::User,
                        path,
                        user_owned: true,
                        optional: true,
                    }),
                    // No home means no user services, like a missing root.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => user_error = Some(error),
                }
            }
            (roots, user_error)
        }
    }
}

fn runtime_root_missing(error: &RuntimeRootError) -> bool {
    error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn select_targets(
    services: Vec<ScopedService>,
    target: &Target,
    discovery_failed: bool,
) -> Result<Vec<ScopedService>, ActionError> {
    let Target::Service(name) = target else {
        return Ok(services);
    };
    let matches: Vec<ScopedService> = services
        .into_iter()
        .filter(|service| service.service.name == *name)
        .collect();
    match matches.len() {
        0 if discovery_failed => Err(ActionError::PartialFailure),
        0 => Err(ActionError::ServiceNotFound(name.clone())),
        1 => Ok(matches),
        _ => Err(ActionError::AmbiguousService(name.clone())),
    }
}

async fn contact(
    service: &ScopedService,
    action: &ControlAction,
    operation: Operation,
) -> Result<(OutputRecord, Option<ExitClass>), ActionError> {
    // Opened before the supervisor is asked anything, so that its end is seen
    // even when its directory goes first.
    let mut lock = if waiting::ends_supervisor(operation) {
        SupervisorLock::open(&service.service.directory).unwrap_or_default()
    } else {
        None
    };
    let (expected_generation, initial) = if operation == Operation::Status {
        (GenerationMatch::Any, Initial::default())
    } else {
        let status = exchange(
            &service.service,
            &status_request(&service.service),
            CONTROL_IO_TIMEOUT,
        )
        .await?;
        if !status.code.is_success() {
            let class = response_exit_class(status.code);
            return Ok((record(service, status), Some(class)));
        }
        // One that the supervisor did not hold while it answered is not its own.
        lock = lock.filter(|lock| lock.is_held().unwrap_or(false));
        let generation = status.generation;
        (
            generation.map_or(GenerationMatch::NoChild, GenerationMatch::Exact),
            Initial::shown_by(&status),
        )
    };
    // One budget covers the reply and the wait after it: a supervisor may
    // withhold the reply to a mutation until the work is complete.
    let started = Instant::now();
    let patience = reply_timeout(operation, action.wait_timeout);
    let request = Request {
        operation,
        service: service.service.name.clone(),
        expected_supervisor: initial.supervisor,
        expected_generation,
        scope: action.scope,
        signal: action.signal,
    };
    let reply = exchange(&service.service, &request, patience)
        .await
        .map_err(|error| reply_error(operation, error));
    let mut response = match reply {
        Err(ActionError::LifecycleTimeout) => {
            return unanswered(service, operation, initial, lock.as_ref(), patience).await;
        }
        reply => reply?,
    };
    if response.code.is_success()
        && !action.no_wait
        && matches!(
            operation,
            Operation::Start
                | Operation::Stop
                | Operation::Restart
                | Operation::Once
                | Operation::Exit
                | Operation::Halt
        )
    {
        let mut last = None;
        let waited = timeout(
            action
                .wait_timeout
                .saturating_sub(started.elapsed())
                .max(FINAL_LOOK),
            wait_for_completion(
                &service.service,
                operation,
                initial,
                lock.as_ref(),
                response,
                &mut last,
            ),
        )
        .await;
        response = match (waited, last) {
            (Ok(waited), _) => {
                let (response, outcome) = waited?;
                if outcome == WaitOutcome::Abandoned {
                    return Ok(abandoned(service, response));
                }
                response
            }
            (Err(_), Some(last)) => return Ok(timed_out(service, last, action.wait_timeout)),
            (Err(_), None) => return Err(ActionError::LifecycleTimeout),
        };
    }
    let failure = (!response.code.is_success()).then_some(response_exit_class(response.code));
    Ok((record(service, response), failure))
}

/// The `result` of a service that could not be asked, or did not answer.
const fn error_result(error: &ActionError) -> &'static str {
    match error {
        ActionError::LifecycleTimeout => "timeout",
        _ => "transport-error",
    }
}

/// How long to wait for the reply to `operation`.
///
/// Status is answered at once. A mutation of a descriptor-tracked service is
/// answered only after its hook and lifetime wait, so its reply is awaited
/// for the lifecycle budget, and never for less than the default deadline.
fn reply_timeout(operation: Operation, wait_timeout: Duration) -> Duration {
    if operation == Operation::Status {
        CONTROL_IO_TIMEOUT
    } else {
        wait_timeout.max(CONTROL_IO_TIMEOUT)
    }
}

/// A mutation whose reply did not arrive in time ran out of its lifecycle
/// budget; any other failure is reported as it is.
fn reply_error(operation: Operation, error: ActionError) -> ActionError {
    match error {
        ActionError::Transport(TransportError::Timeout) if operation != Operation::Status => {
            ActionError::LifecycleTimeout
        }
        error => error,
    }
}

/// The probe that precedes a request and follows it up.
fn status_request(service: &RuntimeService) -> Request {
    Request {
        operation: Operation::Status,
        service: service.name.clone(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    }
}

/// Ask one supervisor and wait for its answer, all within `deadline`.
async fn exchange(
    service: &RuntimeService,
    request: &Request,
    deadline: Duration,
) -> Result<Response, ActionError> {
    timeout(deadline, send(service, request, deadline))
        .await
        .map_err(|_elapsed| ActionError::Transport(TransportError::Timeout))?
}

async fn send(
    service: &RuntimeService,
    request: &Request,
    reply_timeout: Duration,
) -> Result<Response, ActionError> {
    let mut stream = timeout(CONTROL_IO_TIMEOUT, UnixStream::connect(&service.socket))
        .await
        .map_err(|_| ActionError::ConnectTimeout)?
        .map_err(ActionError::Connect)?;
    write_request(&mut stream, request).await?;
    read_response_with_timeout(&mut stream, reply_timeout)
        .await
        .map_err(ActionError::from)
}

fn record(service: &ScopedService, response: Response) -> OutputRecord {
    let status = response.status.as_ref();
    OutputRecord {
        scope: service.origin,
        service: service.service.name.clone(),
        result: response.code.name().to_owned(),
        supervisor_pid: status.and_then(|value| value.supervisor_pid),
        main_pid: status.and_then(|value| value.main_pid),
        generation: response.generation.map(Generation::get),
        desired: status.map(|value| desired_state_name(value.desired).to_owned()),
        state: status.map(|value| value.state.name().to_owned()),
        readiness: status.map(|value| value.readiness.name().to_owned()),
        uptime_seconds: status.and_then(|value| value.uptime_seconds),
        down_seconds: status.and_then(|value| value.down_seconds),
        starts: status.map(|value| value.starts),
        failures: status.map(|value| value.failures),
        last_result: status.and_then(last_result_name),
        completed: status.map(|value| value.completed),
        backoff_seconds: status.and_then(|value| value.backoff_seconds),
        logger: status.map(|value| value.logger.name().to_owned()),
        logger_last_result: status
            .and_then(|value| value.logger_last_result)
            .map(LoggerLastResult::name),
        command: status.map(|value| value.command.clone()),
        message: explained_message(response.message, status),
    }
}

/// Why a supervisor could not be reached. One that was killed leaves its socket
/// behind, and "connection refused" alone does not say so.
fn explained_error(error: &ActionError, service: &RuntimeService) -> String {
    let refused = matches!(
        error,
        ActionError::Connect(cause) if cause.kind() == io::ErrorKind::ConnectionRefused
    );
    if refused && matches!(supervisor_is_active(&service.directory), Ok(false)) {
        "no supervisor is running; the last one was killed and left its socket behind".to_owned()
    } else {
        error.to_string()
    }
}

/// The last result, extended with the stage and cause of a failed start.
fn last_result_name(status: &StatusSnapshot) -> Option<String> {
    let result = status.last_result?.name();
    Some(match status.last_spawn_failure {
        Some(detail) => format!("{result}:{}", detail.name()),
        None => result,
    })
}

/// Append, in words, why the service or its logger could not start, so the
/// table answers that without the operator decoding a status value.
fn explained_message(mut message: String, status: Option<&StatusSnapshot>) -> String {
    let Some(status) = status else {
        return message;
    };
    if let Some(detail) = status.last_spawn_failure {
        message.push_str("; start: ");
        message.push_str(&detail.describe());
    }
    if let Some(result) = status.logger_last_result {
        message.push_str("; logger: ");
        message.push_str(&result.describe());
    }
    message
}

const fn response_exit_class(code: ResponseCode) -> ExitClass {
    match code {
        ResponseCode::Ok => ExitClass::Success,
        ResponseCode::NotFound => ExitClass::NotFound,
        ResponseCode::PermissionDenied => ExitClass::Permission,
        ResponseCode::Conflict => ExitClass::TemporaryFailure,
        ResponseCode::Invalid => ExitClass::Data,
        ResponseCode::Internal => ExitClass::Software,
    }
}

#[cfg(test)]
mod tests;
