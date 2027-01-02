//! Processes, files, and requests of the foreground contracts, each cleaned up when it is dropped.

use std::{
    error::Error,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use immortal_core::{
    control::{
        GenerationMatch, Operation, Request, Response, ResponseCode, SignalScope, read_response,
        write_request,
    },
    exit::ExitClass,
    status::{ServiceState, StatusSnapshot},
};
use tokio::{net::UnixStream, runtime::Builder};

use super::stderr_log::StderrLog;
use super::{COMMAND_TIMEOUT, POLL_INTERVAL};

/// Wait for a childless `expected` state, halt the supervisor, and return the
/// status snapshot that showed the state.
pub(super) fn wait_for_childless_state_and_halt(
    socket: &Path,
    service: &str,
    expected: ServiceState,
) -> Result<StatusSnapshot, Box<dyn Error>> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        if socket.exists() {
            let status = control_request(socket, Operation::Status, service, GenerationMatch::Any)?;
            if status.code == ResponseCode::Ok
                && let Some(snapshot) = status
                    .status
                    .filter(|snapshot| snapshot.state == expected && snapshot.main_pid.is_none())
            {
                let halt =
                    control_request(socket, Operation::Halt, service, GenerationMatch::NoChild)?;
                if halt.code == ResponseCode::Ok {
                    return Ok(snapshot);
                }
                return Err(format!("halt returned {}: {}", halt.code.name(), halt.message).into());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("service `{service}` did not reach {expected:?}").into());
        }
        thread::sleep(POLL_INTERVAL);
    }
}

pub(super) fn control_request(
    socket: &Path,
    operation: Operation,
    service: &str,
    expected_generation: GenerationMatch,
) -> Result<Response, Box<dyn Error>> {
    let request = Request {
        operation,
        service: service.to_owned(),
        expected_supervisor: None,
        expected_generation,
        scope: SignalScope::Main,
        signal: None,
    };
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        let mut stream = UnixStream::connect(socket).await?;
        write_request(&mut stream, &request).await?;
        read_response(&mut stream).await.map_err(Into::into)
    })
}

#[track_caller]
pub(super) fn run<'argument>(
    binary: &Path,
    arguments: impl IntoIterator<Item = &'argument str>,
) -> Result<ExitStatus, Box<dyn Error>> {
    let caller = std::panic::Location::caller();
    let child = spawn_immortal(binary, arguments)?;
    ChildGuard::new(child)
        .wait(COMMAND_TIMEOUT)
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "immortal invocation at {}:{} did not finish: {error}",
                    caller.file(),
                    caller.line()
                ),
            )
            .into()
        })
}

pub(super) fn run_with_home<'argument>(
    binary: &Path,
    arguments: impl IntoIterator<Item = &'argument str>,
    home: &Path,
) -> Result<ExitStatus, Box<dyn Error>> {
    let child = spawn_immortal_with_home(binary, arguments, home)?;
    ChildGuard::new(child)
        .wait(COMMAND_TIMEOUT)
        .map_err(Into::into)
}

pub(super) fn spawn_immortal<'argument>(
    binary: &Path,
    arguments: impl IntoIterator<Item = &'argument str>,
) -> std::io::Result<Child> {
    spawn_immortal_with_home(binary, arguments, &TemporaryDirectory::test_home_path())
}

pub(super) fn spawn_immortal_with_home<'argument>(
    binary: &Path,
    arguments: impl IntoIterator<Item = &'argument str>,
    home: &Path,
) -> std::io::Result<Child> {
    Command::new(binary)
        .args(arguments)
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(StderrLog::stdio()?)
        .spawn()
}

pub(super) fn assert_status(
    status: ExitStatus,
    expected: ExitClass,
    context: &str,
) -> Result<(), Box<dyn Error>> {
    if status.code() == Some(i32::from(expected.value())) {
        Ok(())
    } else {
        Err(format!(
            "{context} returned {status}; expected exit {}\nsupervisor stderr:\n{}",
            expected.value(),
            StderrLog::tail()
        )
        .into())
    }
}

pub(super) struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    pub(super) const fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    #[track_caller]
    pub(super) fn wait(mut self, timeout: Duration) -> std::io::Result<ExitStatus> {
        let caller = std::panic::Location::caller();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.child.kill()?;
                let _ = self.child.wait();
                self.reaped = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "immortal CLI contract waited at {}:{} exceeded its deadline\nsupervisor stderr:\n{}",
                        caller.file(),
                        caller.line(),
                        StderrLog::tail()
                    ),
                ));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct ConfigFile(PathBuf);

impl ConfigFile {
    pub(super) fn new(name: &str, contents: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("im-{name}-{}.yml", std::process::id()));
        fs::write(&path, contents)?;
        Ok(Self(path))
    }

    pub(super) fn path_str(&self) -> Result<&str, Box<dyn Error>> {
        self.0
            .to_str()
            .ok_or_else(|| "temporary configuration path is not UTF-8".into())
    }

    pub(super) fn service_name(&self) -> Result<&str, Box<dyn Error>> {
        self.0
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "temporary configuration stem is not UTF-8".into())
    }
}

impl Drop for ConfigFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) struct TemporaryDirectory(pub(super) PathBuf);

impl TemporaryDirectory {
    pub(super) fn new(name: &str) -> std::io::Result<Self> {
        // Keep Unix-socket paths short and off reboot-volatile /tmp.
        let path = Path::new("/var/tmp").join(format!("im-fg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }

    pub(super) fn test_home_path() -> PathBuf {
        Path::new("/var/tmp").join(format!("im-fg-home-{}", std::process::id()))
    }

    pub(super) fn path_str(&self) -> Result<&str, Box<dyn Error>> {
        self.0
            .to_str()
            .ok_or_else(|| "temporary directory path is not UTF-8".into())
    }

    pub(super) fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.0.join(path)
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct HomeAlias(PathBuf);

impl HomeAlias {
    pub(super) fn new(target: &Path) -> std::io::Result<Self> {
        let path = TemporaryDirectory::test_home_path();
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&path);
        symlink(target, &path)?;
        Ok(Self(path))
    }
}

impl Drop for HomeAlias {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) struct MarkerFile(pub(super) PathBuf);

impl MarkerFile {
    pub(super) fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("immortal-foreground-{name}-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        Self(path)
    }

    pub(super) fn path_str(&self) -> Result<&str, Box<dyn Error>> {
        self.0
            .to_str()
            .ok_or_else(|| "temporary marker path is not UTF-8".into())
    }

    pub(super) fn wait(&self, timeout: Duration) -> std::io::Result<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.0.exists() {
                return Ok(());
            }
            thread::sleep(POLL_INTERVAL);
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "supervised child did not publish its test marker",
        ))
    }
}

impl Drop for MarkerFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
