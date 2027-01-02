//! Stops of disabled services and halts of deleted ones.
//!
//! They are carried out one after another before any start is planned. What was
//! applied is recorded as soon as a stop is accepted, and removed only once a
//! halted supervisor is gone.

use std::{collections::BTreeMap, sync::atomic::Ordering};

use immortal_core::{
    control::Operation,
    reconcile::{DefinitionSnapshots, ReconcileAction},
    runtime::{RuntimeOwner, supervisor_is_active},
};

use super::{
    super::{ActionError, ReconcileAction as DirectoryAction},
    OperationalState, ServiceFailure,
    errors::{MutationError, ServiceFailureKind},
    requests::mutate,
    waits::{wait_for_absence, wait_for_down},
};

#[derive(Default)]
pub(super) struct StopOutcome {
    pub(super) failures: Vec<ServiceFailure>,
    pub(super) deleted: Vec<String>,
}

pub(super) async fn apply_stops(
    action: &DirectoryAction,
    desired: &BTreeMap<String, immortal_core::config::ServiceConfig>,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
    discovery: &immortal_core::runtime::DiscoveryResult,
) -> Result<StopOutcome, ActionError> {
    let names: Vec<String> = operational
        .pending
        .iter()
        .filter_map(|(name, pending)| (*pending == ReconcileAction::Stop).then_some(name.clone()))
        .collect();
    let mut outcome = StopOutcome::default();
    for name in names {
        if operational.ending.load(Ordering::Relaxed) {
            break;
        }
        let deleting = !desired.contains_key(&name);
        let result =
            apply_one_stop(action, desired, snapshots, operational, &name, discovery).await;
        match result {
            Ok(()) => {
                if let Some(config) = desired.get(&name) {
                    operational.known.insert(name.clone(), config.clone());
                } else {
                    operational.known.remove(&name);
                }
                operational.pending.remove(&name);
                if deleting {
                    outcome.deleted.push(name);
                }
            }
            Err(MutationError::Isolated(error)) => {
                outcome.failures.push(ServiceFailure::new(&name, error));
            }
            Err(MutationError::RuntimeLost(error)) => {
                return Err(ActionError::Runtime(error));
            }
        }
    }
    Ok(outcome)
}

async fn apply_one_stop(
    action: &DirectoryAction,
    desired: &BTreeMap<String, immortal_core::config::ServiceConfig>,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
    name: &str,
    discovery: &immortal_core::runtime::DiscoveryResult,
) -> Result<(), MutationError> {
    let Some(service) = discovery.services.get(name) else {
        let directory = action.runtime_directory.join(name);
        if supervisor_is_active(&directory)? {
            return Err(MutationError::Isolated(
                ServiceFailureKind::ActiveWithoutControl,
            ));
        }
        if !desired.contains_key(name) {
            // Taking the directory over removes the socket of a supervisor
            // that was killed, so status no longer lists the service.
            if directory.exists() {
                drop(RuntimeOwner::acquire(&directory)?);
            }
            snapshots.remove_applied(name)?;
        }
        return Ok(());
    };
    if let Some(config) = desired.get(name) {
        if let Err(error) = mutate(service, Operation::Stop).await {
            operational.unanswered_stops.insert(name.to_owned());
            return Err(error.into());
        }
        // The accepted stop is carried out however long it takes. Recording it
        // only once it was seen to end made enabling the service again look
        // like no change, and it stayed down.
        operational.pending.remove(name);
        operational.known.insert(name.to_owned(), config.clone());
        snapshots.record_applied(name, config)?;
        wait_for_down(&action.runtime_directory, name).await?;
    } else {
        mutate(service, Operation::Halt).await?;
        wait_for_absence(&action.runtime_directory, name).await?;
        snapshots.remove_applied(name)?;
    }
    Ok(())
}
