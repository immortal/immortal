//! The re-executed leader and holder, their marker files, and the cleanup of a
//! scenario.

use std::{
    env,
    error::Error,
    fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use immortal_core::process::{
    ChildEvent, ProcessGroupId, ProcessId, ProcessSignal, process_group_exists, reap_any_event,
    reap_event, signal_child,
};

use super::{
    EVENT_TIMEOUT, FIXTURE_HOLD, FIXTURE_MODE, FIXTURE_TIMEOUT, POLL_INTERVAL, release_directory,
};

pub(super) const FIXTURE_DIR: &str = "IMMORTAL_RETIRING_FIXTURE_DIR";

const FIXTURE_GROUP: &str = "IMMORTAL_RETIRING_FIXTURE_GROUP";

/// The holder keeps its member unreaped at most this long if never released.
const HOLDER_TIMEOUT: Duration = Duration::from_secs(20);

/// Run as the service leader: hand a holder outside the group our group ID.
///
/// The holder places its member in this group and reports ready; the leader
/// then exits so the broker reaps it and kills the group. The holder is never
/// waited for here: it must outlive this leader, and whichever process inherits
/// it as a child reaps it.
pub(super) fn leader_fixture() -> Result<(), Box<dyn Error>> {
    let paths = FixturePaths::from_environment()?;
    let group = wait_for_contents(&paths.group(), FIXTURE_TIMEOUT)?;
    Command::new(env::current_exe()?)
        .env(FIXTURE_MODE, "holder")
        .env(FIXTURE_DIR, &paths.base)
        .env(FIXTURE_GROUP, group.trim())
        .process_group(0)
        .spawn()?;
    wait_for_contents(&paths.ready(), FIXTURE_TIMEOUT)?;
    if env::var_os(FIXTURE_HOLD).is_some() {
        // Stay in the group until the scenario kills it, within the deadline.
        thread::sleep(FIXTURE_TIMEOUT);
    }
    Ok(())
}

/// Run as the holder: keep one member of the leader's group unreaped.
///
/// The member joins the leader's group while the holder stays in its own, so
/// once the broker kills that group the member's zombie can be reaped only by
/// the holder. The holder reaps it when released or at its hard deadline.
pub(super) fn holder_fixture() -> Result<(), Box<dyn Error>> {
    let paths = FixturePaths::from_environment()?;
    let group: i32 = env::var(FIXTURE_GROUP)?.parse()?;
    let mut member = Command::new("/bin/sleep")
        .arg("30")
        .process_group(group)
        .spawn()?;
    fs::write(paths.ready(), std::process::id().to_string())?;
    let _ = wait_for_contents(&paths.release_path(), HOLDER_TIMEOUT);
    let _ = member.kill();
    member.wait()?;
    Ok(())
}

pub(super) fn read_holder(paths: &FixturePaths) -> Result<ProcessId, Box<dyn Error>> {
    let raw: i32 = wait_for_contents(&paths.ready(), FIXTURE_TIMEOUT)?
        .trim()
        .parse()?;
    ProcessId::new(raw).ok_or_else(|| "holder reported an invalid process ID".into())
}

/// The holder leads its own process group, whose ID is the holder's PID.
pub(super) fn holder_group(holder: ProcessId) -> io::Result<ProcessGroupId> {
    ProcessGroupId::try_from(holder.get())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// Wait until `path` exists with nonempty contents, and return them.
fn wait_for_contents(path: &Path, timeout: Duration) -> io::Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(contents) = fs::read_to_string(path)
            && !contents.is_empty()
        {
            return Ok(contents);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for {}", path.display()),
            ));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Marker files shared by the contract and its re-executed fixtures.
pub(super) struct FixturePaths {
    pub(super) base: PathBuf,
    pub(super) cleanup: Option<release_directory::ReleaseDirectory>,
}

impl FixturePaths {
    pub(super) fn new(name: &str) -> io::Result<Self> {
        let base = env::temp_dir().join(format!("immortal-retiring-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base)?;
        let cleanup = Some(release_directory::ReleaseDirectory::new(
            base.clone(),
            &["release", "stop"],
        ));
        Ok(Self { base, cleanup })
    }

    pub(super) fn from_environment() -> io::Result<Self> {
        let base = env::var_os(FIXTURE_DIR)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("fixture directory is not set"))?;
        Ok(Self {
            base,
            cleanup: None,
        })
    }

    pub(super) fn record(&self, group: ProcessGroupId) {
        if let Some(cleanup) = &self.cleanup {
            cleanup.record(group);
        }
    }

    pub(super) fn group(&self) -> PathBuf {
        self.base.join("group")
    }

    pub(super) fn mark(&self) -> PathBuf {
        self.base.join("mark")
    }

    pub(super) fn ready(&self) -> PathBuf {
        self.base.join("ready")
    }

    pub(super) fn release_path(&self) -> PathBuf {
        self.base.join("release")
    }

    pub(super) fn stop(&self) -> PathBuf {
        self.base.join("stop")
    }

    pub(super) fn done(&self) -> PathBuf {
        self.base.join("done")
    }

    pub(super) fn release(&self) -> io::Result<()> {
        fs::write(self.release_path(), "release")
    }
}

impl Drop for FixturePaths {
    fn drop(&mut self) {
        // A holder can report before the scenario reaches read_holder.
        if let Ok(raw) = fs::read_to_string(self.ready())
            && let Ok(pid) = raw.trim().parse::<i32>()
            && let Ok(group) = ProcessGroupId::try_from(pid)
        {
            self.record(group);
        }
        drop(self.cleanup.take());
    }
}

/// Reaps the broker, and releases and awaits the holder.
///
/// The holder is the leader's child, so once the leader exits it reparents to
/// the broker, and to this process if the broker exits first; on macOS launchd
/// adopts it instead. Dropping an unfinished reaper kills an unreaped broker,
/// releases the holder, and waits until the holder is gone and every child of
/// this process is reaped, so a failing scenario leaves nothing behind.
pub(super) struct ScenarioReaper<'paths> {
    pub(super) broker: ProcessId,
    pub(super) broker_reaped: bool,
    pub(super) finished: bool,
    pub(super) paths: &'paths FixturePaths,
}

impl<'paths> ScenarioReaper<'paths> {
    pub(super) const fn new(broker: ProcessId, paths: &'paths FixturePaths) -> Self {
        Self {
            broker,
            broker_reaped: false,
            finished: false,
            paths,
        }
    }

    /// Reap the broker and require exit status `expected`.
    pub(super) fn wait_for_broker(&mut self, holder: ProcessId, expected: u8) -> io::Result<()> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            match reap_event(self.broker)? {
                Some(event) if event.pid() == self.broker && event.is_terminal() => {
                    self.broker_reaped = true;
                    return match event {
                        ChildEvent::Exited { code, .. } if code == expected => Ok(()),
                        event => Err(io::Error::other(format!(
                            "broker terminated with {event:?}, expected status {expected}"
                        ))),
                    };
                }
                Some(event) if event.pid() == holder => {}
                Some(event) => {
                    return Err(io::Error::other(format!(
                        "reaped unexpected child event {event:?}"
                    )));
                }
                None => {}
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for the process broker",
                ));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Release the holder and wait until it has exited and been reaped.
    pub(super) fn release_holder(&mut self, holder: ProcessId) -> io::Result<()> {
        self.paths.release()?;
        let group = holder_group(holder)?;
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            match reap_any_event() {
                Ok(Some(event)) if event.pid() == holder => {}
                Ok(Some(event)) => {
                    return Err(io::Error::other(format!(
                        "reaped unexpected child event {event:?}"
                    )));
                }
                Ok(None) => {}
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
                Err(error) => return Err(error),
            }
            if !process_group_exists(group)? {
                self.finished = true;
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "released holder did not exit",
                ));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for ScenarioReaper<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if !self.broker_reaped {
            let _ = signal_child(self.broker, ProcessSignal::Kill);
        }
        let _ = self.paths.release();
        let holder = fs::read_to_string(self.paths.ready())
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok())
            .and_then(|raw| ProcessGroupId::try_from(raw).ok());
        let deadline = Instant::now() + HOLDER_TIMEOUT;
        while Instant::now() < deadline {
            let children_left = reap_any_event().is_ok();
            let holder_left =
                holder.is_some_and(|group| process_group_exists(group).unwrap_or(false));
            if !children_left && !holder_left {
                return;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}
