//! Native filesystem notifications as debounced full-reconciliation triggers.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    future::pending,
    path::{Path, PathBuf},
    time::Duration,
};

use notify::{Config, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{
    sync::mpsc,
    time::{Instant, Interval, MissedTickBehavior, interval_at, sleep_until},
};

use crate::reconcile::DirectoryIdentity;

/// Bounded native events retained until the next full reconciliation.
pub const WATCH_EVENT_CAPACITY: usize = 256;
/// Default editor-event debounce interval.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
/// Periodic recovery scan for dropped/coalesced native events.
pub const DEFAULT_SAFETY_SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Why a complete authoritative scan is required.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerReason {
    /// Startup scan before relying on notifications.
    Initial,
    /// One or more native events survived debounce.
    Filesystem,
    /// Periodic recovery scan independent of notification delivery.
    Periodic,
}

/// One scan trigger plus non-fatal watcher diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileTrigger {
    /// Trigger category.
    pub reason: TriggerReason,
    /// Watcher errors observed during this debounce window.
    pub watcher_errors: Vec<String>,
}

/// Failure to initialize native directory monitoring.
#[derive(Debug)]
pub struct WatchError(notify::Error);

impl Display for WatchError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unable to watch definitions directory: {}",
            self.0
        )
    }
}

impl Error for WatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// Owns the native watcher and emits only authoritative-scan triggers.
pub struct ReconcileTriggers {
    watcher: RecommendedWatcher,
    directory: PathBuf,
    /// The directory the watcher follows; another may take its path.
    watched: Option<DirectoryIdentity>,
    /// Where that one was, without the links above it, which may be switched.
    watched_path: PathBuf,
    events: mpsc::Receiver<notify::Result<Event>>,
    periodic: Interval,
    debounce: Duration,
    initial: bool,
    watcher_lost: bool,
}

impl ReconcileTriggers {
    /// Watch one directory non-recursively with production defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if the native watcher cannot be created or registered.
    pub fn new(directory: &Path) -> Result<Self, WatchError> {
        Self::with_intervals(directory, DEFAULT_DEBOUNCE, DEFAULT_SAFETY_SCAN_INTERVAL)
    }

    /// Watch with explicit debounce and safety-scan intervals.
    ///
    /// # Errors
    ///
    /// Returns an error for intervals that are zero or beyond the clock, or when the native watcher cannot be
    /// created or registered.
    pub fn with_intervals(
        directory: &Path,
        debounce: Duration,
        safety_scan_interval: Duration,
    ) -> Result<Self, WatchError> {
        if debounce.is_zero() || safety_scan_interval.is_zero() {
            return Err(WatchError(notify::Error::generic(
                "watch intervals must be greater than zero",
            )));
        }
        let (sender, events) = mpsc::channel(WATCH_EVENT_CAPACITY);
        // Every scan opens and closes the directory and its definitions. Access
        // events would therefore make each scan schedule the next one forever.
        let config = Config::default().with_event_kinds(EventKindMask::CORE);
        let mut watcher = RecommendedWatcher::new(
            move |event| {
                // A full periodic scan is authoritative, so a saturated channel may
                // safely coalesce additional hints instead of blocking this thread.
                let _ignored = sender.try_send(event);
            },
            config,
        )
        .map_err(WatchError)?;
        // Identified before it is watched, so that a directory replaced in
        // between is noticed rather than taken for the watched one.
        let identity = DirectoryIdentity::of(directory).ok();
        let watched_path = resolved(directory);
        watcher
            .watch(&watched_path, RecursiveMode::NonRecursive)
            .map_err(WatchError)?;
        let first = Instant::now()
            .checked_add(safety_scan_interval)
            .ok_or_else(|| WatchError(notify::Error::generic("the scan interval is too long")))?;
        let mut periodic = interval_at(first, safety_scan_interval);
        periodic.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            watcher,
            directory: directory.to_owned(),
            watched: identity,
            watched_path,
            events,
            periodic,
            debounce,
            initial: true,
            watcher_lost: false,
        })
    }

    /// Close the native event channel to emulate a dead watcher backend.
    #[cfg(test)]
    pub(super) fn simulate_watcher_loss(&mut self) {
        self.events.close();
    }

    /// Wait for the next reason to perform a complete directory scan.
    pub async fn next(&mut self) -> ReconcileTrigger {
        if self.initial {
            self.initial = false;
            return ReconcileTrigger {
                reason: TriggerReason::Initial,
                watcher_errors: Vec::new(),
            };
        }

        let mut errors = Vec::new();
        if self.follow_replaced_directory(&mut errors) {
            return ReconcileTrigger {
                reason: TriggerReason::Filesystem,
                watcher_errors: errors,
            };
        }
        let Self {
            events,
            periodic,
            watcher_lost,
            ..
        } = self;
        let hint = tokio::select! {
            event = watch_event(events, watcher_lost) => {
                let hint = event.is_some();
                record_error(event, &mut errors);
                hint
            }
            _ = periodic.tick() => false,
        };
        if !hint {
            // Either the safety scan fired or the watcher was just lost. Both
            // want one authoritative scan now rather than a debounce window
            // waiting on hints which will never arrive.
            return ReconcileTrigger {
                reason: TriggerReason::Periodic,
                watcher_errors: errors,
            };
        }
        self.debounce_events(errors).await
    }

    /// Watch the directory that now has the path of the watched one.
    ///
    /// A native watch belongs to a directory, not to its path, so it says
    /// nothing about a directory that was removed and created again, or that a
    /// link above it no longer leads to. Returns
    /// whether a new watch began; what changed before it needs a scan.
    fn follow_replaced_directory(&mut self, errors: &mut Vec<String>) -> bool {
        let Ok(current) = DirectoryIdentity::of(&self.directory) else {
            return false;
        };
        if self.watched.as_ref() == Some(&current) {
            return false;
        }
        // The old watch may have ended together with its directory.
        let _ignored = self.watcher.unwatch(&self.watched_path);
        self.watched_path = resolved(&self.directory);
        match self
            .watcher
            .watch(&self.watched_path, RecursiveMode::NonRecursive)
        {
            Ok(()) => {
                self.watched = Some(current);
                true
            }
            Err(error) => {
                errors.push(format!(
                    "unable to watch the replaced definitions directory: {error}"
                ));
                false
            }
        }
    }

    async fn debounce_events(&mut self, mut errors: Vec<String>) -> ReconcileTrigger {
        let Self {
            events,
            periodic,
            debounce,
            watcher_lost,
            ..
        } = self;
        let mut deadline = Instant::now() + *debounce;
        loop {
            tokio::select! {
                () = sleep_until(deadline) => {
                    return ReconcileTrigger {
                        reason: TriggerReason::Filesystem,
                        watcher_errors: errors,
                    };
                }
                event = watch_event(events, watcher_lost) => {
                    let extend = event.is_some();
                    record_error(event, &mut errors);
                    if extend {
                        deadline = Instant::now() + *debounce;
                    }
                }
                _ = periodic.tick() => {
                    return ReconcileTrigger {
                        reason: TriggerReason::Periodic,
                        watcher_errors: errors,
                    };
                }
            }
        }
    }
}

/// The path without links, or as it is when it cannot be resolved now.
fn resolved(directory: &Path) -> PathBuf {
    directory
        .canonicalize()
        .unwrap_or_else(|_| directory.to_owned())
}

/// Await the next native hint, or never resolve once the watcher is gone.
///
/// A closed channel means the `notify` backend has exited. Its receiver then
/// reports readiness immediately and forever, so selecting on it would spin the
/// trigger loop at full processor cost and starve the debounce deadline. The
/// loss is reported exactly once, after which this arm stays pending and
/// periodic safety scans remain the only trigger.
///
/// Cancellation-safe: `recv` is, and the loss flag is only written once the
/// receiver has already resolved.
async fn watch_event(
    events: &mut mpsc::Receiver<notify::Result<Event>>,
    lost: &mut bool,
) -> Option<notify::Result<Event>> {
    if !*lost {
        if let Some(event) = events.recv().await {
            return Some(event);
        }
        *lost = true;
        return None;
    }
    pending().await
}

fn record_error(event: Option<notify::Result<Event>>, errors: &mut Vec<String>) {
    match event {
        Some(Err(error)) => errors.push(error.to_string()),
        None => errors.push(
            "filesystem watcher stopped; reconciliation continues on periodic scans only"
                .to_owned(),
        ),
        Some(Ok(_)) => {}
    }
}

#[cfg(test)]
mod tests;
