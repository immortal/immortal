//! Definition-relative path resolution applied before daemonization.
//!
//! [`resolve_paths`] rewrites every configuration path so its meaning
//! survives a working-directory change: the service executable resolves
//! against the (already resolved) working directory, while every other
//! executable, log, and PID path resolves against the configuration file's
//! own directory. Bare executable names are left untouched so the process
//! executor can still resolve them through `PATH`. [`validate_resolved`]
//! then checks that the resolved working directory actually exists, a
//! property only knowable once resolution has run.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use super::{ConfigError, FileLogConfig, FileLogRoutes, ServiceConfig};
use crate::logging::resolve_link;

/// Resolve every path whose meaning would otherwise change after daemonization.
///
/// Service executable paths containing `/` are relative to the resolved working
/// directory. Hook/logger executables and file/PID paths are relative to the
/// configuration directory. Bare executable names remain available for `PATH`
/// lookup by the process executor.
///
/// # Errors
///
/// Returns an error if an absolute executable path cannot be represented as
/// UTF-8 by the argv-based configuration model, or if `base` is relative and
/// the current directory is not available.
pub fn resolve_paths(config: &mut ServiceConfig, base: &Path) -> Result<(), ConfigError> {
    let base = if base.is_absolute() {
        base.to_owned()
    } else {
        std::env::current_dir()?.join(base)
    };
    let base = normalize_absolute(&base, Path::new("."));
    if let Some(directory) = &mut config.working_directory {
        *directory = normalize_absolute(&base, directory);
    }
    let command_base = config.working_directory.as_deref().unwrap_or(&base);
    resolve_argv_executable(&mut config.command, command_base)?;
    if let Some(hook) = &mut config.start_condition {
        resolve_argv_executable(&mut hook.command, &base)?;
    }
    if let Some(hook) = &mut config.post_exit {
        resolve_argv_executable(&mut hook.command, &base)?;
    }
    if let Some(tracking) = &mut config.descriptor_tracking {
        resolve_argv_executable(&mut tracking.stop.command, &base)?;
        resolve_argv_executable(&mut tracking.reload.command, &base)?;
    }
    resolve_optional_path(&mut config.logging.file_adapter, &base);
    if let Some(files) = &mut config.logging.files {
        match files {
            FileLogRoutes::Combined(file) => resolve_file_log_path(file, &base),
            FileLogRoutes::Selected { stdout, stderr } => {
                if let Some(file) = stdout {
                    resolve_file_log_path(file, &base);
                }
                if let Some(file) = stderr {
                    resolve_file_log_path(file, &base);
                }
            }
        }
    }
    if let Some(logger) = &mut config.logging.logger {
        resolve_argv_executable(logger, &base)?;
    }
    resolve_optional_path(&mut config.pid_files.supervisor, &base);
    resolve_optional_path(&mut config.pid_files.main, &base);
    Ok(())
}

fn resolve_file_log_path(file: &mut FileLogConfig, base: &Path) {
    file.file = normalize_absolute(base, &file.file);
}

fn resolve_optional_path(path: &mut Option<PathBuf>, base: &Path) {
    if let Some(value) = path {
        *value = normalize_absolute(base, value);
    }
}

fn resolve_argv_executable(argv: &mut [String], base: &Path) -> Result<(), ConfigError> {
    let Some(executable) = argv.first_mut() else {
        return Ok(());
    };
    if !executable.as_bytes().contains(&b'/') {
        return Ok(());
    }
    let resolved = normalize_absolute(base, Path::new(executable));
    *executable = resolved.into_os_string().into_string().map_err(|_| {
        ConfigError::Validation(vec![
            "resolved executable path is not valid UTF-8".to_owned(),
        ])
    })?;
    Ok(())
}

fn normalize_absolute(base: &Path, path: &Path) -> PathBuf {
    let candidate = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => step_out(&mut normalized),
            Component::Normal(value) => normalized.push(value),
        }
    }
    normalized
}

/// Apply one `..` to `path`.
///
/// Only the parent of a real directory can be named by dropping its last
/// component. Behind a symbolic link `..` is the parent of the link's target,
/// and behind anything else it is an error, so it is kept for the system.
fn step_out(path: &mut PathBuf) {
    if path.parent().is_none() {
        return;
    }
    let directory = path.file_name().is_some()
        && fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir());
    if directory {
        path.pop();
    } else {
        path.push("..");
    }
}

/// Confirm every resolved, existence-dependent path is actually usable.
///
/// # Errors
///
/// Returns an error when the resolved working directory is missing or is
/// not a directory, when a log or PID file is one, or when two of them are one
/// file because of a symbolic link.
pub(super) fn validate_resolved(config: &ServiceConfig) -> Result<(), ConfigError> {
    let mut errors = Vec::new();
    if let Some(directory) = &config.working_directory {
        match fs::metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => errors.push(format!(
                "working_directory `{}` is not a directory",
                directory.display()
            )),
            Err(error) => errors.push(format!(
                "working_directory `{}` is unavailable: {error}",
                directory.display()
            )),
        }
    }
    let (combined, output, errors_output) = match &config.logging.files {
        Some(FileLogRoutes::Combined(file)) => (Some(file), None, None),
        Some(FileLogRoutes::Selected { stdout, stderr }) => {
            (None, stdout.as_ref(), stderr.as_ref())
        }
        None => (None, None, None),
    };
    let destinations = [
        ("log", combined.map(|log| &log.file)),
        ("log.stdout", output.map(|log| &log.file)),
        ("log.stderr", errors_output.map(|log| &log.file)),
        ("pid_files.supervisor", config.pid_files.supervisor.as_ref()),
        ("pid_files.main", config.pid_files.main.as_ref()),
    ];
    let mut written: Vec<(&str, PathBuf)> = Vec::with_capacity(destinations.len());
    for (field, file) in destinations {
        let Some(file) = file else { continue };
        if file.is_dir() {
            errors.push(format!("{field}: `{}` is a directory", file.display()));
            continue;
        }
        let target = written_file(file, field.starts_with("log"));
        if let Some((other, _)) = written.iter().find(|(_, written)| *written == target) {
            errors.push(format!(
                "{other} and {field} name the same file `{}` through a symbolic link",
                target.display()
            ));
        }
        written.push((field, target));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Validation(errors))
    }
}

/// The file that writing to `path` changes, as far as it can be told now.
///
/// A log goes to the file a symbolic link leads to, while a PID file takes the
/// place of the link itself. Either may lie in a directory reached by a link.
fn written_file(path: &Path, follows_link: bool) -> PathBuf {
    let linked = follows_link.then(|| resolve_link(path).ok()).flatten();
    let path = linked.as_deref().unwrap_or(path);
    match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests;
