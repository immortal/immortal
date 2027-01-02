//! Disabling a service beside supervisors of every ownership.
//!
//! Regression: only the records told who had started a supervisor, and they may
//! be missing, older, or of the supervisor before it. A service that the manager
//! had launched then outlived being disabled, and one that an operator ran was
//! stopped. Each case leaves the records in one such state, as a manager that
//! was killed does, and looks at what one pass of a new manager makes of it.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use immortal_core::{
    control::{CONTROL_IO_TIMEOUT, Operation},
    process::{
        ProcessBrokerEndpoint, ProcessId, ProcessSignal, SignalTarget, signal, start_process_broker,
    },
    reconcile::LaunchConcurrency,
    runtime::supervisor_is_active,
    status::{Ownership, ServiceState, StatusSnapshot},
};
use immortaldir::cli::actions::{ActionError, ReconcileAction as DirectoryAction, reconcile};
use tokio::{
    runtime::Builder,
    time::{Duration, Instant, sleep},
};

use super::{
    DEADLINE,
    processes::TestProcess,
    services::{
        halt_if_present, service_status, set_desired_state, wait_for_ready_command,
        wait_for_service_absence, wait_for_service_state,
    },
};

const SERVICES: [&str; 28] = [
    "first-scan",
    "torn",
    "shadow",
    "shadow-new",
    "unwritten",
    "unwritten-new",
    "unremembered",
    "taken-first",
    "taken-second",
    "reclaimed",
    "slot",
    "slot-new",
    "recorded",
    "unrecorded",
    "older-same",
    "older-other",
    "same-command",
    "damaged",
    "adopted",
    "edited",
    "unsettled",
    "refusing",
    "frozen",
    "socketless",
    "old-name",
    "new-name",
    "old-mute",
    "new-mute",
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
    for _pass in 0..70 {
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
        self.prove_a_stopped_service_without_records_waits().await?;
        self.prove_a_failed_applied_write_preserves_the_observed_command()
            .await?;
        self.prove_one_started_in_an_empty_slot_is_recorded()
            .await?;
        self.prove_launched_ones_are_stopped().await?;
        self.prove_hand_started_ones_are_kept().await?;
        self.prove_a_released_one_is_kept().await?;
        self.prove_one_started_during_its_stop_is_kept().await?;
        self.prove_an_unrecorded_disable_is_undone().await?;
        self.prove_a_failed_stop_is_repeated().await?;
        self.prove_an_unanswered_look_changes_nothing().await?;
        self.prove_a_damaged_record_starts_nothing().await?;
        self.prove_a_successor_is_no_successful_start().await?;
        self.prove_a_lost_socket_is_no_success().await?;
        self.prove_a_renamed_one_runs_once().await?;
        self.prove_a_renamed_one_without_a_socket_runs_once()
            .await?;
        self.prove_what_was_started_by_hand_is_recognized().await
    }

    /// Regression: a disabled service without a supervisor was remembered as
    /// settled, so one started by hand later was never recorded, and ran twice
    /// once its definition was renamed while no manager ran.
    async fn prove_one_started_in_an_empty_slot_is_recorded(
        &mut self,
    ) -> Result<(), Box<dyn Error>> {
        self.define("slot", "27", false)?;
        // Starts follow the stops of a scan, so this one shows that it is done.
        self.define("first-scan", "27", true)?;
        let runtime = self.action.runtime_directory.clone();
        let mut manager = TestProcess::spawn_manager(
            &self.action.supervisor_binary,
            &self.action.directory,
            &runtime,
        )?;
        let first = self.record("first-scan", "applied");
        wait_until("the first scan", || first.exists()).await?;
        self.start_by_hand("slot").await?;
        // Writing the same definition again prompts the next scan.
        self.define("slot", "27", false)?;
        let applied = self.record("slot", "applied");
        let recorded = wait_until("a record of `slot`", || applied.exists()).await;
        manager.terminate()?;
        recorded?;

        fs::remove_file(self.action.directory.join("slot.yml"))?;
        self.define("slot-new", "27", true)?;
        expect_failure(self.pass().await, "slot-new")?;
        if supervisor_is_active(&runtime.join("slot-new"))? {
            return Err("a service started by hand ran twice after a rename".into());
        }
        self.pass().await?;
        wait_for_ready_command(&runtime, "slot-new", "27").await
    }

    async fn prove_launched_ones_are_stopped(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("recorded", "27").await?;
        self.disable_and_pass("recorded", "27").await?;
        self.expect_stopped("recorded").await?;

        // Nothing of the launch could be recorded.
        self.launch("unrecorded", "27").await?;
        for kind in ["applied", "launch"] {
            fs::remove_file(self.record("unrecorded", kind))?;
        }
        self.disable_and_pass("unrecorded", "27").await?;
        self.expect_stopped("unrecorded").await?;

        // It had been disabled before, and only that is recorded.
        for (name, seconds) in [("older-same", "27"), ("older-other", "26")] {
            self.launch(name, "27").await?;
            self.disable_and_pass(name, "27").await?;
            self.expect_stopped(name).await?;
            let applied = self.record(name, "applied");
            let disabled = fs::read(&applied)?;
            self.launch(name, seconds).await?;
            fs::write(&applied, &disabled)?;
            let launched = self.status(name).await?.supervisor_pid;
            self.pass().await?;
            if self.status(name).await?.supervisor_pid != launched {
                return Err(format!("`{name}` was replaced for an older record").into());
            }
            fs::write(&applied, &disabled)?;
            self.disable_and_pass(name, seconds).await?;
            self.expect_stopped(name).await?;
        }
        Ok(())
    }

    async fn prove_hand_started_ones_are_kept(&mut self) -> Result<(), Box<dyn Error>> {
        // The record is of the supervisor before it, with the same command.
        for name in ["same-command", "damaged"] {
            self.launch(name, "27").await?;
            set_desired_state(&self.action.runtime_directory, name, Operation::Halt).await?;
            wait_for_service_absence(&self.action.runtime_directory, name).await?;
            self.start_by_hand(name).await?;
            if name == "damaged" {
                fs::write(self.record(name, "applied"), "command: [")?;
            }
            self.disable_and_keep(name, Ownership::Operator).await?;
        }
        // An enabled definition had taken it over.
        self.start_by_hand("adopted").await?;
        self.define("adopted", "27", true)?;
        self.pass().await?;
        if !self.record("adopted", "applied").exists() {
            return Err("a supervisor running the definition was not adopted".into());
        }
        self.disable_and_keep("adopted", Ownership::Operator)
            .await?;
        // Enabled again, the definition replaces it.
        self.launch("adopted", "27").await?;
        self.disable_and_pass("adopted", "27").await?;
        self.expect_stopped("adopted").await
    }

    /// Regression: a command changed in the edit that disabled the service made
    /// a later start by an operator look like the run that had to be stopped.
    async fn prove_a_released_one_is_kept(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("edited", "27").await?;
        // An operator who stops and starts an enabled service changes nothing.
        for (operation, state) in [
            (Operation::Stop, ServiceState::Down),
            (Operation::Start, ServiceState::Ready),
        ] {
            set_desired_state(&self.action.runtime_directory, "edited", operation).await?;
            wait_for_service_state(&self.action.runtime_directory, "edited", state).await?;
        }
        self.disable_and_pass("edited", "26").await?;
        self.expect_stopped("edited").await?;
        set_desired_state(&self.action.runtime_directory, "edited", Operation::Start).await?;
        wait_for_ready_command(&self.action.runtime_directory, "edited", "27").await?;
        self.disable_and_keep("edited", Ownership::Released).await?;
        self.launch("edited", "26").await
    }

    /// Regression: a manager was killed after its request to disable the service
    /// had been carried out. Enabling it again looked like no change.
    /// Regression: an operator started the service again while it was stopping, and
    /// the pass waited for an end that did not come, and reported a failure.
    async fn prove_one_started_during_its_stop_is_kept(&mut self) -> Result<(), Box<dyn Error>> {
        let name = "reclaimed";
        fs::write(
            self.action.directory.join("reclaimed.yml"),
            "version: 2\ncommand: [/bin/sleep, '27']\npost_exit:\n  command: [/bin/sleep, '2']\n  timeout_seconds: 10\n",
        )?;
        self.pass().await?;
        let runtime = self.action.runtime_directory.clone();
        wait_for_ready_command(&runtime, name, "27").await?;
        self.define(name, "27", false)?;
        let (passed, started) = tokio::join!(self.pass(), async {
            wait_for_ownership(&runtime, name, Ownership::Disabled).await?;
            set_desired_state(&runtime, name, Operation::Start).await
        });
        started?;
        passed?;
        wait_for_ready_command(&runtime, name, "27").await?;
        let ownership = self.status(name).await?.ownership;
        if ownership != Ownership::Released {
            return Err(format!("`{name}` was started again and is {ownership:?}").into());
        }
        Ok(())
    }

    async fn prove_an_unrecorded_disable_is_undone(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("unsettled", "27").await?;
        let runtime = &self.action.runtime_directory;
        set_desired_state(runtime, "unsettled", Operation::Disable).await?;
        wait_for_service_state(runtime, "unsettled", ServiceState::Down).await?;
        self.launch("unsettled", "27").await
    }

    /// A stop command that fails leaves the service up, which is no operator's
    /// doing, so the next pass has to ask again.
    async fn prove_a_failed_stop_is_repeated(&mut self) -> Result<(), Box<dyn Error>> {
        let root = self.action.runtime_directory.with_file_name("refusing");
        let root = root.display();
        let definition = self.action.directory.join("refusing.yml");
        let define = |enabled: bool| {
            fs::write(
                &definition,
                format!(
                    "version: 2\nenabled: {enabled}\ncommand:\n  - /bin/sh\n  - -c\n  - 'rm -f {root}.stop; (while [ ! -e {root}.stop ]; do /bin/sleep 0.05; done) & exit 0'\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/sh, -c, 'test -e {root}.slow && /bin/sleep 2; test -e {root}.allowed && : > {root}.stop']\n    timeout_seconds: 5\n  reload:\n    command: [/usr/bin/true]\n    timeout_seconds: 2\n  lifetime_timeout_seconds: 5\n"
                ),
            )
        };
        define(true)?;
        self.pass().await?;
        wait_for_service_state(
            &self.action.runtime_directory,
            "refusing",
            ServiceState::Ready,
        )
        .await?;
        define(false)?;
        let failed = self.pass().await;
        expect_failure(failed, "refusing")?;
        // Regression: while the stop command still ran, the service counted as
        // stopped; the command then failed and nobody asked again.
        fs::write(format!("{root}.slow"), b"")?;
        let runtime = self.action.runtime_directory.clone();
        let (asked, failed) = tokio::join!(
            set_desired_state(&runtime, "refusing", Operation::Disable),
            async {
                sleep(Duration::from_millis(500)).await;
                self.pass().await
            }
        );
        if asked.is_ok() {
            return Err("a failing stop command was reported as a success".into());
        }
        fs::write(format!("{root}.allowed"), b"")?;
        expect_failure(failed, "refusing")?;
        self.pass().await?;
        self.expect_stopped("refusing").await
    }

    /// Regression: a supervisor that did not answer at first sight, and did a
    /// moment later, was replaced, which started a service an operator stopped.
    async fn prove_an_unanswered_look_changes_nothing(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("frozen", "27").await?;
        let runtime = self.action.runtime_directory.clone();
        set_desired_state(&runtime, "frozen", Operation::Stop).await?;
        wait_for_service_state(&runtime, "frozen", ServiceState::Down).await?;
        let supervisor = self.status("frozen").await?.supervisor_pid;
        let process = supervisor.ok_or("the supervisor published no PID")?;
        let process = SignalTarget::Process(ProcessId::try_from(i32::try_from(process)?)?);
        self.define("frozen", "26", true)?;
        signal(process, ProcessSignal::Stop)?;
        // It answers again just after the look has timed out.
        let (passed, resumed) = tokio::join!(self.pass(), async {
            sleep(CONTROL_IO_TIMEOUT + Duration::from_millis(700)).await;
            signal(process, ProcessSignal::Continue)
        });
        resumed?;
        expect_failure(passed, "frozen")?;
        self.pass().await?;
        let after = self.status("frozen").await?;
        if after.supervisor_pid != supervisor || after.state != ServiceState::Down {
            return Err(format!("a stopped service was replaced: {after:?}").into());
        }
        Ok(())
    }

    /// Regression: nothing was known of a service with a damaged record, so an
    /// edit replaced and started it although an operator had stopped it.
    async fn prove_a_damaged_record_starts_nothing(&mut self) -> Result<(), Box<dyn Error>> {
        self.launch("torn", "27").await?;
        let runtime = self.action.runtime_directory.clone();
        set_desired_state(&runtime, "torn", Operation::Stop).await?;
        wait_for_service_state(&runtime, "torn", ServiceState::Down).await?;
        let before = self.status("torn").await?.supervisor_pid;
        fs::write(self.record("torn", "launch"), "command: [")?;
        self.define("torn", "26", true)?;
        self.pass().await?;
        let after = self.status("torn").await?;
        if after.supervisor_pid != before || after.state != ServiceState::Down {
            return Err(format!("a stopped service was replaced: {after:?}").into());
        }
        Ok(())
    }

    async fn prove_a_stopped_service_without_records_waits(
        &mut self,
    ) -> Result<(), Box<dyn Error>> {
        let name = "unremembered";
        self.launch(name, "27").await?;
        let runtime = self.action.runtime_directory.clone();
        set_desired_state(&runtime, name, Operation::Stop).await?;
        wait_for_service_state(&runtime, name, ServiceState::Down).await?;
        let before = self.status(name).await?.supervisor_pid;
        for kind in ["applied", "launch"] {
            fs::remove_file(self.record(name, kind))?;
        }
        self.define(name, "26", true)?;
        self.pass().await?;
        let after = self.status(name).await?;
        if after.supervisor_pid != before || after.state != ServiceState::Down {
            return Err(
                format!("a stopped service without records was replaced: {after:?}").into(),
            );
        }
        set_desired_state(&runtime, name, Operation::Start).await?;
        self.pass().await?;
        wait_for_ready_command(&runtime, name, "26").await
    }

    /// Regression: an operator replaced a supervisor while the pass waited for
    /// another one, and the new one was reported as the successful launch.
    async fn prove_a_successor_is_no_successful_start(&mut self) -> Result<(), Box<dyn Error>> {
        let release = self.action.runtime_directory.with_file_name("release");
        fs::write(
            self.action.directory.join("taken-first.yml"),
            format!(
                "version: 2\ncommand: [/bin/sleep, '27']\nstart_condition:\n  command: [/bin/sh, -c, 'test -e {}']\n  timeout_seconds: 2\n  backoff:\n    initial_seconds: 1\n    max_seconds: 1\n    multiplier: 2\n    jitter_percent: 0\n",
                release.display()
            ),
        )?;
        self.define("taken-second", "26", true)?;
        let broker = self.brokers.pop().ok_or("too few brokers")?;
        let runtime = self.action.runtime_directory.clone();
        let contract = &*self;
        let (passed, replaced) = tokio::join!(
            reconcile::execute_with_endpoint(&contract.action, Some(broker)),
            async {
                let applied = contract.record("taken-second", "applied");
                wait_until("the launch", || applied.exists()).await?;
                set_desired_state(&runtime, "taken-second", Operation::Halt).await?;
                wait_for_service_absence(&runtime, "taken-second").await?;
                contract.start_by_hand("taken-second").await?;
                fs::write(&release, b"")?;
                Ok::<(), Box<dyn Error>>(())
            }
        );
        replaced?;
        expect_failure(passed.map_err(Into::into), "taken-second")
    }

    /// Regression: only the command of the definition was recorded, not the one
    /// an operator had started under it, and that one ran twice after a rename.
    async fn prove_what_was_started_by_hand_is_recognized(&mut self) -> Result<(), Box<dyn Error>> {
        self.define("shadow", "25", false)?;
        self.start_by_hand("shadow").await?;
        self.pass().await?;
        let supervisor = self.remove_socket("shadow").await?;
        fs::remove_file(self.action.directory.join("shadow.yml"))?;
        self.define("shadow-new", "27", true)?;
        let passed = self.pass().await;
        let twice = supervisor_is_active(&self.action.runtime_directory.join("shadow-new"))?;
        self.terminate("shadow", supervisor).await?;
        if twice {
            return Err("a service started by hand ran twice after a silent rename".into());
        }
        expect_failures(passed, &["shadow", "shadow-new"])
    }

    async fn prove_a_failed_applied_write_preserves_the_observed_command(
        &mut self,
    ) -> Result<(), Box<dyn Error>> {
        self.define("unwritten", "25", false)?;
        self.start_by_hand("unwritten").await?;
        let applied = self.record("unwritten", "applied");
        fs::create_dir(&applied)?;
        let failed = self.pass().await;
        fs::remove_dir(&applied)?;
        expect_failure(failed, "unwritten")?;

        let supervisor = self.remove_socket("unwritten").await?;
        let checked = self.check_unwritten_rename().await;
        self.terminate("unwritten", supervisor).await?;
        checked
    }

    async fn check_unwritten_rename(&mut self) -> Result<(), Box<dyn Error>> {
        fs::remove_file(self.action.directory.join("unwritten.yml"))?;
        self.define("unwritten-new", "27", true)?;
        let passed = self.pass().await;
        if supervisor_is_active(&self.action.runtime_directory.join("unwritten-new"))? {
            return Err("a failed applied-state write let a silent hand start run twice".into());
        }
        expect_failures(passed, &["unwritten-new"])
    }

    async fn prove_a_lost_socket_is_no_success(&mut self) -> Result<(), Box<dyn Error>> {
        let supervisor = self.launch_without_socket("socketless").await?;
        // Only the launch was recorded.
        fs::remove_file(self.record("socketless", "applied"))?;
        let passed = self.disable_and_pass("socketless", "27").await;
        self.terminate("socketless", supervisor).await?;
        expect_failure(passed, "socketless")?;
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
        expect_failure(passed, "new-name")?;
        // The deletion is confirmed, and the new name starts.
        self.pass().await?;
        wait_for_ready_command(&self.action.runtime_directory, "new-name", "27").await?;
        wait_for_service_absence(&self.action.runtime_directory, "old-name").await
    }

    async fn prove_a_renamed_one_without_a_socket_runs_once(
        &mut self,
    ) -> Result<(), Box<dyn Error>> {
        let supervisor = self.launch_without_socket("old-mute").await?;
        fs::remove_file(self.action.directory.join("old-mute.yml"))?;
        self.define("new-mute", "27", true)?;
        let passed = self.pass().await;
        // The second pass confirms the deletion, and cannot halt the old one.
        let confirmed = self.pass().await;
        let twice = supervisor_is_active(&self.action.runtime_directory.join("new-mute"))?;
        self.terminate("old-mute", supervisor).await?;
        if twice {
            return Err("a renamed service without a control socket ran twice".into());
        }
        expect_failures(passed, &["old-mute", "new-mute"])?;
        if confirmed.is_ok() {
            return Err("a supervisor that could not be halted was not reported".into());
        }
        self.pass().await?;
        wait_for_ready_command(&self.action.runtime_directory, "new-mute", "27").await
    }

    async fn launch_without_socket(&mut self, name: &str) -> Result<ProcessId, Box<dyn Error>> {
        self.launch(name, "27").await?;
        self.remove_socket(name).await
    }

    async fn remove_socket(&self, name: &str) -> Result<ProcessId, Box<dyn Error>> {
        let supervisor = self
            .status(name)
            .await?
            .supervisor_pid
            .ok_or("the supervisor published no PID")?;
        let directory = self.action.runtime_directory.join(name);
        fs::remove_file(directory.join("immortal.sock"))?;
        Ok(ProcessId::try_from(i32::try_from(supervisor)?)?)
    }

    async fn terminate(&self, name: &str, supervisor: ProcessId) -> Result<(), Box<dyn Error>> {
        signal(SignalTarget::Process(supervisor), ProcessSignal::Terminate)?;
        let deadline = Instant::now() + DEADLINE;
        while supervisor_is_active(&self.action.runtime_directory.join(name))? {
            if Instant::now() >= deadline {
                return Err(format!("the supervisor of `{name}` did not end").into());
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok(())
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
        let ownership = self.status(name).await?.ownership;
        if ownership != Ownership::Manager {
            return Err(format!("`{name}` was launched and is {ownership:?}").into());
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

    /// What is meant to be settled when a pass returns, so neither may wait.
    async fn expect_stopped(&self, name: &str) -> Result<(), Box<dyn Error>> {
        let status = self.status(name).await?;
        if status.state != ServiceState::Down || status.ownership != Ownership::Disabled {
            return Err(format!("`{name}` is {status:?}, not disabled").into());
        }
        Ok(())
    }

    /// Disable a service that an operator runs; no pass may touch it.
    async fn disable_and_keep(
        &mut self,
        name: &str,
        ownership: Ownership,
    ) -> Result<(), Box<dyn Error>> {
        let before = self.status(name).await?;
        self.disable_and_pass(name, "27").await?;
        self.pass().await?;
        let after = self.status(name).await?;
        if after.ownership != ownership
            || after.state != ServiceState::Ready
            || (after.supervisor_pid, after.main_pid) != (before.supervisor_pid, before.main_pid)
        {
            return Err(format!("`{name}` was touched: {before:?}, then {after:?}").into());
        }
        Ok(())
    }
}

/// The pass has to fail for this one service.
fn expect_failure(passed: Result<(), Box<dyn Error>>, name: &str) -> Result<(), Box<dyn Error>> {
    expect_failures(passed, &[name])
}

/// The pass has to fail for exactly these services, in this order.
fn expect_failures(
    passed: Result<(), Box<dyn Error>>,
    names: &[&str],
) -> Result<(), Box<dyn Error>> {
    let Err(error) = passed else {
        return Err(format!("the pass did not report {names:?}").into());
    };
    match error.downcast_ref::<ActionError>() {
        Some(ActionError::Partial(failures))
            if failures.len() == names.len()
                && failures.iter().zip(names).all(|(failure, name)| {
                    failure
                        .to_string()
                        .starts_with(&format!("service `{name}`:"))
                }) =>
        {
            Ok(())
        }
        _ => Err(error),
    }
}

async fn wait_until(what: &str, reached: impl Fn() -> bool) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + DEADLINE;
    while !reached() {
        if Instant::now() >= deadline {
            return Err(format!("the manager did not get to {what}").into());
        }
        sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn wait_for_ownership(
    runtime: &Path,
    name: &str,
    expected: Ownership,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let status = service_status(runtime, name).await?.1.status;
        if status.is_some_and(|status| status.ownership == expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("`{name}` did not become {expected:?}").into());
        }
        sleep(Duration::from_millis(10)).await;
    }
}
