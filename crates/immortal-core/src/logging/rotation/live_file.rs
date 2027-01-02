//! The live file and its directory entry: found through links, opened,
//! replaced, and put back.
//!
//! A replacement keeps the access that the file it replaces had, and a name is
//! never taken from a file that somebody else put there.

use std::{
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown},
    path::{Path, PathBuf},
};

use crate::platform::MAX_SYMBOLIC_LINKS;

/// Follow a symbolic link to the file it names, so rotation replaces that file
/// and never the link. The file need not exist, so its archives are found after
/// it was removed. A path that is no link, or does not exist, is kept.
pub(crate) fn resolve_link(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => match fs::canonicalize(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => dangling_target(path),
            resolved => resolved,
        },
        Ok(_) => Ok(path.to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(error),
    }
}

/// Name the missing file that a chain of symbolic links ends at.
fn dangling_target(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_owned();
    // One look more than links allowed: the last one is the missing file.
    for _ in 0..=MAX_SYMBOLIC_LINKS {
        match fs::read_link(&target) {
            Ok(next) => {
                let parent = target.parent().unwrap_or_else(|| Path::new(""));
                target = parent.join(next);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                return Ok(target);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many symbolic links"))
}

/// What one attempt to write left to do.
pub(super) enum Progress<'a> {
    Wrote(&'a [u8]),
    Full(io::Error),
}

/// Tell what of `bytes` is still to be written, so that no attempt repeats or
/// skips any of it.
pub(super) fn remaining(bytes: &[u8], attempt: io::Result<usize>) -> io::Result<Progress<'_>> {
    match attempt {
        Ok(0) => Err(io::ErrorKind::WriteZero.into()),
        Ok(written) => Ok(Progress::Wrote(bytes.get(written..).unwrap_or_default())),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(Progress::Wrote(bytes)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            ) =>
        {
            Ok(Progress::Full(error))
        }
        Err(error) => Err(error),
    }
}

/// Open or create a regular file for appending.
///
/// Opening a FIFO waits for a reader, which would stop the adapter, and with it
/// the service, before anything could be reported. The type is therefore
/// checked first, and the nonblocking flag, which regular files ignore, covers
/// a file exchanged in between.
pub(super) fn open_append(path: &Path) -> io::Result<(File, Metadata)> {
    match fs::metadata(path) {
        Ok(metadata) => require_regular_file(&metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    require_regular_file(&metadata)?;
    Ok((file, metadata))
}

/// Give an archive the name of the live file again, unless that name was taken.
///
/// A rename would replace what another adapter wrote there meanwhile. Where the
/// file cannot be put back, as on a filesystem without hard links, it stays an
/// archive, and output goes on to it until a new live file can be created.
pub(super) fn put_back(archive: &Path, live: &Path) -> io::Result<()> {
    fs::hard_link(archive, live)?;
    fs::remove_file(archive)
}

/// Create the live file anew with the access of the file it replaces, or open
/// the one another program already put there.
pub(super) fn open_replacement(path: &Path, replaced: &Metadata) -> io::Result<(File, Metadata)> {
    let mode = replaced.mode() & 0o777;
    let created = OpenOptions::new()
        .create_new(true)
        .append(true)
        // Group and others get access only once the group is known.
        .mode(mode & 0o700)
        .open(path);
    let file = match created {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return open_append(path),
        Err(error) => return Err(error),
    };
    carry_access(&file, replaced, mode)?;
    let metadata = file.metadata()?;
    Ok((file, metadata))
}

/// Give a new file the owner, group, and mode of the one it replaces.
///
/// Only root can give a file away, and only a member can set a group. Where the
/// group cannot be kept, the group of the new file gets no more access than
/// everyone has. None of this may stop output, so a refusal leaves the file
/// with less access instead of failing.
fn carry_access(file: &File, replaced: &Metadata, mode: u32) -> io::Result<()> {
    let created = file.metadata()?;
    if created.uid() != replaced.uid() {
        let _unprivileged = fchown(file, Some(replaced.uid()), None);
    }
    let group_kept =
        created.gid() == replaced.gid() || fchown(file, None, Some(replaced.gid())).is_ok();
    let mode = if group_kept {
        mode
    } else {
        mode & (0o707 | ((mode & 0o007) << 3))
    };
    let _restricted = file.set_permissions(Permissions::from_mode(mode));
    Ok(())
}

fn require_regular_file(metadata: &Metadata) -> io::Result<()> {
    if metadata.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log destination is not a regular file",
        ))
    }
}

pub(super) fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()
}
