//! What the manager remembers between two scans.
//!
//! It is the only copy, owned by the reconciliation loop: what each service is
//! known to run, what is still to be done, and which stops and changes are
//! unsettled.

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    sync::{Arc, atomic::AtomicBool},
};

use immortal_core::{
    control::Response,
    reconcile::{DefinitionSnapshots, DesiredStateTracker, ReconcileAction, StagedSnapshot},
    runtime::supervisor_is_active,
    status::{Ownership, reported_command},
    supervisor::DesiredState,
};

use super::{
    super::ReconcileAction as DirectoryAction,
    ServiceFailure,
    errors::ServiceFailureKind,
    planning::{DesiredPlan, MovingServices},
    requests::status,
};

#[derive(Default)]
pub(super) struct OperationalState {
    pub(super) known: BTreeMap<String, immortal_core::config::ServiceConfig>,
    pub(super) pending: BTreeMap<String, ReconcileAction>,
    /// Services whose stop is not settled. It may still be carried out, as by a
    /// stop hook slower than the lifecycle deadline.
    pub(super) unanswered_stops: BTreeSet<String>,
    /// Commands we observed but could not checkpoint for the next manager.
    pub(super) unwritten_commands: BTreeMap<String, Vec<String>>,
    /// Services whose change was reported to wait for them to run again.
    pub(super) waiting: BTreeSet<String>,
    /// The directory that last held a definition.
    pub(super) definitions: Option<String>,
    /// Set once TERM or INT arrived: finish what is in flight, begin no more.
    pub(super) ending: Arc<AtomicBool>,
}

impl OperationalState {
    /// Plan for a service whose last stop was not settled: ask for it again while
    /// the service is disabled. Once it is enabled the supervisor is looked at as
    /// at first sight, because only it knows whether it was disabled.
    pub(super) fn settle_unanswered_stop(
        &mut self,
        name: &str,
        config: &immortal_core::config::ServiceConfig,
        missing: bool,
    ) -> Option<DesiredPlan> {
        if missing || !self.unanswered_stops.remove(name) {
            return None;
        }
        if config.enabled {
            self.known.remove(name);
            return None;
        }
        Some(DesiredPlan::replace(config))
    }

    /// Withhold every service that is a missing one under another name, until the
    /// supervisor of the old name has ended.
    ///
    /// A missing definition keeps its service until the deletion is confirmed,
    /// so a renamed one would run twice meanwhile. Each supervisor is asked
    /// for its command, which under a disabled definition may be another than
    /// the recorded one. One that is unknown and does not answer withholds
    /// nothing, because it could do so for ever.
    pub(super) async fn withhold_moved(
        &mut self,
        action: &DirectoryAction,
        tracker: &DesiredStateTracker,
        discovery: &immortal_core::runtime::DiscoveryResult,
        snapshots: &DefinitionSnapshots,
    ) -> Vec<ServiceFailure> {
        let mut moving = MovingServices::default();
        for name in tracker.missing() {
            if !supervisor_is_active(&action.runtime_directory.join(name)).unwrap_or(true) {
                continue;
            }
            let answer = match discovery.services.get(name) {
                Some(service) => status(service).await.ok(),
                None => None,
            };
            let reported = answer
                .and_then(|response| response.status)
                .map(|status| status.command);
            if let Some(reported) = reported {
                moving.insert(name, reported);
                continue;
            }
            // Without an answer any of these may be what runs.
            let observed = self
                .unwritten_commands
                .get(name)
                .cloned()
                .or_else(|| snapshots.load_observed_command(name).ok().flatten());
            if let Some(command) = observed {
                moving.insert(name, command);
            }
            let recorded = [
                self.known.get(name).cloned(),
                snapshots.load_launched(name).ok().flatten(),
                snapshots.load_applied(name).ok().flatten(),
            ];
            for config in recorded.into_iter().flatten() {
                moving.insert(name, reported_command(&config.command));
                if !config.enabled {
                    // An older manager could store an abbreviated command in
                    // a disabled launch snapshot.
                    moving.insert(name, config.command);
                }
            }
        }
        let mut withheld = Vec::new();
        self.pending.retain(|name, pending| {
            let origin = tracker
                .desired()
                .get(name)
                .filter(|_| *pending != ReconcileAction::Stop)
                .and_then(|config| moving.origin(config));
            if let Some(origin) = origin {
                let kind = ServiceFailureKind::StillNamed(origin.to_owned());
                withheld.push(ServiceFailure::new(name, kind));
            }
            origin.is_none()
        });
        withheld
    }

    /// Forget what a disabled service ran once its supervisor is gone.
    ///
    /// Nothing is launched for it, so a supervisor that appears later was
    /// started by hand and must not be taken for one that is known.
    pub(super) fn forget_ended(
        &mut self,
        action: &DirectoryAction,
        name: &str,
        snapshots: &DefinitionSnapshots,
    ) -> io::Result<()> {
        if self.known.contains_key(name)
            && !supervisor_is_active(&action.runtime_directory.join(name))?
        {
            snapshots.remove_applied(name)?;
            self.forget_service(name);
        }
        Ok(())
    }

    pub(super) fn forget_service(&mut self, name: &str) {
        self.known.remove(name);
        self.unwritten_commands.remove(name);
    }

    /// Save the observed argv for renames and keep it in this manager if the
    /// checkpoint fails. The caller reports the failed write and retries it.
    pub(super) fn record_observed_command(
        &mut self,
        name: &str,
        command: Vec<String>,
        snapshots: &DefinitionSnapshots,
    ) -> io::Result<()> {
        let result = snapshots.record_observed_command(name, &command);
        if result.is_err() {
            self.unwritten_commands.insert(name.to_owned(), command);
        } else {
            self.unwritten_commands.remove(name);
        }
        result
    }

    /// Whether a changed definition has to wait because its service is meant to
    /// stay down, as an operator or its restart policy left it.
    ///
    /// What is wanted decides, not the current state: a service that is still
    /// stopping must not be started again by the change, and one that is down
    /// only because its logger cannot run may be repaired by it.
    pub(super) fn change_waits(&mut self, name: &str, current: &Response) -> bool {
        let enabling = self.known.get(name).is_some_and(|known| !known.enabled);
        let down = !enabling
            && current.status.as_ref().is_some_and(|status| {
                status.desired == DesiredState::Down
                    && matches!(status.ownership, Ownership::Manager | Ownership::Operator)
            });
        if !down {
            self.waiting.remove(name);
        } else if self.waiting.insert(name.to_owned()) {
            let _ = writeln!(
                io::stderr().lock(),
                "service `{name}`: the changed definition waits while the service is down; \
                 start it, or halt its supervisor to apply the change"
            );
        }
        down
    }

    /// Record that a supervisor launched with `config` and runs it now.
    ///
    /// A launcher exits successfully only once its daemon owns the control
    /// socket, so the definition is applied whether or not the service becomes
    /// Ready in time. Recording it only after Ready made a service slower than
    /// the lifecycle deadline look unapplied, and every later scan halted and
    /// relaunched it, even once it was Ready.
    pub(super) fn record_launch(
        &mut self,
        name: &str,
        config: &immortal_core::config::ServiceConfig,
        staged: &StagedSnapshot,
        snapshots: &DefinitionSnapshots,
    ) -> Result<(), ServiceFailureKind> {
        self.pending.remove(name);
        self.waiting.remove(name);
        self.unwritten_commands.remove(name);
        self.known.insert(name.to_owned(), config.clone());
        snapshots.record_launch(name, config, staged)?;
        Ok(())
    }
}
