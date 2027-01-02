//! Output that a logger never read is not lost without a word.
//!
//! Regression: the broker keeps the reading end of the pipe open, so a service
//! writes successfully also while its logger reads nothing. A logger that was
//! killed after its time to drain, or had given up, took that output with it.

#[path = "../../immortal-core/tests/support/test_directory.rs"]
mod test_directory;

use std::{
    error::Error,
    fs,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::test_directory::TestDirectory;

/// Longer than the drain, terminate, and kill periods of one logger together.
const DEADLINE: Duration = Duration::from_secs(30);

/// Supervise a service that writes five bytes once its `logger` runs, to its end.
///
/// Its standard error is `stderr`, which it alone holds afterwards.
fn supervise(name: &str, logger: &str, stderr: UnixStream) -> Result<ExitStatus, Box<dyn Error>> {
    let directory = TestDirectory::new(name)?;
    let config = directory.path().join("api.yml");
    fs::write(
        &config,
        format!(
            "version: 2\ncommand: [/bin/sh, -c, 'sleep 1; echo lost']\n\
             restart: {{policy: never, exit_when_done: true}}\n\
             logger: [/bin/sh, -c, '{logger}']\n\
             logger_restart: {{max_retries: 0}}\n"
        ),
    )?;
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_immortal"))
        .arg("--foreground")
        .arg("--control-dir")
        .arg(directory.path().join("api"))
        .arg("--config")
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(OwnedFd::from(stderr))
        .spawn()?;
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = supervisor.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            // Its broker notices the loss and ends the service and the logger.
            supervisor.kill()?;
            supervisor.wait()?;
            return Err(format!("the supervisor of `{name}` did not end").into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn prove(name: &str, logger: &str, lost: bool) -> Result<(), Box<dyn Error>> {
    let (mut reader, stderr) = UnixStream::pair()?;
    supervise(name, logger, stderr)?;
    let mut diagnostics = String::new();
    reader.read_to_string(&mut diagnostics)?;
    let reported = diagnostics.contains("5 bytes of output that the logger had not read");
    if reported == lost {
        Ok(())
    } else {
        Err(format!("`{name}` reported {diagnostics:?}").into())
    }
}

#[test]
fn a_logger_that_closed_its_input_is_reported() -> Result<(), Box<dyn Error>> {
    prove("closed-input", "exec <&-; exec sleep 60", true)
}

#[test]
fn a_logger_that_gave_up_is_reported() -> Result<(), Box<dyn Error>> {
    prove("gave-up", "sleep 0.2; exit 1", true)
}

#[test]
fn a_logger_that_read_everything_is_not() -> Result<(), Box<dyn Error>> {
    prove("read", "cat > /dev/null", false)
}

/// Regression: that report waited for room in a pipe nobody read, so the broker
/// did not end, and its supervisor failed or stayed.
#[test]
fn a_report_nobody_reads_does_not_keep_the_supervisor() -> Result<(), Box<dyn Error>> {
    let (_reader, mut stderr) = UnixStream::pair()?;
    stderr.set_nonblocking(true)?;
    while stderr.write(&[b'x'; 1024]).is_ok() {}
    stderr.set_nonblocking(false)?;
    let status = supervise("nobody-reads", "sleep 0.2; exit 1", stderr)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the supervisor ended with {status}").into())
    }
}
