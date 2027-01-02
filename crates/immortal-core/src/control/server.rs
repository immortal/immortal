//! Control server: one task per client, one owner of the lifecycle state.
//!
//! The server accepts authorized connections from the `listener` and hands each
//! to a per-client task. The supervisor event loop remains the only
//! lifecycle-state owner; connection tasks decode one request, forward it over
//! a bounded channel, and write the eventual response.

use std::{io, sync::Arc, time::Duration};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::sleep,
};

use super::{
    Request, Response, TransportError,
    listener::{AcceptError, AuthorizedConnection, ControlListener, PeerCredentials},
    transport::{read_request, write_response},
};

/// Authenticated request forwarded to the single-owner supervisor event loop.
#[cfg(unix)]
#[derive(Debug)]
pub struct ControlCommand {
    request: Request,
    peer: PeerCredentials,
    response: oneshot::Sender<Response>,
}

#[cfg(unix)]
impl ControlCommand {
    /// Validated bounded request received from the peer.
    #[must_use]
    pub const fn request(&self) -> &Request {
        &self.request
    }

    /// Credentials authenticated before reading the request.
    #[must_use]
    pub const fn peer(&self) -> PeerCredentials {
        self.peer
    }

    /// Complete this request after lifecycle work and status publication.
    ///
    /// # Errors
    ///
    /// Returns the boxed response when the client disconnected before completion.
    pub fn respond(self, response: Response) -> Result<(), Box<Response>> {
        self.response.send(response).map_err(Box::new)
    }

    /// Build an accepted command for in-crate tests, without a socket.
    ///
    /// The peer is the current effective user, whom the listener always
    /// authorizes; the receiver observes the response the executor sends.
    #[cfg(test)]
    pub(crate) fn for_test(request: Request) -> (Self, oneshot::Receiver<Response>) {
        let (response, receiver) = oneshot::channel();
        let command = Self {
            request,
            peer: PeerCredentials {
                uid: nix::unistd::geteuid().as_raw(),
                gid: nix::unistd::getegid().as_raw(),
                pid: None,
            },
            response,
        };
        (command, receiver)
    }
}

/// Backoff applied after an accept failure caused by exhausted descriptors or
/// kernel buffers.
///
/// Those conditions persist until an unrelated descriptor is released, so
/// retrying immediately would spin the accept loop at full speed while the
/// supervisor still has to service process events, timers, and signals. The
/// delay is deliberately short: the listener stays bound throughout, so it only
/// paces retries and never delays an accept that could have succeeded.
#[cfg(unix)]
const ACCEPT_EXHAUSTION_BACKOFF: Duration = Duration::from_millis(100);

/// Whether an accept failure leaves the listener usable.
///
/// A connection aborted or reset between `accept` and the credential read is
/// attributable to the peer, and an interrupted or would-block accept is
/// attributable to scheduling; neither says anything about the listener. So is
/// descriptor or buffer exhaustion, which is a whole-process resource condition
/// that resolves on its own. Anything else is treated as an unusable listener,
/// because continuing would hide a permanently broken control endpoint behind
/// an infinite loop.
///
/// `EMFILE`, `ENFILE`, and `ENOBUFS` have no stable [`io::ErrorKind`] across the
/// supported platforms and Rust versions, so they are matched on the raw errno.
#[cfg(unix)]
fn accept_error_is_transient(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    accept_error_is_exhaustion(error)
}

/// Whether an accept failure is a transient resource shortage worth pacing.
#[cfg(unix)]
fn accept_error_is_exhaustion(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

/// Run the authenticated socket side of the control server.
///
/// Each accepted client is bounded by [`ControlListener`], frame deadlines, and
/// the supplied bounded command channel. The receiving supervisor event loop
/// remains the only owner of lifecycle state. Malformed/disconnected clients
/// are isolated to their connection task. Shutdown stops accepting, and each
/// remaining client task ends at once unless a response was already queued
/// for it, which it still writes within the frame deadline; every task is
/// joined before returning. The last answer of a supervisor, such as the one
/// to the halt that ends it, is therefore delivered rather than cut off.
///
/// Transient accept failures (peer aborts, interruptions, and descriptor or
/// buffer exhaustion) are absorbed so a single unlucky connection cannot stop
/// the supervisor.
///
/// # Errors
///
/// Returns a fatal listener failure or a closed command receiver.
#[cfg(unix)]
pub async fn run_control_server(
    listener: Arc<ControlListener>,
    commands: mpsc::Sender<ControlCommand>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), AcceptError> {
    let mut tasks = JoinSet::new();
    if *shutdown.borrow() {
        return Ok(());
    }
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            () = commands.closed() => return Err(AcceptError::ShuttingDown),
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    let sender = commands.clone();
                    let shutdown = shutdown.clone();
                    tasks.spawn(async move {
                        let _isolated_error =
                            serve_control_connection(connection, sender, shutdown).await;
                    });
                }
                Err(
                    AcceptError::Timeout
                    | AcceptError::PeerCredentials(_)
                    | AcceptError::PermissionDenied { .. },
                ) => {}
                Err(AcceptError::Io(error)) if accept_error_is_transient(&error) => {
                    if accept_error_is_exhaustion(&error) {
                        sleep(ACCEPT_EXHAUSTION_BACKOFF).await;
                    }
                }
                Err(error) => return Err(error),
            },
            Some(_completed) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    // Every task observes the same shutdown, so each one ends without being
    // aborted, after at most one bounded response write.
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// Resolve once shutdown is requested or its sender is gone.
#[cfg(unix)]
async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
async fn serve_control_connection(
    mut connection: AuthorizedConnection,
    commands: mpsc::Sender<ControlCommand>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), TransportError> {
    let request = tokio::select! {
        request = read_request(connection.stream_mut()) => request?,
        () = shutdown_requested(&mut shutdown) => return Ok(()),
    };
    let peer = connection.peer();
    let (response, mut receiver) = oneshot::channel();
    let command = ControlCommand {
        request,
        peer,
        response,
    };
    tokio::select! {
        sent = commands.send(command) => sent.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "supervisor control command receiver closed",
            )
        })?,
        () = shutdown_requested(&mut shutdown) => return Ok(()),
    }
    // A response the supervisor queued before it asked for shutdown is still
    // owed to the client: check for it first, and once more when shutdown is
    // what woke this task.
    let response = tokio::select! {
        biased;
        response = &mut receiver => response.ok(),
        () = shutdown_requested(&mut shutdown) => receiver.try_recv().ok(),
    };
    let Some(response) = response else {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "supervisor dropped a control response",
        )
        .into());
    };
    write_response(connection.stream_mut(), &response).await
}

#[cfg(test)]
mod tests;
