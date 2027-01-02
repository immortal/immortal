//! Policy bounds and cross-field invariants for one service definition.
//!
//! [`validate`] is the single gate applied to both freshly parsed
//! `version: 2` documents and directly constructed
//! [`super::model::ServiceConfig`] values (see
//! [`super::model::ServiceConfig::for_command`] and
//! [`super::model::LoggingConfig::for_direct`]), so every construction path
//! observes identical bounds. Every failure is collected rather than
//! returned on the first violation, so callers see every problem in one
//! [`super::ConfigError::Validation`] report instead of iterating.

use std::{collections::BTreeSet, path::Path};

use crate::{
    logging::MAX_ROTATED_NAME_BYTES,
    process::{MAX_ARGUMENTS, MAX_ENVIRONMENT},
    service_name::is_safe_service_name,
};

use super::{
    BackoffConfig, CommandHook, ConfigError, EnvironmentMode, FileLogConfig, FileLogRoutes,
    LoggerRestartConfig, LoggingConfig, ProcessMode, ServiceConfig, StartConditionConfig,
    environment::{environment_key_is_valid, environment_value_is_valid},
};

const MAX_OPERATION_SECONDS: u64 = 86_400;
/// Longest argument, or `NAME=value` entry, Linux accepts in `execve` with its
/// terminating NUL counted. It applies everywhere, so a definition that is
/// valid on one platform is valid on all.
const MAX_EXEC_STRING_BYTES: usize = 128 * 1024 - 1;
/// Longest accepted scheduling interval, one year in seconds.
///
/// Bounds every field which delays or spaces out a lifecycle transition:
/// `start_delay_seconds` and each backoff's `max_seconds` and
/// `reset_after_seconds`. It is public so command-line parsing can reject an
/// out-of-range value as usage rather than deferring to configuration
/// validation, without duplicating the bound.
pub const MAX_SCHEDULE_SECONDS: u64 = 31_536_000;

pub(super) fn validate(config: &ServiceConfig) -> Result<(), ConfigError> {
    let mut errors = Vec::new();
    validate_argv(&config.command, "command", &mut errors);
    validate_optional_text(config.user.as_deref(), "user", &mut errors);
    validate_environment(config, &mut errors);
    validate_program_search(config, &mut errors);
    validate_service_names(&config.requires, &mut errors);
    if config.start_delay_seconds > MAX_SCHEDULE_SECONDS {
        errors.push(format!(
            "start_delay_seconds must not exceed {MAX_SCHEDULE_SECONDS}"
        ));
    }
    if config.restart.success_exit_codes.is_empty() {
        errors.push("restart.success_exit_codes must not be empty".to_owned());
    }
    validate_backoff(&config.restart.backoff, "restart.backoff", &mut errors);
    if let Some(burst) = &config.restart.limits.burst
        && (burst.starts == 0 || burst.window_seconds == 0)
    {
        errors.push("restart.limits.burst values must be greater than zero".to_owned());
    }
    validate_timeout(
        config.readiness.timeout_seconds,
        "readiness.timeout_seconds",
        &mut errors,
    );
    if let Some(condition) = &config.start_condition {
        validate_start_condition(condition, &mut errors);
    }
    if let Some(hook) = &config.post_exit {
        validate_hook(hook, "post_exit", &mut errors);
    }
    validate_logging(&config.logging, &mut errors);
    validate_path(
        config.working_directory.as_deref(),
        "working_directory",
        &mut errors,
    );
    validate_pid_files(config, &mut errors);

    match (config.process_mode, config.descriptor_tracking.as_ref()) {
        (ProcessMode::DescriptorTracking, Some(tracking)) => {
            validate_hook(&tracking.stop, "descriptor_tracking.stop", &mut errors);
            validate_hook(&tracking.reload, "descriptor_tracking.reload", &mut errors);
            validate_timeout(
                tracking.lifetime_timeout_seconds,
                "descriptor_tracking.lifetime_timeout_seconds",
                &mut errors,
            );
        }
        (ProcessMode::DescriptorTracking, None) => errors.push(
            "descriptor-tracking process mode requires descriptor_tracking stop and reload hooks"
                .to_owned(),
        ),
        (ProcessMode::Foreground, Some(_)) => errors.push(
            "descriptor_tracking is valid only with process_mode: descriptor-tracking".to_owned(),
        ),
        (ProcessMode::Foreground, None) => {}
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Validation(errors))
    }
}

fn validate_logging(config: &LoggingConfig, errors: &mut Vec<String>) {
    if let Some(files) = &config.files {
        match files {
            FileLogRoutes::Combined(file) => validate_file_log(file, "log", errors),
            FileLogRoutes::Selected { stdout, stderr } => {
                if stdout.is_none() && stderr.is_none() {
                    errors.push("log must configure stdout or stderr".to_owned());
                }
                if let Some(file) = stdout {
                    validate_file_log(file, "log.stdout", errors);
                }
                if let Some(file) = stderr {
                    validate_file_log(file, "log.stderr", errors);
                }
                if let (Some(stdout), Some(stderr)) = (stdout, stderr)
                    && stdout.file == stderr.file
                {
                    errors.push(
                        "log.stdout and log.stderr name the same file; use log.file for both \
                         streams"
                            .to_owned(),
                    );
                }
            }
        }
    }
    if let Some(logger) = &config.logger {
        validate_argv(logger, "logger", errors);
    }
    validate_backoff(&config.restart.backoff, "logger_restart.backoff", errors);
    if config.logger.is_none() && config.restart != LoggerRestartConfig::default() {
        errors.push("logger_restart requires logger".to_owned());
    }
    validate_path(config.file_adapter.as_deref(), "log_adapter", errors);
    if config.file_adapter.is_some() && config.files.is_none() {
        errors.push("log_adapter requires log".to_owned());
    }
}

fn validate_backoff(backoff: &BackoffConfig, path: &str, errors: &mut Vec<String>) {
    if backoff.initial_seconds == 0 {
        errors.push(format!("{path}.initial_seconds must be greater than zero"));
    }
    if backoff.max_seconds < backoff.initial_seconds {
        errors.push(format!(
            "{path}.max_seconds must be at least initial_seconds"
        ));
    }
    if backoff.max_seconds > MAX_SCHEDULE_SECONDS {
        errors.push(format!(
            "{path}.max_seconds must not exceed {MAX_SCHEDULE_SECONDS}"
        ));
    }
    if backoff.reset_after_seconds > MAX_SCHEDULE_SECONDS {
        errors.push(format!(
            "{path}.reset_after_seconds must not exceed {MAX_SCHEDULE_SECONDS}"
        ));
    }
    if backoff.multiplier == 0 {
        errors.push(format!("{path}.multiplier must be at least one"));
    }
    if backoff.jitter_percent > 100 {
        errors.push(format!("{path}.jitter_percent must not exceed 100"));
    }
}

fn validate_hook(hook: &CommandHook, path: &str, errors: &mut Vec<String>) {
    validate_argv(&hook.command, &format!("{path}.command"), errors);
    validate_timeout(
        hook.timeout_seconds,
        &format!("{path}.timeout_seconds"),
        errors,
    );
}

fn validate_start_condition(condition: &StartConditionConfig, errors: &mut Vec<String>) {
    validate_argv(&condition.command, "start_condition.command", errors);
    validate_timeout(
        condition.timeout_seconds,
        "start_condition.timeout_seconds",
        errors,
    );
    validate_backoff(
        &BackoffConfig::from(&condition.backoff),
        "start_condition.backoff",
        errors,
    );
}

/// Bound how long one operation may take.
fn validate_timeout(seconds: u64, path: &str, errors: &mut Vec<String>) {
    if seconds == 0 {
        errors.push(format!("{path} must be greater than zero"));
    } else if seconds > MAX_OPERATION_SECONDS {
        errors.push(format!("{path} must not exceed {MAX_OPERATION_SECONDS}"));
    }
}

pub(super) fn validate_file_log(file: &FileLogConfig, path: &str, errors: &mut Vec<String>) {
    validate_path(Some(&file.file), &format!("{path}.file"), errors);
    if file.file.file_name().is_none() && !file.file.as_os_str().is_empty() {
        errors.push(format!("{path}.file must name a file, not a directory"));
    }
    if file.max_age_seconds == Some(0) {
        errors.push(format!("{path}.age must be greater than zero"));
    }
    if file.max_bytes == Some(0) {
        errors.push(format!("{path}.size must be greater than zero"));
    }
    if file.keep == Some(0) {
        errors.push(format!("{path}.keep must be greater than zero"));
    }
    if file.keep.is_some() && file.max_age_seconds.is_none() && file.max_bytes.is_none() {
        errors.push(format!("{path}.keep requires age or size"));
    }
    if (file.max_age_seconds.is_some() || file.max_bytes.is_some())
        && file
            .file
            .file_name()
            .is_some_and(|name| name.len() > MAX_ROTATED_NAME_BYTES)
    {
        errors.push(format!(
            "{path}.file name exceeds {MAX_ROTATED_NAME_BYTES} bytes, which leaves no room for the \
             names of its rotated files"
        ));
    }
}

pub(super) fn validate_argv(argv: &[String], path: &str, errors: &mut Vec<String>) {
    match argv.first() {
        None => errors.push(format!("{path} must contain an executable")),
        Some(executable) if executable.is_empty() => {
            errors.push(format!("{path} executable must not be empty"));
        }
        Some(_) => {}
    }
    if argv.len() > MAX_ARGUMENTS.saturating_add(1) {
        errors.push(format!(
            "{path} has {} arguments; the limit is {MAX_ARGUMENTS}",
            argv.len().saturating_sub(1)
        ));
    }
    if argv
        .iter()
        .any(|argument| argument.len() > MAX_EXEC_STRING_BYTES)
    {
        errors.push(format!(
            "{path} has an argument longer than {MAX_EXEC_STRING_BYTES} bytes"
        ));
    }
    if argv.iter().any(|argument| argument.contains('\0')) {
        errors.push(format!("{path} must not contain NUL"));
    }
}

fn validate_optional_text(value: Option<&str>, path: &str, errors: &mut Vec<String>) {
    if value.is_some_and(|text| text.is_empty() || text.contains('\0')) {
        errors.push(format!("{path} must not be empty or contain NUL"));
    }
}

fn validate_service_names(names: &[String], errors: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    for name in names {
        if !is_safe_service_name(name) {
            errors.push(format!(
                "requires entry `{name}` is not a safe service name"
            ));
        } else if !seen.insert(name) {
            errors.push(format!("requires contains duplicate service `{name}`"));
        }
    }
}

fn validate_environment(config: &ServiceConfig, errors: &mut Vec<String>) {
    if config.environment.len() > MAX_ENVIRONMENT {
        errors.push(format!(
            "environment has {} entries; the limit is {MAX_ENVIRONMENT}",
            config.environment.len()
        ));
    }
    for (key, value) in &config.environment {
        if key.len().saturating_add(value.len()) >= MAX_EXEC_STRING_BYTES {
            errors.push(format!(
                "environment entry `{key}` is longer than {MAX_EXEC_STRING_BYTES} bytes"
            ));
        }
        if !environment_key_is_valid(key) {
            errors.push(format!("environment key `{key}` is invalid"));
        }
        if !environment_value_is_valid(value) {
            errors.push(format!("environment value for `{key}` contains NUL"));
        }
    }
}

/// A program without a `/` is looked up in the `PATH` of the service, which
/// `environment_mode: clear` empties unless the definition sets it. An empty
/// `PATH` is one: it names the working directory. A disabled service is not
/// asked whether it could run, so that it can always be stopped.
fn validate_program_search(config: &ServiceConfig, errors: &mut Vec<String>) {
    if !config.enabled
        || config.environment_mode != EnvironmentMode::Clear
        || config.environment.contains_key("PATH")
    {
        return;
    }
    let tracking = config.descriptor_tracking.as_ref();
    for (path, command) in [
        ("command", Some(&config.command)),
        (
            "start_condition.command",
            config.start_condition.as_ref().map(|hook| &hook.command),
        ),
        (
            "post_exit.command",
            config.post_exit.as_ref().map(|hook| &hook.command),
        ),
        (
            "descriptor_tracking.stop.command",
            tracking.map(|tracking| &tracking.stop.command),
        ),
        (
            "descriptor_tracking.reload.command",
            tracking.map(|tracking| &tracking.reload.command),
        ),
        ("logger", config.logging.logger.as_ref()),
    ] {
        if let Some(program) = command.and_then(|command| command.first())
            && !program.is_empty()
            && !program.contains('/')
        {
            errors.push(format!(
                "{path}: `{program}` cannot be found without PATH; give its full path or set \
                 PATH in environment"
            ));
        }
    }
}

fn validate_pid_files(config: &ServiceConfig, errors: &mut Vec<String>) {
    validate_path(
        config.pid_files.supervisor.as_deref(),
        "pid_files.supervisor",
        errors,
    );
    validate_path(config.pid_files.main.as_deref(), "pid_files.main", errors);
    if let (Some(supervisor), Some(main)) = (&config.pid_files.supervisor, &config.pid_files.main)
        && supervisor == main
    {
        errors.push("pid_files.supervisor and pid_files.main name the same file".to_owned());
    }
    for (path, field) in [
        (&config.pid_files.supervisor, "pid_files.supervisor"),
        (&config.pid_files.main, "pid_files.main"),
    ] {
        if let Some(path) = path
            && config.logging.names_file(path)
        {
            errors.push(format!("{field} and log name the same file"));
        }
    }
}

fn validate_path(path: Option<&Path>, field: &str, errors: &mut Vec<String>) {
    let Some(path) = path.map(Path::as_os_str) else {
        return;
    };
    if path.is_empty() {
        errors.push(format!("{field} must not be empty"));
    }
    if path.as_encoded_bytes().contains(&0) {
        errors.push(format!("{field} must not contain NUL"));
    }
}

#[cfg(test)]
mod tests;
