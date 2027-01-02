//! Last command reported by a supervisor left running under a disabled definition.
//!
//! Rename detection uses this record only while a supervisor still holds its
//! lock and cannot report its command. Desired and launch snapshots describe
//! configurations and remain independent of this observation.

use std::io;

use super::DefinitionSnapshots;
use crate::status::{MAX_STATUS_ARGUMENTS, MAX_STATUS_COMMAND_BYTES};

pub(super) const OBSERVED_COMMAND_SUFFIX: &str = ".observed.argv";
const HEADER: &str = "1\n";
// Leave room for separators and the omission marker appended by status.
const MAX_RECORD_BYTES: usize = MAX_STATUS_COMMAND_BYTES + MAX_STATUS_ARGUMENTS + 64;

impl DefinitionSnapshots {
    /// Checkpoint the exact reported argv, including any omission fingerprint.
    ///
    /// # Errors
    /// Returns an error for an invalid name, unrepresentable argv, or failure to
    /// atomically write the owner-only record.
    pub fn record_observed_command(&self, name: &str, command: &[String]) -> io::Result<()> {
        let path = self.state_path(name, OBSERVED_COMMAND_SUFFIX)?;
        let size = record_size(command).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid observed command")
        })?;
        let mut contents = String::with_capacity(size);
        contents.push_str(HEADER);
        for argument in command {
            contents.push_str(argument);
            contents.push('\0');
        }
        self.atomic_replace(&path, name, contents.as_bytes())
    }

    /// Load argv for rename detection when the supervisor cannot be asked.
    ///
    /// # Errors
    /// Returns an error for an unsafe, unreadable, oversized, or malformed record.
    pub fn load_observed_command(&self, name: &str) -> io::Result<Option<Vec<String>>> {
        let path = self.state_path(name, OBSERVED_COMMAND_SUFFIX)?;
        let Some(bytes) = self.read_owned_file(&path, MAX_RECORD_BYTES)? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid observed command");
        let arguments = text
            .strip_prefix(HEADER)
            .and_then(|text| text.strip_suffix('\0'))
            .ok_or_else(malformed)?;
        let command = arguments
            .split('\0')
            .take(MAX_STATUS_ARGUMENTS + 1)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        record_size(&command).ok_or_else(malformed)?;
        Ok(Some(command))
    }

    pub(super) fn remove_observed_command(&self, name: &str) -> io::Result<()> {
        self.remove_record(&self.state_path(name, OBSERVED_COMMAND_SUFFIX)?)
    }
}

fn record_size(command: &[String]) -> Option<usize> {
    if command.len() > MAX_STATUS_ARGUMENTS || command.first().is_none_or(String::is_empty) {
        return None;
    }
    let mut size = HEADER.len();
    for argument in command {
        if argument.contains('\0') {
            return None;
        }
        size = size.saturating_add(argument.len()).saturating_add(1);
    }
    (size <= MAX_RECORD_BYTES).then_some(size)
}
