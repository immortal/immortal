//! Jobs that finish at once, and a definition repaired after a logger typo.
//!
//! Regressions: a job with `exit_when_done: true` ran again at every scan, a
//! job faster than the status poll was reported as `lifecycle deadline
//! exceeded`, a service that required such a job was skipped without a word,
//! and a definition whose logger could not start could not be replaced because
//! its supervisor ignored halt.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path};

use immortal_core::{
    process::{ProcessBrokerEndpoint, start_process_broker},
    reconcile::LaunchConcurrency,
    status::ServiceState,
};
use immortaldir::cli::actions::{ActionError, ReconcileAction as DirectoryAction, reconcile};
use tokio::runtime::Builder;

use super::services::{halt_if_present, wait_for_ready_command, wait_for_service_state};

const SERVICES: [&str; 3] = ["after", "job", "typo"];

pub(super) fn prove_finished_jobs(root: &Path) -> Result<(), Box<dyn Error>> {
    let definitions = root.join("job-definitions");
    let runtime = root.join("job-runtime");
    for (directory, mode) in [(&definitions, 0o755), (&runtime, 0o700)] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    // Brokers are created before any Tokio runtime exists.
    let passes = [
        start_process_broker()?,
        start_process_broker()?,
        start_process_broker()?,
    ];
    let tokio = Builder::new_current_thread().enable_all().build()?;
    let result = tokio.block_on(run(&definitions, &runtime, passes));
    let cleanup = tokio.block_on(async {
        let mut first_failure = Ok(());
        for name in SERVICES {
            let halted = halt_if_present(&runtime, name).await;
            if first_failure.is_ok() {
                first_failure = halted;
            }
        }
        first_failure
    });
    result.and(cleanup)
}

async fn run(
    definitions: &Path,
    runtime: &Path,
    passes: [ProcessBrokerEndpoint; 3],
) -> Result<(), Box<dyn Error>> {
    let [first, second, third] = passes;
    let runs = definitions
        .parent()
        .ok_or("definitions have no parent")?
        .join("job-runs");
    fs::write(
        definitions.join("job.yml"),
        format!(
            "version: 2\ncommand: [/bin/sh, -c, 'echo run >> \"{}\"']\nrestart:\n  policy: on-failure\n  exit_when_done: true\n",
            runs.display()
        ),
    )?;
    fs::write(
        definitions.join("after.yml"),
        "version: 2\ncommand: [/bin/sleep, '30']\nrequires: [job]\n",
    )?;
    let typo = definitions.join("typo.yml");
    fs::write(
        &typo,
        "version: 2\ncommand: [/bin/sleep, '30']\nlogger: [/nonexistent/logger]\n",
    )?;

    let action = action(definitions, runtime)?;
    match reconcile::execute_with_endpoint(&action, Some(first)).await {
        Err(ActionError::Partial(failures))
            if failures.len() == 1
                && failures
                    .iter()
                    .all(|failure| failure.to_string().contains("`typo`")) => {}
        outcome => return Err(format!("expected only `typo` to fail: {outcome:?}").into()),
    }
    wait_for_service_state(runtime, "job", ServiceState::Down).await?;
    wait_for_ready_command(runtime, "after", "30").await?;
    wait_for_service_state(runtime, "typo", ServiceState::Initializing).await?;

    fs::write(
        &typo,
        "version: 2\ncommand: [/bin/sleep, '29']\nlogger: [/bin/cat]\n",
    )?;
    reconcile::execute_with_endpoint(&action, Some(second)).await?;
    wait_for_ready_command(runtime, "typo", "29").await?;

    reconcile::execute_with_endpoint(&action, Some(third)).await?;
    let recorded = fs::read_to_string(&runs)?;
    if recorded != "run\n" {
        return Err(format!("a finished job ran more than once: {recorded:?}").into());
    }
    Ok(())
}

fn action(definitions: &Path, runtime: &Path) -> Result<DirectoryAction, Box<dyn Error>> {
    Ok(DirectoryAction {
        directory: definitions.to_path_buf(),
        runtime_directory: runtime.to_path_buf(),
        scan_interval_seconds: 1,
        supervisor_binary: std::env::current_exe()?,
        launch_concurrency: LaunchConcurrency::new(8)?,
        once: true,
        dry_run: false,
    })
}
