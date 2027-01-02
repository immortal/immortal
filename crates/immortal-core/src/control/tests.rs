//! Facade-spanning control protocol, decision, and transport tests.

use std::{error::Error, time::Duration};

use tokio::io::{AsyncWriteExt, duplex};

use super::{
    ControlEffect, GenerationMatch, MAX_FRAME_BYTES, Operation, PROTOCOL_VERSION, ProtocolError,
    Request, Response, ResponseCode, Signal, SignalScope, StopCompletion, TransportError,
    decide_request, read_request, read_request_with_timeout, read_response, write_request,
    write_response,
};
use crate::status::{
    LastResult, LoggerStatus, MAX_STATUS_ARGUMENTS, Ownership, ReadinessStatus, ServiceState,
    StatusSnapshot,
};
use crate::supervisor::{
    DesiredState, FailureReason, Generation, RestartDecision, StateMachine, SupervisorState,
};

#[test]
fn all_signal_names_round_trip() -> Result<(), Box<dyn Error>> {
    for name in [
        "usr1", "usr2", "alrm", "cont", "hup", "int", "kill", "ttin", "ttou", "quit", "stop",
        "term", "winch",
    ] {
        let signal = Signal::from_name(name).ok_or(ProtocolError::UnknownSignal(u8::MAX))?;
        let request = Request {
            operation: Operation::Signal,
            service: "api.worker-1".to_owned(),
            expected_supervisor: Some(u32::MAX),
            expected_generation: GenerationMatch::Exact(Generation::from_protocol(42)),
            scope: SignalScope::Group,
            signal: Some(signal),
        };
        assert_eq!(Request::decode(&request.encode()?)?, request);
        assert_eq!(signal.name(), name);
    }
    Ok(())
}

#[test]
fn status_is_valid_before_the_first_child() {
    let mut machine = StateMachine::default();
    let decision = decide_request(
        "api",
        &mut machine,
        &Request {
            operation: Operation::Status,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Any,
            scope: SignalScope::Main,
            signal: None,
        },
    );
    assert_eq!(decision.response.code, ResponseCode::Ok);
    assert_eq!(decision.response.generation, None);
    assert_eq!(decision.response.message, "desired=up state=down");
    assert_eq!(decision.effect, ControlEffect::None);
}

#[test]
fn restart_is_bound_to_the_exact_live_generation() -> Result<(), Box<dyn Error>> {
    let mut machine = ready_machine()?;
    let generation = machine
        .state()
        .live_generation()
        .ok_or("ready machine has no generation")?;
    let stale = decide_request(
        "api",
        &mut machine,
        &Request {
            operation: Operation::Restart,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::NoChild,
            scope: SignalScope::Main,
            signal: None,
        },
    );
    assert_eq!(stale.response.code, ResponseCode::Conflict);
    assert_eq!(stale.effect, ControlEffect::None);

    let accepted = decide_request(
        "api",
        &mut machine,
        &Request {
            operation: Operation::Restart,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::Exact(generation),
            scope: SignalScope::Main,
            signal: None,
        },
    );
    assert_eq!(accepted.response.code, ResponseCode::Ok);
    assert_eq!(machine.desired(), DesiredState::Up);
    assert_eq!(
        accepted.effect,
        ControlEffect::StopGroup {
            generation,
            after: StopCompletion::Restart,
        }
    );
    Ok(())
}

#[test]
fn signal_requires_a_live_generation() {
    let mut machine = StateMachine::default();
    let decision = decide_request(
        "api",
        &mut machine,
        &Request {
            operation: Operation::Signal,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::NoChild,
            scope: SignalScope::Main,
            signal: Some(Signal::Hangup),
        },
    );
    assert_eq!(decision.response.code, ResponseCode::Invalid);
    assert_eq!(decision.effect, ControlEffect::None);
}

#[test]
fn manual_restart_resets_configured_failure() -> Result<(), Box<dyn Error>> {
    let mut machine = StateMachine::default();
    machine.begin_start()?;
    let generation = machine.preconditions_ready()?;
    machine.child_started(generation)?;
    machine.child_reaped(generation, RestartDecision::Fail(FailureReason::RetryLimit))?;
    assert!(matches!(machine.state(), SupervisorState::Failed(_)));

    let decision = decide_request(
        "api",
        &mut machine,
        &Request {
            operation: Operation::Restart,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: GenerationMatch::NoChild,
            scope: SignalScope::Main,
            signal: None,
        },
    );
    assert_eq!(machine.state(), SupervisorState::Down);
    assert_eq!(machine.desired(), DesiredState::Up);
    assert_eq!(decision.effect, ControlEffect::BeginStart);
    Ok(())
}

fn ready_machine() -> Result<StateMachine, Box<dyn Error>> {
    let mut machine = StateMachine::default();
    machine.begin_start()?;
    let generation = machine.preconditions_ready()?;
    machine.child_started(generation)?;
    machine.child_ready(generation)?;
    Ok(machine)
}

#[test]
fn every_lifecycle_operation_round_trips() -> Result<(), Box<dyn Error>> {
    for operation in [
        Operation::Status,
        Operation::Start,
        Operation::Stop,
        Operation::Disable,
        Operation::Restart,
        Operation::Once,
        Operation::Exit,
        Operation::Halt,
    ] {
        let request = Request {
            operation,
            service: "api".to_owned(),
            expected_supervisor: None,
            expected_generation: if operation == Operation::Status {
                GenerationMatch::Any
            } else {
                GenerationMatch::NoChild
            },
            scope: SignalScope::Main,
            signal: None,
        };
        assert_eq!(Request::decode(&request.encode()?)?, request);
    }
    Ok(())
}

#[test]
fn rejects_oversized_truncated_and_trailing_frames() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        Request::decode(&vec![0; MAX_FRAME_BYTES + 1]),
        Err(ProtocolError::FrameTooLarge(_))
    ));
    assert!(matches!(
        Request::decode(b"IMMO"),
        Err(ProtocolError::Truncated)
    ));
    let mut valid = Request {
        operation: Operation::Status,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::NoChild,
        scope: SignalScope::Main,
        signal: None,
    }
    .encode()?;
    valid.push(0);
    assert!(matches!(
        Request::decode(&valid),
        Err(ProtocolError::TrailingBytes)
    ));
    Ok(())
}

#[test]
fn rejects_unknown_version_operation_scope_and_signal() -> Result<(), Box<dyn Error>> {
    let request = Request {
        operation: Operation::Signal,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::NoChild,
        scope: SignalScope::Main,
        signal: Some(Signal::Hangup),
    };
    let frame = request.encode()?;

    let mut version = frame.clone();
    if let Some(byte) = version.get_mut(4) {
        *byte = PROTOCOL_VERSION.saturating_add(1);
    }
    assert!(matches!(
        Request::decode(&version),
        Err(ProtocolError::UnsupportedVersion(_))
    ));

    let mut operation = frame.clone();
    if let Some(byte) = operation.get_mut(5) {
        *byte = u8::MAX;
    }
    assert!(matches!(
        Request::decode(&operation),
        Err(ProtocolError::UnknownOperation(_))
    ));

    let mut scope = frame.clone();
    if let Some(byte) = scope.get_mut(6) {
        *byte = u8::MAX;
    }
    assert!(matches!(
        Request::decode(&scope),
        Err(ProtocolError::UnknownScope(_))
    ));

    let mut signal = frame;
    if let Some(byte) = signal.get_mut(7) {
        *byte = u8::MAX;
    }
    assert!(matches!(
        Request::decode(&signal),
        Err(ProtocolError::UnknownSignal(_))
    ));
    Ok(())
}

#[test]
fn rejects_unsafe_names_and_inconsistent_signal_fields() {
    let unsafe_name = Request {
        operation: Operation::Status,
        service: "../api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    assert!(matches!(
        unsafe_name.encode(),
        Err(ProtocolError::UnsafeServiceName)
    ));

    let missing = Request {
        operation: Operation::Signal,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::NoChild,
        scope: SignalScope::Main,
        signal: None,
    };
    assert!(matches!(
        missing.encode(),
        Err(ProtocolError::MissingSignal)
    ));

    let unguarded = Request {
        operation: Operation::Restart,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    assert!(matches!(
        unguarded.encode(),
        Err(ProtocolError::MissingGenerationMatch)
    ));
}

#[test]
fn bounded_response_round_trips() -> Result<(), Box<dyn Error>> {
    for code in [
        ResponseCode::Ok,
        ResponseCode::NotFound,
        ResponseCode::PermissionDenied,
        ResponseCode::Conflict,
        ResponseCode::Invalid,
        ResponseCode::Internal,
    ] {
        let response = Response {
            code,
            generation: Some(Generation::from_protocol(7)),
            message: "state=ready".to_owned(),
            status: None,
        };
        assert_eq!(Response::decode(&response.encode()?)?, response);
    }
    Ok(())
}

#[test]
fn typed_status_payload_round_trips_every_field() -> Result<(), Box<dyn Error>> {
    let status = StatusSnapshot {
        supervisor_pid: Some(101),
        ownership: Ownership::Released,
        main_pid: Some(202),
        desired: DesiredState::Up,
        state: ServiceState::Backoff,
        readiness: ReadinessStatus::TimedOut,
        uptime_seconds: Some(17),
        down_seconds: Some(3),
        starts: 9,
        failures: 4,
        last_result: Some(LastResult::Signaled(9)),
        completed: true,
        last_spawn_failure: None,
        backoff_seconds: Some(8),
        logger: LoggerStatus::Failed,
        logger_last_result: None,
        command: vec!["/usr/bin/api".to_owned(), "argument with spaces".to_owned()],
    };
    let response = Response {
        code: ResponseCode::Ok,
        generation: Some(Generation::from_protocol(7)),
        message: "status".to_owned(),
        status: Some(status),
    };
    assert_eq!(Response::decode(&response.encode()?)?, response);
    Ok(())
}

#[test]
fn typed_status_rejects_unknown_payload_and_unbounded_arguments() -> Result<(), Box<dyn Error>> {
    let response = Response {
        code: ResponseCode::Ok,
        generation: None,
        message: String::new(),
        status: None,
    };
    let mut unknown = response.encode()?;
    if let Some(payload) = unknown.get_mut(6) {
        *payload = u8::MAX;
    }
    assert!(matches!(
        Response::decode(&unknown),
        Err(ProtocolError::UnknownResponsePayload(_))
    ));

    let mut status = StatusSnapshot::from_machine(&StateMachine::default());
    status.command = vec!["argument".to_owned(); MAX_STATUS_ARGUMENTS + 1];
    assert!(matches!(
        (Response {
            code: ResponseCode::Ok,
            generation: None,
            message: String::new(),
            status: Some(status),
        })
        .encode(),
        Err(ProtocolError::TooManyStatusArguments)
    ));
    Ok(())
}

#[test]
fn response_rejects_oversized_and_malformed_data() {
    let oversized = Response {
        code: ResponseCode::Ok,
        generation: None,
        message: "x".repeat(MAX_FRAME_BYTES),
        status: None,
    };
    assert!(matches!(
        oversized.encode(),
        Err(ProtocolError::MessageTooLong | ProtocolError::FrameTooLarge(_))
    ));
    assert!(matches!(
        Response::decode(b"IMMO"),
        Err(ProtocolError::Truncated)
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn async_transport_round_trips_one_request_and_response() -> Result<(), Box<dyn Error>> {
    let request = Request {
        operation: Operation::Signal,
        service: "worker".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Exact(Generation::from_protocol(9)),
        scope: SignalScope::Group,
        signal: Some(Signal::Terminate),
    };
    let response = Response {
        code: ResponseCode::Ok,
        generation: Some(Generation::from_protocol(9)),
        message: "signal accepted".to_owned(),
        status: None,
    };
    let (mut client, mut server) = duplex(1024);

    write_request(&mut client, &request).await?;
    assert_eq!(read_request(&mut server).await?, request);
    write_response(&mut server, &response).await?;
    assert_eq!(read_response(&mut client).await?, response);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn async_transport_times_out_idle_clients() {
    let (_writer, mut reader) = duplex(64);
    let result = read_request_with_timeout(&mut reader, Duration::from_millis(1)).await;
    assert!(matches!(result, Err(TransportError::Timeout)));
}

#[tokio::test(flavor = "current_thread")]
async fn async_transport_rejects_declared_oversized_frames_before_payload_read()
-> Result<(), Box<dyn Error>> {
    let request = Request {
        operation: Operation::Status,
        service: "api".to_owned(),
        expected_supervisor: None,
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let mut header = request.encode()?;
    header.truncate(super::HEADER_BYTES);
    let length = u16::MAX.to_be_bytes();
    if let Some(target) = header.get_mut(super::HEADER_BYTES - 2..) {
        target.copy_from_slice(&length);
    }
    let (mut writer, mut reader) = duplex(64);
    writer.write_all(&header).await?;

    let result = read_request(&mut reader).await;
    assert!(matches!(
        result,
        Err(TransportError::Protocol(ProtocolError::FrameTooLarge(_)))
    ));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn async_transport_reports_truncated_frames() -> Result<(), Box<dyn Error>> {
    let (mut writer, mut reader) = duplex(64);
    writer.write_all(b"IMMO").await?;
    writer.shutdown().await?;

    let result = read_request(&mut reader).await;
    assert!(matches!(result, Err(TransportError::Io(_))));
    Ok(())
}
