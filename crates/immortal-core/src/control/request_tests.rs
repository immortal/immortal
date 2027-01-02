//! Wire tests for the supervisor that a request is addressed to.

use std::error::Error;

use super::{GenerationMatch, HEADER_BYTES, Operation, ProtocolError, Request, SignalScope};

/// The supervisor opens the payload whose length the header declares.
#[test]
fn request_rejects_a_missing_or_impossible_supervisor() -> Result<(), Box<dyn Error>> {
    let mut request = Request {
        operation: Operation::Halt,
        service: "a".to_owned(),
        expected_supervisor: Some(7),
        expected_generation: GenerationMatch::NoChild,
        scope: SignalScope::Main,
        signal: None,
    };
    let frame = request.encode()?;
    for length in 0..frame.len() {
        let cut = frame.get(..length).ok_or("frame is too short")?;
        assert!(matches!(
            Request::decode(cut),
            Err(ProtocolError::Truncated)
        ));
    }
    let mut short = frame;
    short
        .get_mut(HEADER_BYTES - 2..HEADER_BYTES)
        .ok_or("no length field")?
        .copy_from_slice(&3_u16.to_be_bytes());
    assert!(matches!(
        Request::decode(&short),
        Err(ProtocolError::Truncated)
    ));
    request.expected_supervisor = Some(0);
    assert!(matches!(
        request.encode(),
        Err(ProtocolError::InvalidSupervisor)
    ));
    Ok(())
}
