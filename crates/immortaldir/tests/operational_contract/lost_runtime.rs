//! A runtime root that was moved away while its supervisors ran.
//!
//! Regression: the next manager found the new root empty and started every
//! service a second time, beside the copies nobody could reach any more.

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};

use immortal_core::process::ProcessBrokerEndpoint;
use immortaldir::cli::actions::{ReconcileAction as DirectoryAction, reconcile};
use tokio::time::sleep;

use super::{
    DEADLINE,
    lost_supervisors::{is_running, sleep_definition},
    services::{service_status, wait_for_ready_command},
};

pub(super) async fn prove_one_copy_after_the_root_moved(
    action: &DirectoryAction,
    pass: &mut impl FnMut() -> Result<ProcessBrokerEndpoint, &'static str>,
) -> Result<(), Box<dyn Error>> {
    let runtime = &action.runtime_directory;
    sleep_definition(&action.directory, "moved", "30")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "moved", "30").await?;
    let old = processes(action).await?;

    fs::rename(runtime, runtime.with_file_name("lost-runtime-moved"))?;
    fs::create_dir(runtime)?;
    fs::set_permissions(runtime, fs::Permissions::from_mode(0o700))?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "moved", "30").await?;
    let new = processes(action).await?;

    let deadline = Instant::now() + DEADLINE;
    while is_running(old.0)? || is_running(old.1)? {
        if Instant::now() >= deadline {
            return Err("the service of the moved root still runs beside its successor".into());
        }
        sleep(Duration::from_millis(20)).await;
    }
    wait_for_ready_command(runtime, "moved", "30").await?;
    if processes(action).await? != new || old.0 == new.0 {
        return Err("the successor did not outlive the supervisor before it".into());
    }
    Ok(())
}

/// The supervisor and the service process of `moved`.
async fn processes(action: &DirectoryAction) -> Result<(u32, u32), Box<dyn Error>> {
    let status = service_status(&action.runtime_directory, "moved")
        .await?
        .1
        .status
        .ok_or("the supervisor published no status")?;
    Ok((
        status.supervisor_pid.ok_or("no supervisor PID")?,
        status.main_pid.ok_or("no service PID")?,
    ))
}
