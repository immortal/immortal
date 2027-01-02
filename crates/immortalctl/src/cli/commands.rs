//! Clap command and option definitions for `immortalctl`.

mod aliases;

use std::ffi::OsString;

use clap::{
    Arg, ArgAction, ArgGroup, ArgMatches, ColorChoice, Command, Error, ValueHint,
    builder::{
        PossibleValuesParser,
        styling::{AnsiColor, Effects, Styles},
    },
    error::ErrorKind,
    parser::ValueSource,
};

const SIGNALS: [&str; 13] = [
    "alrm", "cont", "hup", "int", "kill", "quit", "stop", "term", "ttin", "ttou", "usr1", "usr2",
    "winch",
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
            "Inspect immortal supervisors and request lifecycle or signal operations. With no \
             subcommand, status for safely discoverable system and user services is selected. \
             Lifecycle commands wait for typed completion by default; --no-wait returns once the \
             supervisor has answered the request, without waiting for it to complete.",
        )
        .after_help(
            "Examples:
  immortalctl
  immortalctl status api
  immortalctl --runtime-scope user status api
  immortalctl restart api
  immortalctl stop --all
  immortalctl signal usr2 worker",
        )
        .color(ColorChoice::Auto)
        .styles(styles())
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .arg(arg_help())
        .arg(arg_runtime_dir())
        .arg(arg_runtime_scope())
        .arg(arg_output())
        .arg(arg_color())
        .arg(arg_no_header())
        .arg(arg_timeout())
        .arg(arg_no_wait())
        .arg(arg_legacy_signal())
        .arg(arg_legacy_target())
        .subcommand(command_status())
        .subcommand(service_command("start", "Start a stopped service"))
        .subcommand(service_command(
            "stop",
            "Stop a service without exiting its supervisor",
        ))
        .subcommand(service_command(
            "restart",
            "Restart a service without replacing its supervisor",
        ))
        .subcommand(service_command(
            "once",
            "Start a service without restarting it after its next exit",
        ))
        .subcommand(service_command(
            "exit",
            "Exit a supervisor and leave its service running",
        ))
        .subcommand(service_command(
            "halt",
            "Stop a service and exit its supervisor",
        ))
        .subcommand(command_signal())
}

/// Parse arguments after translating released multi-character short flags.
///
/// # Errors
///
/// Returns Clap's structured error for invalid syntax or conflicting legacy
/// signal flags.
pub fn try_get_matches_from<I, T>(arguments: I) -> Result<ArgMatches, Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let command = new();
    let arguments = arguments.into_iter().map(Into::into).collect();
    let arguments = aliases::translate(&command, arguments);
    let matches = command.try_get_matches_from(arguments)?;
    check_selection(&matches)?;
    Ok(matches)
}

/// Refuse combinations in words that name what was typed, not the hidden
/// options the single-dash aliases are translated to.
fn check_selection(matches: &ArgMatches) -> Result<(), Error> {
    let conflict = |message: String| Err(new().error(ErrorKind::ArgumentConflict, message));
    let signals = matches
        .get_many::<String>("legacy-signal")
        .map_or(0, Iterator::count);
    let target = matches.get_one::<String>("legacy-target");
    match (signals, target) {
        (0, Some(word)) => {
            return Err(new().error(
                ErrorKind::InvalidSubcommand,
                format!(
                    "`{word}` is not a command; to see one service use `immortalctl status SERVICE`"
                ),
            ));
        }
        (1, None) => {
            return Err(new().error(
                ErrorKind::MissingRequiredArgument,
                "a signal alias needs a service, as in `immortalctl -t SERVICE`",
            ));
        }
        (2.., _) => return conflict("only one signal alias can be used at a time".to_owned()),
        _ => {}
    }
    if both_on_command_line(matches, "runtime-dir", "runtime-scope") {
        return conflict("use either `--runtime-dir` or `--runtime-scope`".to_owned());
    }
    Ok(())
}

fn both_on_command_line(matches: &ArgMatches, first: &str, second: &str) -> bool {
    [first, second]
        .iter()
        .all(|id| matches.value_source(id) == Some(ValueSource::CommandLine))
}

fn styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .usage(AnsiColor::Green.on_default() | Effects::BOLD)
        .literal(AnsiColor::Blue.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Green.on_default())
}

fn arg_help() -> Arg {
    Arg::new("help")
        .short('h')
        .long("help")
        .help("Print help")
        .action(ArgAction::Help)
        .global(true)
}

fn arg_legacy_signal() -> Arg {
    Arg::new("legacy-signal")
        .long("legacy-signal")
        .hide(true)
        .value_parser(PossibleValuesParser::new(SIGNALS))
        .action(ArgAction::Append)
}

fn arg_legacy_target() -> Arg {
    Arg::new("legacy-target")
        .value_name("SERVICE")
        .hide(true)
        .num_args(0..=1)
}

fn arg_runtime_dir() -> Arg {
    Arg::new("runtime-dir")
        .long("runtime-dir")
        .value_name("DIR")
        .value_hint(ValueHint::DirPath)
        .env("IMMORTAL_SDIR")
        .help("Discover supervisors only under DIR instead of automatic system/user roots")
        .global(true)
}

fn arg_runtime_scope() -> Arg {
    Arg::new("runtime-scope")
        .long("runtime-scope")
        .value_name("SCOPE")
        .value_parser(["all", "system", "user"])
        .default_value("all")
        .help("Limit automatic discovery to system or user supervisors")
        .global(true)
}

fn arg_output() -> Arg {
    Arg::new("output")
        .short('o')
        .long("output")
        .value_name("FORMAT")
        .value_parser(["table", "json"])
        .default_value("table")
        .help("Select the output format")
        .global(true)
}

fn arg_color() -> Arg {
    Arg::new("color")
        .long("color")
        .value_name("WHEN")
        .value_parser(["auto", "always", "never"])
        .default_value("auto")
        .help("Color the state and the result in the table; auto does so on a terminal")
        .global(true)
}

fn arg_no_header() -> Arg {
    Arg::new("no-header")
        .long("no-header")
        .help("Omit the table header")
        .action(ArgAction::SetTrue)
        .global(true)
        .conflicts_with("output")
}

fn arg_timeout() -> Arg {
    Arg::new("timeout")
        .long("timeout")
        .value_name("SECONDS")
        .value_parser(clap::value_parser!(u64).range(1..))
        .default_value("30")
        .help("Maximum time to wait for lifecycle completion")
        .global(true)
}

fn arg_no_wait() -> Arg {
    Arg::new("no-wait")
        .long("no-wait")
        .help("Do not wait for a lifecycle request to complete once the supervisor has answered it")
        .action(ArgAction::SetTrue)
        .global(true)
}

fn command_status() -> Command {
    Command::new("status")
        .about("Show service status")
        .arg(arg_service(false))
        .arg(arg_all())
}

fn service_command(name: &'static str, about: &'static str) -> Command {
    Command::new(name)
        .about(about)
        .arg(arg_service(false))
        .arg(arg_all())
        .group(
            ArgGroup::new("target")
                .args(["service", "all"])
                .required(true),
        )
}

fn command_signal() -> Command {
    Command::new("signal")
        .about("Send a Unix signal to a supervised service")
        .override_usage("immortalctl signal [OPTIONS] <SIGNAL> <SERVICE|--all>")
        .arg(
            Arg::new("signal")
                .value_name("SIGNAL")
                .help("Signal name")
                .required(true)
                .ignore_case(true)
                .value_parser(PossibleValuesParser::new(SIGNALS)),
        )
        .arg(
            Arg::new("scope")
                .long("scope")
                .value_name("SCOPE")
                .value_parser(["main", "group"])
                .default_value("main")
                .help("Target the main process or its owned process group"),
        )
        .arg(arg_service(false))
        .arg(arg_all())
        .group(
            ArgGroup::new("target")
                .args(["service", "all"])
                .required(true),
        )
}

fn arg_service(required: bool) -> Arg {
    Arg::new("service")
        .value_name("SERVICE")
        .help("Service name")
        .required(required)
        .conflicts_with("all")
}

fn arg_all() -> Arg {
    Arg::new("all")
        .short('a')
        .long("all")
        .help("Target all discovered services")
        .action(ArgAction::SetTrue)
        .conflicts_with("service")
}

#[cfg(test)]
mod tests;
