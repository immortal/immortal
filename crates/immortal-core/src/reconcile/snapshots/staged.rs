//! A snapshot that is complete on disk but not yet visible under its name.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

/// A complete snapshot that is not visible under its name yet, and is removed
/// again unless it gets published.
///
/// It can be read at [`Self::path`] from the beginning, so a supervisor can be
/// launched with it even when the last step of publishing fails.
#[derive(Debug)]
pub struct StagedSnapshot {
    pub(super) temporary: PathBuf,
    pub(super) destination: PathBuf,
    pub(super) directory: PathBuf,
    pub(super) published: bool,
}

impl StagedSnapshot {
    /// Where the snapshot is now.
    #[must_use]
    pub fn path(&self) -> &Path {
        if self.published {
            &self.destination
        } else {
            &self.temporary
        }
    }

    /// Give the snapshot its name, replacing an earlier one.
    ///
    /// # Errors
    ///
    /// Returns a rename or parent-directory sync failure.
    pub fn publish(&mut self) -> io::Result<()> {
        fs::rename(&self.temporary, &self.destination)
            .and_then(|()| {
                self.published = true;
                File::open(&self.directory)?.sync_all()
            })
            .map_err(|error| named(&self.destination, &error))
    }
}

impl Drop for StagedSnapshot {
    fn drop(&mut self) {
        if !self.published {
            let _ignored = fs::remove_file(&self.temporary);
        }
    }
}

/// The same failure, with the path it is about.
pub(super) fn named(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
