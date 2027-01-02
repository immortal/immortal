//! The whole life of one controlled service, operation by operation.

use std::{error::Error, path::Path};

use immortal_core::{
    control::{GenerationMatch, Operation, Request, ResponseCode, Signal, SignalScope},
    exit::ExitClass,
    status::{LoggerStatus, ServiceState},
    supervisor::Generation,
};

use super::control_client::{
    assert_status, lifecycle_request, request, require_ok, require_state, status,
    wait_for_new_ready, wait_for_occurrences, wait_for_state,
};
use super::fixtures::{ChildGuard, ConfigFile, RuntimeDirectory, spawn_immortal};
use super::{COMMAND_TIMEOUT, path_str};

/// One service through every operation, its status checked after each.
pub(super) fn prove_controlled_lifecycle(binary: &Path) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new()?;
    let marker = runtime.root().join("events");
    let config = ConfigFile::new(
        "controlled",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'trap \"printf usr1\\n >> \\\"$MARKER\\\"\" USR1; trap \"exit 0\" TERM; printf start\\n >> \"$MARKER\"; while :; do sleep 1; done']\nenvironment:\n  MARKER: '{}'\nlogger: [/bin/cat]\n",
            path_str(&marker)?
        ),
    )?;

    let child = spawn_immortal(binary, &config, runtime.service())?;
    let child = ChildGuard::new(child);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;
    wait_for_occurrences(&marker, "start", 1, COMMAND_TIMEOUT)?;

    let initial_status = status(runtime.socket())?;
    let first = require_state(&initial_status, ServiceState::Ready)?;
    let snapshot = initial_status
        .status
        .as_ref()
        .ok_or("status payload is absent")?;
    if snapshot.supervisor_pid != Some(child.id())
        || snapshot.main_pid.is_none()
        || snapshot.starts != 1
        || snapshot.failures != 0
        || snapshot.logger != LoggerStatus::Ready
        || snapshot.command.first().map(String::as_str) != Some("/bin/sh")
    {
        return Err(format!("incomplete initial runtime status: {snapshot:?}").into());
    }
    prove_wrong_targets_are_refused(&runtime, first)?;

    let signal = request(
        runtime.socket(),
        &Request {
            operation: Operation::Signal,
            service: runtime.service_name().to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Exact(first),
            scope: SignalScope::Main,
            signal: Some(Signal::User1),
        },
    )?;
    require_ok(&signal, "USR1 delivery")?;
    wait_for_occurrences(&marker, "usr1", 1, COMMAND_TIMEOUT)?;
    prove_signal_burst_remains_generation_bound(runtime.socket(), runtime.service_name(), first)?;

    let stop = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Stop,
        first,
    )?;
    require_ok(&stop, "stop")?;
    wait_for_state(runtime.socket(), ServiceState::Down, None, COMMAND_TIMEOUT)?;
    require_complete_down_status(&runtime)?;

    let duplicate = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
    assert_status(
        duplicate.wait(COMMAND_TIMEOUT)?,
        ExitClass::TemporaryFailure,
        "duplicate runtime owner",
    )?;

    prove_once(&runtime, &marker)?;

    let third = prove_start_and_restart(&runtime, &marker, first)?;

    let unsafe_exit = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Exit,
        third,
    )?;
    if unsafe_exit.code != ResponseCode::Invalid {
        return Err("logged service exit did not reject incomplete graph detachment".into());
    }
    wait_for_state(
        runtime.socket(),
        ServiceState::Ready,
        Some(third),
        COMMAND_TIMEOUT,
    )?;

    let halt = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Halt,
        third,
    )?;
    require_ok(&halt, "halt")?;
    assert_status(
        child.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "controlled supervisor halt",
    )?;
    if runtime.socket().exists() {
        return Err("control socket remained after supervisor exit".into());
    }

    Ok(())
}

/// Another service name and an older generation are refused.
fn prove_wrong_targets_are_refused(
    runtime: &RuntimeDirectory,
    first: Generation,
) -> Result<(), Box<dyn Error>> {
    let wrong_service = request(
        runtime.socket(),
        &Request {
            operation: Operation::Status,
            service: "another-service".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Any,
            scope: SignalScope::Main,
            signal: None,
        },
    )?;
    if wrong_service.code != ResponseCode::NotFound {
        return Err("service-name mismatch was not rejected".into());
    }
    let stale =
        Generation::new(first.get().saturating_add(10)).ok_or("invalid stale generation")?;
    let stale_stop = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Stop,
        stale,
    )?;
    if stale_stop.code != ResponseCode::Conflict {
        return Err("stale generation mutation was not rejected".into());
    }
    Ok(())
}

/// A single run ends down.
fn prove_once(runtime: &RuntimeDirectory, marker: &Path) -> Result<(), Box<dyn Error>> {
    let once = request(
        runtime.socket(),
        &Request {
            operation: Operation::Once,
            service: runtime.service_name().to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::NoChild,
            scope: SignalScope::Main,
            signal: None,
        },
    )?;
    require_ok(&once, "once")?;
    let once_generation =
        wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
    wait_for_occurrences(marker, "start", 2, COMMAND_TIMEOUT)?;
    let finish_once = request(
        runtime.socket(),
        &Request {
            operation: Operation::Signal,
            service: runtime.service_name().to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Exact(once_generation),
            scope: SignalScope::Main,
            signal: Some(Signal::Kill),
        },
    )?;
    require_ok(&finish_once, "once termination")?;
    wait_for_state(runtime.socket(), ServiceState::Down, None, COMMAND_TIMEOUT)?;
    Ok(())
}

/// Each start is a new generation, and counted.
fn prove_start_and_restart(
    runtime: &RuntimeDirectory,
    marker: &Path,
    first: Generation,
) -> Result<Generation, Box<dyn Error>> {
    let start = request(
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
    require_ok(&start, "start")?;
    let second = wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;
    if second == first {
        return Err("start reused the previous generation".into());
    }
    if status(runtime.socket())?
        .status
        .is_none_or(|status| status.starts != 3)
    {
        return Err("start count was not published after manual start".into());
    }
    wait_for_occurrences(marker, "start", 3, COMMAND_TIMEOUT)?;

    let restart = lifecycle_request(
        runtime.socket(),
        runtime.service_name(),
        Operation::Restart,
        second,
    )?;
    require_ok(&restart, "restart")?;
    let third = wait_for_new_ready(runtime.socket(), second, COMMAND_TIMEOUT)?;
    if status(runtime.socket())?
        .status
        .is_none_or(|status| status.starts != 4)
    {
        return Err("start count was not published after restart".into());
    }
    wait_for_occurrences(marker, "start", 4, COMMAND_TIMEOUT)?;
    Ok(third)
}

/// A stopped service tells how it ended, and keeps its logger.
fn require_complete_down_status(runtime: &RuntimeDirectory) -> Result<(), Box<dyn Error>> {
    let down = status(runtime.socket())?;
    let down = down
        .status
        .as_ref()
        .ok_or("down status payload is absent")?;
    if down.main_pid.is_some()
        || down.starts != 1
        || down.failures != 0
        || down.logger != LoggerStatus::Ready
        || down.last_result.is_none()
        || down.down_seconds.is_none()
    {
        return Err(format!("incomplete down runtime status: {down:?}").into());
    }
    Ok(())
}

fn prove_signal_burst_remains_generation_bound(
    socket: &Path,
    service: &str,
    generation: Generation,
) -> Result<(), Box<dyn Error>> {
    let signal = Request {
        operation: Operation::Signal,
        service: service.to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Exact(generation),
        scope: SignalScope::Main,
        signal: Some(Signal::WindowChange),
    };
    for _request in 0..32 {
        let response = request(socket, &signal)?;
        require_ok(&response, "generation-bound signal burst")?;
    }
    let response = status(socket)?;
    if require_state(&response, ServiceState::Ready)? != generation {
        return Err("signal burst changed the live generation".into());
    }
    Ok(())
}
