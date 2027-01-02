//! A host without free descriptors is reported as that.
//!
//! Regression: a broker that could not create its log pipes only closed its
//! connection, so the supervisor reported an internal failure and its cause
//! nowhere but in a line of the broker.

use std::{
    error::Error,
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const DEADLINE: Duration = Duration::from_secs(30);
/// From too few for any start to enough for the supervisor but not its broker.
const LIMITS: std::ops::RangeInclusive<u32> = 8..=20;
const SOFTWARE: i32 = 70;
const OS_ERROR: i32 = 71;

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ignored = fs::remove_dir_all(&self.0);
    }
}

/// Supervise a job with two log files and a logger to its end, with at most
/// `limit` descriptors, and return the exit code and the diagnostics.
fn supervise(directory: &TestDirectory, limit: u32) -> Result<(i32, String), Box<dyn Error>> {
    let stderr = directory.0.join(format!("{limit}.stderr"));
    let mut supervisor = Command::new("/bin/sh")
        .args(["-c", "ulimit -n \"$1\" && shift && exec \"$@\"", "sh"])
        .arg(limit.to_string())
        .arg(env!("CARGO_BIN_EXE_immortal"))
        .arg("--foreground")
        .arg("--control-dir")
        .arg(directory.0.join(format!("api{limit}")))
        .arg("--config")
        .arg(directory.0.join("api.yml"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr)?)
        .spawn()?;
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = supervisor.try_wait()? {
            let code = status.code().ok_or("ended by a signal")?;
            return Ok((code, fs::read_to_string(&stderr)?));
        }
        if Instant::now() >= deadline {
            supervisor.kill()?;
            supervisor.wait()?;
            return Err(format!("the supervisor with {limit} descriptors did not end").into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_broker_without_descriptors_names_the_cause() -> Result<(), Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!("immortal-scarce-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&path)?;
    let directory = TestDirectory(fs::canonicalize(path)?);
    let root = directory.0.display();
    fs::write(
        directory.0.join("api.yml"),
        format!(
            "version: 2\ncommand: [/bin/sh, -c, ':']\n\
             restart: {{policy: never, exit_when_done: true}}\n\
             log: {{stdout: {{file: {root}/out.log}}, stderr: {{file: {root}/err.log}}}}\n\
             logger: [/bin/cat]\nlogger_restart: {{max_retries: 0}}\n"
        ),
    )?;
    for limit in LIMITS {
        let (code, diagnostics) = supervise(&directory, limit)?;
        if code == SOFTWARE {
            return Err(
                format!("{limit} descriptors: an internal failure, {diagnostics:?}").into(),
            );
        }
        if code == OS_ERROR && diagnostics.contains("unable to start the process broker: ") {
            // With more, the supervisor stays and its status names the cause.
            return Ok(());
        }
    }
    Err("no limit kept only the broker from starting".into())
}
