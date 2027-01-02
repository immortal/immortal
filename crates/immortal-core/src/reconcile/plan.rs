//! Semantic desired-state action planning.
//!
//! Planning compares normalized service configurations rather than file metadata,
//! and leaves the deletion policy to its caller. The tracker keeps the last valid
//! definition of a service whose file became invalid.

use crate::config::ServiceConfig;

/// Desired-state change computed from two valid semantic snapshots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconcileAction {
    /// Definition became enabled and has no current supervisor.
    Start,
    /// Valid normalized configuration changed.
    Restart,
    /// Definition is disabled or was stably removed.
    Stop,
    /// Valid desired and current state are already equivalent.
    Keep,
}

/// Compute semantic desired-state action without relying on mtimes.
#[must_use]
pub fn compare(
    previous: Option<&ServiceConfig>,
    desired: Option<&ServiceConfig>,
) -> ReconcileAction {
    match (previous, desired) {
        (None, Some(config)) if config.enabled => ReconcileAction::Start,
        (Some(_), None) => ReconcileAction::Stop,
        (None, Some(_) | None) => ReconcileAction::Keep,
        (Some(old), Some(new)) if old == new => ReconcileAction::Keep,
        (Some(old), Some(new)) if old.enabled && !new.enabled => ReconcileAction::Stop,
        (Some(old), Some(new)) if !old.enabled && new.enabled => ReconcileAction::Start,
        (Some(_), Some(new)) if !new.enabled => ReconcileAction::Keep,
        (Some(_), Some(_)) => ReconcileAction::Restart,
    }
}
