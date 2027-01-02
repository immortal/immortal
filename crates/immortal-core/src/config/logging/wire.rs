//! Every accepted logging wire shape and their reconciliation into one config.
//!
//! The `log`, `logger`, and `stderr` fields accepted by
//! [`super::super::document::ConfigDocument`] describe local file routing and
//! external logger delegation. [`normalize_logging`] is the single place that
//! reconciles them into one canonical [`super::super::model::LoggingConfig`];
//! an ambiguity becomes a validation error instead of a silent guess.

use std::path::PathBuf;

use serde::Deserialize;

use super::super::{ConfigError, FileLogConfig, FileLogRoutes, LoggerRestartConfig, LoggingConfig};
use super::quantity::{deserialize_optional_log_age, deserialize_optional_log_size};

/// `log` with either one combined destination or explicit streams.
///
/// One struct holds both shapes, so a mistake in any field is reported as that
/// mistake, at its line, rather than as a shape that matched nothing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct LogInput {
    file: Option<PathBuf>,
    #[serde(default, deserialize_with = "deserialize_optional_log_age")]
    age: Option<u64>,
    #[serde(default, alias = "num")]
    keep: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_optional_log_size")]
    size: Option<u64>,
    #[serde(default)]
    timestamp: bool,
    stdout: Option<FileLogInput>,
    stderr: Option<FileLogInput>,
}

/// Wire shape of one local-file destination before default and unit normalization.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct FileLogInput {
    file: PathBuf,
    #[serde(default, deserialize_with = "deserialize_optional_log_age")]
    age: Option<u64>,
    #[serde(default, alias = "num")]
    keep: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_optional_log_size")]
    size: Option<u64>,
    #[serde(default)]
    timestamp: bool,
}

/// Reconcile every accepted logging alias into one canonical [`LoggingConfig`].
///
/// # Errors
///
/// Returns a validation error when a destination is missing, when two fields
/// describe the same stream, or when a policy has nothing to apply to.
pub(in super::super) fn normalize_logging(
    log: Option<LogInput>,
    logger: Option<Vec<String>>,
    file_adapter: Option<PathBuf>,
    logger_restart: Option<LoggerRestartConfig>,
    stderr_alias: Option<FileLogInput>,
) -> Result<LoggingConfig, ConfigError> {
    let files = normalize_file_routes(log, stderr_alias)?;
    if file_adapter.is_some() && files.is_none() {
        return Err(logging_validation("log_adapter requires a log destination"));
    }
    if logger_restart.is_some() && logger.is_none() {
        return Err(logging_validation("logger_restart requires logger"));
    }
    Ok(LoggingConfig {
        files,
        logger,
        file_adapter,
        restart: logger_restart.unwrap_or_default(),
    })
}

fn normalize_file_routes(
    log: Option<LogInput>,
    stderr_alias: Option<FileLogInput>,
) -> Result<Option<FileLogRoutes>, ConfigError> {
    let Some(log) = log else {
        return Ok(stderr_alias.map(|stderr| FileLogRoutes::Selected {
            stdout: None,
            stderr: Some(stderr.into_config()),
        }));
    };
    let LogInput {
        file,
        age,
        keep,
        size,
        timestamp,
        stdout,
        stderr,
    } = log;
    let has_policy = age.is_some() || keep.is_some() || size.is_some() || timestamp;
    let has_streams = stdout.is_some() || stderr.is_some();
    let combined = match file {
        Some(_) if has_streams => {
            return Err(logging_validation(
                "log.file cannot be combined with log.stdout or log.stderr",
            ));
        }
        Some(file) => FileLogInput {
            file,
            age,
            keep,
            size,
            timestamp,
        }
        .into_config(),
        None if has_policy => {
            return Err(logging_validation(
                "log.age, log.keep, log.size, and log.timestamp require log.file; give each \
                 stream its own",
            ));
        }
        None if stderr_alias.is_some() => {
            return Err(logging_validation(
                "top-level stderr duplicates or conflicts with nested log.stderr",
            ));
        }
        None if has_streams => {
            return Ok(Some(FileLogRoutes::Selected {
                stdout: stdout.map(FileLogInput::into_config),
                stderr: stderr.map(FileLogInput::into_config),
            }));
        }
        None => {
            return Err(logging_validation(
                "log must contain a file, stdout, or stderr destination",
            ));
        }
    };
    Ok(Some(match stderr_alias {
        Some(stderr) => FileLogRoutes::Selected {
            stdout: Some(combined),
            stderr: Some(stderr.into_config()),
        },
        None => FileLogRoutes::Combined(combined),
    }))
}

impl FileLogInput {
    fn into_config(self) -> FileLogConfig {
        FileLogConfig {
            file: self.file,
            max_age_seconds: self.age,
            keep: normalized_keep(self.age, self.size, self.keep),
            max_bytes: self.size,
            timestamp: self.timestamp,
        }
    }
}

fn normalized_keep(age: Option<u64>, size: Option<u64>, keep: Option<u32>) -> Option<u32> {
    if keep.is_none() && (age.is_some() || size.is_some()) {
        Some(super::super::DEFAULT_LOG_KEEP)
    } else {
        keep
    }
}

fn logging_validation(message: &str) -> ConfigError {
    ConfigError::Validation(vec![message.to_owned()])
}

#[cfg(test)]
mod tests {
    use std::{error::Error, path::PathBuf};

    use crate::config::{BackoffConfig, ConfigError, FileLogRoutes, emit_config, parse_str};

    #[test]
    fn logging_schema_normalizes_combined_and_selected_routes() -> Result<(), Box<dyn Error>> {
        let combined = parse_str(
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  age: 86400\n  size: 1\nlogger: [/usr/bin/logger, -t, app]\n",
        )?;
        let Some(FileLogRoutes::Combined(file)) = &combined.logging.files else {
            return Err("combined log route is missing".into());
        };
        assert_eq!(file.file, PathBuf::from("/tmp/app.log"));
        assert_eq!(file.max_age_seconds, Some(86_400));
        assert_eq!(file.max_bytes, Some(1_048_576));
        assert_eq!(file.keep, Some(7));
        assert_eq!(
            combined.logging.logger,
            Some(vec![
                "/usr/bin/logger".to_owned(),
                "-t".to_owned(),
                "app".to_owned()
            ])
        );
        let emitted = emit_config(&combined)?;
        assert!(emitted.contains("age: 1d"));
        assert!(emitted.contains("size: 1MiB"));
        assert!(emitted.contains("keep: 7"));
        assert!(!emitted.lines().any(|line| line == "logging:"));

        let selected = parse_str(
            "version: 2\ncommand: [/bin/true]\nlog:\n  stderr:\n    file: /tmp/app.err\n",
        )?;
        let Some(FileLogRoutes::Selected { stdout, stderr }) = &selected.logging.files else {
            return Err("selected log routes are missing".into());
        };
        assert_eq!(stdout, &None);
        assert_eq!(
            stderr.as_ref().map(|file| &file.file),
            Some(&PathBuf::from("/tmp/app.err"))
        );
        Ok(())
    }

    #[test]
    fn logging_schema_rejects_ambiguous_ineffective_and_unbounded_values() {
        for source in [
            "version: 2\ncommand: [/bin/true]\nlog: {}\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  stdout:\n    file: /tmp/out.log\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  keep: 7\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  age: 0\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  age: 01s\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  age: 1month\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  size: 0\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  size: 1.5MiB\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  size: 1MB\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  size: 18446744073709551615GiB\n",
            "version: 2\ncommand: [/bin/true]\nlog_adapter: /bin/cat\n",
            "version: 2\ncommand: [/bin/true]\nlogger_restart:\n  max_retries: 1\n",
            "version: 2\ncommand: [/bin/true]\nlogger: []\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  stdout:\n    file: /tmp/out.log\n    logger: [/bin/cat]\n",
        ] {
            assert!(
                parse_str(source).is_err(),
                "unexpected valid source: {source}"
            );
        }
    }

    /// Regression: every mistake below `log` was reported as `data did not
    /// match any variant of untagged enum LogInput`.
    #[test]
    fn a_mistake_in_log_is_named() {
        let long = "x".repeat(201);
        for (fields, expected) in [
            ("{file: a, age: 1month}", "log age must use"),
            ("{file: a, size: 0}", "log size must"),
            ("{file: a, sise: 1}", "unknown field `sise`"),
            ("{stdout: {file: a, age: 5x}}", "log age has an unknown"),
            ("{stdout: {age: 5}}", "missing field `file`"),
            ("{file: a, stdout: {file: b}}", "cannot be combined"),
            ("{age: 5}", "require log.file"),
            ("{}", "must contain a file"),
            (
                "{stdout: {file: /a}, stderr: {file: /a}}",
                "name the same file",
            ),
            (&format!("{{file: /{long}, size: 1}}"), "no room"),
            ("{file: a}\nlogging: {}", "unknown field `logging`"),
        ] {
            let error = parse_str(&format!("version: 2\ncommand: [a]\nlog: {fields}\n"))
                .map_or_else(|error| error.to_string(), |_| "accepted".to_owned());
            assert!(error.contains(expected), "{fields}: {error}");
        }
        let accepted = format!("version: 2\ncommand: [a]\nlog: {{file: /{long}}}\n");
        assert!(parse_str(&accepted).is_ok(), "it is never rotated");
    }

    #[test]
    fn logging_compatibility_aliases_emit_only_canonical_fields() -> Result<(), Box<dyn Error>> {
        let config = parse_str(
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  age: 86400\n  num: 7\n  size: 1\nstderr:\n  file: /tmp/app.err\n",
        )?;
        let Some(FileLogRoutes::Selected {
            stdout: Some(stdout),
            stderr: Some(stderr),
        }) = &config.logging.files
        else {
            return Err("Go-compatible split routes are missing".into());
        };
        assert_eq!(stdout.file, PathBuf::from("/tmp/app.log"));
        assert_eq!(stderr.file, PathBuf::from("/tmp/app.err"));
        let emitted = emit_config(&config)?;
        assert!(emitted.lines().any(|line| line == "  stderr:"));
        assert!(!emitted.lines().any(|line| line == "stderr:"));
        assert!(!emitted.contains("num:"));
        Ok(())
    }

    #[test]
    fn logging_compatibility_rejects_conflicts() {
        for source in [
            "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/app.log\n  keep: 7\n  num: 7\n  size: 1MiB\n",
            "version: 2\ncommand: [/bin/true]\nlog:\n  stderr:\n    file: /tmp/app.err\nstderr:\n  file: /tmp/legacy.err\n",
        ] {
            assert!(
                parse_str(source).is_err(),
                "unexpected valid source: {source}"
            );
        }
    }

    #[test]
    fn logger_restart_policy_parses_defaults_bounds_and_unknown_fields()
    -> Result<(), Box<dyn Error>> {
        let config = parse_str(
            r"
version: 2
command: [service]
logger: [/bin/cat]
logger_restart:
  max_retries: 4
  backoff:
    initial_seconds: 2
    max_seconds: 8
    multiplier: 3
    jitter_percent: 5
    reset_after_seconds: 20
",
        )?;
        assert_eq!(config.logging.restart.max_retries, Some(4));
        assert_eq!(config.logging.restart.backoff.initial_seconds, 2);
        assert_eq!(config.logging.restart.backoff.max_seconds, 8);
        assert_eq!(config.logging.restart.backoff.multiplier, 3);
        assert_eq!(config.logging.restart.backoff.jitter_percent, 5);
        assert_eq!(config.logging.restart.backoff.reset_after_seconds, 20);

        let defaults = parse_str("version: 2\ncommand: [service]\n")?;
        assert_eq!(defaults.logging.restart.max_retries, None);
        assert_eq!(defaults.logging.restart.backoff, BackoffConfig::default());
        assert!(matches!(
            parse_str(
                "version: 2\ncommand: [service]\nlogger: [/bin/cat]\nlogger_restart:\n  backoff:\n    initial_seconds: 0\n"
            ),
            Err(ConfigError::Validation(_))
        ));
        assert!(matches!(
            parse_str(
                "version: 2\ncommand: [service]\nlogger: [/bin/cat]\nlogger_restart:\n  future: true\n"
            ),
            Err(ConfigError::Parse(_))
        ));
        Ok(())
    }
}
