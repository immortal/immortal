//! Durable normalized definition snapshots and deletion-confirmation ledger.
//!
//! Applied snapshots remain the configuration authority while the tracker ledger
//! stores only safe service names and bounded absence counts. Every read and
//! write validates ownership, file type, permissions, size, and replacement
//! identity so persisted reconciliation state cannot be redirected or widened by
//! filesystem races.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as FmtWrite,
    fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{limits::MAX_RECORDED_SERVICES, scan::metadata_changed, tracker::DesiredStateTracker};
use crate::{
    config::{MAX_CONFIG_BYTES, ServiceConfig, emit_config, parse_record_at},
    platform::FileIdentity,
    service_name::is_safe_service_name,
};

const SNAPSHOT_DIRECTORY: &str = ".definitions";
pub(in crate::reconcile) const TRACKER_STATE_FILE: &str = "tracker.state";
const DIRECTORY_STATE_FILE: &str = "directory.state";
const MAX_DIRECTORY_STATE_BYTES: usize = 256;
const TRACKER_STATE_VERSION: usize = 1;
pub(in crate::reconcile) const MAX_TRACKER_STATE_BYTES: usize = 2 * 1024 * 1024;
/// Longest name whose state files, and the temporary ones beside them, fit in
/// a 255-byte file name.
const MAX_RECORDED_NAME_BYTES: usize = 200;
static NEXT_SNAPSHOT: AtomicU64 = AtomicU64::new(0);

/// Sole right to reconcile one runtime root, held while it exists.
#[derive(Debug)]
pub struct ManagerLock {
    directory: File,
    path: PathBuf,
}

impl ManagerLock {
    /// Whether the locked directory is still the one at its path.
    ///
    /// A removed one holds no record any more, and neither does its lock keep
    /// another manager away.
    #[must_use]
    pub fn is_current(&self) -> bool {
        match (self.directory.metadata(), fs::symlink_metadata(&self.path)) {
            (Ok(held), Ok(current)) => FileIdentity::of(&held) == FileIdentity::of(&current),
            _ => false,
        }
    }
}

impl Drop for ManagerLock {
    fn drop(&mut self) {
        let _ignored = self.directory.unlock();
    }
}

/// A complete snapshot that is not visible under its name yet, and is removed
/// again unless it gets published.
///
/// It can be read at [`Self::path`] from the beginning, so a supervisor can be
/// launched with it even when the last step of publishing fails.
#[derive(Debug)]
pub struct StagedSnapshot {
    temporary: PathBuf,
    destination: PathBuf,
    directory: PathBuf,
    published: bool,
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
fn named(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Whether a record was refused for what it is, rather than for a failure to
/// read it. Reading it again would not help.
#[must_use]
pub fn record_is_damaged(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
    )
}

/// Whether `immortaldir` keeps a record of the service in this runtime directory,
/// and so would start the service again once its supervisor is gone.
///
/// A record that cannot be looked for counts as one.
pub(crate) fn is_managed(service_directory: &Path) -> bool {
    let (Some(root), Some(name)) = (
        service_directory.parent(),
        service_directory.file_name().and_then(|name| name.to_str()),
    ) else {
        return false;
    };
    ["launch", "applied"].into_iter().any(|kind| {
        let record = root
            .join(SNAPSHOT_DIRECTORY)
            .join(record_file_name(name, kind));
        !matches!(fs::symlink_metadata(record), Err(error) if error.kind() == io::ErrorKind::NotFound)
    })
}

fn record_file_name(name: &str, kind: &str) -> String {
    format!("{name}.{kind}.yml")
}

/// Secure store for immutable normalized definitions passed to new supervisors.
#[derive(Debug)]
pub struct DefinitionSnapshots {
    pub(in crate::reconcile) directory: PathBuf,
    owner_uid: u32,
}

impl DefinitionSnapshots {
    /// Open or create the owner-only hidden snapshot directory below a runtime root.
    ///
    /// # Errors
    ///
    /// Returns an error when the runtime root is unsafe or the snapshot directory
    /// is a symlink, has a different owner, or is not mode `0700`.
    pub fn open(runtime_root: &Path) -> io::Result<Self> {
        crate::runtime::discover(runtime_root).map_err(io::Error::other)?;
        let root = fs::symlink_metadata(runtime_root)?;
        let directory = runtime_root.join(SNAPSHOT_DIRECTORY);
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&directory)?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || metadata.uid() != root.uid()
            || metadata.mode() & 0o777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe reconciliation snapshot directory",
            ));
        }
        Ok(Self {
            directory,
            owner_uid: metadata.uid(),
        })
    }

    /// Take the sole right to reconcile this runtime root, until the returned
    /// lock is dropped, and remove what an interrupted write left behind.
    ///
    /// Two managers would each halt what the other one launched.
    ///
    /// # Errors
    ///
    /// Returns `WouldBlock` while another manager holds the lock, or the
    /// failure to open the snapshot directory.
    pub fn lock(&self) -> io::Result<ManagerLock> {
        let directory = File::open(&self.directory)?;
        directory.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
            TryLockError::Error(error) => error,
        })?;
        for entry in fs::read_dir(&self.directory)?.flatten() {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if name.starts_with(b".") && name.ends_with(b".tmp") {
                let _ignored = fs::remove_file(entry.path());
            }
        }
        Ok(ManagerLock {
            directory,
            path: self.directory.clone(),
        })
    }

    /// Write what `name` is to be launched with, without publishing it yet.
    ///
    /// Everything that can fail for want of space or permission has then been
    /// done before the running supervisor is ended.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsafe name, serialization, exclusive creation,
    /// write, or sync failure.
    pub fn stage(&self, name: &str, config: &ServiceConfig) -> io::Result<StagedSnapshot> {
        self.stage_named(name, "launch", config)
    }

    /// Atomically publish one normalized definition and return its stable path.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsafe name, serialization, exclusive creation,
    /// write, sync, rename, or parent-directory sync failure.
    pub fn publish(&self, name: &str, config: &ServiceConfig) -> io::Result<PathBuf> {
        self.publish_named(name, "launch", config)
    }

    /// Persist the last desired state successfully applied by reconciliation.
    ///
    /// # Errors
    ///
    /// Returns the same validation, serialization, and atomic-write failures as
    /// [`Self::publish`].
    pub fn record_applied(&self, name: &str, config: &ServiceConfig) -> io::Result<()> {
        let _path = self.publish_named(name, "applied", config)?;
        Ok(())
    }

    /// Record that `name` was launched with `staged` and now runs `config`.
    ///
    /// A snapshot that never got its name was launched from where it was staged.
    /// The launch record beside it is then of an earlier launch, and would be
    /// taken for what runs, so it is removed and the applied one stands alone.
    ///
    /// # Errors
    ///
    /// Returns the failures of [`Self::record_applied`], or a failure to remove
    /// the outdated launch record. The next manager may then replace the
    /// supervisor once.
    pub fn record_launch(
        &self,
        name: &str,
        config: &ServiceConfig,
        staged: &StagedSnapshot,
    ) -> io::Result<()> {
        self.record_applied(name, config)?;
        if staged.published {
            return Ok(());
        }
        self.remove_named(name, "launch")
    }

    /// Load the last applied desired state without following replacement links.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsafe name, unsafe entry type/ownership/mode, or
    /// configuration parse and validation failure.
    pub fn load_applied(&self, name: &str) -> io::Result<Option<ServiceConfig>> {
        self.load_named(name, "applied")
    }

    /// Load what the latest launch of `name` was given.
    ///
    /// It is published before the launch and recorded as applied only after it,
    /// so a manager that ended in between finds here what really runs.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::load_applied`].
    pub fn load_launched(&self, name: &str) -> io::Result<Option<ServiceConfig>> {
        self.load_named(name, "launch")
    }

    fn load_named(&self, name: &str, kind: &str) -> io::Result<Option<ServiceConfig>> {
        let path = self.named_path(name, kind)?;
        let Some(bytes) = self.read_owned_file(&path, MAX_CONFIG_BYTES)? else {
            return Ok(None);
        };
        parse_record_at(&bytes, &path)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Remove a service's state after its definition is stably deleted and its
    /// supervisor halted.
    ///
    /// The mode of a file does not matter here: its contents are not used.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsafe name or filesystem removal failure.
    pub fn remove_applied(&self, name: &str) -> io::Result<()> {
        self.remove_named(name, "launch")?;
        self.remove_named(name, "applied")
    }

    fn remove_named(&self, name: &str, kind: &str) -> io::Result<()> {
        let path = self.named_path(name, kind)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.uid() != self.owner_uid
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe applied-state snapshot",
            ));
        }
        fs::remove_file(path)
    }

    /// Restore desired configurations and deletion confirmations after restart,
    /// with a description of every record that could not be used.
    ///
    /// Applied snapshots remain the configuration authority. The bounded tracker
    /// ledger contributes only safe service names and consecutive-absence counts.
    /// An entry launched but never recorded as applied keeps what it was launched
    /// with, so its deletion is still noticed; one with neither is ignored.
    ///
    /// Damage stays with what it touches: a service with a bad record is known
    /// by its name, and a bad ledger is rebuilt from the records, which costs at
    /// most one deletion confirmation. Neither is trusted or followed.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot directory cannot be read.
    pub fn load_tracker(&self) -> io::Result<(DesiredStateTracker, Vec<String>)> {
        let mut problems = Vec::new();
        let ledger = self.directory.join(TRACKER_STATE_FILE);
        let mut counts = match self.load_tracker_counts(&ledger) {
            Err(error) if record_is_damaged(&error) => {
                problems.push(format!("{}: rebuilt: {error}", ledger.display()));
                BTreeMap::new()
            }
            counts => counts?,
        };
        for name in self.recorded_names(&mut problems)? {
            counts.entry(name).or_insert(0);
        }

        let mut tracker = DesiredStateTracker::default();
        for (name, count) in counts {
            // A name too long for its state files never had any.
            if name.len() > MAX_RECORDED_NAME_BYTES {
                continue;
            }
            let recorded = match (self.load_applied(&name), self.load_launched(&name)) {
                (Ok(None), launched) => launched,
                (Ok(Some(applied)), Err(error)) if record_is_damaged(&error) => {
                    problems.push(format!("service `{name}`: unusable launch record: {error}"));
                    Ok(Some(applied))
                }
                (applied, _) => applied,
            };
            match recorded {
                Ok(Some(config)) => {
                    tracker.desired.insert(name.clone(), config);
                }
                Ok(None) => continue,
                Err(error) if record_is_damaged(&error) => {
                    problems.push(format!("service `{name}`: unusable record: {error}"));
                    tracker.unreadable.insert(name.clone());
                }
                Err(error) => return Err(error),
            }
            if count > 0 {
                let count = count.min(tracker.deletion_confirmations.get());
                tracker.absent_scans.insert(name, count);
            }
        }
        Ok((tracker, problems))
    }

    /// The directory that last held a definition, as [`Self::record_directory`]
    /// was told, or `None` without a usable record. While services are known,
    /// its absence must not be taken for an unknown directory that is trusted.
    ///
    /// # Errors
    ///
    /// Returns a failure to read the record.
    pub fn load_directory(&self) -> io::Result<Option<String>> {
        let path = self.directory.join(DIRECTORY_STATE_FILE);
        match self.read_owned_file(&path, MAX_DIRECTORY_STATE_BYTES) {
            Ok(bytes) => Ok(bytes.and_then(|bytes| String::from_utf8(bytes).ok())),
            Err(error) if record_is_damaged(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Remember which directory held definitions, for the next manager.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::record_tracker`].
    pub fn record_directory(&self, identity: &str) -> io::Result<()> {
        let destination = self.directory.join(DIRECTORY_STATE_FILE);
        self.atomic_replace(&destination, "directory", identity.as_bytes())
    }

    /// Atomically checkpoint desired names and deletion confirmations.
    ///
    /// The ledger deliberately excludes configuration contents, which remain in
    /// validated applied snapshots, and retains confirmed deletions until the
    /// caller acknowledges successful supervisor cleanup.
    ///
    /// # Errors
    ///
    /// Returns an error for serialization bounds or atomic write/sync failures.
    pub fn record_tracker(&self, tracker: &DesiredStateTracker) -> io::Result<()> {
        let mut names: BTreeSet<&str> = tracker.desired.keys().map(String::as_str).collect();
        names.extend(tracker.absent_scans.keys().map(String::as_str));
        names.extend(tracker.unreadable.iter().map(String::as_str));
        if names.len() > MAX_RECORDED_SERVICES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tracker service count exceeds definition limit",
            ));
        }

        let mut contents = format!("version\t{TRACKER_STATE_VERSION}\n");
        for name in names {
            let count = tracker.absent_scans.get(name).copied().unwrap_or(0);
            if count > tracker.deletion_confirmations.get() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tracker absence count exceeds deletion threshold",
                ));
            }
            writeln!(&mut contents, "{name}\t{count}").map_err(io::Error::other)?;
            if contents.len() > MAX_TRACKER_STATE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tracker state exceeds size limit",
                ));
            }
        }
        let destination = self.directory.join(TRACKER_STATE_FILE);
        self.atomic_replace(&destination, "tracker", contents.as_bytes())
    }

    fn load_tracker_counts(&self, path: &Path) -> io::Result<BTreeMap<String, usize>> {
        let Some(bytes) = self.read_owned_file(path, MAX_TRACKER_STATE_BYTES)? else {
            return Ok(BTreeMap::new());
        };
        let contents = std::str::from_utf8(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("tracker state is not UTF-8: {error}"),
            )
        })?;
        let mut lines = contents.lines();
        let header = format!("version\t{TRACKER_STATE_VERSION}");
        if lines.next() != Some(header.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported tracker state version",
            ));
        }

        let mut counts = BTreeMap::new();
        for line in lines {
            let Some((name, count)) = line.split_once('\t') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed tracker state entry",
                ));
            };
            if !is_safe_service_name(name) || count.contains('\t') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsafe tracker state entry",
                ));
            }
            let count = count.parse::<usize>().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid tracker absence count: {error}"),
                )
            })?;
            if counts.insert(name.to_owned(), count).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate tracker state entry",
                ));
            }
            if counts.len() > MAX_RECORDED_SERVICES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "tracker service count exceeds definition limit",
                ));
            }
        }
        Ok(counts)
    }

    /// Names of every service with a record of its own.
    fn recorded_names(&self, problems: &mut Vec<String>) -> io::Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(name) = file_name
                .strip_suffix(".applied.yml")
                .or_else(|| file_name.strip_suffix(".launch.yml"))
            else {
                continue;
            };
            if !is_safe_service_name(name) {
                problems.push(format!(
                    "{}: ignored: not a service name",
                    entry.path().display()
                ));
                continue;
            }
            names.insert(name.to_owned());
            if names.len() > MAX_RECORDED_SERVICES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "snapshot count exceeds definition limit",
                ));
            }
        }
        Ok(names)
    }

    fn read_owned_file(&self, path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !self.state_file_is_safe(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe reconciliation state file",
            ));
        }
        if metadata.len() > limit as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reconciliation state file exceeds size limit",
            ));
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let mut file = options.open(path)?;
        let before = file.metadata()?;
        if !self.state_file_is_safe(&before) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe opened reconciliation state file",
            ));
        }
        if metadata_changed(&metadata, &before) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reconciliation state changed before open",
            ));
        }
        if before.len() > limit as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reconciliation state file exceeds size limit",
            ));
        }
        let capacity = usize::try_from(before.len()).map_or(limit, |size| size.min(limit));
        let mut bytes = Vec::with_capacity(capacity);
        (&mut file)
            .take(limit.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        let file_after = file.metadata()?;
        let path_after = fs::symlink_metadata(path)?;
        if bytes.len() > limit
            || !self.state_file_is_safe(&file_after)
            || !self.state_file_is_safe(&path_after)
            || metadata_changed(&before, &file_after)
            || metadata_changed(&before, &path_after)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reconciliation state changed during read",
            ));
        }
        Ok(Some(bytes))
    }

    fn state_file_is_safe(&self, metadata: &Metadata) -> bool {
        metadata.is_file() && metadata.uid() == self.owner_uid && metadata.mode() & 0o777 == 0o600
    }

    fn publish_named(&self, name: &str, kind: &str, config: &ServiceConfig) -> io::Result<PathBuf> {
        let mut staged = self.stage_named(name, kind, config)?;
        staged.publish()?;
        Ok(staged.path().to_owned())
    }

    fn stage_named(
        &self,
        name: &str,
        kind: &str,
        config: &ServiceConfig,
    ) -> io::Result<StagedSnapshot> {
        let destination = self.named_path(name, kind)?;
        let contents = emit_config(config).map_err(io::Error::other)?;
        if contents.len() > MAX_CONFIG_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the normalized definition exceeds the size limit",
            ));
        }
        self.stage_contents(destination, name, contents.as_bytes())
    }

    fn atomic_replace(&self, destination: &Path, label: &str, contents: &[u8]) -> io::Result<()> {
        self.stage_contents(destination.to_owned(), label, contents)?
            .publish()
    }

    fn stage_contents(
        &self,
        destination: PathBuf,
        label: &str,
        contents: &[u8],
    ) -> io::Result<StagedSnapshot> {
        self.write_staged(destination, label, contents)
            .map_err(|error| named(&self.directory, &error))
    }

    fn write_staged(
        &self,
        destination: PathBuf,
        label: &str,
        contents: &[u8],
    ) -> io::Result<StagedSnapshot> {
        let sequence = NEXT_SNAPSHOT.fetch_add(1, Ordering::Relaxed);
        let temporary =
            self.directory
                .join(format!(".{label}.{}.{}.tmp", std::process::id(), sequence));
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let mut file = options.open(&temporary)?;
        // From here on, dropping the staged file removes it.
        let staged = StagedSnapshot {
            temporary,
            destination,
            directory: self.directory.clone(),
            published: false,
        };
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(staged)
    }

    fn named_path(&self, name: &str, kind: &str) -> io::Result<PathBuf> {
        if !is_safe_service_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe snapshot service name",
            ));
        }
        Ok(self.directory.join(record_file_name(name, kind)))
    }
}
