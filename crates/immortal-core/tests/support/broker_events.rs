//! Read a broker's events one by one, each within the
//! `EVENT_TIMEOUT` of the test that includes this file.

use std::{error::Error, io};

use immortal_core::process::{ProcessBrokerClient, ProcessBrokerEvent};
use tokio::time;

use super::EVENT_TIMEOUT;

/// Return the next event, which the test awaits as `description`.
///
/// # Errors
///
/// Returns the deadline that passed, or the failure of the broker's connection.
pub async fn receive(
    client: &mut ProcessBrokerClient,
    description: &str,
) -> Result<ProcessBrokerEvent, Box<dyn Error>> {
    time::timeout(EVENT_TIMEOUT, client.next_event())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for {description}"),
            )
        })?
        .map_err(Into::into)
}

/// Require the next event to be the one that `predicate` accepts.
///
/// # Errors
///
/// Returns the event that came instead, or the failure of [`receive`].
pub async fn expect(
    client: &mut ProcessBrokerClient,
    description: &str,
    predicate: impl FnOnce(&ProcessBrokerEvent) -> bool,
) -> Result<(), Box<dyn Error>> {
    let event = receive(client, description).await?;
    if predicate(&event) {
        Ok(())
    } else {
        Err(io::Error::other(format!("expected {description}, received {event:?}")).into())
    }
}
