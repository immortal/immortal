//! Run one command of an installed binary to its end, within the
//! `COMMAND_TIMEOUT` of the test that includes this file.

use std::{
    error::Error,
    ffi::OsStr,
    io::{self, Read},
    path::Path,
    process::{Child, Command, ExitStatus, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use immortal_core::exit::ExitClass;

use super::COMMAND_TIMEOUT;

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Run `binary` without input and return its status and both outputs.
///
/// # Errors
///
/// Returns the failure to run it, or to end within the deadline; it is then
/// killed and reaped.
pub fn run(binary: &Path, arguments: &[&OsStr]) -> Result<Output, Box<dyn Error>> {
    let child = Command::new(binary)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(ChildGuard {
        child,
        reaped: false,
    }
    .wait_with_output()?)
}

/// Require the documented exit status of `expected`.
///
/// # Errors
///
/// Returns an error that names `context` when the command ended otherwise.
pub fn require_status(
    status: ExitStatus,
    expected: ExitClass,
    context: &str,
) -> Result<(), Box<dyn Error>> {
    if status.code() == Some(i32::from(expected.value())) {
        Ok(())
    } else {
        Err(format!(
            "{context} returned {status}; expected exit {}",
            expected.value()
        )
        .into())
    }
}

struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    fn wait_with_output(mut self) -> io::Result<Output> {
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                break status;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the command exceeded its deadline",
                ));
            }
            thread::sleep(POLL_INTERVAL);
        };
        Ok(Output {
            status,
            stdout: read_all(self.child.stdout.take())?,
            stderr: read_all(self.child.stderr.take())?,
        })
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            let _killed = self.child.kill();
            let _status = self.child.wait();
        }
    }
}

fn read_all(stream: Option<impl Read>) -> io::Result<Vec<u8>> {
    let mut contents = Vec::new();
    stream
        .ok_or_else(|| io::Error::other("command output was not piped"))?
        .read_to_end(&mut contents)?;
    Ok(contents)
}
