//! Clap command and option definitions for `immortalctl`.

use std::ffi::{OsStr, OsString};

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
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    let has_subcommand = arguments.iter().skip(1).any(|argument| {
        matches!(
            argument.to_str(),
            Some("status" | "start" | "stop" | "restart" | "once" | "exit" | "halt" | "signal")
        )
    });
    let mut normalized = Vec::with_capacity(arguments.len());
    for (position, argument) in arguments.into_iter().enumerate() {
        if position == 0 || has_subcommand {
            normalized.push(argument);
            continue;
        }
        if let Some(signal) = legacy_signal_name(&argument) {
            normalized.push(OsString::from("--legacy-signal"));
            normalized.push(OsString::from(signal));
        } else if argument == OsStr::new("-A") {
            normalized.push(OsString::from("--color=never"));
        } else if argument == OsStr::new("-v") {
            normalized.push(OsString::from("--version"));
        } else {
            normalized.push(argument);
        }
    }
    let matches = new().try_get_matches_from(normalized)?;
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

/// Map a Go-era single-dash signal spelling onto its canonical signal name.
///
/// These aliases are accepted only when no subcommand is present. `-h` is
/// deliberately absent: it means help everywhere else, so accepting it as
/// `hup` silently signalled a production service whenever an operator asked
/// for usage. `immortalctl signal hup <service>` is the explicit spelling.
fn legacy_signal_name(argument: &OsStr) -> Option<&'static str> {
    match argument.to_str() {
        Some("-1") => Some("usr1"),
        Some("-2") => Some("usr2"),
        Some("-a") => Some("alrm"),
        Some("-c") => Some("cont"),
        Some("-i") => Some("int"),
        Some("-k") => Some("kill"),
        Some("-in") => Some("ttin"),
        Some("-ou") => Some("ttou"),
        Some("-q") => Some("quit"),
        Some("-s") => Some("stop"),
        Some("-t") => Some("term"),
        Some("-w") => Some("winch"),
        Some(_) | None => None,
    }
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
mod tests {
    use clap::{
        builder::styling::{AnsiColor, Effects},
        error::ErrorKind,
    };

    use std::error::Error;

    use super::{new, try_get_matches_from};

    #[test]
    fn command_definition_is_valid() {
        new().debug_assert();
    }

    #[test]
    fn help_uses_project_palette() {
        let command = new();
        let styles = command.get_styles();

        assert_eq!(
            styles.get_header(),
            &(AnsiColor::Yellow.on_default() | Effects::BOLD)
        );
        assert_eq!(
            styles.get_usage(),
            &(AnsiColor::Green.on_default() | Effects::BOLD)
        );
        assert_eq!(
            styles.get_literal(),
            &(AnsiColor::Blue.on_default() | Effects::BOLD)
        );
        assert_eq!(styles.get_placeholder(), &AnsiColor::Green.on_default());
    }

    #[test]
    fn help_is_available() {
        let result = try_get_matches_from(["immortalctl", "--help"]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::DisplayHelp)
        );
    }

    #[test]
    fn version_is_available() {
        let short = new()
            .try_get_matches_from(["immortalctl", "-V"])
            .err()
            .map(|error| error.to_string());
        assert_eq!(
            short,
            Some(format!(
                "{} {}\n",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            ))
        );

        let long = new()
            .try_get_matches_from(["immortalctl", "--version"])
            .err()
            .map(|error| error.to_string());
        assert_eq!(
            long,
            Some(format!(
                "{} {}\n",
                env!("CARGO_PKG_NAME"),
                immortal_core::build_info::long_version()
            ))
        );
        assert_eq!(
            new().get_long_version(),
            Some(immortal_core::build_info::long_version())
        );
        let result = new().try_get_matches_from(["immortalctl", "--version"]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::DisplayVersion)
        );
    }

    #[test]
    fn no_subcommand_selects_default_status_path() {
        let result = new().try_get_matches_from(["immortalctl"]);
        assert!(result.is_ok());
        let Some(matches) = result.ok() else {
            return;
        };

        assert!(matches.subcommand().is_none());
    }

    #[test]
    fn runtime_root_override_conflicts_with_automatic_scope() {
        let result = try_get_matches_from([
            "immortalctl",
            "--runtime-dir",
            "/tmp/immortal",
            "--runtime-scope",
            "user",
        ]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::ArgumentConflict)
        );
    }

    #[test]
    fn lifecycle_commands_require_a_target() {
        for action in ["start", "stop", "restart", "once", "exit", "halt"] {
            let missing = new().try_get_matches_from(["immortalctl", action]);
            assert_eq!(
                missing.err().map(|error| error.kind()),
                Some(ErrorKind::MissingRequiredArgument)
            );

            let service = new().try_get_matches_from(["immortalctl", action, "api"]);
            assert!(service.is_ok());

            let all = new().try_get_matches_from(["immortalctl", action, "--all"]);
            assert!(all.is_ok());
        }
    }

    #[test]
    fn signal_names_are_typed() {
        let valid = new().try_get_matches_from(["immortalctl", "signal", "USR2", "worker"]);
        assert!(valid.is_ok());

        let invalid = new().try_get_matches_from(["immortalctl", "signal", "invalid", "worker"]);
        assert_eq!(
            invalid.err().map(|error| error.kind()),
            Some(ErrorKind::InvalidValue)
        );
    }

    #[test]
    fn output_options_are_typed() {
        let result = new().try_get_matches_from([
            "immortalctl",
            "--output",
            "json",
            "--color",
            "never",
            "status",
            "api",
        ]);
        assert!(result.is_ok());
        let Some(matches) = result.ok() else {
            return;
        };

        assert_eq!(
            matches.get_one::<String>("output").map(String::as_str),
            Some("json")
        );
        assert_eq!(
            matches.get_one::<String>("color").map(String::as_str),
            Some("never")
        );
    }

    #[test]
    fn lifecycle_wait_options_are_typed_and_positive() {
        let matches = new()
            .try_get_matches_from([
                "immortalctl",
                "restart",
                "api",
                "--timeout",
                "12",
                "--no-wait",
            ])
            .ok();
        assert_eq!(
            matches
                .as_ref()
                .and_then(|matches| matches.get_one::<u64>("timeout")),
            Some(&12)
        );
        assert!(matches.is_some_and(|matches| matches.get_flag("no-wait")));

        let invalid =
            new().try_get_matches_from(["immortalctl", "restart", "api", "--timeout", "0"]);
        assert_eq!(
            invalid.err().map(|error| error.kind()),
            Some(ErrorKind::ValueValidation)
        );
    }

    #[test]
    fn all_released_signal_flags_are_normalized() {
        for (option, expected) in [
            ("-1", "usr1"),
            ("-2", "usr2"),
            ("-a", "alrm"),
            ("-c", "cont"),
            ("-i", "int"),
            ("-k", "kill"),
            ("-in", "ttin"),
            ("-ou", "ttou"),
            ("-q", "quit"),
            ("-s", "stop"),
            ("-t", "term"),
            ("-w", "winch"),
        ] {
            let result = try_get_matches_from(["immortalctl", option, "api"]);
            assert!(result.is_ok());
            let Some(matches) = result.ok() else {
                return;
            };
            assert_eq!(
                matches
                    .get_many::<String>("legacy-signal")
                    .and_then(|mut values| values.next())
                    .map(String::as_str),
                Some(expected)
            );
            assert_eq!(
                matches
                    .get_one::<String>("legacy-target")
                    .map(String::as_str),
                Some("api")
            );
        }
    }

    #[test]
    fn modern_all_flag_is_not_rewritten_as_alarm() {
        let result = try_get_matches_from(["immortalctl", "stop", "--all"]);
        assert!(result.is_ok());
    }

    /// Asking for help must never signal a service.
    ///
    /// `-h` was accepted as the Go-era alias for `hup`, so `immortalctl -h api`
    /// silently sent SIGHUP to a production service while the operator was
    /// asking for usage. Both help spellings now display help, and the signal
    /// is reachable only through its explicit subcommand.
    #[test]
    fn short_help_displays_help_instead_of_signalling() {
        for spelling in ["-h", "--help"] {
            let result = try_get_matches_from(["immortalctl", spelling, "api"]);
            assert_eq!(
                result.err().map(|error| error.kind()),
                Some(ErrorKind::DisplayHelp),
                "{spelling} must display help"
            );
        }
    }

    /// Regression: only the bare command knew its help options, so asking any
    /// subcommand for help was a usage error.
    #[test]
    fn every_subcommand_displays_help() {
        for name in [
            "status", "start", "stop", "restart", "once", "exit", "halt", "signal",
        ] {
            for spelling in ["-h", "--help"] {
                let error = try_get_matches_from(["immortalctl", name, spelling]).err();
                assert_eq!(
                    error.as_ref().map(clap::Error::kind),
                    Some(ErrorKind::DisplayHelp),
                    "{name} {spelling}"
                );
                assert!(
                    error.is_some_and(|error| error
                        .to_string()
                        .contains(&format!("immortalctl {name} "))),
                    "{name} {spelling} must describe its own usage"
                );
            }
        }
    }

    /// The signal itself stays reachable through its explicit spelling.
    #[test]
    fn hup_remains_available_as_an_explicit_signal() -> Result<(), Box<dyn Error>> {
        let matches = try_get_matches_from(["immortalctl", "signal", "hup", "api"])?;
        let (name, submatches) = matches
            .subcommand()
            .ok_or("signal subcommand was not selected")?;
        assert_eq!(name, "signal");
        assert_eq!(
            submatches.get_one::<String>("signal").map(String::as_str),
            Some("hup")
        );
        Ok(())
    }

    /// Regression: these errors named the hidden `--legacy-signal` option, which
    /// nobody had typed, or ended with an internal-failure status.
    #[test]
    fn wrong_selections_are_explained_in_the_words_that_were_typed() {
        for (arguments, kind, words) in [
            (
                ["immortalctl", "api"].as_slice(),
                ErrorKind::InvalidSubcommand,
                "immortalctl status SERVICE",
            ),
            (
                &["immortalctl", "-t"],
                ErrorKind::MissingRequiredArgument,
                "needs a service",
            ),
            (
                &["immortalctl", "-c", "-t", "api"],
                ErrorKind::ArgumentConflict,
                "only one signal alias",
            ),
            (
                &[
                    "immortalctl",
                    "--runtime-dir",
                    "/r",
                    "--runtime-scope",
                    "user",
                ],
                ErrorKind::ArgumentConflict,
                "--runtime-scope",
            ),
        ] {
            let error = try_get_matches_from(arguments).err();
            assert_eq!(error.as_ref().map(clap::Error::kind), Some(kind));
            let text = error.map(|error| error.to_string()).unwrap_or_default();
            assert!(text.contains(words) && !text.contains("legacy"), "{text}");
        }
    }
}
