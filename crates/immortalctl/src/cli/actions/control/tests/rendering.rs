//! Colors in the table, and what a dead supervisor is called.

use std::{
    error::Error,
    fs, io,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

use immortal_core::{
    control::{Response, ResponseCode},
    exit::ExitClass,
    runtime::RuntimeService,
    status::{ServiceState, StatusSnapshot},
    supervisor::StateMachine,
};

use super::{
    super::{
        super::{ActionError, OutputFormat},
        RuntimeOrigin, ScopedService, explained_error,
        output::render_output,
        record,
    },
    TestDirectory,
};

fn rendered(
    state: ServiceState,
    format: OutputFormat,
    colored: bool,
) -> Result<String, Box<dyn Error>> {
    let mut status = StatusSnapshot::from_machine(&StateMachine::default());
    status.state = state;
    let service = ScopedService {
        origin: RuntimeOrigin::User,
        service: RuntimeService {
            name: "api".to_owned(),
            directory: "/r/api".into(),
            socket: "/r/api/immortal.sock".into(),
            owner_uid: 0,
        },
    };
    let response = Response {
        code: ResponseCode::Ok,
        generation: None,
        message: "status".to_owned(),
        status: Some(status),
    };
    let mut output = Vec::new();
    render_output(
        &mut output,
        &[record(&service, response)],
        format,
        true,
        colored,
    )?;
    Ok(String::from_utf8(output)?)
}

/// Regression: `--color` was accepted and did nothing.
#[test]
fn only_a_colored_table_carries_color_codes() -> Result<(), Box<dyn Error>> {
    for (state, code) in [
        (ServiceState::Ready, "\u{1b}[32mready\u{1b}[0m"),
        (ServiceState::Backoff, "\u{1b}[33mbackoff\u{1b}[0m"),
        (ServiceState::Failed, "\u{1b}[31mfailed\u{1b}[0m"),
    ] {
        let colored = rendered(state, OutputFormat::Table, true)?;
        assert!(colored.contains(code), "{colored:?}");
        let plain = rendered(state, OutputFormat::Table, false)?;
        assert!(!plain.contains('\u{1b}'), "{plain:?}");
        assert_eq!(plain.matches('\t').count(), colored.matches('\t').count());
        assert!(!rendered(state, OutputFormat::Json, true)?.contains("\\u001b"));
    }
    Ok(())
}

/// Regression: a killed supervisor was only "connection refused".
#[test]
fn a_killed_supervisor_is_named_and_other_errors_are_kept() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("control")?;
    let directory = fs::canonicalize(root.path())?.join("api");
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let service = RuntimeService {
        name: "api".to_owned(),
        socket: directory.join("immortal.sock"),
        owner_uid: fs::metadata(&directory)?.uid(),
        directory,
    };
    let refused = ActionError::Connect(io::ErrorKind::ConnectionRefused.into());
    assert!(explained_error(&refused, &service).contains("was killed"));
    let other = ActionError::ConnectTimeout;
    assert_eq!(explained_error(&other, &service), other.to_string());
    Ok(())
}

/// Regression: a reader that closed the pipe made JSON output an internal
/// failure, while the table reported failed output.
#[test]
fn a_closed_pipe_is_an_output_failure_in_every_format() -> Result<(), Box<dyn Error>> {
    for format in [OutputFormat::Json, OutputFormat::Table] {
        let (reader, mut writer) = io::pipe()?;
        drop(reader);
        match render_output(&mut writer, &[], format, false, false) {
            Err(error @ ActionError::Output(_)) => {
                assert_eq!(error.exit_class(), ExitClass::IoError);
            }
            other => return Err(format!("{format:?} returned {other:?}").into()),
        }
    }
    Ok(())
}
