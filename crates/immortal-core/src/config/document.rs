//! Strict `version: 2` wire schema and its single parsing entry point.
//!
//! [`ConfigDocument`] mirrors exactly the fields accepted by one YAML
//! document; unknown keys are rejected so migrations and typos surface
//! immediately instead of silently no-oping. [`parse_current`] destructures
//! one decoded document into the canonical [`super::model::ServiceConfig`],
//! delegating every logging alias to [`super::logging`].
//! [`yaml_options`] centralizes the bounded parser budget shared by every
//! decode call in the configuration pipeline, so a hostile or malformed
//! document cannot exhaust memory or recursion before validation ever runs.

use std::{collections::BTreeMap, path::PathBuf};

use serde::Deserialize;

use super::{
    CommandHook, ConfigError, DescriptorTrackingConfig, EnvironmentMode, LoggerRestartConfig,
    MAX_CONFIG_BYTES, PidFiles, ProcessMode, ReadinessConfig, RestartConfig, ServiceConfig,
    StartConditionConfig,
    logging::{FileLogInput, LogInput, normalize_logging},
};

/// The only schema version this decoder accepts.
pub(super) const CURRENT_VERSION: u8 = 2;

/// Minimal probe used to select a schema before the full document is decoded.
#[derive(Deserialize)]
pub(super) struct VersionHeader {
    pub(super) version: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigDocument {
    version: u8,
    #[serde(default = "default_true")]
    enabled: bool,
    command: Vec<String>,
    working_directory: Option<PathBuf>,
    #[serde(default, alias = "env")]
    environment: BTreeMap<String, String>,
    #[serde(default)]
    environment_mode: EnvironmentMode,
    user: Option<String>,
    #[serde(default)]
    start_delay_seconds: u64,
    #[serde(default)]
    restart: RestartConfig,
    #[serde(default)]
    readiness: ReadinessConfig,
    #[serde(default)]
    requires: Vec<String>,
    start_condition: Option<StartConditionConfig>,
    post_exit: Option<CommandHook>,
    log: Option<LogInput>,
    logger: Option<Vec<String>>,
    log_adapter: Option<PathBuf>,
    logger_restart: Option<LoggerRestartConfig>,
    /// Deprecated Go-compatible alias for `log.stderr`.
    stderr: Option<FileLogInput>,
    #[serde(default)]
    pid_files: PidFiles,
    #[serde(default)]
    process_mode: ProcessMode,
    descriptor_tracking: Option<DescriptorTrackingConfig>,
}

fn default_true() -> bool {
    true
}

/// Decode one already version-selected `version: 2` document into the canonical model.
///
/// # Errors
///
/// Returns an error when the document does not match the strict schema or
/// its logging fields cannot be normalized into one canonical route set.
pub(super) fn parse_current(source: &str) -> Result<ServiceConfig, ConfigError> {
    let document: ConfigDocument = serde_saphyr::from_str_with_options(source, yaml_options())
        .map_err(|error| parse_error(&error))?;
    // The caller selects the version before dispatching here, but this decoder
    // is what binds the strict `version: 2` schema to the canonical model. A
    // real check keeps that binding true in release builds too, rather than
    // relying on an assertion which compiles away.
    if document.version != CURRENT_VERSION {
        return Err(ConfigError::UnsupportedVersion(u64::from(document.version)));
    }
    let ConfigDocument {
        version: _,
        enabled,
        command,
        working_directory,
        environment,
        environment_mode,
        user,
        start_delay_seconds,
        restart,
        readiness,
        requires,
        start_condition,
        post_exit,
        log,
        logger,
        log_adapter,
        logger_restart,
        stderr,
        pid_files,
        process_mode,
        descriptor_tracking,
    } = document;
    let logging = normalize_logging(log, logger, log_adapter, logger_restart, stderr)?;
    Ok(ServiceConfig {
        enabled,
        command,
        working_directory,
        environment,
        environment_mode,
        user,
        start_delay_seconds,
        restart,
        readiness,
        requires,
        start_condition,
        post_exit,
        logging,
        pid_files,
        process_mode,
        descriptor_tracking,
    })
}

/// Report a YAML error in words for an operator, not for a library user.
pub(super) fn parse_error(error: &serde_saphyr::Error) -> ConfigError {
    ConfigError::Parse(error.render_with_formatter(&serde_saphyr::UserMessageFormatter))
}

/// Bounded YAML parser budget and scalar policy shared by every decode call.
///
/// Quoted scalars are strings, so typed numeric and boolean fields reject them,
/// and tags on field names are errors. Text fields, environment values among
/// them, take the scalar as it is written: `NO`, `010` and `1.0` stay that.
pub(super) fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_events: 100_000,
            max_aliases: 128,
            max_anchors: 128,
            max_depth: 32,
            max_documents: 2,
            max_nodes: 50_000,
            max_total_scalar_bytes: MAX_CONFIG_BYTES,
            max_total_comment_bytes: MAX_CONFIG_BYTES,
            max_merge_keys: 128,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 100_000,
            max_replay_stack_depth: 32,
            max_alias_expansions_per_anchor: 128,
        },
        coerce_quoted_scalars: false,
        lowercase_radix_prefixes_only: true,
        reject_tagged_field_names: true,
    }
}

#[cfg(test)]
mod tests;
