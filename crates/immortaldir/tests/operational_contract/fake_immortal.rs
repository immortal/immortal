//! The supervisor launcher that the manager under test starts in place of
//! `immortal`.
//!
//! It also proves the order of the launches: the independent ones overlap, and
//! the dependent one comes after them.

use std::{
    error::Error,
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use immortal_core::{
    config::parse_file,
    executor::{DaemonRunOutcome, SupervisorOrigin, run_daemon},
};

use super::DEADLINE;

pub(super) fn run_fake_immortal(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let config_path = arguments.get(2).ok_or("missing fake config path")?;
    if arguments.get(3).map(String::as_str) != Some("--control-dir") {
        return Err("missing fake control-dir option".into());
    }
    let control = arguments.get(4).ok_or("missing fake control directory")?;
    if Path::new(control)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("launch-failure")
    {
        return Err("injected supervisor launcher failure".into());
    }
    let origin = match arguments.get(5).map(String::as_str) {
        Some("--managed") => SupervisorOrigin::Manager,
        None => SupervisorOrigin::Operator,
        Some(other) => return Err(format!("unexpected launcher option {other}").into()),
    };
    prove_parallel_launcher(Path::new(control))?;
    prove_dependency_gate(Path::new(control))?;
    let config = parse_file(Path::new(config_path))?;
    match run_daemon(&config, Some(Path::new(control)), origin)? {
        DaemonRunOutcome::Parent | DaemonRunOutcome::Daemon(_) => Ok(()),
    }
}

fn prove_dependency_gate(control: &Path) -> Result<(), Box<dyn Error>> {
    if control.file_name().and_then(|name| name.to_str()) != Some("dependent") {
        return Ok(());
    }
    let root = control
        .parent()
        .and_then(Path::parent)
        .ok_or("dependent control directory has no test root")?;
    if ["parallel-a", "parallel-b"]
        .into_iter()
        .all(|name| root.join(format!(".{name}-service")).exists())
    {
        Ok(())
    } else {
        Err("dependent launcher ran before its requirements started".into())
    }
}

fn prove_parallel_launcher(control: &Path) -> Result<(), Box<dyn Error>> {
    let Some(name) = control.file_name().and_then(|name| name.to_str()) else {
        return Err("fake control directory has no UTF-8 service name".into());
    };
    let sibling = match name {
        "parallel-a" => "parallel-b",
        "parallel-b" => "parallel-a",
        _ => return Ok(()),
    };
    let root = control
        .parent()
        .and_then(Path::parent)
        .ok_or("fake control directory has no test root")?;
    fs::write(root.join(format!(".{name}-launching")), b"")?;
    let sibling_marker = root.join(format!(".{sibling}-launching"));
    let deadline = Instant::now() + DEADLINE;
    while !sibling_marker.exists() {
        if Instant::now() >= deadline {
            return Err("independent supervisor launchers did not overlap".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
