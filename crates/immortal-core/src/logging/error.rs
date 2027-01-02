//! Typed failures for logging planning and retention.
//!
//! The error type is shared by the private logging children but re-exported by
//! the facade so callers continue to handle all logging failures through the
//! canonical `immortal_core::logging::LoggingError` path.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

/// Invalid logger plan or retention.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggingError {
    /// External logger argv has no executable.
    EmptyExternalCommand,
    /// Selected local-file routing has no stream.
    EmptyFileSelection,
    /// Archive count cannot fit the target platform.
    RetentionCountTooLarge,
}

impl Display for LoggingError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyExternalCommand => formatter.write_str("external logger command is empty"),
            Self::EmptyFileSelection => formatter.write_str("local log selection is empty"),
            Self::RetentionCountTooLarge => {
                formatter.write_str("logging retention count is too large")
            }
        }
    }
}

impl Error for LoggingError {}
