//! Clap command and option definitions for `immortal`.

use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
};

use clap::{
    Arg, ArgAction, ArgGroup, ArgMatches, ColorChoice, Command, Error, ValueHint,
    builder::{
        NonEmptyStringValueParser,
        styling::{AnsiColor, Effects, Styles},
    },
    error::ErrorKind,
};
use immortal_core::config::MAX_SCHEDULE_SECONDS;

const CONFIG_CONFLICTS: [&str; 10] = [
    "env-dir",
    "logfile",
    "logger",
    "name",
    "retries",
    "child-pid",
    "supervisor-pid",
    "user",
    "working-dir",
    "wait",
];

/// Build the command-line interface.
#[must_use]
pub fn new() -> Command {
    Command::new(env!("CARGO_PKG_NAME"))
        .version(env!("CARGO_PKG_VERSION"))
        .long_version(immortal_core::build_info::long_version())
        .author(env!("CARGO_PKG_AUTHORS"))
        .about(env!("CARGO_PKG_DESCRIPTION"))
        .long_about(
            "Run a command detached from its controlling terminal, supervise it, and restart it \
             when it exits. Foreground, checked daemon startup, and authenticated control are \
             backed by process contracts.",
        )
        .override_usage(
            "immortal [OPTIONS] (-n <SERVICE> | --control-dir <DIR>) <COMMAND> [ARGUMENTS]...\n       \
             immortal [OPTIONS] --config <FILE>",
        )
        .after_help(
            "Examples:
  immortal --foreground --name api --retries 3 /usr/local/bin/api
  immortal --name api --logfile /var/log/api.log /usr/local/bin/api
  immortal --name api --logger /usr/bin/logger -t api -- /usr/local/bin/api
  immortal --foreground --config /usr/local/etc/immortal/run.yml
  immortal --config run.yml --check-config",
        )
        .color(ColorChoice::Auto)
        .styles(styles())
        .arg_required_else_help(true)
        .disable_help_subcommand(true)
        .trailing_var_arg(true)
        .group(
            ArgGroup::new("service-source")
                .args(["config", "command"])
                .required(true),
        )
        .arg(arg_foreground())
        .arg(arg_name())
        .arg(arg_retries())
        .arg(arg_check_config())
        .arg(arg_child_pid())
        .arg(arg_config())
        .arg(arg_control_dir())
        .arg(arg_environment_directory())
        .arg(arg_logfile())
        .arg(arg_logger())
        .arg(arg_managed())
        .arg(arg_supervisor_pid())
        .arg(arg_user())
        .arg(arg_working_dir())
        .arg(arg_wait())
        .arg(arg_command())
}

/// Parse arguments while rejecting ambiguous historical single-dash spellings.
///
/// Exact logger and child argv remain under those programs' ownership, even
/// when an argument is exactly `-name` or `-logger`.
///
/// # Errors
///
/// Returns Clap's structured syntax or validation error.
pub fn try_get_matches_from<I, T>(arguments: I) -> Result<ArgMatches, Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    let matches = new().try_get_matches_from(arguments.clone())?;
    let command_arguments = matches
        .get_many::<String>("command")
        .map_or(0, Iterator::count);
    let option_end = arguments.len().saturating_sub(command_arguments);
    let logger_indices: BTreeSet<usize> =
        matches.indices_of("logger").into_iter().flatten().collect();
    let ambiguous = arguments
        .iter()
        .enumerate()
        .take(option_end)
        .skip(1)
        .find_map(|(index, argument)| {
            (!logger_indices.contains(&index)
                && (argument == OsStr::new("-name") || argument == OsStr::new("-logger")))
            .then_some(argument)
        });
    if let Some(argument) = ambiguous {
        let message = if argument == OsStr::new("-name") {
            "the historical `-name` spelling is unsupported; use `-n SERVICE` or `--name SERVICE`"
        } else {
            "the historical `-logger` spelling is unsupported; use `--logger PROGRAM [ARGUMENTS]... -- COMMAND"
        };
        return Err(new().error(ErrorKind::UnknownArgument, message));
    }
    Ok(matches)
}

fn styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .usage(AnsiColor::Green.on_default() | Effects::BOLD)
        .literal(AnsiColor::Blue.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Green.on_default())
}

fn arg_foreground() -> Arg {
    Arg::new("foreground")
        .short('f')
        .long("foreground")
        .help("Stay in the foreground instead of daemonizing")
        .action(ArgAction::SetTrue)
}

fn arg_name() -> Arg {
    Arg::new("name")
        .short('n')
        .long("name")
        .value_name("SERVICE")
        .value_parser(NonEmptyStringValueParser::new())
        .help("Use SERVICE below the effective user's .immortal runtime root")
        .required_unless_present_any(["config", "control-dir", "check-config"])
        .conflicts_with_all(["config", "control-dir"])
}

fn arg_retries() -> Arg {
    Arg::new("retries")
        .short('r')
        .long("retries")
        .value_name("COUNT")
        .help("Restarts after the first start before the service is left failed; -1 means no limit")
        .default_value("-1")
        .allow_hyphen_values(true)
        .value_parser(clap::value_parser!(i32).range(-1..))
        .conflicts_with("config")
}

fn arg_check_config() -> Arg {
    Arg::new("check-config")
        .long("check-config")
        .help("Validate and print the configuration, then exit")
        .action(ArgAction::SetTrue)
        .requires("config")
        .conflicts_with("command")
}

fn arg_child_pid() -> Arg {
    Arg::new("child-pid")
        .short('p')
        .long("child-pid")
        .value_name("PIDFILE")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::FilePath)
        .help("Write the supervised child PID to PIDFILE")
        .conflicts_with("config")
}

fn arg_config() -> Arg {
    Arg::new("config")
        .short('c')
        .long("config")
        .value_name("FILE")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::FilePath)
        .help("Load service configuration from FILE")
        .conflicts_with_all(CONFIG_CONFLICTS)
}

fn arg_control_dir() -> Arg {
    Arg::new("control-dir")
        .long("control-dir")
        .value_name("DIR")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::DirPath)
        .help("Own DIR as this service's runtime directory and serve its control socket")
}

fn arg_environment_directory() -> Arg {
    Arg::new("env-dir")
        .short('e')
        .long("env-dir")
        .value_name("DIR")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::DirPath)
        .help("Set environment variables specified by files in the dir")
        .conflicts_with("config")
}

fn arg_logfile() -> Arg {
    Arg::new("logfile")
        .short('l')
        .long("logfile")
        .value_name("FILE")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::FilePath)
        .help("Write combined stdout/stderr to FILE with 1 MiB rotation and 7 archives")
        .conflicts_with("config")
}

fn arg_logger() -> Arg {
    Arg::new("logger")
        .long("logger")
        .value_name("PROGRAM [ARGUMENTS]...")
        .help("Pipe combined stdout/stderr to exact logger argv; terminate it with --")
        .num_args(1..)
        .allow_hyphen_values(true)
        .value_terminator("--")
        .conflicts_with("config")
}

fn arg_managed() -> Arg {
    Arg::new("managed")
        .long("managed")
        .help("Report immortaldir as the owner, which passes this to what it launches")
        .action(ArgAction::SetTrue)
        .requires("config")
        .requires("control-dir")
        .conflicts_with_all(["check-config", "command", "foreground"])
}

fn arg_supervisor_pid() -> Arg {
    Arg::new("supervisor-pid")
        .short('P')
        .long("supervisor-pid")
        .value_name("PIDFILE")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::FilePath)
        .help("Write the supervisor PID to PIDFILE")
        .conflicts_with("config")
}

fn arg_user() -> Arg {
    Arg::new("user")
        .short('u')
        .long("user")
        .value_name("USER")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::Username)
        .help("Execute the supervised command as USER")
        .conflicts_with("config")
}

fn arg_working_dir() -> Arg {
    Arg::new("working-dir")
        .short('d')
        .long("working-dir")
        .value_name("DIR")
        .value_parser(NonEmptyStringValueParser::new())
        .value_hint(ValueHint::DirPath)
        .help("Change to DIR before starting the command")
        .conflicts_with("config")
}

fn arg_wait() -> Arg {
    Arg::new("wait")
        .short('w')
        .long("wait")
        .value_name("SECONDS")
        .help("Wait SECONDS before starting the command")
        .value_parser(clap::value_parser!(u64).range(0..=MAX_SCHEDULE_SECONDS))
        .conflicts_with("config")
}

fn arg_command() -> Arg {
    Arg::new("command")
        .value_name("COMMAND")
        .value_hint(ValueHint::CommandWithArguments)
        .help("Command and arguments to supervise")
        .num_args(1..)
}

#[cfg(test)]
mod tests;
