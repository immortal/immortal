//! Replaced services are down for no longer than their own stop takes.
//!
//! Regressions: a batch halted all of its services before it launched any, so a
//! fast one stayed down while the others stopped; a manager told to end went on
//! halting services, which its init system then killed it before launching
//! again; a one-shot pass told to end left its service halted; and a change made
//! while an operator's stop was still under way started the service again.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use immortal_core::{
    control::Operation,
    process::{ProcessId, ProcessSignal, SignalTarget, signal},
    runtime::supervisor_is_active,
    status::ServiceState,
};
use tokio::runtime::Builder;

use super::{
    TestProcess, halt_if_present, service_status, set_desired_state, wait_for_ready_command,
    wait_for_reconciliation_window, wait_for_service_state,
};

const SERVICES: [&str; 3] = ["a-fast", "b-slow", "c-slow"];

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
    let mut once = TestProcess {
        child: Command::new(&executable)
            .arg("--manager")
            .args([definitions, runtime])
            .arg("--once")
            .spawn()?,
    };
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
        "version: 2\ncommand: [/bin/true]\nuser: immortal-no-such-user\n",
        "version: 2\ncommand: [/bin/true]\npid_files: {main: /immortal-no-such-directory/pid}\n",
    ] {
        fs::write(definitions.join("a-fast.yml"), definition)?;
        wait_for_reconciliation_window().await;
        wait_for_ready_command(runtime, "a-fast", "v5").await?;
    }
    // The change that waited is applied by the first scan that finds the
    // service wanted again.
    set_desired_state(runtime, "c-slow", Operation::Start).await?;
    fixture.define("c-slow", "v5")?;
    wait_for_ready_command(runtime, "c-slow", "v5").await?;
    manager.terminate()?;
    prove_an_emptied_directory_deletes_nothing(fixture, &executable).await
}

/// Regression: only a running manager knew which directory had held the
/// definitions, so two one-shot passes over an empty one in its place, as
/// beside a filesystem that is not mounted, deleted every service.
async fn prove_an_emptied_directory_deletes_nothing(
    fixture: &Fixture<'_>,
    executable: &Path,
) -> Result<(), Box<dyn Error>> {
    let pass = || -> std::io::Result<TestProcess> {
        Ok(TestProcess {
            child: Command::new(executable)
                .arg("--manager")
                .args([fixture.definitions, fixture.runtime])
                .arg("--once")
                .spawn()?,
        })
    };
    fs::rename(fixture.definitions, fixture.root.join("unmounted"))?;
    fs::create_dir(fixture.definitions)?;
    fs::set_permissions(fixture.definitions, fs::Permissions::from_mode(0o755))?;
    // A damaged record of the directory is no reason to trust the empty one.
    for pass_number in 0..5 {
        if pass_number == 2 {
            fs::write(fixture.runtime.join(".definitions/directory.state"), [0xff])?;
        }
        if pass()?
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
        pass()?.wait_for_success("pass over the accepted directory")?;
    }
    if supervisor_is_active(&fixture.runtime.join("a-fast"))? {
        return Err("a service without a definition was kept".into());
    }
    Ok(())
}
