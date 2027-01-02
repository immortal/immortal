//! What the records say while a start or a stop is under way.
//!
//! A manager can end between asking for a change and recording it. What it
//! leaves must not look like the state before the change, so an old record is
//! removed before a launch, and a stop is noted before it is asked for.

use std::{fs, io};

use super::{DefinitionSnapshots, record_is_damaged};
use crate::config::ServiceConfig;

impl DefinitionSnapshots {
    /// Forget that `name` was disabled, because it is about to be launched.
    ///
    /// The record of a disabled service outranks the launch beside it, which is
    /// of the run before. Were it left until the launch is recorded, a manager
    /// that ended in between would take the new supervisor for the stopped one.
    ///
    /// # Errors
    ///
    /// Returns a failure to read or remove the record.
    pub fn forget_disabled(&self, name: &str) -> io::Result<()> {
        match self.load_applied(name) {
            Ok(Some(applied)) if !applied.enabled => self.remove_named(name, "applied"),
            Err(error) if !record_is_damaged(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// Note that `name` is about to be stopped for `config`, which disables it.
    ///
    /// The note lasts until an applied state is recorded. A manager that ended
    /// before the stop was answered may have had it carried out all the same.
    ///
    /// # Errors
    ///
    /// Returns the same failures as [`Self::publish`].
    pub fn note_stop(&self, name: &str, config: &ServiceConfig) -> io::Result<()> {
        let _path = self.publish_named(name, "stop", config)?;
        Ok(())
    }

    /// Whether a stop of `name` was begun and never settled.
    ///
    /// # Errors
    ///
    /// Returns an unsafe name or a failure to look for the note.
    pub fn stop_is_unsettled(&self, name: &str) -> io::Result<bool> {
        match fs::symlink_metadata(self.named_path(name, "stop")?) {
            Ok(_note) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}
