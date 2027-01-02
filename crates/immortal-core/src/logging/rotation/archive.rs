//! Archives of one live log file: their names, listing, and retention.
//!
//! An archive is a regular file beside the live one with the exact name
//! `<live>.@<unix-nanoseconds>.<adapter-pid>.<sequence>`. Nothing else is ever
//! listed or removed. The sink in the parent module makes the archives.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{RotationPolicy, resolve_link};

/// The latest time taken from a clock for an archive name, in the year 2554. The
/// numbers above it let later archives still sort after one of that time.
pub(super) const LATEST_ARCHIVE_TIME: u64 = u64::MAX - (1 << 32);

/// The time for an archive name, or the nearest one that a name may hold: a wrong
/// clock is no reason to let the live file grow.
pub(super) fn unix_nanoseconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos())
            .unwrap_or(u64::MAX)
            .min(LATEST_ARCHIVE_TIME)
    })
}

pub(super) fn archive_path_is_available(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// One Immortal-owned rotated file and its parsed storage identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Archive {
    path: PathBuf,
    unix_nanoseconds: u64,
    adapter_pid: u32,
    sequence: u64,
    byte_length: u64,
}

impl Archive {
    /// Archive path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Rotation time measured in nanoseconds since the Unix epoch.
    #[must_use]
    pub const fn unix_nanoseconds(&self) -> u64 {
        self.unix_nanoseconds
    }

    /// Process identifier of the `immortallog` adapter that rotated the file.
    #[must_use]
    pub const fn adapter_pid(&self) -> u32 {
        self.adapter_pid
    }

    /// Per-adapter sequence used to disambiguate archive names.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// File length observed while scanning the archive directory.
    #[must_use]
    pub const fn byte_length(&self) -> u64 {
        self.byte_length
    }
}

/// List archives owned by one live-file namespace in chronological order.
///
/// The live file need not exist. Only regular non-symlink siblings named
/// `<live>.@<unix-nanoseconds>.<adapter-pid>.<sequence>` are returned. For a
/// symbolic link they are the siblings of the file it points to, where the
/// sink writes them.
///
/// # Errors
///
/// Returns an error when the live filename is not UTF-8 or its parent
/// directory or matching archive metadata cannot be read.
pub fn archives(path: &Path) -> io::Result<Vec<Archive>> {
    let path = resolve_link(path)?;
    let (parent, prefix) = archive_location(&path)?;
    let mut archives = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let archive_path = entry.path();
        let Some(name) = archive_path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((unix_nanoseconds, adapter_pid, sequence)) = archive_identity(name, &prefix)
        else {
            continue;
        };
        let metadata = match fs::symlink_metadata(&archive_path) {
            Ok(metadata) => metadata,
            // Another adapter, an operator, or this sink's own retention may
            // remove an archive while the directory is being walked. A
            // vanished archive simply is not retained, and failing here would
            // turn a routine log write into a hard error.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() && !metadata.file_type().is_symlink() {
            archives.push(Archive {
                path: archive_path,
                unix_nanoseconds,
                adapter_pid,
                sequence,
                byte_length: metadata.len(),
            });
        }
    }
    archives.sort_by_key(|archive| {
        (
            archive.unix_nanoseconds,
            archive.adapter_pid,
            archive.sequence,
        )
    });
    Ok(archives)
}

/// Remove the oldest archives beyond the limits of `policy`.
///
/// One that cannot be removed is left out of the count: the others must
/// neither be kept for ever nor be removed early because of it. The first
/// failure is returned once all are done.
pub(super) fn prune(
    archives: &[Archive],
    policy: RotationPolicy,
    remove: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut total_bytes = archives.iter().fold(0_u64, |total, archive| {
        total.saturating_add(archive.byte_length)
    });
    let mut remaining = archives.len();
    let mut failure = None;
    for archive in archives {
        let over_count = policy.keep.is_some_and(|keep| remaining > keep);
        let over_bytes = policy
            .max_total_bytes
            .is_some_and(|limit| total_bytes > limit);
        if !(over_count || over_bytes) {
            break;
        }
        // Retention is idempotent: an archive somebody else already
        // removed has met the goal, so it must not fail the write.
        if let Err(error) = remove(&archive.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            failure.get_or_insert(error);
        }
        remaining = remaining.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(archive.byte_length);
    }
    failure.map_or(Ok(()), Err)
}

pub(super) fn archive_location(path: &Path) -> io::Result<(&Path, String)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "log filename is not UTF-8"))?;
    Ok((parent, format!("{filename}.@")))
}

fn archive_identity(name: &str, prefix: &str) -> Option<(u64, u32, u64)> {
    let mut fields = name.strip_prefix(prefix)?.split('.');
    let timestamp = fields.next()?;
    let process = fields.next()?;
    let sequence = fields.next()?;
    if fields.next().is_some()
        || [timestamp, process, sequence]
            .iter()
            .any(|field| field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    Some((
        // 64 bits reach the year 2554, so a longer number is not one of ours,
        // nor is the last one: no later archive could sort after it.
        timestamp.parse().ok().filter(|time| *time < u64::MAX)?,
        process.parse().ok()?,
        sequence.parse().ok()?,
    ))
}
