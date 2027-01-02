//! Rotating file sink and Immortal-owned archive retention.
//!
//! This child owns sync-before-rename rotation and archive-name allocation; its
//! private `archive` child lists the archives and removes those beyond the
//! limits, and its private `age` child tells how old the live file is.
//!
//! Output comes first. The sink rotates only between lines, and a rotation or
//! retention step that fails is reported and retried later while the current
//! file keeps growing: ending the adapter there dropped the bytes it had
//! already taken from the pipe. A daemonized supervisor has no stderr, so the
//! log file itself also gets one line about the failure. Before each write the
//! sink checks that its path still names the file it holds, so a file renamed,
//! removed, truncated, or rotated by someone else is followed instead of
//! written to unseen.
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

pub use self::archive::{Archive, archives};
use self::{
    age::FileAge,
    archive::{archive_location, prune},
};
use super::LoggingError;
use crate::{
    config::FileLogConfig,
    platform::{FileIdentity, MAX_SYMBOLIC_LINKS},
};

mod age;
mod archive;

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

/// The latest time taken from a clock for an archive name, in the year 2554. The
/// numbers above it let later archives still sort after one of that time.
const LATEST_ARCHIVE_TIME: u64 = u64::MAX - (1 << 32);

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

/// Append-only file sink with atomic rename rotation and bounded retention.
///
/// Rotation syncs the live file before renaming it into Immortal's `.@`
/// namespace. Retention never removes siblings outside the exact archive shape.
pub struct RotatingFile {
    path: PathBuf,
    file: File,
    policy: RotationPolicy,
    bytes_written: u64,
    age: FileAge,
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
    noted: Option<Step>,
}

/// A step which failed while the sink went on writing.
struct Deferred {
    step: Step,
    kind: io::ErrorKind,
    message: String,
    reported: bool,
    retry_at: Instant,
}

/// What failed, and so what waits for the next attempt.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// The live file is still the old one.
    Rotation,
    /// The new file is in place; its directory entry or old archives are left.
    Cleanup,
}

impl Deferred {
    fn error(&self) -> io::Error {
        let message = format!("{}: {}", self.step.failed(), self.message);
        io::Error::new(self.kind, message)
    }

    fn warning(&self) -> io::Error {
        let what = self.step.failed();
        let message = format!("{what} and will be retried: {}", self.message);
        io::Error::new(self.kind, message)
    }

    fn is_waiting(&self) -> bool {
        Instant::now() < self.retry_at
    }
}

impl Step {
    const fn failed(self) -> &'static str {
        match self {
            Self::Rotation => "log rotation failed",
            Self::Cleanup => "log cleanup after a rotation failed",
        }
    }
}

/// A failed step of [`RotatingFile::rotate`].
struct StepError(Step, io::Error);

impl From<io::Error> for StepError {
    fn from(error: io::Error) -> Self {
        Self(Step::Rotation, error)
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
            // bound.
            age: FileAge::of(&metadata),
            archive_sequence: 0,
            line_open: false,
            line_bytes: 0,
            deferred: None,
            unreachable: false,
            noted: None,
        };
        if let Err(error) = sink.enforce_retention() {
            sink.defer(Step::Cleanup, &error);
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
        Some(deferred.warning())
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
            && let Err(StepError(step, error)) = self.rotate()
        {
            self.defer(step, &error);
            self.note_failure()?;
        }
        for part in parts {
            self.write_part(part)?;
        }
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
                    // Counted at once: between attempts the length of the
                    // file, with what it already took, is learned again.
                    let written = rest.len().saturating_sub(left.len());
                    self.bytes_written = self
                        .bytes_written
                        .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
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
            (Ok(named), Ok(held)) if FileIdentity::of(&named) == FileIdentity::of(&held) => {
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
                self.age = FileAge::of(&metadata);
                self.line_open = false;
                self.line_bytes = 0;
                self.deferred = None;
                self.noted = None;
                self.unreachable = false;
            }
            Err(error) => {
                self.unreachable = self.file.metadata().is_ok_and(|held| held.nlink() == 0);
                self.defer(Step::Rotation, &error);
            }
        }
    }

    /// Say in the log file what is waiting to be tried again: a failed rotation
    /// once in each file, a failed cleanup once until it succeeds. Repeated in
    /// every file, that one would take the room of the service's own lines.
    ///
    /// Inside an unfinished line nothing is added, so no record is altered.
    fn note_failure(&mut self) -> io::Result<()> {
        if self.line_open {
            return Ok(());
        }
        let Some(deferred) = self
            .deferred
            .as_ref()
            .filter(|deferred| self.noted != Some(deferred.step))
        else {
            return Ok(());
        };
        let notice = format!("immortallog: {}\n", deferred.warning());
        self.noted = Some(deferred.step);
        self.write_part(notice.as_bytes())
    }

    /// Remember a failure and when to try again. One already waiting stays,
    /// unless it was a cleanup and now the rotation itself fails.
    fn defer(&mut self, step: Step, error: &io::Error) {
        let keep = self
            .deferred
            .as_ref()
            .is_some_and(|waiting| waiting.is_waiting() && waiting.step <= step);
        if !keep {
            self.deferred = Some(Deferred {
                step,
                kind: error.kind(),
                message: error.to_string(),
                reported: false,
                retry_at: Instant::now() + ROTATION_RETRY,
            });
        }
    }

    /// Only a failed rotation delays the next one. A failed cleanup must not
    /// let the new file outgrow its limit.
    fn rotation_is_delayed(&self) -> bool {
        self.deferred
            .as_ref()
            .is_some_and(|deferred| deferred.step == Step::Rotation && deferred.is_waiting())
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
        self.policy
            .max_age
            .is_some_and(|limit| self.age.has_reached(limit))
    }

    fn rotate(&mut self) -> Result<(), StepError> {
        self.sync()?;
        // The sync can take long enough for another adapter of the same file
        // to rotate it first; renaming would then archive its new file.
        let held = self.file.metadata()?;
        if FileIdentity::of(&fs::metadata(&self.path)?) != FileIdentity::of(&held) {
            self.follow_live_file();
            return Ok(());
        }
        let archive = self.next_archive_path()?;
        fs::rename(&self.path, &archive)?;
        let replacement = match open_replacement(&self.path, &held) {
            Ok((file, _metadata)) => file,
            Err(error) => {
                if put_back(&archive, &self.path)
                    .is_err_and(|kept| kept.kind() == io::ErrorKind::AlreadyExists)
                {
                    // Another adapter made the new file meanwhile, so the
                    // rotation is complete.
                    self.follow_live_file();
                    return Ok(());
                }
                return Err(error.into());
            }
        };
        self.file = replacement;
        self.bytes_written = 0;
        self.age = FileAge::new();
        self.line_open = false;
        self.line_bytes = 0;
        let cleaned = sync_parent(&self.path).and(self.enforce_retention());
        self.finish_rotation(cleaned)
    }

    /// Settle what is known of failures once a new file is in place, by whether
    /// the work after the rename succeeded.
    fn finish_rotation(&mut self, cleaned: io::Result<()>) -> Result<(), StepError> {
        let Err(error) = cleaned else {
            self.deferred = None;
            self.noted = None;
            return Ok(());
        };
        // A cleanup that keeps failing is reported now and then, not at every
        // rotation.
        self.deferred = self
            .deferred
            .take()
            .filter(|waiting| waiting.step == Step::Cleanup);
        self.noted = self.noted.filter(|step| *step == Step::Cleanup);
        Err(StepError(Step::Cleanup, error))
    }

    fn next_archive_path(&mut self) -> io::Result<PathBuf> {
        let (parent, prefix) = archive_location(&self.path)?;
        // Retention removes the oldest names first. After the clock stepped
        // back a new archive must still sort after every existing one, or it
        // would be the first to go.
        let newest = archives(&self.path)?
            .last()
            .map_or(0, |archive| archive.unix_nanoseconds().saturating_add(1));
        let timestamp = unix_nanoseconds(SystemTime::now()).max(newest);
        // Such a name is not taken for an archive, so it would never be removed.
        if timestamp == u64::MAX {
            return Err(io::Error::other(
                "an existing archive has the last possible time in its name",
            ));
        }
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
        prune(&archives(&self.path)?, self.policy, |path| {
            fs::remove_file(path)
        })
    }
}

/// The time for an archive name, or the nearest one that a name may hold: a wrong
/// clock is no reason to let the live file grow.
fn unix_nanoseconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos())
            .unwrap_or(u64::MAX)
            .min(LATEST_ARCHIVE_TIME)
    })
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

/// Give an archive the name of the live file again, unless that name was taken.
///
/// A rename would replace what another adapter wrote there meanwhile. Where the
/// file cannot be put back, as on a filesystem without hard links, it stays an
/// archive, and output goes on to it until a new live file can be created.
fn put_back(archive: &Path, live: &Path) -> io::Result<()> {
    fs::hard_link(archive, live)?;
    fs::remove_file(archive)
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
