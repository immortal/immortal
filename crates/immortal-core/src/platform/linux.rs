//! Linux-specific process and filesystem integration.

use std::io;

use nix::sys::resource::{Resource, getrlimit};

/// How many symbolic links the system follows in one path.
pub(crate) const MAX_SYMBOLIC_LINKS: usize = 40;

/// The most bytes one `execve` may be given: a quarter of the stack limit,
/// between 128 KiB and 6 MiB. `sysconf` leaves the upper bound out.
pub(crate) fn exec_limit() -> io::Result<Option<usize>> {
    let (stack, _hard) = getrlimit(Resource::RLIMIT_STACK)?;
    let limit = (stack / 4).clamp(128 * 1024, 6 * 1024 * 1024);
    Ok(usize::try_from(limit).ok())
}
