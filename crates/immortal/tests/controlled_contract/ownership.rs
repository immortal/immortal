//! Ownership of a supervisor that the directory manager launched.

use std::{error::Error, path::Path, process::Command, thread, time::Instant};

use immortal_core::{
    control::{GenerationMatch, Operation, Request, SignalScope},
    process::{ProcessId, ProcessSignal, SignalTarget, signal},
    runtime::supervisor_is_active,
    status::{Ownership, ServiceState},
};

use super::control_client::{lifecycle_request, request, require_ok, status, wait_for_state};
use super::fixtures::{ConfigFile, RuntimeDirectory};
use super::{COMMAND_TIMEOUT, POLL_INTERVAL, path_str};

/// Ends the detached supervisor if the contract did not.
struct Detached<'a>(&'a Path, ProcessId);

impl Drop for Detached<'_> {
    fn drop(&mut self) {
        if supervisor_is_active(self.0).unwrap_or(false) {
            let _ignored = signal(SignalTarget::Process(self.1), ProcessSignal::Terminate);
        }
    }
}

/// The option reaches the status of the detached supervisor; an ordinary stop
/// and start leave the service to the manager, and a start after it was disabled
/// does not.
pub(super) fn prove_a_managed_service_is_released(binary: &Path) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new_named("managed")?;
    let config = ConfigFile::new("managed", "version: 2\ncommand: [/bin/sleep, '30']\n")?;
    let started = Command::new(binary)
        .args(["--config", config.path_str()?])
        .args(["--control-dir", path_str(runtime.service())?, "--managed"])
        .status()?;
    if !started.success() {
        return Err(format!("the managed supervisor did not start: {started}").into());
    }
    let supervisor = status(runtime.socket())?
        .status
        .and_then(|status| status.supervisor_pid)
        .ok_or("the supervisor published no PID")?;
    let supervisor = ProcessId::try_from(i32::try_from(supervisor)?)?;
    let _detached = Detached(runtime.service(), supervisor);

    let mut generation =
        wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
    require_ownership(&runtime, Ownership::Manager)?;
    for (stop, stopped, started) in [
        (Operation::Stop, Ownership::Manager, Ownership::Manager),
        (Operation::Disable, Ownership::Disabled, Ownership::Released),
    ] {
        let response =
            lifecycle_request(runtime.socket(), runtime.service_name(), stop, generation)?;
        require_ok(&response, "stop")?;
        wait_for_state(runtime.socket(), ServiceState::Down, None, COMMAND_TIMEOUT)?;
        require_ownership(&runtime, stopped)?;
        let response = request(
            runtime.socket(),
            &Request {
                operation: Operation::Start,
                service: runtime.service_name().to_owned(),
                expected_supervisor: None,
                expected_generation: GenerationMatch::NoChild,
                scope: SignalScope::Main,
                signal: None,
            },
        )?;
        require_ok(&response, "start")?;
        generation = wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
        require_ownership(&runtime, started)?;
    }
    let halt = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Halt,
        generation,
    )?;
    require_ok(&halt, "halt")?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    while supervisor_is_active(runtime.service())? {
        if Instant::now() >= deadline {
            return Err("the halted supervisor did not end".into());
        }
        thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}

fn require_ownership(
    runtime: &RuntimeDirectory,
    expected: Ownership,
) -> Result<(), Box<dyn Error>> {
    let ownership = status(runtime.socket())?
        .status
        .map(|status| status.ownership);
    if ownership == Some(expected) {
        Ok(())
    } else {
        Err(format!("ownership is {ownership:?}, not {expected:?}").into())
    }
}
