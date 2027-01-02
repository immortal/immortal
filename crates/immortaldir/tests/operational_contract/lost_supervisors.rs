//! Supervisors that were killed, and a manager that ended before its record.
//!
//! Regressions: a supervisor ended by `SIGKILL` left its socket, so its service
//! was never launched again and could be neither changed nor deleted; a change
//! or a deletion made after an unrecorded launch was ignored for good; and
//! disabling a service that had given up failed after a full deadline.

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use immortal_core::{
    control::Operation,
    process::{
        ProcessBrokerEndpoint, ProcessId, ProcessSignal, SignalTarget, signal, start_process_broker,
    },
    reconcile::{DefinitionSnapshots, LaunchConcurrency},
    runtime::{discover, supervisor_is_active},
    status::ServiceState,
};
use immortaldir::cli::actions::{ReconcileAction as DirectoryAction, reconcile};
use tokio::{runtime::Builder, time::sleep};

use super::{
    DEADLINE,
    lost_runtime::prove_one_copy_after_the_root_moved,
    services::{
        halt_if_present, service_status, set_desired_state, wait_for_ready_command,
        wait_for_service_absence, wait_for_service_state,
    },
};

const SERVICES: [&str; 6] = ["api", "other", "gone", "hand", "needed", "moved"];

pub(super) fn prove_lost_supervisors(root: &Path) -> Result<(), Box<dyn Error>> {
    let definitions = root.join("lost-definitions");
    let runtime = root.join("lost-runtime");
    for (directory, mode) in [(&definitions, 0o755), (&runtime, 0o700)] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    // Brokers are created before any Tokio runtime exists.
    let mut passes = Vec::new();
    for _pass in 0..19 {
        passes.push(start_process_broker()?);
    }
    let tokio = Builder::new_current_thread().enable_all().build()?;
    let result = tokio.block_on(run(&definitions, &runtime, passes));
    let cleanup = tokio.block_on(async {
        let mut first_failure = Ok(());
        for name in SERVICES {
            if supervisor_is_active(&runtime.join(name))? {
                let halted = halt_if_present(&runtime, name).await;
                if first_failure.is_ok() {
                    first_failure = halted;
                }
            }
        }
        first_failure
    });
    result.and(cleanup)
}

async fn run(
    definitions: &Path,
    runtime: &Path,
    passes: Vec<ProcessBrokerEndpoint>,
) -> Result<(), Box<dyn Error>> {
    let mut passes = passes.into_iter();
    let mut pass = || passes.next().ok_or("too few brokers for the passes");
    let action = DirectoryAction {
        directory: definitions.to_path_buf(),
        runtime_directory: runtime.to_path_buf(),
        scan_interval_seconds: 1,
        supervisor_binary: std::env::current_exe()?,
        launch_concurrency: LaunchConcurrency::new(8)?,
        once: true,
        dry_run: false,
    };
    for name in ["api", "other", "gone"] {
        sleep_definition(definitions, name, "30")?;
    }
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;

    // Killed supervisors: one is launched again with its changed definition,
    // one whose definition is deleted is forgotten.
    kill_supervisor(runtime, "api").await?;
    kill_supervisor(runtime, "gone").await?;
    sleep_definition(definitions, "api", "29")?;
    fs::remove_file(definitions.join("gone.yml"))?;
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "api", "29").await?;
    if supervisor_is_active(&runtime.join("gone"))? {
        return Err("a service was launched while its deletion was confirmed".into());
    }
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;
    if DefinitionSnapshots::open(runtime)?
        .load_applied("gone")?
        .is_some()
    {
        return Err("a deleted service with a killed supervisor was kept".into());
    }
    if discover(runtime)?.services.contains_key("gone") {
        return Err("the socket of a deleted service was left behind".into());
    }

    // A manager that ended before recording its launches.
    for name in ["api", "other"] {
        fs::remove_file(
            runtime
                .join(".definitions")
                .join(format!("{name}.applied.yml")),
        )?;
    }
    sleep_definition(definitions, "api", "28")?;
    fs::remove_file(definitions.join("other.yml"))?;
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "api", "28").await?;
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;
    wait_for_service_absence(runtime, "other").await?;

    // A service that gave up is disabled at once.
    let failing =
        "version: 2\ncommand: [/usr/bin/false]\nrestart:\n  limits:\n    max_retries: 0\n";
    fs::write(definitions.join("api.yml"), failing)?;
    let given_up = reconcile::execute_with_endpoint(&action, Some(pass()?)).await;
    wait_for_service_state(runtime, "api", ServiceState::Failed)
        .await
        .map_err(|error| format!("{error}; the pass ended with {given_up:?}"))?;
    fs::write(
        definitions.join("api.yml"),
        format!("{failing}enabled: false\n"),
    )?;
    reconcile::execute_with_endpoint(&action, Some(pass()?)).await?;

    prove_supervisors_started_by_hand(&action, &mut pass).await?;
    prove_a_change_waits_before_its_requirement(&action, &mut pass).await?;
    prove_one_copy_after_the_root_moved(&action, &mut pass).await
}

pub(super) fn sleep_definition(
    definitions: &Path,
    name: &str,
    seconds: &str,
) -> std::io::Result<()> {
    fs::write(
        definitions.join(format!("{name}.yml")),
        format!("version: 2\ncommand: [/bin/sleep, '{seconds}']\n"),
    )
}

/// End a supervisor the way the out-of-memory killer does, and wait until its
/// lock is free. Its service must have ended by then, or a new supervisor would
/// run a second copy beside it.
async fn kill_supervisor(runtime: &Path, name: &str) -> Result<(), Box<dyn Error>> {
    let status = service_status(runtime, name)
        .await?
        .1
        .status
        .ok_or("the supervisor published no status")?;
    let supervisor = status
        .supervisor_pid
        .ok_or("the supervisor published no PID")?;
    let service = status.main_pid.ok_or("the service has no PID")?;
    let supervisor = ProcessId::try_from(i32::try_from(supervisor)?)?;
    signal(SignalTarget::Process(supervisor), ProcessSignal::Kill)?;
    let deadline = Instant::now() + DEADLINE;
    while supervisor_is_active(&runtime.join(name))? {
        if Instant::now() >= deadline {
            return Err(format!("killed supervisor of `{name}` kept its lock").into());
        }
        sleep(Duration::from_millis(10)).await;
    }
    if is_running(service)? {
        return Err(format!("`{name}` outlived the lock of its supervisor").into());
    }
    Ok(())
}

/// Whether the process exists and is not only waiting to be reaped.
pub(super) fn is_running(process: u32) -> std::io::Result<bool> {
    let state = Command::new("ps")
        .args(["-o", "stat=", "-p", &process.to_string()])
        .output()?
        .stdout;
    let state = String::from_utf8_lossy(&state);
    Ok(!state.trim().is_empty() && !state.trim().starts_with('Z'))
}

/// A supervisor without any record: the same command is kept and another one is
/// replaced, but under a disabled definition it is the operator's own.
async fn prove_supervisors_started_by_hand(
    action: &DirectoryAction,
    pass: &mut impl FnMut() -> Result<ProcessBrokerEndpoint, &'static str>,
) -> Result<(), Box<dyn Error>> {
    let (definitions, runtime) = (&action.directory, &action.runtime_directory);
    fs::remove_file(definitions.join("api.yml"))?;
    sleep_definition(definitions, "hand", "30")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "hand", "30").await?;
    let before = supervisor_pid(runtime, "hand").await?;

    forget(runtime, "hand")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    if supervisor_pid(runtime, "hand").await? != before {
        return Err("a supervisor already running the definition was replaced".into());
    }

    forget(runtime, "hand")?;
    sleep_definition(definitions, "hand", "29")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "hand", "29").await?;

    // The records describe the supervisor before this one.
    set_desired_state(runtime, "hand", Operation::Halt).await?;
    wait_for_service_absence(runtime, "hand").await?;
    let by_hand = runtime.with_file_name("by-hand.yml");
    fs::write(&by_hand, "version: 2\ncommand: [/bin/sleep, '27']\n")?;
    start_by_hand(action, &by_hand).await?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "hand", "29").await?;

    // A damaged record tells nothing, and costs no more than a replacement.
    fs::write(runtime.join(".definitions/hand.applied.yml"), "command: [")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_ready_command(runtime, "hand", "29").await?;

    // What the manager launched is stopped once it is disabled.
    fs::write(
        definitions.join("hand.yml"),
        "version: 2\nenabled: false\ncommand: [/bin/sleep, '29']\n",
    )?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    wait_for_service_state(runtime, "hand", ServiceState::Down).await?;

    // Regression: what an operator starts while it is disabled was stopped.
    set_desired_state(runtime, "hand", Operation::Halt).await?;
    wait_for_service_absence(runtime, "hand").await?;
    start_by_hand(action, &by_hand).await?;
    let before = supervisor_pid(runtime, "hand").await?;
    for _ in 0..2 {
        reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
        wait_for_ready_command(runtime, "hand", "27").await?;
    }
    if supervisor_pid(runtime, "hand").await? != before {
        return Err("a disabled service started by hand was replaced".into());
    }
    Ok(())
}

/// Start a supervisor for `hand` without the manager, running `config`.
async fn start_by_hand(action: &DirectoryAction, config: &Path) -> Result<(), Box<dyn Error>> {
    let started = Command::new(&action.supervisor_binary)
        .arg("--config")
        .arg(config)
        .arg("--control-dir")
        .arg(action.runtime_directory.join("hand"))
        .status()?;
    if !started.success() {
        return Err(format!("the supervisor started by hand ended with {started}").into());
    }
    wait_for_ready_command(&action.runtime_directory, "hand", "27").await
}

/// A changed service an operator stopped only waits; whether its requirement is
/// ready does not matter until it may start.
async fn prove_a_change_waits_before_its_requirement(
    action: &DirectoryAction,
    pass: &mut impl FnMut() -> Result<ProcessBrokerEndpoint, &'static str>,
) -> Result<(), Box<dyn Error>> {
    let (definitions, runtime) = (&action.directory, &action.runtime_directory);
    sleep_definition(definitions, "needed", "30")?;
    sleep_definition(definitions, "hand", "30")?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    for name in ["needed", "hand"] {
        wait_for_ready_command(runtime, name, "30").await?;
        set_desired_state(runtime, name, Operation::Stop).await?;
        wait_for_service_state(runtime, name, ServiceState::Down).await?;
    }
    fs::write(
        definitions.join("hand.yml"),
        "version: 2\ncommand: [/bin/sleep, '28']\nrequires: [needed]\n",
    )?;
    reconcile::execute_with_endpoint(action, Some(pass()?)).await?;
    Ok(())
}

/// Remove every record of what the manager launched. An adopted supervisor has
/// an applied record only.
fn forget(runtime: &Path, name: &str) -> std::io::Result<()> {
    let records = runtime.join(".definitions");
    fs::remove_file(records.join(format!("{name}.applied.yml")))?;
    match fs::remove_file(records.join(format!("{name}.launch.yml"))) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _removed => Ok(()),
    }
}

async fn supervisor_pid(runtime: &Path, name: &str) -> Result<u32, Box<dyn Error>> {
    service_status(runtime, name)
        .await?
        .1
        .status
        .and_then(|status| status.supervisor_pid)
        .ok_or_else(|| "the supervisor published no PID".into())
}
