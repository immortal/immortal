//! Operating-system integration points supported by immortal.

use std::{fs::Metadata, os::unix::fs::MetadataExt};

mod account;

pub(crate) use account::resolve as resolve_account;

/// How many symbolic links the system follows in one path.
#[cfg(not(target_os = "linux"))]
pub(crate) const MAX_SYMBOLIC_LINKS: usize = 32;

/// The most bytes one `execve` may be given, if the system limits them.
#[cfg(not(target_os = "linux"))]
pub(crate) fn exec_limit() -> std::io::Result<Option<usize>> {
    let limit = nix::unistd::sysconf(nix::unistd::SysconfVar::ARG_MAX)?;
    Ok(limit.and_then(|limit| usize::try_from(limit).ok()))
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub(crate) use linux::{MAX_SYMBOLIC_LINKS, exec_limit};

/// Time since the system started, by a clock that nobody sets and that goes on
/// while the machine sleeps. Only differences between two readings mean anything.
pub(crate) fn time_since_boot() -> std::time::Duration {
    use rustix::time::{ClockId, clock_gettime};

    // Only on Linux does the monotonic clock stop during sleep.
    #[cfg(target_os = "linux")]
    let clock = ClockId::Boottime;
    #[cfg(not(target_os = "linux"))]
    let clock = ClockId::Monotonic;
    clock_gettime(clock).try_into().unwrap_or_default()
}

/// Stable identity of one filesystem object within a mounted filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    pub(crate) const fn new(device: u64, inode: u64) -> Self {
        Self { device, inode }
    }

    pub(crate) fn of(metadata: &Metadata) -> Self {
        Self::new(metadata.dev(), metadata.ino())
    }
}

/// Whether a path names another entry than `before`, or the same one changed.
pub(crate) fn entry_changed(before: &Metadata, after: &Metadata) -> bool {
    FileIdentity::of(before) != FileIdentity::of(after)
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
}

impl std::fmt::Display for FileIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.device, self.inode)
    }
}

#[cfg(not(any(target_os = "freebsd", target_os = "linux", target_os = "macos")))]
compile_error!("immortal currently supports Linux, macOS, and FreeBSD");
