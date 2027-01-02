use std::{error::Error, io};

use super::MAX_EXEC_STRING_BYTES;
use crate::config::{ConfigError, ProcessMode, RestartPolicy, parse_str};

#[test]
fn parses_strict_v2_restart_and_readiness_policy() -> Result<(), Box<dyn Error>> {
    let config = parse_str(
        r"
version: 2
command: [/usr/bin/example, --foreground]
restart:
  policy: on-failure
  success_exit_codes: [0, 2]
  exit_when_done: true
  limits:
    max_retries: 10
    max_elapsed_seconds: 300
    burst:
      starts: 5
      window_seconds: 60
  backoff:
    initial_seconds: 2
    max_seconds: 30
    multiplier: 2
    jitter_percent: 10
    reset_after_seconds: 120
readiness:
  mode: notify-fd
  timeout_seconds: 15
",
    )?;

    assert_eq!(config.restart.policy, RestartPolicy::OnFailure);
    assert_eq!(config.restart.limits.max_retries, Some(10));
    assert!(config.restart.exit_when_done);
    Ok(())
}

#[test]
fn start_condition_has_independent_typed_backoff() -> Result<(), Box<dyn Error>> {
    let config = parse_str(
        r"
version: 2
command: [service]
start_condition:
  command: [/usr/bin/test, -e, /run/network-ready]
  timeout_seconds: 5
  backoff:
    initial_seconds: 2
    max_seconds: 20
    multiplier: 2
    jitter_percent: 5
",
    )?;
    let condition = config
        .start_condition
        .as_ref()
        .ok_or_else(|| io::Error::other("start condition missing"))?;
    assert_eq!(condition.timeout_seconds, 5);
    assert_eq!(condition.backoff.initial_seconds, 2);
    assert_eq!(condition.backoff.max_seconds, 20);

    let invalid = parse_str(
        r"
version: 2
command: [service]
start_condition:
  command: [/bin/false]
  timeout_seconds: 0
  backoff:
    initial_seconds: 5
    max_seconds: 1
",
    );
    assert!(matches!(invalid, Err(ConfigError::Validation(_))));
    Ok(())
}

#[test]
fn validates_commands_dependencies_and_descriptor_tracking() -> Result<(), Box<dyn Error>> {
    let invalid = parse_str(
        r"
version: 2
command: []
requires: [../escape, duplicate, duplicate]
process_mode: descriptor-tracking
",
    );
    let Err(ConfigError::Validation(errors)) = invalid else {
        return Err(io::Error::other("invalid service did not produce validation errors").into());
    };
    assert!(errors.iter().any(|error| error.contains("executable")));
    assert!(
        errors
            .iter()
            .any(|error| error.contains("safe service name"))
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("duplicate service"))
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("stop and reload hooks"))
    );
    Ok(())
}

#[test]
fn descriptor_tracking_requires_bounded_stop_and_reload_hooks() -> Result<(), Box<dyn Error>> {
    let result = parse_str("version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\n");
    assert!(matches!(result, Err(ConfigError::Validation(_))));

    let config = parse_str(
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/usr/local/bin/service-stop]\n    timeout_seconds: 30\n  reload:\n    command: [/usr/local/bin/service-reload]\n    timeout_seconds: 10\n  lifetime_timeout_seconds: 30\n",
    )?;
    assert_eq!(config.process_mode, ProcessMode::DescriptorTracking);
    let tracking = config
        .descriptor_tracking
        .ok_or_else(|| io::Error::other("descriptor tracking configuration is absent"))?;
    assert_eq!(tracking.stop.timeout_seconds, 30);
    assert_eq!(tracking.reload.timeout_seconds, 10);
    assert_eq!(tracking.lifetime_timeout_seconds, 30);
    Ok(())
}

#[test]
fn descriptor_tracking_rejects_partial_misplaced_and_unknown_fields() {
    for source in [
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: []\n    timeout_seconds: 0\n  reload:\n    command: []\n    timeout_seconds: 0\n  lifetime_timeout_seconds: 0\n",
        "version: 2\ncommand: [/bin/true]\ndescriptor_tracking:\n  stop:\n    command: [/bin/true]\n    timeout_seconds: 1\n  reload:\n    command: [/bin/true]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 1\n",
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/true]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 1\n",
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/true]\n    timeout_seconds: 1\n  reload:\n    command: [/bin/true]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 1\n  future: true\n",
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/true]\n    timeout_seconds: 86401\n  reload:\n    command: [/bin/true]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 86401\n",
    ] {
        assert!(parse_str(source).is_err());
    }
}

/// Regression: these passed `--check-config` and then could never run.
#[test]
fn definitions_that_cannot_run_are_rejected() {
    let long = format!("command: [/bin/true{}]", ", a".repeat(4_097));
    for (fields, expected) in [
        (long.as_str(), "the limit is 4096"),
        (
            "command: [/bin/true]\nlog:\n  file: \"/tmp/a\\0b\"",
            "log.file must not contain NUL",
        ),
        (
            "command: [/bin/true]\nlog:\n  file: /",
            "log.file must name a file",
        ),
        (
            "command: [/bin/true]\nlog:\n  file: /tmp/x\npid_files:\n  main: /tmp/x",
            "pid_files.main and log name the same file",
        ),
    ] {
        let message = parse_str(&format!("version: 2\n{fields}\n"))
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(message.contains(expected), "{message}");
    }
    let mut entries = String::new();
    for index in 0..4_097 {
        entries.extend(["  K", &index.to_string(), ": a\n"]);
    }
    let crowded = parse_str(&format!(
        "version: 2\ncommand: [/bin/true]\nenvironment:\n{entries}"
    ));
    assert!(crowded.is_err_and(|error| error.to_string().contains("the limit is 4096")));
    let longest = format!("version: 2\ncommand: [/bin/true{}]\n", ", a".repeat(4_096));
    assert!(parse_str(&longest).is_ok());
}

/// Regression: Linux refuses a longer string, so the service was accepted
/// and could never be executed.
#[test]
fn strings_too_long_to_execute_are_rejected() -> Result<(), Box<dyn Error>> {
    let argument = |bytes: usize| {
        parse_str(&format!(
            "version: 2\ncommand: [/bin/true, {}]\n",
            "x".repeat(bytes)
        ))
    };
    argument(MAX_EXEC_STRING_BYTES)?;
    assert!(argument(MAX_EXEC_STRING_BYTES + 1).is_err());
    let variable = |bytes: usize| {
        parse_str(&format!(
            "version: 2\ncommand: [/bin/true]\nenvironment: {{A: {}}}\n",
            "x".repeat(bytes)
        ))
    };
    variable(MAX_EXEC_STRING_BYTES - 2)?;
    assert!(variable(MAX_EXEC_STRING_BYTES - 1).is_err());
    Ok(())
}

/// Regression: a bare program with an emptied environment passed the check
/// and then failed at every start.
#[test]
fn a_bare_program_needs_a_path() {
    let clear = "version: 2\nenvironment_mode: clear\n";
    for (source, valid) in [
        ("command: [app]\n", false),
        ("command: [/bin/app]\n", true),
        ("command: [app]\nenvironment: {PATH: /bin}\n", true),
        ("command: [/bin/app]\nlogger: [logger]\n", false),
        (
            "command: [/bin/app]\npost_exit: {command: [hook], timeout_seconds: 1}\n",
            false,
        ),
    ] {
        let parsed = parse_str(&format!("{clear}{source}"));
        assert_eq!(parsed.is_ok(), valid, "{source}");
    }
    assert!(parse_str("version: 2\ncommand: [app]\n").is_ok());
}
