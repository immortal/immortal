use clap::{
    builder::styling::{AnsiColor, Effects},
    error::ErrorKind,
};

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
fn env_dir_preserves_released_help_text() {
    let help = new().render_long_help().to_string();
    assert!(help.contains("Set environment variables specified by files in the dir"));
}

/// Regression: the error asked for `--name`, which a check cannot use.
#[test]
fn a_check_without_a_file_asks_for_the_file() -> Result<(), &'static str> {
    let error = new()
        .try_get_matches_from(["immortal", "--check-config"])
        .err()
        .ok_or("a check without a file was accepted")?;
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    let message = error.to_string();
    assert!(message.contains("--config <FILE>"));
    assert!(!message.contains("--name <SERVICE>\n"), "{message}");
    Ok(())
}

#[test]
fn help_is_available() {
    let result = new().try_get_matches_from(["immortal", "--help"]);
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(ErrorKind::DisplayHelp)
    );
}

#[test]
fn version_is_available() {
    let short = new()
        .try_get_matches_from(["immortal", "-V"])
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
        .try_get_matches_from(["immortal", "--version"])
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
    for option in ["-V", "--version"] {
        let result = new().try_get_matches_from(["immortal", option]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::DisplayVersion)
        );
    }
}

#[test]
fn useful_short_options_are_accepted() {
    let result = new().try_get_matches_from([
        "immortal",
        "-f",
        "-n",
        "sleeper",
        "-r",
        "2",
        "-p",
        "/tmp/child.pid",
        "-P",
        "/tmp/supervisor.pid",
        "-u",
        "www",
        "-d",
        "/tmp",
        "-e",
        "/tmp/env",
        "-l",
        "/tmp/sleep.log",
        "-w",
        "3",
        "sleep",
        "30",
    ]);
    assert!(result.is_ok());
}

#[test]
fn modern_long_options_are_typed() {
    let result = new().try_get_matches_from([
        "immortal",
        "--foreground",
        "--retries",
        "2",
        "--control-dir",
        "/tmp/service",
        "--env-dir",
        "/tmp/env",
        "--logfile",
        "/tmp/sleep.log",
        "--wait",
        "3",
        "sleep",
        "30",
    ]);
    assert!(result.is_ok());
    let Some(matches) = result.ok() else {
        return;
    };

    assert!(matches.get_flag("foreground"));
    assert_eq!(matches.get_one::<i32>("retries"), Some(&2));
    assert_eq!(matches.get_one::<u64>("wait"), Some(&3));
    assert_eq!(
        matches.get_one::<String>("control-dir").map(String::as_str),
        Some("/tmp/service")
    );
    assert_eq!(
        matches.get_one::<String>("env-dir").map(String::as_str),
        Some("/tmp/env")
    );
    assert_eq!(
        matches.get_one::<String>("logfile").map(String::as_str),
        Some("/tmp/sleep.log")
    );
}

#[test]
fn config_check_requires_config() {
    let valid = new().try_get_matches_from(["immortal", "-c", "run.yml", "--check-config"]);
    assert!(valid.is_ok());

    let invalid = new().try_get_matches_from(["immortal", "--check-config"]);
    assert_eq!(
        invalid.err().map(|error| error.kind()),
        Some(ErrorKind::MissingRequiredArgument)
    );
}

#[test]
fn removed_nonoperational_options_are_rejected() {
    for option in ["--follow-pid", "--log-file"] {
        let result = new().try_get_matches_from(["immortal", option, "value", "/bin/true"]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::UnknownArgument)
        );
    }
}

#[test]
fn exact_logger_argv_and_child_argv_are_separated_by_double_dash() {
    let result = try_get_matches_from([
        "immortal",
        "--name",
        "api",
        "--logfile",
        "/tmp/api.log",
        "--logger",
        "/usr/bin/logger",
        "-t",
        "api",
        "-name",
        "logger-value",
        "--",
        "/usr/local/bin/api",
        "--serve",
    ]);
    assert!(result.is_ok());
    let Some(matches) = result.ok() else {
        return;
    };
    let logger = matches
        .get_many::<String>("logger")
        .map(|values| values.map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let command = matches
        .get_many::<String>("command")
        .map(|values| values.map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    assert_eq!(
        logger,
        ["/usr/bin/logger", "-t", "api", "-name", "logger-value"]
    );
    assert_eq!(command, ["/usr/local/bin/api", "--serve"]);
}

#[test]
fn logger_requires_a_service_separator() {
    let result = try_get_matches_from([
        "immortal",
        "--name",
        "api",
        "--logger",
        "/bin/cat",
        "/usr/local/bin/api",
    ]);
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(ErrorKind::MissingRequiredArgument)
    );
}

#[test]
fn historical_spellings_are_rejected_before_but_preserved_after_boundaries() {
    let rejected = try_get_matches_from(["immortal", "-name", "sleep", "sleep", "30"]);
    assert_eq!(
        rejected.err().map(|error| error.kind()),
        Some(ErrorKind::UnknownArgument)
    );
    let rejected_logger =
        try_get_matches_from(["immortal", "--name", "sleep", "-logger", "value", "sleep"]);
    assert_eq!(
        rejected_logger.err().map(|error| error.kind()),
        Some(ErrorKind::UnknownArgument)
    );

    let accepted =
        try_get_matches_from(["immortal", "--name", "shell", "sh", "-name", "child-value"]);
    assert!(accepted.is_ok());
    let command = accepted
        .ok()
        .and_then(|matches| {
            matches
                .get_many::<String>("command")
                .map(|values| values.cloned().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    assert_eq!(command, ["sh", "-name", "child-value"]);
}

#[test]
fn config_rejects_ignored_command_options() {
    for (option, value) in [
        ("--env-dir", "/tmp/env"),
        ("--logfile", "/tmp/api.log"),
        ("--name", "api"),
        ("--retries", "2"),
        ("--child-pid", "/tmp/child.pid"),
        ("--supervisor-pid", "/tmp/supervisor.pid"),
        ("--user", "www"),
        ("--working-dir", "/tmp"),
        ("--wait", "2"),
    ] {
        let result = new().try_get_matches_from(["immortal", "--config", "run.yml", option, value]);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::ArgumentConflict)
        );
    }
    let logger =
        new().try_get_matches_from(["immortal", "--config", "run.yml", "--logger", "/bin/cat"]);
    assert_eq!(
        logger.err().map(|error| error.kind()),
        Some(ErrorKind::ArgumentConflict)
    );
}

#[test]
fn child_options_after_command_are_preserved() {
    let result = new().try_get_matches_from([
        "immortal",
        "--name",
        "child-options",
        "sh",
        "-c",
        "echo ready",
        "--check-config",
        "-cc",
        "-ctl",
        "-v",
        "-e",
        "/tmp/env",
        "--logger",
        "child-argument",
    ]);
    assert!(result.is_ok());
    let Some(matches) = result.ok() else {
        return;
    };
    let command = matches
        .get_many::<String>("command")
        .map(|values| values.map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();

    assert_eq!(
        command,
        [
            "sh",
            "-c",
            "echo ready",
            "--check-config",
            "-cc",
            "-ctl",
            "-v",
            "-e",
            "/tmp/env",
            "--logger",
            "child-argument",
        ]
    );
}

#[test]
fn retries_default_matches_go_version() {
    let result = new().try_get_matches_from(["immortal", "--name", "true-test", "true"]);
    assert!(result.is_ok());
    let Some(matches) = result.ok() else {
        return;
    };

    assert_eq!(matches.get_one::<i32>("retries"), Some(&-1));
}

#[test]
fn direct_command_requires_name_or_control_directory() {
    let missing = new().try_get_matches_from(["immortal", "sleep", "30"]);
    assert_eq!(
        missing.err().map(|error| error.kind()),
        Some(ErrorKind::MissingRequiredArgument)
    );

    assert!(
        new()
            .try_get_matches_from(["immortal", "--name", "sleep", "sleep", "30"])
            .is_ok()
    );
    assert!(
        new()
            .try_get_matches_from([
                "immortal",
                "--control-dir",
                "/run/immortal/sleep",
                "sleep",
                "30",
            ])
            .is_ok()
    );
}

#[test]
fn name_conflicts_with_config_and_exact_control_directory() {
    for result in [
        new().try_get_matches_from(["immortal", "--name", "sleep", "--config", "sleep.yml"]),
        new().try_get_matches_from([
            "immortal",
            "--name",
            "sleep",
            "--control-dir",
            "/run/immortal/sleep",
            "sleep",
            "30",
        ]),
    ] {
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::ArgumentConflict)
        );
    }
}

/// Only what `immortaldir` launches is managed: a definition in the background,
/// with its runtime directory.
#[test]
fn managed_needs_a_definition_and_its_runtime_directory() {
    let launch = ["immortal", "-c", "run.yml", "--control-dir", "/run/api"];
    let managed = |more: &[&'static str]| {
        let arguments = launch.iter().chain(&["--managed"]).chain(more).copied();
        new().try_get_matches_from(arguments)
    };
    assert!(managed(&[]).is_ok());
    for more in ["--foreground", "--check-config"] {
        assert!(managed(&[more]).is_err(), "{more}");
    }
    for arguments in [
        ["immortal", "-c", "run.yml", "--managed"].as_slice(),
        &["immortal", "--managed", "-n", "api", "sleep"],
        &[
            "immortal",
            "--managed",
            "--control-dir",
            "/run/api",
            "sleep",
        ],
    ] {
        assert!(try_get_matches_from(arguments).is_err(), "{arguments:?}");
    }
}

/// Regression: the command given by mistake was started instead of refused.
#[test]
fn checking_a_configuration_refuses_a_command() {
    for arguments in [
        ["immortal", "-c", "run.yml", "--check-config", "sleep"].as_slice(),
        &["immortal", "--check-config", "-n", "api", "sleep"],
    ] {
        assert!(try_get_matches_from(arguments).is_err(), "{arguments:?}");
    }
}

#[test]
fn empty_option_values_are_refused() {
    for option in ["-d", "-p", "-P", "-l", "-u", "-e"] {
        let arguments = ["immortal", "-n", "api", option, "", "sleep"];
        assert_eq!(
            try_get_matches_from(arguments)
                .err()
                .map(|error| error.kind()),
            Some(ErrorKind::InvalidValue),
            "{option}"
        );
    }
}
