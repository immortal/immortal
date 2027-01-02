use std::error::Error;
use std::ffi::OsString;
use std::time::Duration;

use std::io;

use tokio::io::{AsyncWriteExt, duplex};
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use crate::process::{ProcessCommand, ProcessSignal};
use crate::supervisor::Generation;

use super::super::logging::{BrokerLogging, BrokerLoggingPlan};
use super::super::{BrokerSignalScope, HEADER_BYTES};
use super::{BrokerRequest, ProcessBrokerError, RequestStream, run_broker};

const TEST_DEADLINE: Duration = Duration::from_secs(10);
/// Cancelled request-arm polls to observe before releasing the payload.
///
/// Each poll yields to the runtime, so this both proves the arm survives
/// repeated cancellation and gives the reader task room to buffer the
/// header it has already consumed.
const CANCELLED_POLLS_BEFORE_PAYLOAD: u32 = 64;

fn signal_request(value: u64) -> Result<BrokerRequest, Box<dyn Error>> {
    Ok(BrokerRequest::Signal {
        generation: Generation::new(value).ok_or("invalid test generation")?,
        target: BrokerSignalScope::Group,
        signal: ProcessSignal::Terminate,
    })
}

fn spawn_request(value: u64) -> Result<BrokerRequest, Box<dyn Error>> {
    let mut command = ProcessCommand::new(OsString::from("/usr/bin/env"));
    command.argument(OsString::from("--split-frame-regression"));
    Ok(BrokerRequest::Spawn {
        generation: Generation::new(value).ok_or("invalid test generation")?,
        command,
        startup_timeout: Duration::from_millis(1_500),
        readiness_timeout: None,
        lifetime_tracking: false,
    })
}

/// Regression: a frame whose header and payload straddle a cancellation.
///
/// The broker loop races the request arm against its reap tick, so the arm
/// is cancelled far more often than it completes. Decoding inline dropped
/// the already-consumed header on every cancellation and then misread the
/// payload as the next frame's header, failing the magic check.
#[tokio::test]
async fn request_stream_decodes_a_frame_split_across_cancelled_polls() -> Result<(), Box<dyn Error>>
{
    let (mut supervisor, broker) = duplex(4096);
    let mut requests = RequestStream::spawn(broker);
    let request = spawn_request(3)?;
    let frame = request.encode()?;
    let (header, payload) = frame
        .split_at_checked(HEADER_BYTES)
        .ok_or("encoded frame is shorter than its header")?;
    assert!(payload.len() > HEADER_BYTES);
    supervisor.write_all(header).await?;
    supervisor.flush().await?;

    let payload = payload.to_vec();
    let (release, released) = oneshot::channel();
    let writer = tokio::spawn(async move {
        released.await?;
        supervisor.write_all(&payload).await?;
        supervisor.flush().await?;
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    });

    let mut release = Some(release);
    let mut cancelled_polls = 0_u32;
    let received = tokio::time::timeout(TEST_DEADLINE, async {
        loop {
            tokio::select! {
                biased;
                request = requests.recv() => return request,
                () = tokio::task::yield_now() => {
                    cancelled_polls = cancelled_polls.saturating_add(1);
                    if cancelled_polls == CANCELLED_POLLS_BEFORE_PAYLOAD
                        && let Some(release) = release.take() {
                        let _ = release.send(());
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| "timed out awaiting the split frame")?
    .ok_or("request stream ended before delivering the frame")?;
    writer.await?.map_err(|error| error.to_string())?;
    assert_eq!(received?, request);
    assert!(cancelled_polls >= CANCELLED_POLLS_BEFORE_PAYLOAD);
    Ok(())
}

#[tokio::test]
async fn request_stream_preserves_order_across_streamed_frames() -> Result<(), Box<dyn Error>> {
    let (mut supervisor, broker) = duplex(64);
    let mut requests = RequestStream::spawn(broker);
    let sent: Vec<BrokerRequest> = (1..=8).map(signal_request).collect::<Result<Vec<_>, _>>()?;
    let expected = sent.clone();
    let writer = tokio::spawn(async move {
        for request in &sent {
            for byte in request.encode()? {
                supervisor.write_all(&[byte]).await?;
                supervisor.flush().await?;
                tokio::task::yield_now().await;
            }
        }
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    });

    let mut received = Vec::new();
    tokio::time::timeout(TEST_DEADLINE, async {
        while received.len() < expected.len() {
            match requests.recv().await {
                Some(Ok(request)) => received.push(request),
                Some(Err(error)) => return Err(error.to_string()),
                None => return Err("request stream ended early".to_owned()),
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "timed out draining streamed frames")??;
    writer.await?.map_err(|error| error.to_string())?;
    assert_eq!(received, expected);
    Ok(())
}

#[tokio::test]
async fn request_stream_reports_end_of_stream_for_a_truncated_frame() -> Result<(), Box<dyn Error>>
{
    let (mut supervisor, broker) = duplex(64);
    let mut requests = RequestStream::spawn(broker);
    let frame = signal_request(1)?.encode()?;
    let head = frame
        .split_last()
        .ok_or("encoded frame is empty")?
        .1
        .to_vec();
    supervisor.write_all(&head).await?;
    supervisor.flush().await?;
    drop(supervisor);

    let error = tokio::time::timeout(TEST_DEADLINE, requests.recv())
        .await
        .map_err(|_| "timed out awaiting the truncated frame")?
        .ok_or("request stream ended without reporting truncation")?
        .err()
        .ok_or("truncated frame decoded successfully")?;
    assert!(error.is_end_of_stream());
    Ok(())
}

#[tokio::test]
async fn request_stream_reports_a_protocol_error_for_an_invalid_frame() -> Result<(), Box<dyn Error>>
{
    let (mut supervisor, broker) = duplex(64);
    let mut requests = RequestStream::spawn(broker);
    let mut frame = signal_request(1)?.encode()?;
    let magic = frame.first_mut().ok_or("encoded frame is empty")?;
    *magic = magic.wrapping_add(1);
    supervisor.write_all(&frame).await?;
    supervisor.flush().await?;

    let error = tokio::time::timeout(TEST_DEADLINE, requests.recv())
        .await
        .map_err(|_| "timed out awaiting the invalid frame")?
        .ok_or("request stream ended without reporting the invalid frame")?
        .err()
        .ok_or("invalid frame decoded successfully")?;
    assert!(!error.is_end_of_stream());
    Ok(())
}

#[tokio::test]
async fn request_stream_ends_after_reporting_a_terminal_error() -> Result<(), Box<dyn Error>> {
    let (supervisor, broker) = duplex(64);
    let mut requests = RequestStream::spawn(broker);
    drop(supervisor);

    let first = tokio::time::timeout(TEST_DEADLINE, requests.recv())
        .await
        .map_err(|_| "timed out awaiting the closed stream")?
        .ok_or("closed stream ended without reporting end of stream")?;
    assert!(first.err().is_some_and(|error| error.is_end_of_stream()));
    let next = tokio::time::timeout(TEST_DEADLINE, requests.recv())
        .await
        .map_err(|_| "timed out awaiting stream completion")?;
    assert!(next.is_none());
    Ok(())
}

/// A write to a departed peer is a disconnect, not a broker fault.
///
/// The broker learns the supervisor is gone from whichever direction
/// notices first. Classifying only the read-side kinds let a `BrokenPipe`
/// write escape as a fatal error.
#[test]
fn broken_pipe_is_classified_as_end_of_stream() {
    let error = ProcessBrokerError::connection(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "supervisor closed the connection",
    ));
    assert!(error.is_end_of_stream());
}

/// A genuinely unusable socket must stay fatal so the broker fails closed.
#[test]
fn other_io_kinds_are_not_classified_as_end_of_stream() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::InvalidInput,
        io::ErrorKind::Other,
    ] {
        let error = ProcessBrokerError::connection(io::Error::new(kind, "unusable socket"));
        assert!(!error.is_end_of_stream(), "{kind:?} must stay fatal");
    }
}

/// Regression: only the supervisor socket can report a departed supervisor.
///
/// Releasing a group guard writes to the helper's socket, which reports a
/// dead helper as `BrokenPipe`. Classifying that like a supervisor write
/// ran supervisor-loss cleanup, killing every service of a supervisor that
/// was still connected.
#[test]
fn an_io_failure_outside_the_supervisor_socket_is_not_supervisor_loss() {
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::UnexpectedEof,
    ] {
        let error = ProcessBrokerError::from(io::Error::new(kind, "group helper socket"));
        assert!(!error.is_end_of_stream(), "{kind:?} is not a disconnect");
    }
}

/// Regression: a write that observes the disconnect must reach cleanup.
///
/// Dropping the supervisor half before the broker sends its `Ready` event
/// makes the very first write fail with `BrokenPipe`, deterministically
/// ahead of any queued read error. That failure previously propagated out
/// of `run_broker`, which the launcher reports as a broker fault and which
/// skips the supervisor-loss cleanup entirely.
#[tokio::test]
async fn run_broker_treats_a_broken_pipe_write_as_supervisor_loss() -> Result<(), Box<dyn Error>> {
    let (supervisor, broker) = UnixStream::pair()?;
    drop(supervisor);
    let logging = BrokerLogging::prepare(BrokerLoggingPlan {
        local_files: Vec::new(),
        logger: None,
    })?;

    tokio::time::timeout(TEST_DEADLINE, run_broker(broker, logging, None, false))
        .await
        .map_err(|_| "timed out awaiting broker shutdown")??;
    Ok(())
}
