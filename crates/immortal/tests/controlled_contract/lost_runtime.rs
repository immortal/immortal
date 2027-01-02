//! A supervisor whose runtime directory was removed or moved ends with its service.
//!
//! Regression: it ran on, out of reach of every client, and the directory
//! manager started the service a second time beside it.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path};

use immortal_core::{exit::ExitClass, status::ServiceState};

use crate::control_client::{assert_status, wait_for_file, wait_for_state};
use crate::fixtures::{ChildGuard, ConfigFile, RuntimeDirectory, spawn_immortal};
use crate::{COMMAND_TIMEOUT, path_str};

/// The service gets its TERM, and a successor that already took the path keeps
/// its lock, socket, and service.
pub(crate) fn prove_a_moved_root_ends_the_supervisor(binary: &Path) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new_named("moved")?;
    // Outside the root, which is moved.
    let evidence = RuntimeDirectory::new_named("evidence")?;
    let (ready, stopped) = (
        evidence.root().join("ready"),
        evidence.root().join("stopped"),
    );
    let config = ConfigFile::new(
        "moved",
        &format!(
            "version: 2\ncommand:\n  - /bin/sh\n  - -c\n  - |\n      trap ': > \"$STOPPED\"; exit 0' TERM\n      : > \"$READY\"\n      while :; do /bin/sleep 0.05; done\nenvironment:\n  READY: '{}'\n  STOPPED: '{}'\n",
            path_str(&ready)?,
            path_str(&stopped)?,
        ),
    )?;
    let supervisor = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;
    wait_for_file(&ready, COMMAND_TIMEOUT)?;

    let moved = evidence.root().join("moved-root");
    fs::rename(runtime.root(), &moved)?;
    fs::create_dir(runtime.root())?;
    fs::set_permissions(runtime.root(), fs::Permissions::from_mode(0o755))?;
    let other = ConfigFile::new("successor", "version: 2\ncommand: [/bin/sleep, '60']\n")?;
    let mut successor = ChildGuard::new(spawn_immortal(binary, &other, runtime.service())?);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;

    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::TemporaryFailure,
        "supervisor of a moved runtime root",
    )?;
    if !stopped.exists() {
        return Err("the service was not asked to end".into());
    }
    let diagnostics = fs::read_to_string(moved.join("immortal.stderr"))?;
    if !diagnostics.contains("was removed or moved; stopping the service") {
        return Err(format!("the reason was not reported: {diagnostics:?}").into());
    }
    wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
    if successor.exited()?.is_some() {
        return Err("the successor ended with the supervisor before it".into());
    }
    Ok(())
}

/// A descriptor-tracked service is ended by its own stop hook.
pub(crate) fn prove_a_removed_directory_ends_a_tracked_service(
    binary: &Path,
) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new_named("removed")?;
    let stop = runtime.root().join("stop");
    let config = ConfigFile::new(
        "removed",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, '(while [ ! -e \"$STOP\" ]; do /bin/sleep 0.02; done) & exit 0']\nenvironment:\n  STOP: '{}'\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/sh, -c, ': > \"$STOP\"']\n    timeout_seconds: 5\n  reload:\n    command: [/bin/sh, -c, ':']\n    timeout_seconds: 5\n  lifetime_timeout_seconds: 5\n",
            path_str(&stop)?,
        ),
    )?;
    let supervisor = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;
    wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;

    fs::remove_dir_all(runtime.service())?;
    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::TemporaryFailure,
        "supervisor of a removed runtime directory",
    )?;
    if !stop.exists() || runtime.service().exists() {
        return Err("the stop hook did not run, or the directory came back".into());
    }
    Ok(())
}
