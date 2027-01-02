//! Black-box contracts for the first operational `immortal --foreground` path.

#[path = "../support/stderr_log.rs"]
mod stderr_log;

mod fixtures;
mod logging;

use std::{
    error::Error,
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use immortal_core::{
    exit::ExitClass,
    process::{ProcessGroupId, ProcessId, ProcessSignal, SignalTarget, signal as deliver_signal},
    runtime::{CONTROL_SOCKET_NAME, SUPERVISOR_LOCK_NAME},
    status::ServiceState,
};

use self::fixtures::{
    ChildGuard, ConfigFile, HomeAlias, MarkerFile, TemporaryDirectory, assert_status, run,
    run_with_home, spawn_immortal, wait_for_childless_state_and_halt,
};
use self::stderr_log::StderrLog;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TRUE_PROGRAM: &str = "/usr/bin/true";

fn main() -> Result<(), Box<dyn Error>> {
    let _stderr_log = StderrLog::create()?;
    let binary = Path::new(env!("CARGO_BIN_EXE_immortal"));
    let home = TemporaryDirectory::new("real")?;
    let _home_alias = HomeAlias::new(&home.0)?;
    let runtime_root = home.join(".immortal");
    prove_configuration_checks(binary)?;
    prove_the_automatic_runtime(binary, &runtime_root)?;
    prove_startup_failures_and_readiness(binary)?;
    prove_the_retry_limit(binary, &runtime_root)?;
    prove_exit_after_exhausted_retries(binary)?;
    prove_unsafe_names_are_refused(binary)?;
    prove_the_configured_user(binary)?;
    prove_the_daemon_launcher(binary)?;
    prove_refused_arguments(binary)?;
    prove_the_environment_directory(binary, &runtime_root)?;
    prove_pid_files(binary)?;
    prove_a_signal_ends_supervision(binary, "terminate", ProcessSignal::Terminate)?;
    prove_a_signal_ends_supervision(binary, "interrupt", ProcessSignal::Interrupt)?;
    prove_terminal_interrupt_runs_ordered_shutdown(binary)?;
    logging::prove_direct_logfile_and_logger_receive_both_streams(binary)?;
    logging::prove_logger_exec_permission_denial(binary)?;
    logging::prove_lossless_pipe_backpressure(binary)?;
    logging::prove_logger_drain_timeout_escalates(binary)?;
    prove_unsafe_user_runtime_root_is_rejected(binary)?;
    Ok(())
}

/// Only the strict version 2 schema passes a check.
fn prove_configuration_checks(binary: &Path) -> Result<(), Box<dyn Error>> {
    let legacy = ConfigFile::new("legacy-check", "cmd: /bin/true\n")?;
    assert_status(
        run(binary, ["--config", legacy.path_str()?, "--check-config"])?,
        ExitClass::Configuration,
        "unversioned configuration check",
    )?;
    let canonical = ConfigFile::new("canonical-check", "version: 2\ncommand: [/bin/true]\n")?;
    assert_status(
        run(
            binary,
            ["--config", canonical.path_str()?, "--check-config"],
        )?,
        ExitClass::Success,
        "strict version two configuration check",
    )?;
    Ok(())
}

/// A definition runs in a private directory named after its file.
fn prove_the_automatic_runtime(binary: &Path, runtime_root: &Path) -> Result<(), Box<dyn Error>> {
    let success = ConfigFile::new(
        "success",
        "version: 2\ncommand: [/bin/sh, -c, 'exit 0']\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(binary, ["--foreground", "--config", success.path_str()?])?,
        ExitClass::Success,
        "successful foreground configuration",
    )?;
    let runtime_metadata = fs::symlink_metadata(runtime_root)?;
    if runtime_metadata.permissions().mode() & 0o777 != 0o700 {
        return Err("automatic user runtime root was not created with mode 0700".into());
    }
    let automatic_service = runtime_root.join(success.service_name()?);
    if !automatic_service.join(SUPERVISOR_LOCK_NAME).is_file() {
        return Err("config filename stem did not select the automatic service runtime".into());
    }
    let env_alias = ConfigFile::new(
        "env-alias",
        "version: 2\ncommand: [/bin/sh, -c, 'test \"$DEBUG\" = 1 && test \"$ENVIRONMENT\" = production']\nenv:\n  DEBUG: 1\n  ENVIRONMENT: production\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(binary, ["--foreground", "--config", env_alias.path_str()?])?,
        ExitClass::Success,
        "version two env alias",
    )?;
    Ok(())
}

/// A service that cannot start, or is not ready in time, is a temporary failure.
fn prove_startup_failures_and_readiness(binary: &Path) -> Result<(), Box<dyn Error>> {
    let failed_exec = ConfigFile::new(
        "failed-exec",
        "version: 2\ncommand: [/definitely/not/an/immortal-cli-executable]\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(
            binary,
            ["--foreground", "--config", failed_exec.path_str()?],
        )?,
        ExitClass::TemporaryFailure,
        "failed executable",
    )?;

    let readiness = ConfigFile::new(
        "readiness",
        "version: 2\ncommand: [/bin/sh, -c, 'eval \"printf \\\"READY\\\\n\\\" >&$IMMORTAL_READY_FD\"']\nreadiness:\n  mode: notify-fd\n  timeout_seconds: 2\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(binary, ["--foreground", "--config", readiness.path_str()?])?,
        ExitClass::Success,
        "descriptor readiness",
    )?;

    let invalid_readiness = ConfigFile::new(
        "invalid-readiness",
        "version: 2\ncommand: [/bin/sh, -c, 'eval \"printf \\\"WRONG\\\\n\\\" >&$IMMORTAL_READY_FD\"; exec sleep 30']\nreadiness:\n  mode: notify-fd\n  timeout_seconds: 2\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(
            binary,
            ["--foreground", "--config", invalid_readiness.path_str()?],
        )?,
        ExitClass::TemporaryFailure,
        "invalid descriptor readiness",
    )?;

    let readiness_timeout = ConfigFile::new(
        "readiness-timeout",
        "version: 2\ncommand: [/bin/sleep, '30']\nreadiness:\n  mode: notify-fd\n  timeout_seconds: 1\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(
            binary,
            ["--foreground", "--config", readiness_timeout.path_str()?],
        )?,
        ExitClass::TemporaryFailure,
        "descriptor readiness timeout",
    )?;
    Ok(())
}

/// A service without retries stays failed until its supervisor is halted.
fn prove_the_retry_limit(binary: &Path, runtime_root: &Path) -> Result<(), Box<dyn Error>> {
    let retry_service = runtime_root.join("retry-limit");
    let retry_supervisor = ChildGuard::new(spawn_immortal(
        binary,
        [
            "--foreground",
            "--name",
            "retry-limit",
            "--retries",
            "0",
            TRUE_PROGRAM,
        ],
    )?);
    let retry_socket = retry_service.join(CONTROL_SOCKET_NAME);
    wait_for_childless_state_and_halt(&retry_socket, "retry-limit", ServiceState::Failed)?;
    assert_status(
        retry_supervisor.wait(COMMAND_TIMEOUT).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("retry-limited supervisor did not halt: {error}"),
            )
        })?,
        ExitClass::Success,
        "retry-limited supervisor halt",
    )?;
    if !retry_service.join(SUPERVISOR_LOCK_NAME).is_file() {
        return Err("direct service name did not select the automatic service runtime".into());
    }
    Ok(())
}

/// The supervisor ends after the last retry, with every attempt logged.
fn prove_exit_after_exhausted_retries(binary: &Path) -> Result<(), Box<dyn Error>> {
    let exhausted_attempts = MarkerFile::new("exit-after-retries-attempts");
    let exhausted_log = MarkerFile::new("exit-after-retries-log");
    let exhausted = ConfigFile::new(
        "exit-after-retries",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'printf x >> \"$ATTEMPTS\"; printf \"attempt\\\\n\"; exit 1']\nenvironment:\n  ATTEMPTS: '{}'\nrestart:\n  policy: on-failure\n  exit_when_done: true\n  limits:\n    max_retries: 3\n  backoff:\n    initial_seconds: 1\n    max_seconds: 1\n    multiplier: 1\n    jitter_percent: 0\n    reset_after_seconds: 60\nlog:\n  file: '{}'\n",
            exhausted_attempts.path_str()?,
            exhausted_log.path_str()?
        ),
    )?;
    assert_status(
        run(binary, ["--foreground", "--config", exhausted.path_str()?])?,
        ExitClass::TemporaryFailure,
        "exit after exhausted retries",
    )?;
    if fs::read_to_string(&exhausted_attempts.0)? != "xxxx" {
        return Err(
            "max_retries did not permit exactly three retries after the initial start".into(),
        );
    }
    if fs::read_to_string(&exhausted_log.0)?.lines().count() != 4 {
        return Err("terminal retry exhaustion did not drain all four logged generations".into());
    }
    Ok(())
}

/// A name that is no plain directory name is refused.
fn prove_unsafe_names_are_refused(binary: &Path) -> Result<(), Box<dyn Error>> {
    assert_status(
        run(binary, ["--foreground", "--name", ".hidden", TRUE_PROGRAM])?,
        ExitClass::Configuration,
        "unsafe direct service name",
    )?;
    let unsafe_stem = ConfigFile::new(
        "unsafe stem",
        "version: 2\ncommand: [/bin/true]\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run(
            binary,
            ["--foreground", "--config", unsafe_stem.path_str()?],
        )?,
        ExitClass::Configuration,
        "unsafe configuration filename stem",
    )?;
    Ok(())
}

/// The configured user is applied.
fn prove_the_configured_user(binary: &Path) -> Result<(), Box<dyn Error>> {
    let effective = nix::unistd::geteuid();
    let account = nix::unistd::User::from_uid(effective)?
        .ok_or("effective account is absent from the user database")?;
    let credentialed = ConfigFile::new(
        "credentialed",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'test \"$(id -u)\" = \"$EXPECTED_UID\"']\nuser: {}\nenvironment:\n  EXPECTED_UID: '{}'\nrestart:\n  policy: never\n  exit_when_done: true\n",
            account.name,
            effective.as_raw()
        ),
    )?;
    assert_status(
        run(
            binary,
            ["--foreground", "--config", credentialed.path_str()?],
        )?,
        ExitClass::Success,
        "configured user transition",
    )?;
    Ok(())
}

/// The launcher reports whether the daemon could initialize.
fn prove_the_daemon_launcher(binary: &Path) -> Result<(), Box<dyn Error>> {
    let daemon_marker = MarkerFile::new("daemon-ready");
    let daemon = ConfigFile::new(
        "daemon",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'printf ready > \"$MARKER\"']\nenvironment:\n  MARKER: '{}'\nrestart:\n  policy: never\n  exit_when_done: true\n",
            daemon_marker.path_str()?
        ),
    )?;
    assert_status(
        run(binary, ["--config", daemon.path_str()?])?,
        ExitClass::Success,
        "checked daemon launcher",
    )?;
    daemon_marker.wait(COMMAND_TIMEOUT)?;
    assert_status(
        run(
            binary,
            [
                "--config",
                daemon.path_str()?,
                "--control-dir",
                "relative/runtime",
            ],
        )?,
        ExitClass::Configuration,
        "checked daemon initialization failure",
    )?;
    Ok(())
}

/// Unknown accounts, removed options, and unbounded delays are refused.
fn prove_refused_arguments(binary: &Path) -> Result<(), Box<dyn Error>> {
    let stranger = ConfigFile::new(
        "stranger",
        "version: 2\ncommand: [/bin/true]\nuser: immortal-no-such-user\n",
    )?;
    assert_status(
        run(binary, ["--check-config", "--config", stranger.path_str()?])?,
        ExitClass::Configuration,
        "check of a definition for an unknown account",
    )?;
    assert_status(
        run(binary, ["--log-file", "/tmp/removed.log", TRUE_PROGRAM])?,
        ExitClass::Usage,
        "removed nonoperational option",
    )?;
    // Regression: an unbounded `--wait` reached the executor unvalidated and
    // aborted the supervisor while scheduling its start deadline.
    for wait in ["18446744073709551615", "31536001"] {
        assert_status(
            run(
                binary,
                [
                    "--foreground",
                    "--name",
                    "delayed",
                    "-w",
                    wait,
                    TRUE_PROGRAM,
                ],
            )?,
            ExitClass::Usage,
            "start delay beyond the schedule bound",
        )?;
    }
    Ok(())
}

/// Variables come from the first line of each file of a directory.
fn prove_the_environment_directory(
    binary: &Path,
    runtime_root: &Path,
) -> Result<(), Box<dyn Error>> {
    let environment = TemporaryDirectory::new("environment")?;
    let environment_marker = MarkerFile::new("environment-loaded");
    fs::write(environment.join("FROM_FILE"), "first\nignored\n")?;
    fs::write(environment.join("EMPTY_VALUE"), "\nignored\n")?;
    fs::write(
        environment.join("MARKER"),
        format!("{}\n", environment_marker.path_str()?),
    )?;
    let environment_supervisor = ChildGuard::new(spawn_immortal(
        binary,
        [
            "--foreground",
            "--name",
            "environment-directory",
            "--retries",
            "0",
            "--env-dir",
            environment.path_str()?,
            "/bin/sh",
            "-c",
            "test \"$FROM_FILE\" = first && test -z \"$EMPTY_VALUE\" && : > \"$MARKER\"",
        ],
    )?);
    if !environment_marker.0.exists() {
        environment_marker.wait(COMMAND_TIMEOUT)?;
    }
    wait_for_childless_state_and_halt(
        &runtime_root
            .join("environment-directory")
            .join(CONTROL_SOCKET_NAME),
        "environment-directory",
        ServiceState::Failed,
    )?;
    assert_status(
        environment_supervisor
            .wait(COMMAND_TIMEOUT)
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("environment-directory supervisor did not halt: {error}"),
                )
            })?,
        ExitClass::Success,
        "environment-directory supervisor halt",
    )?;
    let missing_environment = environment.join("missing");
    let missing_environment = missing_environment
        .to_str()
        .ok_or("temporary environment path is not UTF-8")?;
    assert_status(
        run(
            binary,
            [
                "--foreground",
                "--name",
                "missing-environment-directory",
                "--env-dir",
                missing_environment,
                TRUE_PROGRAM,
            ],
        )?,
        ExitClass::Configuration,
        "missing direct environment directory",
    )?;
    Ok(())
}

/// PID files name the supervisor and its child, and go with them.
fn prove_pid_files(binary: &Path) -> Result<(), Box<dyn Error>> {
    let supervisor_pid = MarkerFile::new("supervisor-pid");
    let main_pid = MarkerFile::new("main-pid");
    let pid_config = ConfigFile::new(
        "pid-files",
        &format!(
            "version: 2\ncommand: [/bin/sleep, '1']\npid_files:\n  supervisor: '{}'\n  main: '{}'\nrestart:\n  policy: never\n  exit_when_done: true\n",
            supervisor_pid.path_str()?,
            main_pid.path_str()?
        ),
    )?;
    let pid_supervisor = ChildGuard::new(spawn_immortal(
        binary,
        ["--foreground", "--config", pid_config.path_str()?],
    )?);
    supervisor_pid.wait(COMMAND_TIMEOUT)?;
    main_pid.wait(COMMAND_TIMEOUT)?;
    let published_supervisor: u32 = fs::read_to_string(&supervisor_pid.0)?.trim().parse()?;
    let published_main: u32 = fs::read_to_string(&main_pid.0)?.trim().parse()?;
    if published_supervisor != pid_supervisor.id() || published_main == 0 {
        return Err("PID files did not publish the owned supervisor and child".into());
    }
    assert_status(
        pid_supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "PID file lifecycle",
    )?;
    if supervisor_pid.0.exists() || main_pid.0.exists() {
        return Err("owned PID files remained after supervision ended".into());
    }
    Ok(())
}

/// A signal to the supervisor alone stops its service and ends it cleanly.
fn prove_a_signal_ends_supervision(
    binary: &Path,
    name: &str,
    signal: ProcessSignal,
) -> Result<(), Box<dyn Error>> {
    let ready = MarkerFile::new(&format!("{name}-ready"));
    let config = ConfigFile::new(
        name,
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'printf ready > \"$MARKER\"; exec /bin/sleep 30']\nenvironment:\n  MARKER: '{}'\n",
            ready.path_str()?
        ),
    )?;
    let child = ChildGuard::new(spawn_immortal(
        binary,
        ["--foreground", "--config", config.path_str()?],
    )?);
    ready.wait(COMMAND_TIMEOUT)?;
    let process = ProcessId::new(i32::try_from(child.id())?)
        .ok_or("immortal supervisor PID must be positive")?;
    deliver_signal(SignalTarget::Process(process), signal)?;
    assert_status(child.wait(COMMAND_TIMEOUT)?, ExitClass::Success, name)
}

fn prove_unsafe_user_runtime_root_is_rejected(binary: &Path) -> Result<(), Box<dyn Error>> {
    let home = TemporaryDirectory::new("bad")?;
    let root = home.join(".immortal");
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let config = ConfigFile::new(
        "bad-root",
        "version: 2\ncommand: [/bin/true]\nrestart:\n  policy: never\n  exit_when_done: true\n",
    )?;
    assert_status(
        run_with_home(
            binary,
            ["--foreground", "--config", config.path_str()?],
            &home.0,
        )?,
        ExitClass::Permission,
        "unsafe automatic user runtime root",
    )
}

/// Regression: a terminal interrupt must reach only the supervisor.
///
/// Ctrl-C is delivered to the whole foreground process group. The broker was
/// forked into the supervisor's group and installs no terminal-signal handler,
/// so it died by default action; every containment guard then failed closed and
/// killed the workload group outright, bypassing the ordered `SIGTERM` and
/// grace period. Trapping `SIGTERM` in the service makes the difference
/// observable: the marker exists only when the ordered shutdown actually ran.
fn prove_terminal_interrupt_runs_ordered_shutdown(binary: &Path) -> Result<(), Box<dyn Error>> {
    let ready = MarkerFile::new("group-interrupt-ready");
    let stopped = MarkerFile::new("group-interrupt-stopped");
    let config = ConfigFile::new(
        "group-interrupt",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, 'trap \"printf stopped > \\\"$STOPPED\\\"; exit 0\" TERM; printf ready > \"$READY\"; while true; do sleep 0.05; done']\nenvironment:\n  READY: '{}'\n  STOPPED: '{}'\n",
            ready.path_str()?,
            stopped.path_str()?
        ),
    )?;

    // Stand in for the terminal's foreground process group so the interrupt
    // cannot reach this test runner.
    let child = Command::new(binary)
        .args(["--foreground", "--config", config.path_str()?])
        .env("HOME", TemporaryDirectory::test_home_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(StderrLog::stdio()?)
        .process_group(0)
        .spawn()?;
    let child = ChildGuard::new(child);
    ready.wait(COMMAND_TIMEOUT)?;

    let group = ProcessGroupId::try_from(i32::try_from(child.id())?)?;
    deliver_signal(SignalTarget::Group(group), ProcessSignal::Interrupt)?;

    assert_status(
        child.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "terminal interrupt to the supervisor process group",
    )?;
    stopped.wait(COMMAND_TIMEOUT)?;
    Ok(())
}
