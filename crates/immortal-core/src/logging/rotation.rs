//! Rotating file sink and Immortal-owned archive retention.
//!
//! This child owns sync-before-rename rotation, archive-name allocation,
//! retention pruning, and archive discovery. Retention only removes regular
//! non-symlink siblings matching the exact Immortal archive namespace.
//!
//! Output comes first. The sink rotates only between lines, and a rotation or
//! retention step that fails is reported and retried later while the current
//! file keeps growing: ending the adapter there dropped the bytes it had
//! already taken from the pipe. A daemonized supervisor has no stderr, so the
//! log file itself also gets one line about the failure. Before each write the sink checks that its
//! path still names the file it holds, so a file renamed, removed, truncated,
//! or rotated by someone else is followed instead of written to unseen.
//!
//! A new live file takes over the mode and, where permitted, the owner and group
//! of the file it replaces, so rotation never opens a restricted log to others.

use std::{
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::LoggingError;
use crate::{config::FileLogConfig, platform::file_identity};

/// Longest live-file name, in bytes, whose archive names still fit in the 255
/// bytes common to the supported file systems.
pub const MAX_ROTATED_NAME_BYTES: usize = 200;

/// How long output waits for space on a full disk before the adapter gives up.
///
/// Waiting keeps the pipe full, which holds the service back without losing a
/// byte. Giving up costs what was already read, but shows in the status.
const SPACE_WAIT: Duration = Duration::from_mins(1);
/// Pause between two attempts to write to a full disk.
const SPACE_RETRY: Duration = Duration::from_millis(500);

/// Delay before a failed rotation is tried, and reported, again.
const ROTATION_RETRY: Duration = Duration::from_secs(30);

/// How far one unfinished line may take a file past its size limit before it
/// is split, so a stream without line ends stays bounded.
const LINE_OVERRUN_BYTES: u64 = 64 * 1024;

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

/// Append-only file sink with atomic rename rotation and bounded retention.
///
/// Rotation syncs the live file before renaming it into Immortal's `.@`
/// namespace. Retention never removes siblings outside the exact archive shape.
pub struct RotatingFile {
    path: PathBuf,
    file: File,
    policy: RotationPolicy,
    bytes_written: u64,
    opened_at: SystemTime,
    archive_sequence: u64,
    /// The last byte written did not end a line.
    line_open: bool,
    /// Bytes written since the last line end.
    line_bytes: u64,
    deferred: Option<Deferred>,
    /// The open file has no name any more and its path cannot be opened.
    /// Whatever is written to it is lost once it is closed.
    unreachable: bool,
    /// The live file already tells of the failure that is going on.
    failure_noted: bool,
}

/// A rotation step which failed while the sink went on writing.
struct Deferred {
    kind: io::ErrorKind,
    message: String,
    reported: bool,
    retry_at: Instant,
}

impl Deferred {
    fn error(&self) -> io::Error {
        io::Error::new(self.kind, self.message.clone())
    }
}

impl RotatingFile {
    /// Open or create a destination and enforce existing archive retention.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid destination, a name too long to rotate,
    /// or an open/metadata failure. A retention failure is deferred.
    pub fn open(path: &Path, policy: RotationPolicy) -> io::Result<Self> {
        if path.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log destination must have a filename",
            ));
        }
        validate_rotation_policy(policy)?;
        let resolved = resolve_link(path)?;
        validate_rotated_name(&resolved, policy)?;
        let (file, metadata) = open_append(path)?;
        // A dangling link becomes resolvable once the file exists.
        let resolved = resolve_link(path)?;
        validate_rotated_name(&resolved, policy)?;
        let mut sink = Self {
            path: resolved,
            file,
            policy,
            bytes_written: metadata.len(),
            // The live file's age must survive an adapter restart. Seeding
            // from the modification time restarted the clock on every open,
            // because an actively appended file was just modified, so an
            // age-only policy could never rotate it and the file grew without
            // bound. When the platform cannot report a creation time, an
            // existing file is treated as already due: that costs one rotation
            // at startup, after which the replacement carries a real clock.
            opened_at: metadata.created().unwrap_or(SystemTime::UNIX_EPOCH),
            archive_sequence: 0,
            line_open: false,
            line_bytes: 0,
            deferred: None,
            unreachable: false,
            failure_noted: false,
        };
        if let Err(error) = sink.enforce_retention() {
            sink.defer(&error);
        }
        Ok(sink)
    }

    /// Write an entire byte slice, rotating between its lines when required.
    ///
    /// # Errors
    ///
    /// Returns an error for a write failure. Partial writes are never reported
    /// as success. A rotation failure is deferred; see [`Self::take_warning`].
    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.follow_live_file();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (piece, remaining) = rest.split_at(self.piece_length(rest));
            self.write_parts(&[piece])?;
            rest = remaining;
        }
        Ok(())
    }

    /// The first failed rotation step not yet taken, if there is one.
    ///
    /// The sink keeps writing to the current file and tries again after a
    /// delay, so the caller should report this and carry on.
    pub fn take_warning(&mut self) -> Option<io::Error> {
        let deferred = self.deferred.as_mut().filter(|entry| !entry.reported)?;
        deferred.reported = true;
        Some(deferred.error())
    }

    /// Sync the destination and report a rotation that never succeeded.
    ///
    /// # Errors
    ///
    /// Returns a sync failure, or the failure still deferred at the end.
    pub fn finish(&mut self) -> io::Result<()> {
        self.sync()?;
        self.deferred
            .as_ref()
            .map_or(Ok(()), |deferred| Err(deferred.error()))
    }

    /// How many of `bytes` form the next write: as many whole lines as fit in
    /// the current file, or else in a new one, or else one oversized line.
    fn piece_length(&self, bytes: &[u8]) -> usize {
        if self.rotation_is_delayed() {
            return bytes.len();
        }
        let first_line = || {
            let end = bytes.iter().position(|byte| *byte == b'\n')?;
            end.checked_add(1)
        };
        // A rotation by age waits for the end of the line, so the line ends
        // its own piece. Read blocks seldom end where a line does.
        if self.line_open && self.age_is_due() {
            return first_line().unwrap_or(bytes.len());
        }
        let Some(limit) = self.policy.max_bytes else {
            return bytes.len();
        };
        let whole_lines = |room: u64| {
            let room = usize::try_from(room).unwrap_or(usize::MAX);
            if bytes.len() <= room {
                return Some(bytes.len());
            }
            let window = bytes.get(..room)?;
            let end = window.iter().rposition(|byte| *byte == b'\n')?;
            end.checked_add(1)
        };
        whole_lines(limit.saturating_sub(self.bytes_written))
            .or_else(|| whole_lines(limit).filter(|_| !self.line_open))
            .or_else(first_line)
            .unwrap_or(bytes.len())
    }

    /// Write multiple parts as one rotation unit.
    ///
    /// This keeps a timestamp prefix and its record in the same archive without
    /// buffering arbitrarily large lines.
    ///
    /// # Errors
    ///
    /// Returns an error for length overflow or write failure. A rotation
    /// failure is deferred; see [`Self::take_warning`]. Unlike
    /// [`Self::write_all`] this does not call [`Self::follow_live_file`], which
    /// a caller writing many small records does once per batch.
    pub fn write_parts(&mut self, parts: &[&[u8]]) -> io::Result<()> {
        let incoming = parts.iter().try_fold(0_u64, |total, part| {
            u64::try_from(part.len())
                .ok()
                .and_then(|length| total.checked_add(length))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "log write is too large")
                })
        })?;
        if self.rotation_is_due(incoming)
            && let Err(error) = self.rotate()
        {
            self.defer(&error);
            self.note_failure(&error)?;
        }
        for part in parts {
            self.write_part(part)?;
        }
        self.bytes_written = self.bytes_written.saturating_add(incoming);
        Ok(())
    }

    /// Write one part, waiting while the disk is full or there is no file that
    /// would keep it.
    ///
    /// The live file is followed between attempts, because removing it is one
    /// way an operator makes space.
    fn write_part(&mut self, part: &[u8]) -> io::Result<()> {
        let mut rest = part;
        let mut full_since = None;
        while !rest.is_empty() {
            let progress = if self.unreachable {
                Progress::Full(
                    self.deferred
                        .as_ref()
                        .map_or_else(|| io::ErrorKind::NotFound.into(), Deferred::error),
                )
            } else {
                remaining(rest, self.file.write(rest))?
            };
            match progress {
                Progress::Wrote(left) => {
                    rest = left;
                    full_since = None;
                }
                Progress::Full(error) => {
                    if full_since.get_or_insert_with(Instant::now).elapsed() >= SPACE_WAIT {
                        return Err(error);
                    }
                    thread::sleep(SPACE_RETRY);
                    self.follow_live_file();
                }
            }
        }
        let length = |bytes: &[u8]| u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        match part.iter().rposition(|byte| *byte == b'\n') {
            Some(end) => {
                let open = part.get(end.saturating_add(1)..).unwrap_or_default();
                self.line_open = !open.is_empty();
                self.line_bytes = length(open);
            }
            None if part.is_empty() => {}
            None => {
                self.line_open = true;
                self.line_bytes = self.line_bytes.saturating_add(length(part));
            }
        }
        Ok(())
    }

    /// Make the open file the one its path names, and learn its real length.
    ///
    /// Another program may have renamed, removed, or truncated it, and another
    /// adapter may share it. When the path cannot be opened again, output goes
    /// on to the file already held, unless that was removed.
    pub fn follow_live_file(&mut self) {
        let reopened = match (fs::metadata(&self.path), self.file.metadata()) {
            (Ok(named), Ok(held)) if file_identity(&named) == file_identity(&held) => {
                self.bytes_written = named.len();
                self.unreachable = false;
                return;
            }
            (Err(error), _) if error.kind() != io::ErrorKind::NotFound => Err(error),
            (_, Err(error)) => Err(error),
            (_, Ok(held)) => open_replacement(&self.path, &held),
        };
        match reopened {
            Ok((file, metadata)) => {
                self.file = file;
                self.bytes_written = metadata.len();
                self.opened_at = metadata.created().unwrap_or(SystemTime::UNIX_EPOCH);
                self.line_open = false;
                self.line_bytes = 0;
                self.deferred = None;
                self.unreachable = false;
            }
            Err(error) => {
                self.unreachable = self.file.metadata().is_ok_and(|held| held.nlink() == 0);
                self.defer(&error);
            }
        }
    }

    /// Say in the log file, once per failure, that it is not being rotated.
    ///
    /// Inside an unfinished line nothing is added, so no record is altered.
    fn note_failure(&mut self, error: &io::Error) -> io::Result<()> {
        if self.failure_noted || self.line_open {
            return Ok(());
        }
        self.failure_noted = true;
        let notice = format!("immortallog: log rotation failed and will be retried: {error}\n");
        self.write_part(notice.as_bytes())?;
        self.bytes_written = self
            .bytes_written
            .saturating_add(u64::try_from(notice.len()).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Remember a failure and when to try again. One already waiting stays.
    fn defer(&mut self, error: &io::Error) {
        if !self.rotation_is_delayed() {
            self.deferred = Some(Deferred {
                kind: error.kind(),
                message: error.to_string(),
                reported: false,
                retry_at: Instant::now() + ROTATION_RETRY,
            });
        }
    }

    fn rotation_is_delayed(&self) -> bool {
        self.deferred
            .as_ref()
            .is_some_and(|deferred| Instant::now() < deferred.retry_at)
    }

    /// Flush userspace buffers and request durable file contents.
    ///
    /// # Errors
    ///
    /// Returns an error from flush or `sync_all`.
    pub fn sync(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.sync_all()
    }

    /// Current destination path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn rotation_is_due(&self, incoming: u64) -> bool {
        if self.bytes_written == 0 || self.rotation_is_delayed() {
            return false;
        }
        let length = self.bytes_written.saturating_add(incoming);
        if self.line_open {
            let size_overrun = self
                .policy
                .max_bytes
                .is_some_and(|limit| length > limit.saturating_add(limit.max(LINE_OVERRUN_BYTES)));
            return size_overrun || (self.line_bytes >= LINE_OVERRUN_BYTES && self.age_is_due());
        }
        let size_due = self.policy.max_bytes.is_some_and(|limit| length > limit);
        size_due || self.age_is_due()
    }

    fn age_is_due(&self) -> bool {
        self.policy.max_age.is_some_and(|limit| {
            SystemTime::now()
                .duration_since(self.opened_at)
                .is_ok_and(|age| age >= limit)
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.sync()?;
        // The sync can take long enough for another adapter of the same file
        // to rotate it first; renaming would then archive its new file.
        let held = self.file.metadata()?;
        if file_identity(&fs::metadata(&self.path)?) != file_identity(&held) {
            self.follow_live_file();
            return Ok(());
        }
        let archive = self.next_archive_path()?;
        fs::rename(&self.path, &archive)?;
        let replacement = match open_replacement(&self.path, &held) {
            Ok((file, _metadata)) => file,
            Err(error) => {
                let _rollback = fs::rename(&archive, &self.path);
                return Err(error);
            }
        };
        self.file = replacement;
        self.bytes_written = 0;
        self.opened_at = SystemTime::now();
        self.line_open = false;
        self.line_bytes = 0;
        self.deferred = None;
        sync_parent(&self.path)?;
        self.enforce_retention()?;
        self.failure_noted = false;
        Ok(())
    }

    fn next_archive_path(&mut self) -> io::Result<PathBuf> {
        let (parent, prefix) = archive_location(&self.path)?;
        // Retention removes the oldest names first. After the clock stepped
        // back a new archive must still sort after every existing one, or it
        // would be the first to go.
        let newest = archives(&self.path)?
            .last()
            .map_or(0, |archive| archive.unix_nanoseconds.saturating_add(1));
        let timestamp = unix_nanoseconds(SystemTime::now())?.max(newest);
        for _ in 0..1024 {
            self.archive_sequence = self
                .archive_sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("log archive sequence is exhausted"))?;
            let candidate = parent.join(format!(
                "{prefix}{timestamp}.{}.{}",
                std::process::id(),
                self.archive_sequence
            ));
            if archive_path_is_available(&candidate)? {
                return Ok(candidate);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "unable to allocate unique log archive name",
        ))
    }

    fn enforce_retention(&mut self) -> io::Result<()> {
        let archives = archives(&self.path)?;
        let mut total_bytes = archives.iter().fold(0_u64, |total, archive| {
            total.saturating_add(archive.byte_length)
        });
        let mut remaining = archives.len();
        for archive in archives {
            let over_count = self.policy.keep.is_some_and(|keep| remaining > keep);
            let over_bytes = self
                .policy
                .max_total_bytes
                .is_some_and(|limit| total_bytes > limit);
            if !(over_count || over_bytes) {
                break;
            }
            // Retention is idempotent: an archive somebody else already
            // removed has met the goal, so it must not fail the write.
            if let Err(error) = fs::remove_file(&archive.path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(archive.byte_length);
        }
        Ok(())
    }
}

fn archive_location(path: &Path) -> io::Result<(&Path, String)> {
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
        // 64 bits reach the year 2554, so a longer number is not one of ours.
        timestamp.parse().ok()?,
        process.parse().ok()?,
        sequence.parse().ok()?,
    ))
}

fn unix_nanoseconds(time: SystemTime) -> io::Result<u64> {
    let elapsed = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| io::Error::other("system clock is before the Unix epoch"))?;
    u64::try_from(elapsed.as_nanos())
        .map_err(|_| io::Error::other("system clock is beyond the archive name range"))
}

fn archive_path_is_available(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn validate_rotation_policy(policy: RotationPolicy) -> io::Result<()> {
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

fn validate_rotated_name(path: &Path, policy: RotationPolicy) -> io::Result<()> {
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

/// Follow a symbolic link to the file it names, so rotation replaces that file
/// and never the link. A path that is no link, or does not exist, is kept.
fn resolve_link(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => match fs::canonicalize(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_owned()),
            resolved => resolved,
        },
        Ok(_) => Ok(path.to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(error),
    }
}

/// What one attempt to write left to do.
enum Progress<'a> {
    Wrote(&'a [u8]),
    Full(io::Error),
}

/// Tell what of `bytes` is still to be written, so that no attempt repeats or
/// skips any of it.
fn remaining(bytes: &[u8], attempt: io::Result<usize>) -> io::Result<Progress<'_>> {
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
fn open_append(path: &Path) -> io::Result<(File, Metadata)> {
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

/// Create the live file anew with the access of the file it replaces, or open
/// the one another program already put there.
fn open_replacement(path: &Path, replaced: &Metadata) -> io::Result<(File, Metadata)> {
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

fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()
}

#[cfg(test)]
mod tests;
