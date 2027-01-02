//! When a log file is rotated and what is kept of it, with the limits both must
//! respect.

use std::{io, path::Path, time::Duration};

use super::super::LoggingError;
use crate::config::FileLogConfig;

/// Longest live-file name, in bytes, whose archive names still fit in the 255
/// bytes common to the supported file systems.
pub const MAX_ROTATED_NAME_BYTES: usize = 200;

/// Rotation and retention policy used by the external file adapter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RotationPolicy {
    /// Rotate before the next whole line would exceed this many bytes.
    pub max_bytes: Option<u64>,
    /// Rotate a nonempty file after this elapsed age.
    pub max_age: Option<Duration>,
    /// Maximum number of Immortal-owned archives.
    pub keep: Option<usize>,
    /// Maximum combined bytes across Immortal-owned archives.
    pub max_total_bytes: Option<u64>,
}

impl RotationPolicy {
    /// Convert validated service configuration into adapter limits.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive count cannot fit the target platform's
    /// address space.
    pub fn from_config(config: &FileLogConfig) -> Result<Self, LoggingError> {
        Ok(Self {
            max_bytes: config.max_bytes,
            max_age: config.max_age_seconds.map(Duration::from_secs),
            keep: config
                .keep
                .map(usize::try_from)
                .transpose()
                .map_err(|_| LoggingError::RetentionCountTooLarge)?,
            max_total_bytes: None,
        })
    }
}

pub(super) fn validate_rotation_policy(policy: RotationPolicy) -> io::Result<()> {
    if policy.max_bytes == Some(0)
        || policy.max_age == Some(Duration::ZERO)
        || policy.keep == Some(0)
        || policy.max_total_bytes == Some(0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configured rotation limits must be greater than zero",
        ));
    }
    Ok(())
}

pub(super) fn validate_rotated_name(path: &Path, policy: RotationPolicy) -> io::Result<()> {
    let rotates = policy.max_bytes.is_some() || policy.max_age.is_some();
    if rotates
        && path
            .file_name()
            .is_some_and(|name| name.len() > MAX_ROTATED_NAME_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "log filename exceeds {MAX_ROTATED_NAME_BYTES} bytes, which leaves no room for \
                 the names of its rotated files"
            ),
        ));
    }
    Ok(())
}
