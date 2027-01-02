use std::{error::Error, fs, io, os::unix::fs::symlink, path::Path};

use crate::config::{EnvironmentMode, FileLogRoutes, parse_file, parse_str};

use super::{resolve_paths, validate_resolved};

#[test]
fn file_parser_resolves_paths_before_daemonization() -> Result<(), Box<dyn Error>> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = manifest.join("tests/fixtures/v2/relative.yml");
    let base = manifest.join("tests/fixtures/v2");
    let config = parse_file(&source)?;

    assert_eq!(config.environment_mode, EnvironmentMode::Clear);
    assert_eq!(config.working_directory, Some(base.clone()));
    assert_eq!(
        config.command.first().map(String::as_str),
        base.join("bin/api").to_str()
    );
    let Some(FileLogRoutes::Selected {
        stdout: Some(stdout),
        ..
    }) = &config.logging.files
    else {
        return Err("relative stdout log route is missing".into());
    };
    assert_eq!(stdout.file, base.join("logs/api.log"));
    assert_eq!(
        config.logging.file_adapter,
        Some(base.join("bin/immortallog"))
    );
    assert_eq!(config.pid_files.main, Some(base.join("run/main.pid")));
    assert_eq!(
        config
            .start_condition
            .as_ref()
            .and_then(|hook| hook.command.first())
            .map(String::as_str),
        base.join("checks/network-ready").to_str()
    );
    Ok(())
}

/// Regression: `link/..` named the directory that holds the link, not the
/// parent of its target, so the service ran somewhere else.
#[test]
fn a_parent_behind_a_symbolic_link_is_the_one_of_its_target() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("immortal-paths-{}", std::process::id()));
    fs::create_dir_all(root.join("release/v1"))?;
    std::os::unix::fs::symlink("release/v1", root.join("current"))?;
    let resolve = |path: &str| -> Result<std::path::PathBuf, Box<dyn Error>> {
        let mut config = parse_str(&format!(
            "version: 2\ncommand: [/bin/true]\nworking_directory: {path}\n"
        ))?;
        resolve_paths(&mut config, &root)?;
        config
            .working_directory
            .ok_or_else(|| "no directory".into())
    };
    let result = (|| -> Result<(), Box<dyn Error>> {
        assert_eq!(resolve("release/v1/..")?, root.join("release"));
        assert_eq!(resolve("/..")?, Path::new("/"));
        assert_eq!(
            fs::canonicalize(resolve("current/..")?)?,
            fs::canonicalize(root.join("release"))?
        );
        assert_eq!(
            fs::canonicalize(resolve("current/../..")?)?,
            fs::canonicalize(&root)?
        );
        Ok(())
    })();
    fs::remove_dir_all(&root)?;
    result
}

/// Regression: a directory as log or PID file passed the check, and the
/// service could then never start.
#[test]
fn a_directory_is_no_log_or_pid_file() -> Result<(), Box<dyn Error>> {
    for field in [
        "log: {file: /tmp}",
        "log: {stderr: {file: /tmp/.}}",
        "pid_files: {supervisor: /tmp/}",
        "pid_files: {main: /tmp}",
    ] {
        let mut config = parse_str(&format!("version: 2\ncommand: [/bin/true]\n{field}\n"))?;
        resolve_paths(&mut config, Path::new("/"))?;
        assert!(validate_resolved(&config).is_err(), "{field}");
    }
    Ok(())
}

/// Regression: a relative base left every path relative, although the
/// supervisor changes its directory.
#[test]
fn a_relative_base_still_gives_absolute_paths() -> Result<(), Box<dyn Error>> {
    let mut config = parse_str("version: 2\ncommand: [./app]\nlog: {file: app.log}\n")?;
    resolve_paths(&mut config, Path::new("somewhere"))?;
    let program = config.command.first().ok_or("no program")?;
    assert!(Path::new(program).is_absolute());
    Ok(())
}

#[test]
fn file_parser_rejects_missing_working_directory() -> Result<(), Box<dyn Error>> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = manifest.join("tests/fixtures/v2/relative.yml");
    let yaml = fs::read_to_string(source)?.replace(
        "working_directory: .",
        "working_directory: definitely-missing-directory",
    );
    let mut config = parse_str(&yaml)?;
    let base = manifest.join("tests/fixtures/v2");
    resolve_paths(&mut config, &base)?;
    assert!(validate_resolved(&config).is_err());
    Ok(())
}

#[test]
fn descriptor_tracking_hook_paths_resolve_from_definition_directory() -> Result<(), Box<dyn Error>>
{
    let mut config = parse_str(
        "version: 2\ncommand: [/bin/true]\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [hooks/stop]\n    timeout_seconds: 1\n  reload:\n    command: [hooks/reload]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 1\n",
    )?;
    resolve_paths(&mut config, Path::new("/srv/immortal"))?;
    let tracking = config
        .descriptor_tracking
        .ok_or_else(|| io::Error::other("descriptor tracking configuration is absent"))?;
    assert_eq!(
        tracking.stop.command.first().map(String::as_str),
        Some("/srv/immortal/hooks/stop")
    );
    assert_eq!(
        tracking.reload.command.first().map(String::as_str),
        Some("/srv/immortal/hooks/reload")
    );
    Ok(())
}

/// Regression: two spellings of one path passed until something wrote to it.
#[test]
fn two_spellings_of_one_file_are_found_after_resolution() {
    let source =
        b"version: 2\ncommand: [/bin/true]\nlog:\n  file: ./x.log\npid_files:\n  main: x.log\n";
    let error = crate::config::parse_bytes_at(source, Path::new("/srv/x.yml"))
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(error.contains("name the same file"), "{error}");
}

/// Regressions: a directory in place of a log or PID file, an unknown
/// account, or a missing PATH made the whole definition invalid, so a
/// service could not even be disabled; and the message named `log` for
/// `log.stdout`.
#[test]
fn a_disabled_definition_need_not_be_able_to_run() -> Result<(), Box<dyn Error>> {
    let at = Path::new("/srv/x.yml");
    for problem in [
        "command: [/bin/true]\npid_files: {main: /tmp}\n",
        "command: [/bin/true]\nlog: {stdout: {file: /tmp}}\n",
        "command: [/bin/true]\nworking_directory: /immortal-no-such-directory\n",
        "command: [/bin/true]\nuser: immortal-no-such-user\n",
        "command: [app]\nenvironment_mode: clear\n",
    ] {
        let check = |enabled: bool| {
            let source = format!("version: 2\nenabled: {enabled}\n{problem}");
            crate::config::parse_bytes_at(source.as_bytes(), at)
                .and_then(|config| crate::config::validate_host(&config))
        };
        check(false).map_err(|error| format!("{problem}: {error}"))?;
        let error = check(true).err().map(|error| error.to_string());
        let error = error.ok_or_else(|| format!("accepted: {problem}"))?;
        assert!(
            !problem.contains("stdout") || error.contains("log.stdout:"),
            "{error}"
        );
    }
    Ok(())
}

/// Regression: a log reached through a link to the PID file was written into
/// that file, and removed with it.
#[test]
fn destinations_that_meet_through_links_are_refused() -> Result<(), Box<dyn Error>> {
    let directory =
        std::env::temp_dir().join(format!("immortal-destinations-{}", std::process::id()));
    fs::create_dir(&directory)?;
    let result = check_linked_destinations(&directory);
    fs::remove_dir_all(&directory)?;
    result
}

fn check_linked_destinations(directory: &Path) -> Result<(), Box<dyn Error>> {
    // The file a link leads to does not exist before the first start.
    symlink("main.pid", directory.join("link"))?;
    fs::create_dir(directory.join("real"))?;
    symlink("real", directory.join("other"))?;
    for (files, accepted) in [
        ("log: {file: link}\npid_files: {main: main.pid}", false),
        (
            "log: {stderr: {file: link}}\npid_files: {supervisor: main.pid}",
            false,
        ),
        (
            "log: {stdout: {file: link}, stderr: {file: main.pid}}",
            false,
        ),
        ("log: {file: other/x}\npid_files: {main: real/x}", false),
        ("pid_files: {main: other/x, supervisor: real/x}", false),
        // A PID file replaces the link, so the log keeps its own file.
        ("log: {file: main.pid}\npid_files: {main: link}", true),
        ("log: {file: link}\npid_files: {main: other/x}", true),
    ] {
        let source = format!("version: 2\ncommand: [/bin/true]\n{files}\n");
        let parsed = crate::config::parse_bytes_at(source.as_bytes(), &directory.join("x.yml"));
        let error = parsed.err().map(|error| error.to_string());
        assert_eq!(error.is_none(), accepted, "{files}: {error:?}");
        assert!(error.is_none_or(|error| error.contains("through a symbolic link")));
    }
    Ok(())
}
