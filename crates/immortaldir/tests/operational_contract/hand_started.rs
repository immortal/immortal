//! Disabling a service beside supervisors of either origin.
//!
//! Regression: only the records told who had started a supervisor, and they may
//! be missing, older, or of the supervisor before it. A service that the manager
//! had launched then outlived being disabled, and one that an operator ran was
//! stopped. Each case leaves one such state behind, disables the service, and
//! looks at what one pass does.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use immortal_core::{
    config::ServiceConfig,
    control::Operation,
    process::{
        ProcessBrokerEndpoint, ProcessId, ProcessSignal, SignalTarget, signal, start_process_broker,
    },
    reconcile::{DefinitionSnapshots, LaunchConcurrency},
    runtime::supervisor_is_active,
    status::{ServiceState, StatusSnapshot},
};
use immortaldir::cli::actions::{ReconcileAction as DirectoryAction, reconcile};
use tokio::{
    runtime::Builder,
    time::{Duration, Instant, sleep},
};

use super::{
    DEADLINE,
    services::{
        halt_if_present, service_status, set_desired_state, wait_for_ready_command,
        wait_for_service_absence, wait_for_service_state,
    },
};

const SERVICES: [&str; 11] = [
    "recorded",
    "unrecorded",
    "older-same",
    "older-other",
    "same-command",
    "damaged",
    "adopted",
    "unsettled",
    "socketless",
    "old-name",
    "new-name",
];

pub(super) fn prove_hand_started_supervisors(root: &Path) -> Result<(), Box<dyn Error>> {
    let definitions = root.join("hand-definitions");
    let runtime = root.join("hand-runtime");
    for (directory, mode) in [(&definitions, 0o755), (&runtime, 0o700)] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    // Brokers are created before any Tokio runtime exists.
    let mut brokers = Vec::new();
    for _pass in 0..34 {
        brokers.push(start_process_broker()?);
    }
    let mut contract = Contract {
        action: DirectoryAction {
            directory: definitions,
            runtime_directory: runtime.clone(),
            scan_interval_seconds: 1,
            supervisor_binary: std::env::current_exe()?,
            launch_concurrency: LaunchConcurrency::new(2)?,
            once: true,
            dry_run: false,
        },
        brokers,
    };
    let tokio = Builder::new_current_thread().enable_all().build()?;
    let result = tokio.block_on(contract.run());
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

struct Contract {
    action: DirectoryAction,
    brokers: Vec<ProcessBrokerEndpoint>,
}

impl Contract {
    async fn run(&mut self) -> Result<(), Box<dyn Error>> {
        self.prove_managed_ones_are_stopped().await?;
        self.prove_hand_started_ones_are_kept().await?;
        self.prove_an_unsettled_stop_is_made_good().await?;
        self.prove_a_lost_socket_is_no_success().await?;
        self.prove_a_renamed_one_runs_once().await
    }

    async fn prove_managed_ones_are_stopped(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("recorded", "27").await?;
        self.disable_and_pass("recorded", "27").await?;
        self.expect("recorded", false).await?;

        // The manager ended before a launch whose record it could not publish.
        self.launch("unrecorded", "27").await?;
        for kind in ["applied", "launch"] {
            fs::remove_file(self.record("unrecorded", kind))?;
        }
        self.disable_and_pass("unrecorded", "27").await?;
        self.expect("unrecorded", false).await?;

        // The manager is killed after the launch of a service that was disabled
        // before, and has not recorded it yet.
        for (name, seconds) in [("older-same", "27"), ("older-other", "26")] {
            self.launch(name, "27").await?;
            self.disable_and_pass(name, "27").await?;
            self.expect(name, false).await?;
            self.define(name, seconds, true)?;
            self.pass().await?;
            wait_for_ready_command(&self.action.runtime_directory, name, seconds).await?;
            fs::remove_file(self.record(name, "applied"))?;
            self.disable_and_pass(name, seconds).await?;
            self.expect(name, false).await?;
        }
        // It finds only the launch then, because the older record is gone before
        // the launch is made, as one that fails shows.
        let snapshots = DefinitionSnapshots::open(&self.action.runtime_directory)?;
        let mut disabled = ServiceConfig::for_command(vec!["/bin/sleep".to_owned()])?;
        disabled.enabled = false;
        snapshots.record_applied("launch-failure", &disabled)?;
        self.define("launch-failure", "27", true)?;
        if self.pass().await.is_ok() {
            return Err("an injected launcher failure was not reported".into());
        }
        if snapshots.load_applied("launch-failure")?.is_some() {
            return Err("a launched service is still recorded as disabled".into());
        }
        self.disable_and_pass("launch-failure", "27").await
    }

    async fn prove_hand_started_ones_are_kept(&mut self) -> Result<(), Box<dyn Error>> {
        // A record of the supervisor before it, with the same command.
        for name in ["same-command", "damaged"] {
            self.launch(name, "27").await?;
            set_desired_state(&self.action.runtime_directory, name, Operation::Halt).await?;
            wait_for_service_absence(&self.action.runtime_directory, name).await?;
            self.start_by_hand(name).await?;
            if name == "damaged" {
                fs::write(self.record(name, "applied"), "command: [")?;
            }
            self.disable_and_pass(name, "27").await?;
            self.expect(name, true).await?;
        }
        // Kept by the definition while that was enabled.
        self.start_by_hand("adopted").await?;
        self.define("adopted", "27", true)?;
        self.pass().await?;
        self.disable_and_pass("adopted", "27").await?;
        self.expect("adopted", true).await?;
        // No later pass changes its mind.
        self.pass().await?;
        for name in ["same-command", "damaged", "adopted"] {
            self.expect(name, true).await?;
        }
        // Enabled again, the definition takes the service over.
        self.launch("adopted", "27").await?;
        self.disable_and_pass("adopted", "27").await?;
        self.expect("adopted", false).await
    }

    /// The manager was killed while it waited for the answer to a stop, which
    /// was carried out. Enabling the service again looked like no change.
    async fn prove_an_unsettled_stop_is_made_good(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("unsettled", "27").await?;
        let enabled = fs::read(self.record("unsettled", "applied"))?;
        self.disable_and_pass("unsettled", "27").await?;
        self.expect("unsettled", false).await?;
        if self.record("unsettled", "stop").exists() {
            return Err("a stop that was answered is still noted".into());
        }
        let applied = self.record("unsettled", "applied");
        fs::copy(&applied, self.record("unsettled", "stop"))?;
        fs::write(&applied, enabled)?;
        self.launch("unsettled", "27").await?;
        if self.record("unsettled", "stop").exists() {
            return Err("a stop made good is still noted".into());
        }
        Ok(())
    }

    async fn prove_a_lost_socket_is_no_success(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("socketless", "27").await?;
        let directory = self.action.runtime_directory.join("socketless");
        let supervisor = self
            .status("socketless")
            .await?
            .supervisor_pid
            .ok_or("the supervisor published no PID")?;
        fs::remove_file(directory.join("immortal.sock"))?;
        let passed = self.disable_and_pass("socketless", "27").await;
        let supervisor = ProcessId::try_from(i32::try_from(supervisor)?)?;
        signal(SignalTarget::Process(supervisor), ProcessSignal::Terminate)?;
        let deadline = Instant::now() + DEADLINE;
        while supervisor_is_active(&directory)? {
            if Instant::now() >= deadline {
                return Err("the supervisor without a socket did not end".into());
            }
            sleep(Duration::from_millis(10)).await;
        }
        if passed.is_ok() {
            return Err("a disabled service kept running and the pass succeeded".into());
        }
        self.pass().await
    }

    /// The old definition names another command than the one that runs.
    async fn prove_a_renamed_one_runs_once(&mut self) -> Result<(), Box<dyn Error>> {
        self.define("old-name", "26", false)?;
        self.start_by_hand("old-name").await?;
        self.pass().await?;
        fs::remove_file(self.action.directory.join("old-name.yml"))?;
        self.define("new-name", "27", true)?;
        let passed = self.pass().await;
        if supervisor_is_active(&self.action.runtime_directory.join("new-name"))? {
            return Err("a renamed service ran twice".into());
        }
        if passed.is_ok() {
            return Err("a withheld service was not reported".into());
        }
        // The deletion is confirmed, and the new name starts.
        self.pass().await?;
        wait_for_ready_command(&self.action.runtime_directory, "new-name", "27").await?;
        wait_for_service_absence(&self.action.runtime_directory, "old-name").await
    }

    fn record(&self, name: &str, kind: &str) -> std::path::PathBuf {
        self.action
            .runtime_directory
            .join(format!(".definitions/{name}.{kind}.yml"))
    }

    fn define(&self, name: &str, seconds: &str, enabled: bool) -> std::io::Result<()> {
        fs::write(
            self.action.directory.join(format!("{name}.yml")),
            format!("version: 2\nenabled: {enabled}\ncommand: [/bin/sleep, '{seconds}']\n"),
        )
    }

    async fn pass(&mut self) -> Result<(), Box<dyn Error>> {
        let broker = self.brokers.pop().ok_or("too few brokers")?;
        reconcile::execute_with_endpoint(&self.action, Some(broker)).await?;
        Ok(())
    }

    async fn launch(&mut self, name: &str, seconds: &str) -> Result<(), Box<dyn Error>> {
        self.define(name, seconds, true)?;
        self.pass().await?;
        wait_for_ready_command(&self.action.runtime_directory, name, seconds).await?;
        if !self.status(name).await?.managed {
            return Err(format!("`{name}` does not say that the manager launched it").into());
        }
        Ok(())
    }

    async fn disable_and_pass(&mut self, name: &str, seconds: &str) -> Result<(), Box<dyn Error>> {
        self.define(name, seconds, false)?;
        self.pass().await
    }

    async fn start_by_hand(&self, name: &str) -> Result<(), Box<dyn Error>> {
        let config = self.action.runtime_directory.with_file_name("hand.yml");
        fs::write(&config, "version: 2\ncommand: [/bin/sleep, '27']\n")?;
        let started = Command::new(&self.action.supervisor_binary)
            .arg("--config")
            .arg(config)
            .arg("--control-dir")
            .arg(self.action.runtime_directory.join(name))
            .status()?;
        if !started.success() {
            return Err(format!("the supervisor started by hand ended with {started}").into());
        }
        wait_for_ready_command(&self.action.runtime_directory, name, "27").await
    }

    async fn status(&self, name: &str) -> Result<StatusSnapshot, Box<dyn Error>> {
        service_status(&self.action.runtime_directory, name)
            .await?
            .1
            .status
            .ok_or_else(|| format!("`{name}` published no status").into())
    }

    async fn expect(&self, name: &str, running: bool) -> Result<(), Box<dyn Error>> {
        let state = if running {
            ServiceState::Ready
        } else {
            ServiceState::Down
        };
        // It is settled when the pass returns, so a wrong state is no race.
        let status = self.status(name).await?;
        if status.state != state || status.managed == running {
            return Err(format!(
                "`{name}` is {:?}, managed {}, and not {state:?}",
                status.state, status.managed
            )
            .into());
        }
        wait_for_service_state(&self.action.runtime_directory, name, state).await
    }
}
