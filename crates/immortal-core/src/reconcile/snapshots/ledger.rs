//! Ledger of the known service names and their deletion confirmations.
//!
//! It restores the tracker of a manager that ended. The applied snapshots stay
//! the configuration authority, so a damaged ledger is rebuilt from them and
//! costs at most one confirmation.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs, io,
    path::Path,
};

use super::{
    super::{limits::MAX_RECORDED_SERVICES, tracker::DesiredStateTracker},
    DefinitionSnapshots, MAX_RECORDED_NAME_BYTES,
    observed::OBSERVED_COMMAND_SUFFIX,
    record_is_damaged,
};
use crate::service_name::is_safe_service_name;

pub(in crate::reconcile) const TRACKER_STATE_FILE: &str = "tracker.state";
const TRACKER_STATE_VERSION: usize = 1;
pub(in crate::reconcile) const MAX_TRACKER_STATE_BYTES: usize = 2 * 1024 * 1024;

impl DefinitionSnapshots {
    /// Restore desired configurations and deletion confirmations after restart,
    /// with a description of every record that could not be used.
    ///
    /// Applied snapshots remain the configuration authority. The bounded tracker
    /// ledger contributes only safe service names and consecutive-absence counts.
    /// An entry launched but never recorded as applied keeps what it was launched
    /// with, so its deletion is still noticed. A service with neither snapshot
    /// is known by name only, even if its last observed command was saved.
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
                // Seen, though recording it failed: its supervisor can still
                // be asked, and its deletion is still noticed.
                Ok(None) => {
                    tracker.unreadable.insert(name.clone());
                }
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
                .or_else(|| file_name.strip_suffix(OBSERVED_COMMAND_SUFFIX))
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
}
