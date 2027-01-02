//! Contract subprocesses and their directory, and the rescue of what a failed
//! one leaves running.

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

use immortal_core::{
    process::{ProcessId, ProcessSignal, SignalTarget, signal},
    runtime::discover,
};
use tokio::runtime::Builder;

use super::{DEADLINE, services::halt_if_present};

pub(super) struct TestProcess {
    pub(super) child: Child,
}

impl TestProcess {
    pub(super) fn spawn_manager(
        executable: &Path,
        definitions: &Path,
        runtime: &Path,
    ) -> io::Result<Self> {
        Command::new(executable)
            .arg("--manager")
            .arg(definitions)
            .arg(runtime)
            .spawn()
            .map(|child| Self { child })
    }

    pub(super) fn spawn_contract(executable: &Path, contract: &str) -> io::Result<Self> {
        Command::new(executable)
            .arg(contract)
            .spawn()
            .map(|child| Self { child })
    }

    pub(super) fn terminate(&mut self) -> Result<(), Box<dyn Error>> {
        if let Some(status) = self.child.try_wait()? {
            return successful_status(status, "manager");
        }
        let process = ProcessId::try_from(i32::try_from(self.child.id())?)?;
        signal(SignalTarget::Process(process), ProcessSignal::Terminate)?;
        self.wait_for_success("manager shutdown")
    }

    pub(super) fn wait_for_success(&mut self, context: &str) -> Result<(), Box<dyn Error>> {
        self.wait_for_success_within(context, DEADLINE)
    }

    pub(super) fn wait_for_success_within(
        &mut self,
        context: &str,
        limit: Duration,
    ) -> Result<(), Box<dyn Error>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return successful_status(status, context);
            }
            if Instant::now() >= deadline {
                self.child.kill()?;
                let _status = self.child.wait()?;
                return Err(format!("{context} deadline exceeded").into());
            }
            // Bounded polling observes process exit without assuming signal latency.
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for TestProcess {
    fn drop(&mut self) {
        let abandoned = self.child.id();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ignored = self.child.kill();
            let _ignored = self.child.wait();
        }
        rescue_abandoned_supervisors(abandoned);
    }
}

/// Halt any supervisor a killed or failed contract subprocess left behind.
///
/// A subprocess killed for exceeding its deadline never runs its own cleanup,
/// and one whose contract failed keeps its tree because its cleanup may have
/// failed too. The supervisors it started are daemons in their own sessions, so they
/// outlive both the subprocess and its process group and keep restarting their
/// workloads indefinitely. Their runtime tree is named after the subprocess, so
/// the parent can still reach them once the subprocess is gone. Every step is
/// best effort: this is a rescue path for an already failing test, and a
/// successful contract removes its own tree before this runs.
fn rescue_abandoned_supervisors(child: u32) {
    let root = Path::new("/var/tmp").join(format!("immortaldir-operational-contract-{child}"));
    if !root.is_dir() {
        return;
    }
    halt_supervisors_under(&root);
    let _ignored = fs::remove_dir_all(&root);
}

/// Halt, best effort, every supervisor reachable through a runtime directory
/// directly under `root`.
///
/// It builds its own runtime, so it must run outside any other.
pub(super) fn halt_supervisors_under(root: &Path) {
    if let Ok(tokio) = Builder::new_current_thread().enable_all().build()
        && let Ok(entries) = fs::read_dir(root)
    {
        for runtime in entries.flatten().map(|entry| entry.path()) {
            let Ok(discovered) = discover(&runtime) else {
                continue;
            };
            let names: Vec<String> = discovered.services.keys().cloned().collect();
            tokio.block_on(async {
                for name in names {
                    let _ignored = halt_if_present(&runtime, &name).await;
                }
            });
        }
    }
}

fn successful_status(status: ExitStatus, context: &str) -> Result<(), Box<dyn Error>> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{context} exited unsuccessfully: {status}").into())
    }
}

pub(super) struct TestRoot {
    pub(super) path: PathBuf,
    /// Leave the tree in place when dropped, for the parent's rescue.
    pub(super) keep: bool,
}

impl TestRoot {
    pub(super) fn new() -> Result<Self, Box<dyn Error>> {
        // Keep the rescue path and Unix-socket root short and persistent.
        let path = Path::new("/var/tmp").join(format!(
            "immortaldir-operational-contract-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path)?;
        Ok(Self {
            path: fs::canonicalize(path)?,
            keep: false,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// End a contract subprocess with `result`, keeping the tree when it
    /// failed.
    ///
    /// A failed contract may not have halted every supervisor, and their
    /// control sockets under this tree are the only way to reach them. The
    /// parent halts whatever is left and removes the tree once this
    /// subprocess is gone; see `rescue_abandoned_supervisors`.
    pub(super) fn finish(
        mut self,
        result: Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        self.keep = result.is_err();
        result
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
