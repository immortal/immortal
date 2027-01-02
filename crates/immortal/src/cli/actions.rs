//! Coordination of fully typed `immortal` application operations.
//!
//! Configuration is parsed and direct inputs are materialized before runtime
//! identity is resolved. Exact control directories are preserved, while config
//! stems and direct names prepare the effective user's runtime root through
//! `immortal-core`. Only then may foreground execution or checked daemonization
//! acquire service ownership and start process infrastructure.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    path::PathBuf,
};

use immortal_core::{
    config::ConfigError,
    executor::{ExecutorError, SupervisionOutcome, SupervisorOrigin},
    exit::ExitClass,
};

pub mod check_config;
pub mod supervise_command;
pub mod supervise_config;

mod supervision;

/// Typed direct-command inputs which are safe to apply before broker creation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectService {
    pub child_pid: Option<PathBuf>,
    pub command: Vec<String>,
    pub environment_directory: Option<PathBuf>,
    pub foreground: bool,
    pub logfile: Option<PathBuf>,
    pub logger: Option<Vec<String>>,
    pub retries: i32,
    pub runtime_identity: RuntimeIdentity,
    pub start_delay_seconds: u64,
    pub supervisor_pid: Option<PathBuf>,
    pub user: Option<String>,
    pub working_directory: Option<PathBuf>,
}

/// Exclusive runtime identity selected for one direct command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeIdentity {
    /// Service name resolved below the effective user's runtime root.
    Name(String),
    /// Exact absolute runtime service directory.
    ControlDirectory(PathBuf),
}

/// Typed operation selected by the command line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// Validate a file and emit the normalized supported schema.
    CheckConfig(PathBuf),
    /// Supervise the service described by a configuration file.
    SuperviseConfig {
        control_directory: Option<PathBuf>,
        path: PathBuf,
        foreground: bool,
        origin: SupervisorOrigin,
    },
    /// Supervise a direct argv command.
    SuperviseCommand(DirectService),
}

/// Failure while coordinating an application action.
#[derive(Debug)]
pub enum ActionError {
    /// Configuration parsing, normalization, or emission failed.
    Config(ConfigError),
    /// Normalized output could not be written.
    Output(io::Error),
    /// Automatic user runtime identity could not be prepared safely.
    Runtime(io::Error),
    /// Foreground process execution failed.
    Executor(ExecutorError),
    /// Supervision stopped in a configured terminal failure state.
    ServiceFailed(SupervisionOutcome),
}

impl Display for ActionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => Display::fmt(error, formatter),
            Self::Output(error) => write!(formatter, "unable to write output: {error}"),
            Self::Runtime(error) => write!(formatter, "unable to prepare service runtime: {error}"),
            Self::Executor(error) => Display::fmt(error, formatter),
            Self::ServiceFailed(outcome) => Display::fmt(outcome, formatter),
        }
    }
}

impl Error for ActionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Output(error) | Self::Runtime(error) => Some(error),
            Self::Executor(error) => Some(error),
            Self::ServiceFailed(_) => None,
        }
    }
}

impl From<ConfigError> for ActionError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<io::Error> for ActionError {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

impl From<ExecutorError> for ActionError {
    fn from(error: ExecutorError) -> Self {
        Self::Executor(error)
    }
}

impl ActionError {
    /// Stable process exit classification for this failure.
    #[must_use]
    pub fn exit_class(&self) -> ExitClass {
        match self {
            Self::Config(ConfigError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                ExitClass::NotFound
            }
            Self::Config(ConfigError::Io(error))
            | Self::Executor(ExecutorError::Definition(error))
                if error.kind() == io::ErrorKind::PermissionDenied =>
            {
                ExitClass::Permission
            }
            Self::Config(_) | Self::Executor(ExecutorError::Definition(_)) => {
                ExitClass::Configuration
            }
            Self::Output(_) => ExitClass::IoError,
            Self::Runtime(error) | Self::Executor(ExecutorError::Runtime(error)) => {
                runtime_exit_class(error)
            }
            Self::Executor(ExecutorError::Unsupported(_)) => ExitClass::Unavailable,
            Self::Executor(ExecutorError::OperatingSystem(_) | ExecutorError::Daemon(_)) => {
                ExitClass::OsError
            }
            Self::Executor(ExecutorError::RuntimeLost(_)) | Self::ServiceFailed(_) => {
                ExitClass::TemporaryFailure
            }
            Self::Executor(_) => ExitClass::Software,
        }
    }
}

/// Classify why a service's runtime directory cannot be used.
fn runtime_exit_class(error: &io::Error) -> ExitClass {
    match error.kind() {
        io::ErrorKind::InvalidInput => ExitClass::Configuration,
        io::ErrorKind::PermissionDenied => ExitClass::Permission,
        // Another supervisor holds it, which may end.
        io::ErrorKind::AlreadyExists => ExitClass::TemporaryFailure,
        _ => ExitClass::CantCreate,
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use immortal_core::{config::ConfigError, executor::ExecutorError, exit::ExitClass};

    use super::ActionError;

    /// Regression: a configuration file that does not exist was reported as an
    /// invalid one.
    #[test]
    fn a_missing_configuration_file_is_not_an_invalid_one() {
        for (kind, expected) in [
            (io::ErrorKind::NotFound, ExitClass::NotFound),
            (io::ErrorKind::PermissionDenied, ExitClass::Permission),
            (io::ErrorKind::IsADirectory, ExitClass::Configuration),
        ] {
            let error = ActionError::Config(ConfigError::Io(kind.into()));
            assert_eq!(error.exit_class(), expected);
        }
        let invalid = ActionError::Config(ConfigError::MissingVersion);
        assert_eq!(invalid.exit_class(), ExitClass::Configuration);
    }

    #[test]
    fn a_definition_or_runtime_directory_to_correct_is_no_system_failure() {
        for (kind, definition, runtime) in [
            (
                io::ErrorKind::NotFound,
                ExitClass::Configuration,
                ExitClass::CantCreate,
            ),
            (
                io::ErrorKind::InvalidInput,
                ExitClass::Configuration,
                ExitClass::Configuration,
            ),
            (
                io::ErrorKind::PermissionDenied,
                ExitClass::Permission,
                ExitClass::Permission,
            ),
            (
                io::ErrorKind::AlreadyExists,
                ExitClass::Configuration,
                ExitClass::TemporaryFailure,
            ),
        ] {
            let error = ActionError::Executor(ExecutorError::Definition(kind.into()));
            assert_eq!(error.exit_class(), definition);
            let error = ActionError::Executor(ExecutorError::Runtime(kind.into()));
            assert_eq!(error.exit_class(), runtime);
        }
    }
}
