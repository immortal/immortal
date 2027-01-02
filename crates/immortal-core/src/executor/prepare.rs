//! Pre-runtime command and logging materialization.
//!
//! All configuration-derived process commands, lifecycle hooks, descriptor
//! hooks, and logging pipelines are resolved before the broker forks or Tokio
//! starts. This keeps configuration and credential failures synchronous and
//! typed, and hands the broker a complete descriptor/logging ownership plan.

use std::{ffi::OsString, io, path::Path, time::Duration};

use super::{
    BrokerFileRoute, BrokerLifetimePlan, BrokerLoggerId, BrokerLoggingPlan, ChildResult,
    ExecutorError, FileLogConfig, Generation, LoggingPlan, ProcessCommand, RestartPolicy,
    ServiceConfig, completion::post_exit_command,
};

pub(super) fn prepare_execution(
    config: &ServiceConfig,
    controlled: bool,
) -> Result<PreparedLaunch, ExecutorError> {
    validate_supported(config, controlled)?;
    prepare_commands(config).map_err(ExecutorError::Definition)
}

/// Check that every command of `config` can be prepared for execution here.
///
/// A supervisor does the same before it starts and refuses to run when it
/// fails. A caller about to end one supervisor for the next asks first.
///
/// # Errors
///
/// Returns an error for an unusable account or PID file, an executable that is
/// not in `PATH`, or a command too large to be started.
pub fn check_commands(config: &ServiceConfig) -> io::Result<()> {
    prepare_commands(config).map(drop)
}

/// Check that the programs of `config` are there, before a running supervisor is
/// ended for it.
///
/// A supervisor that is started without its program waits for it, and keeps
/// trying. That is no reason to end a service which runs. The file adapter is
/// checked only when it is configured, since the default one lies beside
/// `immortal`, which need not be beside the caller.
///
/// # Errors
///
/// Returns the failures of [`check_commands`], or the program which is missing or
/// not executable.
pub fn check_replacement(config: &ServiceConfig) -> io::Result<()> {
    let PreparedLaunch {
        execution, logging, ..
    } = prepare_commands(config)?;
    let adapters = logging
        .local_files
        .iter()
        .filter(|_| config.logging.file_adapter.is_some());
    execution
        .commands(execution.post_exit.as_ref())
        .chain(logging.logger.as_ref())
        .chain(adapters.map(|route| &route.command))
        .try_for_each(ProcessCommand::check_program)
}

fn prepare_commands(config: &ServiceConfig) -> io::Result<PreparedLaunch> {
    validate_pid_files(config)?;
    let execution = prepare_processes(config)?;
    let (logging, loggers) = prepare_logging(config, &execution.service)?;
    check_sizes(&execution, &logging)?;
    Ok(PreparedLaunch {
        execution,
        loggers,
        logging,
    })
}

/// Every other command shares the environment of the service, so that is the
/// largest unless another has a longer argument list of its own.
fn check_sizes(execution: &PreparedExecution, logging: &BrokerLoggingPlan) -> io::Result<()> {
    // The hook is told how the service ended; these are the longest values.
    let post_exit = execution.post_exit.as_ref().map(|hook| {
        post_exit_command(
            hook,
            Generation::from_protocol(u64::MAX),
            ChildResult::LifetimeFailed,
            true,
            true,
        )
    });
    execution
        .commands(post_exit.as_ref())
        .chain(logging.logger.as_ref())
        .chain(logging.local_files.iter().map(|route| &route.command))
        .try_for_each(ProcessCommand::check_size)
}

fn prepare_processes(config: &ServiceConfig) -> io::Result<PreparedExecution> {
    let service = ProcessCommand::from_service(config, std::env::vars_os())?;
    let condition = config
        .start_condition
        .as_ref()
        .map(|condition| ProcessCommand::from_lifecycle(&condition.command, &service))
        .transpose()?;
    let post_exit = config
        .post_exit
        .as_ref()
        .map(|hook| ProcessCommand::from_lifecycle(&hook.command, &service))
        .transpose()?;
    let descriptor_stop = config
        .descriptor_tracking
        .as_ref()
        .map(|tracking| ProcessCommand::from_lifecycle(&tracking.stop.command, &service))
        .transpose()?;
    let descriptor_reload = config
        .descriptor_tracking
        .as_ref()
        .map(|tracking| ProcessCommand::from_lifecycle(&tracking.reload.command, &service))
        .transpose()?;
    Ok(PreparedExecution {
        condition,
        descriptor_reload,
        descriptor_stop,
        post_exit,
        service,
    })
}

pub(super) struct PreparedLaunch {
    pub(super) execution: PreparedExecution,
    pub(super) loggers: Vec<BrokerLoggerId>,
    pub(super) logging: BrokerLoggingPlan,
}

pub(super) struct PreparedExecution {
    pub(super) condition: Option<ProcessCommand>,
    pub(super) descriptor_reload: Option<ProcessCommand>,
    pub(super) descriptor_stop: Option<ProcessCommand>,
    pub(super) post_exit: Option<ProcessCommand>,
    pub(super) service: ProcessCommand,
}

impl PreparedExecution {
    /// The service and each command run around it, with `post_exit` in the
    /// place of the hook: one caller checks it as it is run, with its variables.
    fn commands<'a>(
        &'a self,
        post_exit: Option<&'a ProcessCommand>,
    ) -> impl Iterator<Item = &'a ProcessCommand> {
        [
            Some(&self.service),
            self.condition.as_ref(),
            post_exit,
            self.descriptor_stop.as_ref(),
            self.descriptor_reload.as_ref(),
        ]
        .into_iter()
        .flatten()
    }
}

pub(super) fn prepare_logging(
    config: &ServiceConfig,
    service: &ProcessCommand,
) -> io::Result<(BrokerLoggingPlan, Vec<BrokerLoggerId>)> {
    let plan = LoggingPlan::from_config(&config.logging)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if plan.local_files.is_empty() && plan.logger.is_none() {
        return Ok((BrokerLoggingPlan::default(), Vec::new()));
    }
    let adapter = if plan.local_files.is_empty() {
        None
    } else {
        Some(logger_adapter_program(
            config.logging.file_adapter.as_deref(),
        )?)
    };
    let has_logger = plan.logger.is_some();
    let logger = plan
        .logger
        .map(|command| ProcessCommand::from_lifecycle(&command, service))
        .transpose()?;
    let mut local_files = Vec::with_capacity(plan.local_files.len());
    let mut loggers = Vec::new();
    if logger.is_some() {
        loggers.push(BrokerLoggerId::shared_logger());
    }
    for (route_index, route) in plan.local_files.into_iter().enumerate() {
        let route_id = u16::try_from(route_index)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many log routes"))?;
        let adapter = adapter
            .as_ref()
            .ok_or_else(|| io::Error::other("file adapter program is absent"))?;
        local_files.push(BrokerFileRoute {
            stream: route.stream,
            command: prepare_file_adapter(route.file, has_logger, adapter, service)?,
        });
        loggers.push(BrokerLoggerId::new(route_id, 0));
    }
    Ok((
        BrokerLoggingPlan {
            local_files,
            logger,
        },
        loggers,
    ))
}

pub(super) fn logger_adapter_program(configured: Option<&Path>) -> io::Result<OsString> {
    if let Some(configured) = configured {
        return Ok(configured.as_os_str().to_owned());
    }
    let executable = std::env::current_exe()?;
    let directory = executable.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "immortal executable has no parent directory",
        )
    })?;
    Ok(directory.join("immortallog").into_os_string())
}

pub(super) fn prepare_file_adapter(
    config: FileLogConfig,
    has_downstream: bool,
    adapter: &OsString,
    service: &ProcessCommand,
) -> io::Result<ProcessCommand> {
    let mut arguments = Vec::new();
    push_logger_limit(&mut arguments, "--max-age", config.max_age_seconds);
    push_logger_limit(&mut arguments, "--keep", config.keep.map(u64::from));
    push_logger_limit(&mut arguments, "--max-bytes", config.max_bytes);
    if config.timestamp {
        arguments.push(OsString::from("--timestamp"));
    }
    if has_downstream {
        arguments.push(OsString::from("--passthrough"));
    }
    arguments.push(config.file.into_os_string());
    ProcessCommand::from_lifecycle_os(adapter, arguments, service)
}

pub(super) fn push_logger_limit(arguments: &mut Vec<OsString>, option: &str, value: Option<u64>) {
    if let Some(value) = value {
        arguments.push(OsString::from(option));
        arguments.push(OsString::from(value.to_string()));
    }
}
pub(super) fn broker_lifetime_plan(
    config: &ServiceConfig,
    commands: &PreparedExecution,
) -> Result<Option<BrokerLifetimePlan>, ExecutorError> {
    let Some(tracking) = config.descriptor_tracking.as_ref() else {
        return Ok(None);
    };
    let stop = commands.descriptor_stop.as_ref().ok_or_else(|| {
        ExecutorError::OperatingSystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "prepared descriptor stop command is absent",
        ))
    })?;
    Ok(Some(BrokerLifetimePlan::new(
        stop.clone(),
        Duration::from_secs(tracking.stop.timeout_seconds),
        Duration::from_secs(tracking.lifetime_timeout_seconds),
    )?))
}

/// Refuse a PID file that could never be written, before anything is started.
///
/// # Errors
///
/// Returns the path and what is wrong with it.
fn validate_pid_files(config: &ServiceConfig) -> io::Result<()> {
    for path in [&config.pid_files.supervisor, &config.pid_files.main]
        .into_iter()
        .flatten()
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let problem = match parent.metadata() {
            Ok(metadata) if !metadata.is_dir() => Some((
                io::ErrorKind::NotADirectory,
                "its parent is not a directory".to_owned(),
            )),
            Ok(_) if path.is_dir() => {
                Some((io::ErrorKind::IsADirectory, "it is a directory".to_owned()))
            }
            Ok(_) => None,
            Err(error) => Some((error.kind(), format!("its directory: {error}"))),
        };
        if let Some((kind, problem)) = problem {
            return Err(io::Error::new(
                kind,
                format!("unable to use PID file {}: {problem}", path.display()),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_supported(
    config: &ServiceConfig,
    controlled: bool,
) -> Result<(), ExecutorError> {
    if !config.enabled {
        return Err(ExecutorError::Unsupported(
            "the definition is disabled (`enabled: false`)",
        ));
    }
    if !config.requires.is_empty() {
        return Err(ExecutorError::Unsupported(
            "`requires` is resolved by immortaldir; run this definition with it or remove `requires`",
        ));
    }
    if !controlled
        && !config.restart.exit_when_done
        && matches!(
            config.restart.policy,
            RestartPolicy::Never | RestartPolicy::OnFailure
        )
    {
        return Err(ExecutorError::Unsupported(
            "without a control socket this restart policy needs `exit_when_done: true`",
        ));
    }
    Ok(())
}
