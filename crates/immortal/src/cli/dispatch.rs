//! Conversion from Clap matches into typed application actions.

#[cfg(test)]
mod tests;

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    path::PathBuf,
};

use clap::ArgMatches;
use immortal_core::executor::SupervisorOrigin;

use crate::cli::actions::{Action, DirectService, RuntimeIdentity};

/// A required invariant was absent from otherwise valid Clap matches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DispatchError(&'static str);

impl Display for DispatchError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl Error for DispatchError {}

/// Convert parsed command-line matches into a typed action.
///
/// # Errors
///
/// Returns an error if a parser invariant is violated.
pub fn action(matches: &ArgMatches) -> Result<Action, DispatchError> {
    if let Some(path) = matches.get_one::<String>("config") {
        let path = PathBuf::from(path);
        return if matches.get_flag("check-config") {
            Ok(Action::CheckConfig(path))
        } else {
            Ok(Action::SuperviseConfig {
                control_directory: matches.get_one::<String>("control-dir").map(PathBuf::from),
                path,
                foreground: matches.get_flag("foreground"),
                origin: if matches.get_flag("managed") {
                    SupervisorOrigin::Manager
                } else {
                    SupervisorOrigin::Operator
                },
            })
        };
    }

    let command = matches
        .get_many::<String>("command")
        .ok_or(DispatchError("missing service command"))?
        .cloned()
        .collect();
    let runtime_identity = if let Some(directory) = matches.get_one::<String>("control-dir") {
        RuntimeIdentity::ControlDirectory(PathBuf::from(directory))
    } else {
        RuntimeIdentity::Name(
            matches
                .get_one::<String>("name")
                .ok_or(DispatchError("missing direct-command service name"))?
                .clone(),
        )
    };
    Ok(Action::SuperviseCommand(DirectService {
        child_pid: matches.get_one::<String>("child-pid").map(PathBuf::from),
        command,
        environment_directory: matches.get_one::<String>("env-dir").map(PathBuf::from),
        foreground: matches.get_flag("foreground"),
        logfile: matches.get_one::<String>("logfile").map(PathBuf::from),
        logger: matches
            .get_many::<String>("logger")
            .map(|values| values.cloned().collect()),
        retries: matches.get_one::<i32>("retries").copied().unwrap_or(-1),
        runtime_identity,
        start_delay_seconds: matches.get_one::<u64>("wait").copied().unwrap_or(0),
        supervisor_pid: matches
            .get_one::<String>("supervisor-pid")
            .map(PathBuf::from),
        user: matches.get_one::<String>("user").cloned(),
        working_directory: matches.get_one::<String>("working-dir").map(PathBuf::from),
    }))
}
