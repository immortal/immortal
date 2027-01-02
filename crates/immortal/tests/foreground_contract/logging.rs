//! Where the output of a service goes: log file, logger, and the end of either.

use std::{
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, Instant},
};

use immortal_core::{
    control::{GenerationMatch, Operation, ResponseCode},
    exit::ExitClass,
    process::{SpawnFailure, SpawnStage},
    runtime::CONTROL_SOCKET_NAME,
    status::{LoggerLastResult, ServiceState},
};

use super::COMMAND_TIMEOUT;
use super::fixtures::{
    ChildGuard, ConfigFile, MarkerFile, TemporaryDirectory, assert_status, control_request, run,
    spawn_immortal, wait_for_childless_state_and_halt,
};

pub(super) fn prove_direct_logfile_and_logger_receive_both_streams(
    binary: &Path,
) -> Result<(), Box<dyn Error>> {
    let logfile = MarkerFile::new("direct-logfile");
    let logger_output = MarkerFile::new("direct-logger");
    let service_ready = MarkerFile::new("direct-logging-ready");
    let logger_script = format!("cat > '{}'", logger_output.path_str()?);
    let service_script = format!(
        "printf 'direct-stdout\\n'; printf 'direct-stderr\\n' >&2; : > '{}'; exec /bin/sleep 30",
        service_ready.path_str()?
    );
    let supervisor = ChildGuard::new(spawn_immortal(
        binary,
        [
            "--foreground",
            "--name",
            "direct-logging",
            "--logfile",
            logfile.path_str()?,
            "--logger",
            "/bin/sh",
            "-c",
            &logger_script,
            "--",
            "/bin/sh",
            "-c",
            &service_script,
        ],
    )?);
    service_ready.wait(COMMAND_TIMEOUT)?;
    let socket = TemporaryDirectory::test_home_path()
        .join(".immortal")
        .join("direct-logging")
        .join(CONTROL_SOCKET_NAME);
    let status = control_request(
        &socket,
        Operation::Status,
        "direct-logging",
        GenerationMatch::Any,
    )?;
    let generation = status
        .generation
        .ok_or("direct logging status omitted the live generation")?;
    let halt = control_request(
        &socket,
        Operation::Halt,
        "direct-logging",
        GenerationMatch::Exact(generation),
    )?;
    if halt.code != ResponseCode::Ok {
        return Err(format!("direct logging halt failed: {}", halt.message).into());
    }
    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "direct logfile and logger",
    )?;
    let logfile_actual = fs::read_to_string(&logfile.0)?;
    let logger_actual = fs::read_to_string(&logger_output.0)?;
    let mut logfile_lines: Vec<&str> = logfile_actual.lines().collect();
    let mut logger_lines: Vec<&str> = logger_actual.lines().collect();
    logfile_lines.sort_unstable();
    logger_lines.sort_unstable();
    if logfile_lines != ["direct-stderr", "direct-stdout"]
        || logger_lines != ["direct-stderr", "direct-stdout"]
    {
        return Err(format!(
            "direct logging lost or duplicated output: file={logfile_actual:?}, \
             logger={logger_actual:?}"
        )
        .into());
    }
    Ok(())
}

pub(super) fn prove_logger_exec_permission_denial(binary: &Path) -> Result<(), Box<dyn Error>> {
    let logger = MarkerFile::new("logger-no-execute");
    let service = MarkerFile::new("logger-permission-service");
    fs::write(&logger.0, "#!/bin/sh\nexec /bin/cat\n")?;
    fs::set_permissions(&logger.0, fs::Permissions::from_mode(0o600))?;
    let config = ConfigFile::new(
        "logger-permission",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, ': > \"$SERVICE_MARKER\"']\nenvironment:\n  SERVICE_MARKER: '{}'\nlogger: ['{}']\nlogger_restart:\n  max_retries: 0\nrestart:\n  policy: never\n  exit_when_done: true\n",
            service.path_str()?,
            logger.path_str()?
        ),
    )?;
    let supervisor = ChildGuard::new(spawn_immortal(
        binary,
        ["--foreground", "--config", config.path_str()?],
    )?);
    let socket = TemporaryDirectory::test_home_path()
        .join(".immortal")
        .join(config.service_name()?)
        .join(CONTROL_SOCKET_NAME);
    let status =
        wait_for_childless_state_and_halt(&socket, config.service_name()?, ServiceState::Failed)?;
    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "non-executable logger supervisor halt",
    )?;
    // Status alone must say why the logger never ran: a daemonized supervisor
    // has nowhere else to report it.
    let Some(LoggerLastResult::SpawnFailed(detail)) = status.logger_last_result else {
        return Err(format!(
            "status does not name the logger spawn failure: {:?}",
            status.logger_last_result
        )
        .into());
    };
    if detail.stage != SpawnStage::Execute
        || detail.failure != SpawnFailure::OperatingSystem
        || detail
            .os_error
            .map(std::io::Error::from_raw_os_error)
            .map(|error| error.kind())
            != Some(std::io::ErrorKind::PermissionDenied)
    {
        return Err(format!("unexpected logger spawn failure detail: {detail:?}").into());
    }
    if service.0.exists() {
        return Err("service started after logger execute permission denial".into());
    }
    Ok(())
}

pub(super) fn prove_lossless_pipe_backpressure(binary: &Path) -> Result<(), Box<dyn Error>> {
    const PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

    let writing = MarkerFile::new("backpressure-writing");
    let consuming = MarkerFile::new("backpressure-consuming");
    let finished = MarkerFile::new("backpressure-finished");
    let output = MarkerFile::new("backpressure-output");
    let config = ConfigFile::new(
        "logger-backpressure",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, ': > \"$WRITING\"; dd if=/dev/zero bs=1048576 count=16 2>/dev/null; : > \"$FINISHED\"']\nenvironment:\n  WRITING: '{}'\n  CONSUMING: '{}'\n  FINISHED: '{}'\n  OUTPUT: '{}'\nlogger: [/bin/sh, -c, 'while [ ! -e \"$WRITING\" ]; do sleep 0.01; done; sleep 1; : > \"$CONSUMING\"; cat > \"$OUTPUT\"']\nrestart:\n  policy: never\n  exit_when_done: true\n",
            writing.path_str()?,
            consuming.path_str()?,
            finished.path_str()?,
            output.path_str()?
        ),
    )?;
    assert_status(
        run(binary, ["--foreground", "--config", config.path_str()?]).map_err(|error| {
            std::io::Error::other(format!("logger backpressure contract failed: {error}"))
        })?,
        ExitClass::Success,
        "lossless logger backpressure",
    )?;
    let output_metadata = fs::metadata(&output.0)?;
    let consuming_at = fs::metadata(&consuming.0)?.modified()?;
    let finished_at = fs::metadata(&finished.0)?.modified()?;
    if output_metadata.len() != PAYLOAD_BYTES || finished_at < consuming_at {
        return Err(format!(
            "backpressure contract failed: bytes={}, consuming={consuming_at:?}, finished={finished_at:?}",
            output_metadata.len()
        )
        .into());
    }
    Ok(())
}

pub(super) fn prove_logger_drain_timeout_escalates(binary: &Path) -> Result<(), Box<dyn Error>> {
    let terminated = MarkerFile::new("logger-drain-terminated");
    let config = ConfigFile::new(
        "logger-drain-timeout",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'printf drain-timeout']\nenvironment:\n  TERM_MARKER: '{}'\nlogger: [/bin/sh, -c, 'trap \": > \\\"$TERM_MARKER\\\"\" TERM; cat >/dev/null; while :; do sleep 30; done']\nrestart:\n  policy: never\n  exit_when_done: true\n",
            terminated.path_str()?
        ),
    )?;
    let started = Instant::now();
    let child = spawn_immortal(binary, ["--foreground", "--config", config.path_str()?])?;
    assert_status(
        ChildGuard::new(child).wait(Duration::from_secs(20))?,
        ExitClass::Success,
        "logger drain timeout escalation",
    )?;
    if !terminated.0.exists() || started.elapsed() < Duration::from_secs(6) {
        return Err("logger was not drained, terminated, and escalated on schedule".into());
    }
    Ok(())
}
