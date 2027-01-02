//! How old the live file is, however the system clock is changed.
//!
//! The age must survive a restart of the adapter, which only the creation time
//! of the file can tell, so the system clock is asked once, when the file is
//! taken. From then on a clock that nobody sets counts: setting the system clock
//! back must not put a rotation off, and setting it forward must not rotate a
//! file early, which would cost an old archive.

use std::{
    fs::Metadata,
    time::{Duration, SystemTime},
};

use crate::platform::time_since_boot;

/// The age of one live file.
pub(super) struct FileAge {
    /// How old the file was when this adapter took it, or else how far ahead of
    /// the system clock it had been created.
    when_taken: Result<Duration, Duration>,
    /// When that was, as time since the system started.
    taken: Duration,
}

impl FileAge {
    /// Of a file this adapter has just created.
    pub(super) fn new() -> Self {
        Self {
            when_taken: Ok(Duration::ZERO),
            taken: time_since_boot(),
        }
    }

    /// Of an existing file. One whose creation time the platform cannot tell
    /// counts as old: that costs one rotation, and its replacement has an
    /// exact age.
    pub(super) fn of(metadata: &Metadata) -> Self {
        Self::since(metadata.created().unwrap_or(SystemTime::UNIX_EPOCH))
    }

    pub(super) fn since(created: SystemTime) -> Self {
        Self {
            when_taken: SystemTime::now()
                .duration_since(created)
                .map_err(|ahead| ahead.duration()),
            taken: time_since_boot(),
        }
    }

    pub(super) fn has_reached(&self, limit: Duration) -> bool {
        self.reaches(limit, time_since_boot().saturating_sub(self.taken))
    }

    /// Whether the file is due once it was `held` for that long.
    ///
    /// A file from further ahead than `limit` proves that the clock was wrong.
    /// Its real age is unknown, so it is due, or restarts of the adapter could
    /// put its rotation off for as long as the clock had been ahead.
    fn reaches(&self, limit: Duration, held: Duration) -> bool {
        match self.when_taken {
            Ok(age) => age.saturating_add(held) >= limit,
            Err(ahead) => ahead > limit || held >= limit,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::FileAge;

    const MINUTE: Duration = Duration::from_mins(1);
    const LIMIT: Duration = Duration::from_hours(1);

    fn taken(when_taken: Result<Duration, Duration>) -> FileAge {
        FileAge {
            when_taken,
            ..FileAge::new()
        }
    }

    /// Regression: the system clock was compared with the creation time at every
    /// write. Set back, it put the rotation off; set forward, it rotated at once.
    #[test]
    fn only_time_that_passed_makes_a_held_file_older() {
        let file = taken(Ok(50 * MINUTE));
        assert!(!file.reaches(LIMIT, 9 * MINUTE));
        assert!(file.reaches(LIMIT, 10 * MINUTE));
        assert!(!FileAge::new().has_reached(LIMIT));
        assert!(FileAge::new().has_reached(Duration::ZERO));
    }

    #[test]
    fn a_file_from_far_ahead_is_due_at_once() {
        // As little as this is the ordinary difference to a file server.
        for ahead in [MINUTE, LIMIT] {
            assert!(!taken(Err(ahead)).reaches(LIMIT, 59 * MINUTE));
            assert!(taken(Err(ahead)).reaches(LIMIT, LIMIT));
        }
        assert!(taken(Err(LIMIT + MINUTE)).reaches(LIMIT, Duration::ZERO));
    }
}
