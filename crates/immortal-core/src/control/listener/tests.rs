//! Tests for the control socket and who may connect to it.

use std::{error::Error, fs, os::unix::fs::MetadataExt, path::Path, time::Duration};

use tokio::{net::UnixStream, time::timeout};

use super::{
    super::{
        AcceptError, ControlListener, GenerationMatch, Operation, Request, ResponseCode,
        SignalScope, read_request, read_response, write_request,
    },
    peer_is_authorized,
};
use crate::test_directory::TestDirectory;

#[tokio::test(flavor = "current_thread")]
async fn owned_listener_restricts_mode_and_authenticates_owner() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    let listener = ControlListener::bind(&path, 2)?;
    let mut client = UnixStream::connect(&path).await?;
    let mut connection = listener.accept().await?;

    assert_eq!(connection.peer().uid, listener.owner_uid());
    assert_eq!(fs::symlink_metadata(&path)?.mode() & 0o777, 0o600);
    let request = Request {
        operation: Operation::Status,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    write_request(&mut client, &request).await?;
    assert_eq!(read_request(connection.stream_mut()).await?, request);

    drop(connection);
    drop(client);
    drop(listener);
    assert!(!path.exists());
    Ok(())
}

/// Root is authorized against every owner, so it cannot play an unauthorized
/// peer. CI runs as root on some platforms, where only the authorized path is
/// observable.
fn can_act_as_an_unauthorized_peer() -> bool {
    !nix::unistd::geteuid().is_root()
}

/// An unauthorized peer is told why, instead of just having its socket closed.
///
/// The server used to drop the stream, so the client observed an unexpected end
/// of stream and could only report it as a transport fault which might succeed
/// on retry. Refusal is definite, so it has to arrive as a `PermissionDenied`
/// response the client can classify and stop on.
#[tokio::test(flavor = "current_thread")]
async fn listener_tells_an_unauthorized_peer_why_it_was_refused() -> Result<(), Box<dyn Error>> {
    if !can_act_as_an_unauthorized_peer() {
        return Ok(());
    }
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    let mut listener = ControlListener::bind(&path, 1)?;
    // Neither root nor this process, so the connecting peer is unauthorized.
    listener.set_owner_uid_for_test(u32::MAX);

    let mut client = UnixStream::connect(&path).await?;
    assert!(matches!(
        listener.accept().await,
        Err(AcceptError::PermissionDenied { .. })
    ));

    let response = timeout(Duration::from_secs(5), read_response(&mut client)).await??;
    assert_eq!(response.code, ResponseCode::PermissionDenied);
    assert!(response.status.is_none());
    assert!(response.generation.is_none());
    Ok(())
}

/// Rejecting a peer must not consume a client slot permanently.
#[tokio::test(flavor = "current_thread")]
async fn rejected_peers_release_their_client_slot() -> Result<(), Box<dyn Error>> {
    if !can_act_as_an_unauthorized_peer() {
        return Ok(());
    }
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    let mut listener = ControlListener::bind(&path, 1)?;
    let authorized_uid = listener.owner_uid();
    listener.set_owner_uid_for_test(u32::MAX);

    for _ in 0..4 {
        let mut client = UnixStream::connect(&path).await?;
        assert!(matches!(
            listener.accept().await,
            Err(AcceptError::PermissionDenied { .. })
        ));
        let response = timeout(Duration::from_secs(5), read_response(&mut client)).await??;
        assert_eq!(response.code, ResponseCode::PermissionDenied);
    }

    // The single client slot is still available for an authorized peer.
    listener.set_owner_uid_for_test(authorized_uid);
    let _client = UnixStream::connect(&path).await?;
    let accepted = timeout(Duration::from_secs(5), listener.accept()).await??;
    drop(accepted);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn listener_bounds_active_clients() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    let listener = ControlListener::bind(&path, 1)?;
    let first_client = UnixStream::connect(&path).await?;
    let first = listener.accept().await?;
    let second_client = UnixStream::connect(&path).await?;

    assert!(matches!(
        listener.accept_with_timeout(Duration::from_millis(1)).await,
        Err(AcceptError::Timeout)
    ));
    drop(first);
    let second = listener.accept().await?;

    drop(second);
    drop(second_client);
    drop(first_client);
    Ok(())
}

/// A rejected bind must never create, replace, or leave behind a socket.
///
/// Every failure arm after `UnixListener::bind` succeeds has to unlink what it
/// created; two of them returned early instead and leaked the socket inode into
/// the runtime directory, where the next bind would then reject the path as
/// already existing and wedge the supervisor.
#[tokio::test(flavor = "current_thread")]
async fn listener_refuses_unsafe_or_existing_paths() -> Result<(), Box<dyn Error>> {
    assert!(ControlListener::bind(Path::new("relative.sock"), 1).is_err());
    assert!(!Path::new("relative.sock").exists());

    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    fs::write(&path, b"do not replace")?;
    assert!(ControlListener::bind(&path, 1).is_err());
    assert_eq!(fs::read(&path)?, b"do not replace");

    let rejected = directory.path().join("zero-clients.sock");
    assert!(ControlListener::bind(&rejected, 0).is_err());
    assert!(
        !rejected.exists(),
        "a rejected bind must not leave a socket behind"
    );

    // A path which binds cleanly can be bound again once released, which is
    // exactly what a leaked inode would prevent.
    drop(ControlListener::bind(&rejected, 1)?);
    drop(ControlListener::bind(&rejected, 1)?);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn listener_cleanup_never_removes_a_replacement() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("control")?;
    let path = directory.path().join("control.sock");
    let listener = ControlListener::bind(&path, 1)?;
    fs::remove_file(&path)?;
    fs::write(&path, b"replacement")?;

    drop(listener);
    assert_eq!(fs::read(&path)?, b"replacement");
    Ok(())
}

#[test]
fn peer_policy_allows_only_root_or_owner() {
    assert!(peer_is_authorized(0, 1000));
    assert!(peer_is_authorized(1000, 1000));
    assert!(!peer_is_authorized(1001, 1000));
}
