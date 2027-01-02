//! One temporary directory for a test, removed when it is dropped.
//!
//! It lies in `/var/tmp`, because the temporary directory of macOS is so deep
//! that no control socket path fits below it. Only the owner may use it: the
//! directories of definitions and sockets are a trust boundary, and a fixture
//! must not inherit a group-writable umask.

use std::{
    fs::{self, DirBuilder},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A directory of its own, by its canonical path.
pub struct TestDirectory(PathBuf);

impl TestDirectory {
    /// Create a directory that carries `label`, kept short for control sockets.
    ///
    /// # Errors
    ///
    /// Returns the failure to create it, also when it exists already.
    pub fn new(label: &str) -> io::Result<Self> {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            Path::new("/var/tmp").join(format!("immortal-{label}-{}-{sequence}", process::id()));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(fs::canonicalize(path)?))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ignored = fs::remove_dir_all(&self.0);
    }
}
