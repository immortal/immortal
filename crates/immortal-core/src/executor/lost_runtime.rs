//! Noticing that the runtime directory of the service was removed or moved.
//!
//! A supervisor is found, controlled, and kept the only one of its service
//! through `ROOT/SERVICE`. Without it the supervisor cannot be reached, and a
//! directory manager that finds an empty root starts the service a second time.
//! The supervisor therefore stops its service as TERM would and ends.
//!
//! The directory is looked at once a second instead of watched. A native watch
//! follows a directory, not its path, so it misses a rename further up, and it
//! would cost every supervisor a thread, descriptors, and one of the few
//! inotify instances Linux grants a user. One lookup on local storage costs the
//! event loop next to nothing.
//!
//! Ending a healthy service by mistake is worse than noticing late. Only a lock
//! that is absent or another file counts, at two looks in a row, so a directory
//! that is back at once, or hidden for a moment, costs nothing. A lookup that
//! fails otherwise proves nothing and is only reported.

use std::{future::pending, io, path::PathBuf, time::Duration};

use tokio::time::{Instant as TokioInstant, Interval, MissedTickBehavior, interval_at};

use super::{ExecutorError, RuntimeOwner, SupervisionOutcome, overdue::OVERDUE_REPORT_INTERVAL};

/// How often the runtime directory is looked at.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);

/// Looks after the runtime directory of one supervisor.
pub(super) struct RuntimeWatch<'a> {
    owner: Option<&'a RuntimeOwner>,
    looks: Interval,
    missing: bool,
    reported: Option<TokioInstant>,
}

impl<'a> RuntimeWatch<'a> {
    /// A supervisor without a runtime directory has none to lose.
    pub(super) fn new(owner: Option<&'a RuntimeOwner>) -> Self {
        let mut looks = interval_at(TokioInstant::now() + LOOK_INTERVAL, LOOK_INTERVAL);
        // Looks made up for after a pause would not be a second apart.
        looks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self {
            owner,
            looks,
            missing: false,
            reported: None,
        }
    }

    /// Wait until the directory is found lost, and again at each later look
    /// that finds it lost.
    ///
    /// Cancellation-safe: what a look found is kept before the next wait.
    pub(super) async fn lost(&mut self) {
        let Some(owner) = self.owner else {
            return pending().await;
        };
        loop {
            self.looks.tick().await;
            if self.look(owner) {
                return;
            }
        }
    }

    /// Look once; the directory is lost when the look before missed it too.
    fn look(&mut self, owner: &RuntimeOwner) -> bool {
        match owner.is_in_place() {
            Ok(in_place) => {
                let lost = self.missing && !in_place;
                self.missing = !in_place;
                lost
            }
            Err(error) => {
                self.missing = false;
                self.report(owner, &error);
                false
            }
        }
    }

    fn report(&mut self, owner: &RuntimeOwner, error: &io::Error) {
        let now = TokioInstant::now();
        if self
            .reported
            .is_some_and(|last| now.saturating_duration_since(last) < OVERDUE_REPORT_INTERVAL)
        {
            return;
        }
        self.reported = Some(now);
        crate::diagnostic::report(format_args!(
            "immortal supervisor: unable to look at the runtime directory {}: {error}",
            owner.directory().display()
        ));
    }
}

/// What supervision ended with: a service stopped because its runtime directory
/// was lost is no outcome of the service.
pub(super) fn unless_lost(
    outcome: SupervisionOutcome,
    lost: Option<PathBuf>,
) -> Result<SupervisionOutcome, ExecutorError> {
    lost.map_or(Ok(outcome), |directory| {
        Err(ExecutorError::RuntimeLost(directory))
    })
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::{Path, PathBuf},
    };

    use tokio::time::timeout;

    use super::{LOOK_INTERVAL, RuntimeOwner, RuntimeWatch};

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Result<Self, Box<dyn Error>> {
            let path =
                Path::new("/var/tmp").join(format!("immortal-{name}-{}", std::process::id()));
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            Ok(Self(fs::canonicalize(path)?))
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ignored = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn only_two_looks_in_a_row_find_a_directory_lost() -> Result<(), Box<dyn Error>> {
        let root = Root::new("lost-twice")?;
        let (service, moved) = (root.0.join("api"), root.0.join("moved"));
        let owner = RuntimeOwner::acquire(&service)?;
        let mut watch = RuntimeWatch::new(Some(&owner));
        for _ in 0..3 {
            assert!(!watch.look(&owner));
            fs::rename(&service, &moved)?;
            assert!(!watch.look(&owner), "one look was enough");
            fs::rename(&moved, &service)?;
        }
        assert!(!watch.look(&owner));
        fs::rename(&service, &moved)?;
        assert!(!watch.look(&owner));
        // A lookup that fails proves nothing and starts the count again.
        symlink(&service, &service)?;
        assert!(!watch.look(&owner));
        fs::remove_file(&service)?;
        assert!(!watch.look(&owner));
        assert!(watch.look(&owner));
        // A caller that could not act on it is told again.
        assert!(watch.look(&owner));
        Ok(())
    }

    #[tokio::test]
    async fn without_a_directory_nothing_is_ever_lost() {
        let mut watch = RuntimeWatch::new(None);
        let waited = timeout(LOOK_INTERVAL * 3, watch.lost()).await;
        assert!(waited.is_err());
    }
}
