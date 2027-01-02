//! Tests for the server loop, its clients, and its accept failures.

use std::{error::Error, io, sync::Arc};

use tokio::{
    io::AsyncWriteExt,
    net::UnixStream,
    sync::{mpsc, watch},
};

use super::{
    super::{
        AcceptError, ControlListener, GenerationMatch, Operation, Request, Response, ResponseCode,
        SignalScope, read_response, write_request,
    },
    accept_error_is_exhaustion, accept_error_is_transient, run_control_server,
};
use crate::{status::StatusSnapshot, supervisor::StateMachine, test_directory::TestDirectory};

#[tokio::test(flavor = "current_thread")]
async fn server_loop_isolates_bad_clients_and_dispatches_authenticated_requests()
-> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("immortal.sock");
    let listener = Arc::new(ControlListener::bind(&path, 2)?);
    let owner_uid = listener.owner_uid();
    let (sender, mut commands) = mpsc::channel(1);
    let (shutdown_sender, shutdown) = watch::channel(false);
    let mut server = tokio::spawn(run_control_server(Arc::clone(&listener), sender, shutdown));

    let mut malformed = UnixStream::connect(&path).await?;
    malformed.write_all(b"bad").await?;
    drop(malformed);

    let request = Request {
        operation: Operation::Status,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let client = async {
        let mut stream = UnixStream::connect(&path).await?;
        write_request(&mut stream, &request).await?;
        let response = read_response(&mut stream).await?;
        Ok::<Response, Box<dyn Error>>(response)
    };
    let dispatch = async {
        let Some(command) = commands.recv().await else {
            let result = (&mut server).await;
            return Err(format!("control server stopped before dispatch: {result:?}").into());
        };
        assert_eq!(command.request(), &request);
        assert!(command.peer().uid == 0 || command.peer().uid == owner_uid);
        command
            .respond(Response {
                code: ResponseCode::Ok,
                generation: None,
                message: "dispatched".to_owned(),
                status: Some(StatusSnapshot::from_machine(&StateMachine::default())),
            })
            .map_err(|_| "client disconnected before response")?;
        Ok::<(), Box<dyn Error>>(())
    };
    let (client_result, dispatch_result) = tokio::join!(client, dispatch);
    dispatch_result?;
    assert_eq!(client_result?.message, "dispatched");

    shutdown_sender.send(true)?;
    server.await??;
    Ok(())
}

/// Regression: shutdown aborted every connection task, so the reply the
/// supervisor had just queued, typically to the halt that ended it, could be
/// lost and the client saw the connection close instead of success.
#[tokio::test(flavor = "current_thread")]
async fn server_shutdown_delivers_a_response_that_was_already_queued() -> Result<(), Box<dyn Error>>
{
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("immortal.sock");
    let listener = Arc::new(ControlListener::bind(&path, 2)?);
    let (sender, mut commands) = mpsc::channel(1);
    let (shutdown_sender, shutdown) = watch::channel(false);
    let server = tokio::spawn(run_control_server(Arc::clone(&listener), sender, shutdown));

    let request = Request {
        operation: Operation::Halt,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::NoChild,
        scope: SignalScope::Group,
        signal: None,
    };
    let mut answered = UnixStream::connect(&path).await?;
    write_request(&mut answered, &request).await?;
    let command = commands.recv().await.ok_or("control server stopped")?;
    // A second client is still waiting for an answer that never comes.
    let mut unanswered = UnixStream::connect(&path).await?;
    write_request(&mut unanswered, &request).await?;
    let pending = commands.recv().await.ok_or("control server stopped")?;

    // Shutdown is requested and the response queued without yielding between
    // them, so the server sees both when it runs next, shutdown first.
    shutdown_sender.send(true)?;
    command
        .respond(Response {
            code: ResponseCode::Ok,
            generation: None,
            message: "halted".to_owned(),
            status: None,
        })
        .map_err(|_| "client disconnected before response")?;

    assert_eq!(read_response(&mut answered).await?.message, "halted");
    server.await??;
    assert!(
        read_response(&mut unanswered).await.is_err(),
        "a request without a queued response is dropped at shutdown"
    );
    drop(pending);
    Ok(())
}

#[test]
fn accept_classification_separates_peer_and_resource_faults_from_listener_faults() {
    for kind in [
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::Interrupted,
        io::ErrorKind::WouldBlock,
    ] {
        let error = io::Error::new(kind, "peer or scheduling fault");
        assert!(
            accept_error_is_transient(&error),
            "{kind:?} must be transient"
        );
        assert!(
            !accept_error_is_exhaustion(&error),
            "{kind:?} must not be paced as exhaustion"
        );
    }

    for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
        let error = io::Error::from_raw_os_error(errno);
        assert!(
            accept_error_is_transient(&error),
            "errno {errno} must be transient"
        );
        assert!(
            accept_error_is_exhaustion(&error),
            "errno {errno} must be paced"
        );
    }

    for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EFAULT] {
        let error = io::Error::from_raw_os_error(errno);
        assert!(
            !accept_error_is_transient(&error),
            "errno {errno} must stay fatal"
        );
    }
}

/// A burst of aborted peers must leave the control server usable.
///
/// A peer that disconnects before the server reads its credentials surfaces
/// either as a credential failure or, depending on the platform and timing, as
/// an aborted accept. Both are attributable to the peer, so neither may end
/// `run_control_server` and take the supervisor down with it.
#[tokio::test(flavor = "current_thread")]
async fn server_loop_survives_aborted_peers() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("immortal.sock");
    let listener = Arc::new(ControlListener::bind(&path, 2)?);
    let (sender, mut commands) = mpsc::channel(1);
    let (shutdown_sender, shutdown) = watch::channel(false);
    let mut server = tokio::spawn(run_control_server(Arc::clone(&listener), sender, shutdown));

    for _ in 0..32 {
        drop(UnixStream::connect(&path).await?);
        tokio::task::yield_now().await;
    }

    let request = Request {
        operation: Operation::Status,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let client = async {
        let mut stream = UnixStream::connect(&path).await?;
        write_request(&mut stream, &request).await?;
        let response = read_response(&mut stream).await?;
        Ok::<Response, Box<dyn Error>>(response)
    };
    let dispatch = async {
        // Aborted peers never reach dispatch, so the only command is the
        // legitimate request above.
        let Some(command) = commands.recv().await else {
            let result = (&mut server).await;
            return Err(format!("control server stopped after aborted peers: {result:?}").into());
        };
        command
            .respond(Response {
                code: ResponseCode::Ok,
                generation: None,
                message: "survived".to_owned(),
                status: Some(StatusSnapshot::from_machine(&StateMachine::default())),
            })
            .map_err(|_| "client disconnected before response")?;
        Ok::<(), Box<dyn Error>>(())
    };
    let (client_result, dispatch_result) = tokio::join!(client, dispatch);
    dispatch_result?;
    assert_eq!(client_result?.message, "survived");

    shutdown_sender.send(true)?;
    server.await??;
    Ok(())
}

/// Absorbing transient accept failures must not remove the loop's exit paths.
#[tokio::test(flavor = "current_thread")]
async fn server_loop_still_stops_when_the_supervisor_is_gone() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("immortal.sock");
    let listener = Arc::new(ControlListener::bind(&path, 1)?);
    let (sender, commands) = mpsc::channel(1);
    let (_shutdown_sender, shutdown) = watch::channel(false);
    let server = tokio::spawn(run_control_server(Arc::clone(&listener), sender, shutdown));

    drop(commands);
    match server.await? {
        Err(AcceptError::ShuttingDown) => Ok(()),
        other => Err(format!("orphaned control server did not stop: {other:?}").into()),
    }
}
