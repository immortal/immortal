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

    let invalid = new().try_get_matches_from(["immortalctl", "restart", "api", "--timeout", "0"]);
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
