//! Bounded encoding of the typed status inside a response frame.
//!
//! The fields follow each other in wire order, so both directions read from top to
//! bottom. Decoding refuses combinations that no supervisor publishes.

use super::super::{
    ProtocolError,
    wire::{
        Cursor, LOGGER_RESULT_EXITED, LOGGER_RESULT_SIGNALED, LOGGER_RESULT_SPAWN_FAILED,
        STATUS_BACKOFF, STATUS_COMPLETED, STATUS_DOWN_TIME, STATUS_KNOWN_FLAGS, STATUS_LAST_RESULT,
        STATUS_LOGGER_LAST_RESULT, STATUS_MAIN_PID, STATUS_OWNERSHIP, STATUS_OWNERSHIP_SHIFT,
        STATUS_SPAWN_FAILURE, STATUS_SUPERVISOR_PID, STATUS_UPTIME,
    },
};
use crate::{
    process::{SpawnFailure, SpawnStage},
    status::{
        LastResult, LoggerLastResult, LoggerStatus, MAX_STATUS_ARGUMENTS, Ownership,
        ReadinessStatus, ServiceState, SpawnDetail, StatusSnapshot, desired_state_code,
        desired_state_from_code,
    },
};

pub(super) fn encode_status(
    status: &StatusSnapshot,
    frame: &mut Vec<u8>,
) -> Result<(), ProtocolError> {
    if status.supervisor_pid == Some(0) || status.main_pid == Some(0) {
        return Err(ProtocolError::MalformedStatus("PID must be nonzero"));
    }
    let argument_count =
        u16::try_from(status.command.len()).map_err(|_| ProtocolError::TooManyStatusArguments)?;
    if status.command.len() > MAX_STATUS_ARGUMENTS {
        return Err(ProtocolError::TooManyStatusArguments);
    }
    let mut flags = 0_u16;
    flags |= status.supervisor_pid.map_or(0, |_| STATUS_SUPERVISOR_PID);
    flags |= status.main_pid.map_or(0, |_| STATUS_MAIN_PID);
    flags |= status.uptime_seconds.map_or(0, |_| STATUS_UPTIME);
    flags |= status.down_seconds.map_or(0, |_| STATUS_DOWN_TIME);
    flags |= status.backoff_seconds.map_or(0, |_| STATUS_BACKOFF);
    flags |= status.last_result.map_or(0, |_| STATUS_LAST_RESULT);
    if status.last_spawn_failure.is_some() && status.last_result != Some(LastResult::SpawnFailed) {
        return Err(ProtocolError::MalformedStatus(
            "spawn failure detail without a spawn-failed result",
        ));
    }
    flags |= status
        .last_spawn_failure
        .map_or(0, |_| STATUS_SPAWN_FAILURE);
    if status.logger_last_result.is_some() && !logger_explains_failure(status.logger) {
        return Err(ProtocolError::MalformedStatus(LOGGER_RESULT_WHILE_HEALTHY));
    }
    flags |= status
        .logger_last_result
        .map_or(0, |_| STATUS_LOGGER_LAST_RESULT);
    if status.completed {
        flags |= STATUS_COMPLETED;
    }
    flags |= status.ownership.code() << STATUS_OWNERSHIP_SHIFT;
    frame.extend_from_slice(&flags.to_be_bytes());
    frame.push(desired_state_code(status.desired));
    frame.push(status.state.code());
    frame.push(status.readiness.code());
    frame.push(status.logger.code());
    if let Some(value) = status.supervisor_pid {
        frame.extend_from_slice(&value.to_be_bytes());
    }
    if let Some(value) = status.main_pid {
        frame.extend_from_slice(&value.to_be_bytes());
    }
    if let Some(value) = status.uptime_seconds {
        frame.extend_from_slice(&value.to_be_bytes());
    }
    if let Some(value) = status.down_seconds {
        frame.extend_from_slice(&value.to_be_bytes());
    }
    frame.extend_from_slice(&status.starts.to_be_bytes());
    frame.extend_from_slice(&status.failures.to_be_bytes());
    if let Some(value) = status.backoff_seconds {
        frame.extend_from_slice(&value.to_be_bytes());
    }
    if let Some(result) = status.last_result {
        let (kind, value) = result.code();
        frame.extend_from_slice(&[kind, value]);
    }
    if let Some(detail) = status.last_spawn_failure {
        encode_spawn_detail(detail, frame)?;
    }
    match status.logger_last_result {
        Some(LoggerLastResult::SpawnFailed(detail)) => {
            frame.push(LOGGER_RESULT_SPAWN_FAILED);
            encode_spawn_detail(detail, frame)?;
        }
        Some(LoggerLastResult::Exited(code)) => {
            frame.extend_from_slice(&[LOGGER_RESULT_EXITED, code]);
        }
        Some(LoggerLastResult::Signaled(signal)) => {
            frame.extend_from_slice(&[LOGGER_RESULT_SIGNALED, signal]);
        }
        None => {}
    }
    frame.extend_from_slice(&argument_count.to_be_bytes());
    for argument in &status.command {
        let bytes = argument.as_bytes();
        let length =
            u16::try_from(bytes.len()).map_err(|_| ProtocolError::StatusArgumentTooLong)?;
        frame.extend_from_slice(&length.to_be_bytes());
        frame.extend_from_slice(bytes);
    }
    Ok(())
}

pub(super) fn decode_status(cursor: &mut Cursor<'_>) -> Result<StatusSnapshot, ProtocolError> {
    let flags = u16::from_be_bytes(cursor.take::<2>()?);
    if flags & !STATUS_KNOWN_FLAGS != 0 {
        return Err(ProtocolError::MalformedStatus("unknown status flags"));
    }
    let desired = desired_state_from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown desired state"))?;
    let state = ServiceState::from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown service state"))?;
    let readiness = ReadinessStatus::from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown readiness state"))?;
    let logger = LoggerStatus::from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown logger state"))?;
    let ownership = Ownership::from_code((flags & STATUS_OWNERSHIP) >> STATUS_OWNERSHIP_SHIFT)
        .ok_or(ProtocolError::MalformedStatus("unknown ownership"))?;
    let supervisor_pid = decode_optional_u32(cursor, flags, STATUS_SUPERVISOR_PID)?;
    let main_pid = decode_optional_u32(cursor, flags, STATUS_MAIN_PID)?;
    let uptime_seconds = decode_optional_u64(cursor, flags, STATUS_UPTIME)?;
    let down_seconds = decode_optional_u64(cursor, flags, STATUS_DOWN_TIME)?;
    let starts = u64::from_be_bytes(cursor.take::<8>()?);
    let failures = u64::from_be_bytes(cursor.take::<8>()?);
    let backoff_seconds = decode_optional_u64(cursor, flags, STATUS_BACKOFF)?;
    let last_result = if flags & STATUS_LAST_RESULT != 0 {
        LastResult::from_code(cursor.byte()?, cursor.byte()?)
            .ok_or(ProtocolError::MalformedStatus("unknown last-result code"))
            .map(Some)?
    } else {
        None
    };
    let last_spawn_failure = if flags & STATUS_SPAWN_FAILURE != 0 {
        if last_result != Some(LastResult::SpawnFailed) {
            return Err(ProtocolError::MalformedStatus(
                "spawn failure detail without a spawn-failed result",
            ));
        }
        Some(decode_spawn_detail(cursor)?)
    } else {
        None
    };
    let logger_last_result = if flags & STATUS_LOGGER_LAST_RESULT != 0 {
        if !logger_explains_failure(logger) {
            return Err(ProtocolError::MalformedStatus(LOGGER_RESULT_WHILE_HEALTHY));
        }
        Some(match cursor.byte()? {
            LOGGER_RESULT_SPAWN_FAILED => {
                LoggerLastResult::SpawnFailed(decode_spawn_detail(cursor)?)
            }
            LOGGER_RESULT_EXITED => LoggerLastResult::Exited(cursor.byte()?),
            LOGGER_RESULT_SIGNALED => LoggerLastResult::Signaled(cursor.byte()?),
            _ => {
                return Err(ProtocolError::MalformedStatus(
                    "unknown logger last-result code",
                ));
            }
        })
    } else {
        None
    };
    let argument_count = usize::from(u16::from_be_bytes(cursor.take::<2>()?));
    if argument_count > MAX_STATUS_ARGUMENTS {
        return Err(ProtocolError::TooManyStatusArguments);
    }
    let mut command = Vec::with_capacity(argument_count);
    for _ in 0..argument_count {
        let length = usize::from(u16::from_be_bytes(cursor.take::<2>()?));
        command.push(
            std::str::from_utf8(cursor.bytes(length)?)
                .map_err(ProtocolError::InvalidUtf8)?
                .to_owned(),
        );
    }
    Ok(StatusSnapshot {
        supervisor_pid,
        ownership,
        main_pid,
        desired,
        state,
        readiness,
        uptime_seconds,
        down_seconds,
        starts,
        failures,
        last_result,
        completed: flags & STATUS_COMPLETED != 0,
        last_spawn_failure,
        backoff_seconds,
        logger,
        logger_last_result,
        command,
    })
}

const LOGGER_RESULT_WHILE_HEALTHY: &str = "logger failure without an unhealthy logger";

/// Whether a logger failure can accompany this aggregate logger health: the
/// failure explains why a stage is not running, so it has no meaning when
/// every stage runs or none is configured.
const fn logger_explains_failure(logger: LoggerStatus) -> bool {
    match logger {
        LoggerStatus::Starting | LoggerStatus::Backoff | LoggerStatus::Failed => true,
        LoggerStatus::NotConfigured | LoggerStatus::Ready => false,
    }
}

/// Encode a spawn failure as stage, classification, and a signed errno in
/// which zero means that the failure carried none.
fn encode_spawn_detail(detail: SpawnDetail, frame: &mut Vec<u8>) -> Result<(), ProtocolError> {
    if detail.os_error == Some(0) {
        return Err(ProtocolError::MalformedStatus(
            "spawn failure errno must be nonzero",
        ));
    }
    frame.extend_from_slice(&[detail.stage.code(), detail.failure.code()]);
    frame.extend_from_slice(&detail.os_error.unwrap_or(0).to_be_bytes());
    Ok(())
}

fn decode_spawn_detail(cursor: &mut Cursor<'_>) -> Result<SpawnDetail, ProtocolError> {
    let stage = SpawnStage::from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown spawn stage"))?;
    let failure = SpawnFailure::from_code(cursor.byte()?)
        .ok_or(ProtocolError::MalformedStatus("unknown spawn failure"))?;
    let os_error = match i32::from_be_bytes(cursor.take::<4>()?) {
        0 => None,
        error => Some(error),
    };
    Ok(SpawnDetail {
        stage,
        failure,
        os_error,
    })
}

fn decode_optional_u32(
    cursor: &mut Cursor<'_>,
    flags: u16,
    flag: u16,
) -> Result<Option<u32>, ProtocolError> {
    if flags & flag == 0 {
        return Ok(None);
    }
    let value = u32::from_be_bytes(cursor.take::<4>()?);
    if value == 0 {
        return Err(ProtocolError::MalformedStatus("PID must be nonzero"));
    }
    Ok(Some(value))
}

fn decode_optional_u64(
    cursor: &mut Cursor<'_>,
    flags: u16,
    flag: u16,
) -> Result<Option<u64>, ProtocolError> {
    (flags & flag != 0)
        .then(|| cursor.take::<8>().map(u64::from_be_bytes))
        .transpose()
}
