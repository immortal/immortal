use std::{error::Error, path::PathBuf};

use clap::error::ErrorKind;
use immortal_core::{config::MAX_SCHEDULE_SECONDS, executor::SupervisorOrigin};

use super::action;
use crate::cli::{
    actions::{Action, DirectService, RuntimeIdentity},
    commands,
};

#[test]
fn selects_config_check() -> Result<(), Box<dyn Error>> {
    let matches = commands::new().try_get_matches_from([
        "immortal",
        "--config",
        "run.yml",
        "--check-config",
    ])?;
    assert_eq!(
        action(&matches)?,
        Action::CheckConfig(PathBuf::from("run.yml"))
    );
    Ok(())
}

#[test]
fn preserves_direct_argv() -> Result<(), Box<dyn Error>> {
    let matches = commands::new().try_get_matches_from([
        "immortal",
        "--name",
        "shell",
        "/bin/sh",
        "-c",
        "echo ready",
        "--child-option",
    ])?;
    assert_eq!(
        action(&matches)?,
        Action::SuperviseCommand(DirectService {
            child_pid: None,
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "echo ready".to_owned(),
                "--child-option".to_owned(),
            ],
            environment_directory: None,
            foreground: false,
            logfile: None,
            logger: None,
            retries: -1,
            runtime_identity: RuntimeIdentity::Name("shell".to_owned()),
            start_delay_seconds: 0,
            supervisor_pid: None,
            user: None,
            working_directory: None,
        })
    );
    Ok(())
}

#[test]
fn captures_supported_direct_options() -> Result<(), Box<dyn Error>> {
    let matches = commands::new().try_get_matches_from([
        "immortal",
        "--foreground",
        "--name",
        "true-test",
        "--retries",
        "3",
        "--wait",
        "2",
        "--working-dir",
        "/tmp",
        "--child-pid",
        "/tmp/child.pid",
        "--supervisor-pid",
        "/tmp/supervisor.pid",
        "--env-dir",
        "/tmp/environment",
        "--logfile",
        "/tmp/service.log",
        "--user",
        "service-account",
        "--logger",
        "/usr/bin/logger",
        "-t",
        "service",
        "--",
        "/bin/true",
    ])?;
    assert_eq!(
        action(&matches)?,
        Action::SuperviseCommand(DirectService {
            child_pid: Some(PathBuf::from("/tmp/child.pid")),
            command: vec!["/bin/true".to_owned()],
            environment_directory: Some(PathBuf::from("/tmp/environment")),
            foreground: true,
            logfile: Some(PathBuf::from("/tmp/service.log")),
            logger: Some(vec![
                "/usr/bin/logger".to_owned(),
                "-t".to_owned(),
                "service".to_owned(),
            ]),
            retries: 3,
            runtime_identity: RuntimeIdentity::Name("true-test".to_owned()),
            start_delay_seconds: 2,
            supervisor_pid: Some(PathBuf::from("/tmp/supervisor.pid")),
            user: Some("service-account".to_owned()),
            working_directory: Some(PathBuf::from("/tmp")),
        })
    );
    Ok(())
}

#[test]
fn carries_an_exact_control_directory_for_commands_and_configs() -> Result<(), Box<dyn Error>> {
    let command = commands::new().try_get_matches_from([
        "immortal",
        "--control-dir",
        "/run/immortal/api",
        "/bin/true",
    ])?;
    let Action::SuperviseCommand(command) = action(&command)? else {
        return Err("expected a direct command action".into());
    };
    assert_eq!(
        command.runtime_identity,
        RuntimeIdentity::ControlDirectory(PathBuf::from("/run/immortal/api"))
    );
    let config = commands::new().try_get_matches_from([
        "immortal",
        "--config",
        "run.yml",
        "--control-dir",
        "/run/immortal/api",
    ])?;
    assert_eq!(
        action(&config)?,
        Action::SuperviseConfig {
            control_directory: Some(PathBuf::from("/run/immortal/api")),
            path: PathBuf::from("run.yml"),
            foreground: false,
            origin: SupervisorOrigin::Operator,
        }
    );

    let managed = commands::new().try_get_matches_from([
        "immortal",
        "--config",
        "run.yml",
        "--control-dir",
        "/run/immortal/api",
        "--managed",
    ])?;
    assert!(matches!(
        action(&managed)?,
        Action::SuperviseConfig {
            origin: SupervisorOrigin::Manager,
            ..
        }
    ));
    Ok(())
}

#[test]
fn accepts_the_largest_supported_start_delay() -> Result<(), Box<dyn Error>> {
    let matches = commands::new().try_get_matches_from([
        "immortal",
        "--name",
        "delayed",
        "--wait",
        &MAX_SCHEDULE_SECONDS.to_string(),
        "/bin/true",
    ])?;
    let Action::SuperviseCommand(command) = action(&matches)? else {
        return Err("expected a direct command action".into());
    };
    assert_eq!(command.start_delay_seconds, MAX_SCHEDULE_SECONDS);
    Ok(())
}

#[test]
fn rejects_a_start_delay_beyond_the_schedule_bound() {
    for wait in [
        MAX_SCHEDULE_SECONDS.saturating_add(1).to_string(),
        u64::MAX.to_string(),
    ] {
        let parsed = commands::new().try_get_matches_from([
            "immortal",
            "--name",
            "delayed",
            "--wait",
            &wait,
            "/bin/true",
        ]);
        assert!(
            parsed.is_err_and(|error| error.kind() == ErrorKind::ValueValidation),
            "--wait {wait} was not rejected as an out-of-range value"
        );
    }
}
