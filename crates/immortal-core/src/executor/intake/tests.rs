use std::{error::Error, future::pending};

use super::{super::ExecutorEvent, select_executor_event};
use crate::process::ProcessBrokerEvent;

/// Regression: with a broker answer already queued and the deadline passed,
/// an unbiased choice let the deadline win about three times in four, so the
/// timer acted on a wait the answer had already ended.
#[tokio::test]
async fn a_queued_broker_event_is_handled_before_an_expired_deadline() -> Result<(), Box<dyn Error>>
{
    for _ in 0..64 {
        let event = select_executor_event(
            async { Ok(ProcessBrokerEvent::Ready) },
            pending(),
            pending(),
            async {},
            async {},
        )
        .await?;
        assert!(matches!(
            event,
            ExecutorEvent::Broker(ProcessBrokerEvent::Ready)
        ));
    }
    Ok(())
}
