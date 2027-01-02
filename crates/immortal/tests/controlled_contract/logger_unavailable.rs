//! Ending a supervisor whose loggers never start.
//!
//! A missing logger program keeps a supervisor initializing for as long as its
//! retry policy lasts, which is for ever by default. Regression: halt and stop
//! were accepted and then ignored in that state, and a termination signal
//! ended supervision with an error.

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

use immortal_core::{
    control::{GenerationMatch, Operation, Request, SignalScope},
    exit::ExitClass,
    process::{ProcessId, ProcessSignal, SignalTarget, signal as deliver_signal},
    status::{LoggerStatus, ServiceState},
};

use crate::control_client::{
    assert_status, request, require_ok, wait_for_file, wait_for_state, wait_for_state_and_logger,
};
use crate::fixtures::{ChildGuard, ConfigFile, RuntimeDirectory, spawn_immortal};
use crate::{COMMAND_TIMEOUT, path_str};

const RETRY: &str = "logger_restart:\n  backoff:\n    initial_seconds: 1\n    max_seconds: 1\n    multiplier: 1\n    jitter_percent: 0\n    reset_after_seconds: 60\n";

fn childless(runtime: &RuntimeDirectory, operation: Operation) -> Result<(), Box<dyn Error>> {
    let response = request(
        runtime.socket(),
        &Request {
            operation,
            service: runtime.service_name().to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::NoChild,
            scope: SignalScope::Main,
            signal: None,
        },
    )?;
    require_ok(&response, &format!("{operation:?}"))
}

/// Halt and TERM must both end the supervisor cleanly and take along the
/// shared logger that did start beside the file adapter that cannot.
pub(crate) fn prove_an_initializing_supervisor_can_be_ended(
    binary: &Path,
) -> Result<(), Box<dyn Error>> {
    for halted in [true, false] {
        let runtime = RuntimeDirectory::new_named("no-logger")?;
        let logger_pid = runtime.root().join("logger-pid");
        let config = ConfigFile::new(
            "no-logger",
            &format!(
                "version: 2\ncommand: [/bin/sleep, '30']\nlogger: [/bin/sh, -c, 'echo $$ > \"{pid}\"; exec /bin/cat']\nlog:\n  stdout:\n    file: '{root}/out.log'\nlog_adapter: '{root}/missing'\n{RETRY}",
                pid = path_str(&logger_pid)?,
                root = path_str(runtime.root())?,
            ),
        )?;
        let supervisor = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
        runtime.wait_for_socket(COMMAND_TIMEOUT)?;
        wait_for_state_and_logger(
            runtime.socket(),
            ServiceState::Initializing,
            LoggerStatus::Backoff,
            COMMAND_TIMEOUT,
        )?;
        wait_for_file(&logger_pid, COMMAND_TIMEOUT)?;

        if halted {
            childless(&runtime, Operation::Halt)?;
        } else {
            let process = ProcessId::try_from(i32::try_from(supervisor.id())?)?;
            deliver_signal(SignalTarget::Process(process), ProcessSignal::Terminate)?;
        }
        assert_status(
            supervisor.wait(COMMAND_TIMEOUT)?,
            ExitClass::Success,
            "ending an initializing supervisor",
        )?;
        let pid = fs::read_to_string(&logger_pid)?;
        if process_exists(pid.trim())? {
            return Err(format!("logger {pid} outlived its supervisor").into());
        }
    }
    Ok(())
}

/// Stop leaves the service down instead of starting it once the logger works,
/// and a later start still brings it up.
pub(crate) fn prove_a_stop_while_initializing_can_be_undone(
    binary: &Path,
) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new_named("late-logger")?;
    let logger = runtime.root().join("late-logger-program");
    let config = ConfigFile::new(
        "late-logger",
        &format!(
            "version: 2\ncommand: [/bin/sleep, '30']\nlogger: ['{}']\n{RETRY}",
            path_str(&logger)?
        ),
    )?;
    let supervisor = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;
    wait_for_state_and_logger(
        runtime.socket(),
        ServiceState::Initializing,
        LoggerStatus::Backoff,
        COMMAND_TIMEOUT,
    )?;

    childless(&runtime, Operation::Stop)?;
    wait_for_state(runtime.socket(), ServiceState::Down, None, COMMAND_TIMEOUT)?;
    let staged = runtime.root().join("staged");
    fs::write(&staged, "#!/bin/sh\nexec /bin/cat\n")?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fs::rename(&staged, &logger)?;
    let stopped = wait_for_state_and_logger(
        runtime.socket(),
        ServiceState::Down,
        LoggerStatus::Ready,
        COMMAND_TIMEOUT,
    )?;
    if stopped.status.is_none_or(|status| status.starts != 0) {
        return Err("a stopped service was started by its recovered logger".into());
    }

    childless(&runtime, Operation::Start)?;
    wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
    let process = ProcessId::try_from(i32::try_from(supervisor.id())?)?;
    deliver_signal(SignalTarget::Process(process), ProcessSignal::Terminate)?;
    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "supervisor with a recovered logger",
    )
}

fn process_exists(pid: &str) -> Result<bool, Box<dyn Error>> {
    Ok(Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()?
        .success())
}
