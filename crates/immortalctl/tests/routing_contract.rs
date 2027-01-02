//! Black-box contract for exhaustive control-operation routing.

#[path = "../../immortal-core/tests/support/command.rs"]
mod command;
#[path = "../../immortal-core/tests/support/test_directory.rs"]
mod test_directory;

use std::{
    error::Error, ffi::OsStr, fs::DirBuilder, io, os::unix::fs::DirBuilderExt, path::Path, thread,
    time::Duration,
};

use immortal_core::{
    control::{
        ControlListener, Operation, Request, Response, ResponseCode, Signal, SignalScope,
        read_request, write_response,
    },
    exit::ExitClass,
    runtime::CONTROL_SOCKET_NAME,
};
use tokio::{runtime::Builder, sync::oneshot};

use crate::command::{require_status, run};
use crate::test_directory::TestDirectory;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    let binary = Path::new(env!("CARGO_BIN_EXE_immortalctl"));
    let runtime = TestDirectory::new("routing")?;

    prove_startup_routes(binary, runtime.path())?;
    prove_control_routes(binary, runtime.path())?;
    prove_each_operation_reaches_the_supervisor(binary)
}

fn prove_startup_routes(binary: &Path, runtime: &Path) -> Result<(), Box<dyn Error>> {
    let help = run(binary, &[OsStr::new("--help")])?;
    require_status(help.status, ExitClass::Success, "help")?;

    // `-h` was the Go alias for `hup`, so asking the installed binary for help
    // used to signal a named service instead. It must display help and reach
    // no supervisor at all.
    let short_help = run(binary, &[OsStr::new("-h"), OsStr::new("api")])?;
    require_status(short_help.status, ExitClass::Success, "short help")?;
    if !String::from_utf8_lossy(&short_help.stdout).contains("Usage: immortalctl") {
        return Err("-h must display help rather than signal a service".into());
    }

    let subcommand_help = run(binary, &[OsStr::new("halt"), OsStr::new("--help")])?;
    require_status(
        subcommand_help.status,
        ExitClass::Success,
        "subcommand help",
    )?;

    let invalid = run(binary, &[OsStr::new("--definitely-invalid")])?;
    require_status(invalid.status, ExitClass::Usage, "invalid arguments")?;

    let status = run(binary, &[OsStr::new("--runtime-dir"), runtime.as_os_str()])?;
    require_status(status.status, ExitClass::Success, "default status route")
}

fn prove_control_routes(binary: &Path, runtime: &Path) -> Result<(), Box<dyn Error>> {
    for operation in ["start", "stop", "restart", "once", "exit", "halt"] {
        let output = run(
            binary,
            &[
                OsStr::new("--runtime-dir"),
                runtime.as_os_str(),
                OsStr::new(operation),
                OsStr::new("missing"),
            ],
        )?;
        require_status(output.status, ExitClass::NotFound, operation)?;
    }

    let signal = run(
        binary,
        &[
            OsStr::new("--runtime-dir"),
            runtime.as_os_str(),
            OsStr::new("signal"),
            OsStr::new("term"),
            OsStr::new("missing"),
        ],
    )?;
    require_status(signal.status, ExitClass::NotFound, "signal")
}

/// The supervisor receives the operation that was typed, for the named service.
fn prove_each_operation_reaches_the_supervisor(binary: &Path) -> Result<(), Box<dyn Error>> {
    for (words, operation, signal) in [
        (&["status"][..], Operation::Status, None),
        (&["start"], Operation::Start, None),
        (&["stop"], Operation::Stop, None),
        (&["restart"], Operation::Restart, None),
        (&["once"], Operation::Once, None),
        (&["exit"], Operation::Exit, None),
        (&["halt"], Operation::Halt, None),
        (&["signal", "usr2"], Operation::Signal, Some(Signal::User2)),
    ] {
        let runtime = TestDirectory::new("routed")?;
        let directory = runtime.path().join("api");
        DirBuilder::new().mode(0o700).create(&directory)?;
        let (stop, stopped) = oneshot::channel();
        let socket = directory.join(CONTROL_SOCKET_NAME);
        let (bound, ready) = std::sync::mpsc::channel();
        let supervisor = thread::spawn(move || answer_requests(&socket, &bound, stopped));
        ready.recv()?;

        let mut arguments = vec![
            OsStr::new("--no-wait"),
            OsStr::new("--runtime-dir"),
            runtime.path().as_os_str(),
        ];
        arguments.extend(words.iter().map(OsStr::new));
        arguments.push(OsStr::new("api"));
        let output = run(binary, &arguments);
        let _ended = stop.send(());
        let requests = supervisor
            .join()
            .map_err(|_| "the answering thread panicked")??;
        require_status(output?.status, ExitClass::Success, &words.join(" "))?;

        let last = requests.last().ok_or("no request arrived")?;
        if last.operation != operation
            || last.signal != signal
            || last.scope != SignalScope::Main
            || requests.iter().any(|request| request.service != "api")
        {
            return Err(format!("{words:?} was sent as {requests:?}").into());
        }
    }
    Ok(())
}

/// Accept every request as a supervisor would, until `stopped`, and return them.
fn answer_requests(
    socket: &Path,
    bound: &std::sync::mpsc::Sender<()>,
    mut stopped: oneshot::Receiver<()>,
) -> io::Result<Vec<Request>> {
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        let listener = ControlListener::bind(socket, 1)?;
        bound.send(()).map_err(io::Error::other)?;
        let mut requests = Vec::new();
        loop {
            let mut connection = tokio::select! {
                connection = listener.accept() => connection.map_err(io::Error::other)?,
                _ = &mut stopped => return Ok(requests),
            };
            requests.push(
                read_request(connection.stream_mut())
                    .await
                    .map_err(io::Error::other)?,
            );
            let response = Response {
                code: ResponseCode::Ok,
                generation: None,
                message: String::new(),
                status: None,
            };
            write_response(connection.stream_mut(), &response)
                .await
                .map_err(io::Error::other)?;
        }
    })
}
