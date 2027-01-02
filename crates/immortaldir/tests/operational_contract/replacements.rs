//! Replaced services are down for no longer than their own stop takes.
//!
//! Regressions: a batch halted all of its services before it launched any, so a
//! fast one stayed down while the others stopped; a manager told to end went on
//! halting services, which its init system then killed it before launching
//! again; a one-shot pass told to end left its service halted; and a change made
//! while an operator's stop was still under way started the service again.

use std::{
    error::Error,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};

use immortal_core::{
    control::Operation,
    process::{ProcessId, ProcessSignal, SignalTarget, signal},
    runtime::supervisor_is_active,
    status::{ServiceState, StatusSnapshot},
};
use tokio::runtime::Builder;

use super::{
    processes::TestProcess,
    services::{
        halt_if_present, service_status, set_desired_state, wait_for_ready_command,
        wait_for_service_state,
    },
    wait_for_reconciliation_window,
};

const SERVICES: [&str; 3] = ["a-fast", "b-slow", "c-slow"];
/// Another name given to the definition of the first one.
const RENAMED: &str = "0-renamed";

/// The definitions of one contract run. Each service takes its version as the
/// first argument; a slow one needs two seconds to stop.
struct Fixture<'a> {
    root: &'a Path,
    definitions: &'a Path,
    runtime: &'a Path,
}

impl Fixture<'_> {
    fn define(&self, name: &str, version: &str) -> std::io::Result<()> {
        let script = self.root.join(name);
        // Renamed into place, so that no scan reads half a definition.
        let staged = self.definitions.join(format!(".{name}"));
        fs::write(
            &staged,
            format!("version: 2\ncommand: [{}, {version}]\n", script.display()),
        )?;
        fs::rename(staged, self.definitions.join(format!("{name}.yml")))
    }

    /// Begin one pass over the directory.
    fn pass(&self) -> Result<TestProcess, Box<dyn Error>> {
        Ok(TestProcess {
            child: Command::new(std::env::current_exe()?)
                .arg("--manager")
                .args([self.definitions, self.runtime])
                .arg("--once")
                .spawn()?,
        })
    }

    async fn version(&self, name: &str) -> Result<Option<String>, Box<dyn Error>> {
        Ok(service_status(self.runtime, name)
            .await?
            .1
            .status
            .and_then(|status| status.command.get(1).cloned()))
    }

    async fn expect_version(&self, name: &str, version: &str) -> Result<(), Box<dyn Error>> {
        let found = self.version(name).await?;
        if found.as_deref() == Some(version) {
            Ok(())
        } else {
            Err(format!("`{name}` runs {found:?}, not {version}").into())
        }
    }
}

pub(super) fn prove_replacements(root: &Path) -> Result<(), Box<dyn Error>> {
    let (definitions, runtime) = (root.join("definitions"), root.join("runtime"));
    for (directory, mode) in [(&definitions, 0o755), (&runtime, 0o700)] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    for name in SERVICES {
        let trap = if name.ends_with("slow") {
            "trap '/bin/sleep 2; exit 0' TERM\n"
        } else {
            ""
        };
        let script = root.join(name);
        fs::write(
            &script,
            format!("#!/bin/sh\n{trap}while :; do /bin/sleep 0.05; done\n"),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    }
    let fixture = Fixture {
        root,
        definitions: &definitions,
        runtime: &runtime,
    };
    let tokio = Builder::new_current_thread().enable_all().build()?;
    let result = tokio.block_on(run(&fixture));
    let cleanup = tokio.block_on(async {
        let mut first_failure = Ok(());
        for name in SERVICES.into_iter().chain([RENAMED]) {
            let halted = halt_if_present(&runtime, name).await;
            if first_failure.is_ok() {
                first_failure = halted;
            }
        }
        first_failure
    });
    result.and(cleanup)
}

/// Regression: `exit` left the service running, and the next scan started it a
/// second time.
async fn prove_exit_is_refused(runtime: &Path) -> Result<(), Box<dyn Error>> {
    let supervisor = service_status(runtime, "a-fast").await?.1.status;
    if set_desired_state(runtime, "a-fast", Operation::Exit)
        .await
        .is_ok()
    {
        return Err("a managed service was left without its supervisor".into());
    }
    let after = service_status(runtime, "a-fast").await?.1.status;
    let pids = |status: Option<StatusSnapshot>| {
        status.map(|status| (status.supervisor_pid, status.main_pid))
    };
    assert_eq!(pids(supervisor), pids(after));
    Ok(())
}

async fn run(fixture: &Fixture<'_>) -> Result<(), Box<dyn Error>> {
    let (definitions, runtime) = (fixture.definitions, fixture.runtime);
    let executable = std::env::current_exe()?;
    for name in ["a-fast", "b-slow"] {
        fixture.define(name, "v1")?;
    }
    let mut manager = TestProcess::spawn_manager(&executable, definitions, runtime)?;
    for name in ["a-fast", "b-slow"] {
        wait_for_ready_command(runtime, name, "v1").await?;
    }

    prove_exit_is_refused(runtime).await?;

    // The fast service is back before the slow one has ended.
    for name in ["a-fast", "b-slow"] {
        fixture.define(name, "v2")?;
    }
    wait_for_ready_command(runtime, "a-fast", "v2").await?;
    fixture.expect_version("b-slow", "v1").await?;
    wait_for_ready_command(runtime, "b-slow", "v2").await?;

    // Told to end during one replacement, the manager completes that one and
    // leaves the next service running.
    fs::remove_file(definitions.join("a-fast.yml"))?;
    fixture.define("c-slow", "v2")?;
    wait_for_ready_command(runtime, "c-slow", "v2").await?;
    for name in ["b-slow", "c-slow"] {
        fixture.define(name, "v3")?;
    }
    wait_for_service_state(runtime, "b-slow", ServiceState::Stopping).await?;
    manager.terminate()?;
    fixture.expect_version("b-slow", "v3").await?;
    fixture.expect_version("c-slow", "v2").await?;

    // A one-shot pass does the same, and fails because work is left.
    wait_for_ready_command(runtime, "b-slow", "v3").await?;
    fixture.define("b-slow", "v4")?;
    let mut once = fixture.pass()?;
    wait_for_service_state(runtime, "b-slow", ServiceState::Stopping).await?;
    let process = ProcessId::try_from(i32::try_from(once.child.id())?)?;
    signal(SignalTarget::Process(process), ProcessSignal::Terminate)?;
    if once.wait_for_success("interrupted one-shot pass").is_ok() {
        return Err("an interrupted one-shot pass reported success".into());
    }
    fixture.expect_version("b-slow", "v4").await?;

    // An operator's stop outlives a change made while it is carried out, or
    // while the service only waits for its turn.
    let mut manager = TestProcess::spawn_manager(&executable, definitions, runtime)?;
    wait_for_ready_command(runtime, "c-slow", "v3").await?;
    for name in ["b-slow", "c-slow"] {
        fixture.define(name, "v5")?;
    }
    wait_for_service_state(runtime, "b-slow", ServiceState::Stopping).await?;
    set_desired_state(runtime, "c-slow", Operation::Stop).await?;
    wait_for_ready_command(runtime, "b-slow", "v5").await?;
    wait_for_service_state(runtime, "c-slow", ServiceState::Down).await?;
    wait_for_reconciliation_window().await;
    wait_for_service_state(runtime, "c-slow", ServiceState::Down).await?;
    fixture.expect_version("c-slow", "v3").await?;
    set_desired_state(runtime, "b-slow", Operation::Stop).await?;
    fixture.define("b-slow", "v6")?;
    wait_for_service_state(runtime, "b-slow", ServiceState::Down).await?;
    wait_for_reconciliation_window().await;
    wait_for_service_state(runtime, "b-slow", ServiceState::Down).await?;
    fixture.expect_version("b-slow", "v5").await?;

    // A definition no supervisor could run ends nothing.
    fixture.define("a-fast", "v5")?;
    wait_for_ready_command(runtime, "a-fast", "v5").await?;
    for definition in [
        "version: 2\ncommand: [immortal-no-such-program]\n",
        "version: 2\ncommand: [/immortal-no-such-directory/program]\n",
        "version: 2\ncommand: [/etc/passwd]\n",
        "version: 2\ncommand: [/usr/bin]\n",
        "version: 2\ncommand: [/usr/bin/true]\nlogger: [/immortal-no-such-directory/logger]\n",
        "version: 2\ncommand: [/usr/bin/true]\npost_exit: {command: [/etc/passwd], timeout_seconds: 1}\n",
        "version: 2\ncommand: [/usr/bin/true]\nuser: immortal-no-such-user\n",
        "version: 2\ncommand: [/usr/bin/true]\npid_files: {main: /immortal-no-such-directory/pid}\n",
    ] {
        fs::write(definitions.join("a-fast.yml"), definition)?;
        wait_for_reconciliation_window().await;
        wait_for_ready_command(runtime, "a-fast", "v5").await?;
    }
    // A program is looked for from the working directory of its service.
    fs::write(
        definitions.join("a-fast.yml"),
        format!(
            "version: 2\ncommand: [./a-fast, v7]\nworking_directory: {}\n",
            fixture.root.display()
        ),
    )?;
    wait_for_ready_command(runtime, "a-fast", "v7").await?;
    // Regression: when the new snapshot could not be put in place, the old
    // supervisor had already ended and no new one was launched.
    let snapshot = runtime.join(".definitions/a-fast.launch.yml");
    fs::remove_file(&snapshot)?;
    fs::create_dir(&snapshot)?;
    fixture.define("a-fast", "v6")?;
    wait_for_ready_command(runtime, "a-fast", "v6").await?;
    fs::remove_dir(&snapshot)?;
    // Disabling it still works, although it could not run like this.
    fs::write(
        definitions.join("a-fast.yml"),
        "version: 2\nenabled: false\ncommand: [/bin/true]\npid_files: {main: /tmp}\n",
    )?;
    wait_for_service_state(runtime, "a-fast", ServiceState::Down).await?;
    fixture.define("a-fast", "v5")?;
    wait_for_ready_command(runtime, "a-fast", "v5").await?;
    // The change that waited is applied by the first scan that finds the
    // service wanted again.
    set_desired_state(runtime, "c-slow", Operation::Start).await?;
    fixture.define("c-slow", "v5")?;
    wait_for_ready_command(runtime, "c-slow", "v5").await?;
    manager.terminate()?;
    prove_a_renamed_service_runs_once(fixture).await?;
    prove_an_emptied_directory_deletes_nothing(fixture).await?;
    prove_a_switched_release_is_followed(fixture, &executable).await
}

/// Regression: the definitions were read from where a link above them led when the
/// manager started, so a release it was switched to later never ran.
async fn prove_a_switched_release_is_followed(
    fixture: &Fixture<'_>,
    executable: &Path,
) -> Result<(), Box<dyn Error>> {
    let current = fixture.root.join("current");
    let release = |version: &str| -> std::io::Result<()> {
        let definitions = fixture.root.join(version).join("definitions");
        fs::create_dir_all(&definitions)?;
        fs::set_permissions(&definitions, fs::Permissions::from_mode(0o755))?;
        let script = fixture.root.join("a-fast");
        fs::write(
            definitions.join("a-fast.yml"),
            format!("version: 2\ncommand: [{}, {version}]\n", script.display()),
        )?;
        let staged = fixture.root.join("next");
        symlink(version, &staged)?;
        fs::rename(staged, &current)
    };
    release("v8")?;
    let definitions = current.join("definitions");
    let mut manager = TestProcess {
        child: Command::new(executable)
            .arg("--manager")
            .args([&definitions, fixture.runtime])
            .arg("1")
            .spawn()?,
    };
    for version in ["v8", "v9", "v10"] {
        release(version)?;
        wait_for_ready_command(fixture.runtime, "a-fast", version).await?;
    }
    manager.terminate()
}

/// Regression: a renamed definition was started at once, while the service kept
/// running under its old name until the deletion of that was confirmed.
async fn prove_a_renamed_service_runs_once(fixture: &Fixture<'_>) -> Result<(), Box<dyn Error>> {
    for (from, to) in [("a-fast", RENAMED), (RENAMED, "a-fast")] {
        let file = |name: &str| fixture.definitions.join(format!("{name}.yml"));
        fs::rename(file(from), file(to))?;
        if fixture.pass()?.wait_for_success("renaming pass").is_ok() {
            return Err("a withheld start was not reported".into());
        }
        fixture.expect_version(from, "v5").await?;
        if supervisor_is_active(&fixture.runtime.join(to))? {
            return Err(format!("`{to}` was started beside `{from}`").into());
        }
        fixture.pass()?.wait_for_success("confirming pass")?;
        if supervisor_is_active(&fixture.runtime.join(from))? {
            return Err(format!("`{from}` was kept beside `{to}`").into());
        }
        wait_for_ready_command(fixture.runtime, to, "v5").await?;
    }
    // Regression: nor does it run twice when it is renamed over another service,
    // edited as well, and the record of the old name is damaged.
    let file = |name: &str| fixture.definitions.join(format!("{name}.yml"));
    let mut definition = fs::read_to_string(file("a-fast"))?;
    fs::write(file(RENAMED), definition.replace("v5", "other"))?;
    fixture
        .pass()?
        .wait_for_success("pass over another service")?;
    wait_for_ready_command(fixture.runtime, RENAMED, "other").await?;
    fs::write(
        fixture.runtime.join(".definitions/a-fast.applied.yml"),
        "broken\n",
    )?;
    definition.push_str("environment: {EDITED: 'yes'}\n");
    fs::write(file("a-fast"), definition)?;
    fs::rename(file("a-fast"), file(RENAMED))?;
    if fixture.pass()?.wait_for_success("overwriting pass").is_ok() {
        return Err("a withheld replacement was not reported".into());
    }
    fixture.expect_version("a-fast", "v5").await?;
    fixture.expect_version(RENAMED, "other").await?;
    fixture.pass()?.wait_for_success("replacing pass")?;
    wait_for_ready_command(fixture.runtime, RENAMED, "v5").await?;
    if supervisor_is_active(&fixture.runtime.join("a-fast"))? {
        return Err("the overwritten name runs beside the old one".into());
    }
    fs::rename(file(RENAMED), file("a-fast"))?;
    if fixture.pass()?.wait_for_success("pass back").is_ok() {
        return Err("a withheld start was not reported".into());
    }
    fixture.pass()?.wait_for_success("confirming pass back")?;
    wait_for_ready_command(fixture.runtime, "a-fast", "v5").await
}

/// Regression: only a running manager knew which directory had held the
/// definitions, so two one-shot passes over an empty one in its place, as
/// beside a filesystem that is not mounted, deleted every service.
async fn prove_an_emptied_directory_deletes_nothing(
    fixture: &Fixture<'_>,
) -> Result<(), Box<dyn Error>> {
    fs::rename(fixture.definitions, fixture.root.join("unmounted"))?;
    fs::create_dir(fixture.definitions)?;
    fs::set_permissions(fixture.definitions, fs::Permissions::from_mode(0o755))?;
    // A damaged record of the directory is no reason to trust the empty one.
    // Regression: neither is one that cannot be used for its long name, nor are
    // services forgotten of which only the names are known.
    let unusable = fixture.definitions.join(format!("{}.yml", "x".repeat(100)));
    let records = fixture.runtime.join(".definitions");
    for pass_number in 0..11 {
        match pass_number {
            2 => fs::write(records.join("directory.state"), [0xff])?,
            5 => fs::write(&unusable, "version: 2\ncommand: [/bin/sleep, '1']\n")?,
            8 => {
                fs::remove_file(&unusable)?;
                for name in SERVICES {
                    fs::write(records.join(format!("{name}.applied.yml")), "broken\n")?;
                }
            }
            _ => {}
        }
        if fixture
            .pass()?
            .wait_for_success("pass over an empty directory")
            .is_ok()
        {
            return Err("an empty directory in place of another was accepted".into());
        }
    }
    wait_for_ready_command(fixture.runtime, "a-fast", "v5").await?;

    // Any definition, even a disabled one, says that the directory is meant.
    fs::write(
        fixture.definitions.join("none.yml"),
        "version: 2\nenabled: false\ncommand: [/bin/true]\n",
    )?;
    for _pass in 0..2 {
        fixture
            .pass()?
            .wait_for_success("pass over the accepted directory")?;
    }
    if supervisor_is_active(&fixture.runtime.join("a-fast"))? {
        return Err("a service without a definition was kept".into());
    }
    Ok(())
}
