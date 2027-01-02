//! What one service needs, given what its supervisor runs.
//!
//! The configuration a supervisor runs is known from the state this manager
//! recorded. Two cases are not that simple: a manager that ended between a
//! launch and its record finds the launched snapshot instead, and a supervisor
//! started by hand may have none, or one of the supervisor before it. Neither
//! may be taken for running the current definition without evidence, or a change
//! or a deletion is lost.

#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, path::Path};

use immortal_core::{
    config::ServiceConfig,
    reconcile::{DefinitionSnapshots, ReconcileAction, record_is_damaged},
    runtime::{RuntimeService, supervisor_is_active},
    status::{Ownership, reported_command},
};

use super::{errors::ServiceFailureKind, status};

/// What a pass does about one desired service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DesiredPlan {
    /// The supervisor already runs all of the definition that concerns it; only
    /// record that.
    Adopt,
    Apply(ReconcileAction),
    Keep,
}

impl DesiredPlan {
    /// End whatever runs and bring the service to its definition.
    pub(super) const fn replace(desired: &ServiceConfig) -> Self {
        Self::Apply(if desired.enabled {
            ReconcileAction::Restart
        } else {
            ReconcileAction::Stop
        })
    }

    /// Start nothing for a definition that is gone: until its deletion is
    /// confirmed, a service that runs is left alone and no other begins.
    pub(super) const fn while_defined(self, defined: bool) -> Self {
        match self {
            Self::Apply(ReconcileAction::Start | ReconcileAction::Restart) if !defined => {
                Self::Keep
            }
            plan => plan,
        }
    }
}

/// Compare the definition with what was applied last.
pub(super) fn desired_plan(
    supervisor_present: bool,
    desired: &ServiceConfig,
    applied: Option<&ServiceConfig>,
) -> DesiredPlan {
    match (supervisor_present, applied) {
        // Owed even without a control socket, which a supervisor can lose.
        (_, Some(previous)) if !desired.enabled && previous.enabled => {
            DesiredPlan::Apply(ReconcileAction::Stop)
        }
        (true, None) => DesiredPlan::replace(desired),
        (false, _) if desired.enabled => DesiredPlan::Apply(ReconcileAction::Start),
        // What only the manager acts on is no reason to end a service.
        (true, Some(previous))
            if previous != desired && launch_form(previous) == launch_form(desired) =>
        {
            DesiredPlan::Adopt
        }
        (true, Some(previous)) if previous != desired => {
            DesiredPlan::Apply(ReconcileAction::Restart)
        }
        (true, Some(_)) | (false, _) => DesiredPlan::Keep,
    }
}

/// The configuration a supervisor is launched with.
///
/// Requirements are resolved by the manager. It also relaunches an enabled
/// service whose supervisor is gone, and cannot tell one that finished from one
/// that died. A supervisor that exits when done would therefore run its job
/// again at every scan, so it stays, with the service down, as the record that
/// the job ran.
pub(super) fn launch_form(config: &ServiceConfig) -> ServiceConfig {
    let mut launched = config.clone();
    launched.requires.clear();
    launched.restart.exit_when_done = false;
    launched
}

/// Services that run although their definition is missing, by their command.
///
/// The command alone is compared, because a definition is often edited as it is
/// renamed. Two that are unrelated but share it only cost the new one a scan.
#[derive(Default)]
pub(super) struct MovingServices(BTreeMap<Vec<String>, String>);

impl MovingServices {
    /// Add a service with its command as a supervisor reports it.
    pub(super) fn insert(&mut self, name: &str, reported: Vec<String>) {
        self.0.entry(reported).or_insert_with(|| name.to_owned());
    }

    /// The service that runs the command of `desired`.
    pub(super) fn origin(&self, desired: &ServiceConfig) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        self.0
            .get(&reported_command(&desired.command))
            .map(String::as_str)
    }
}

/// What is known about the configuration of a service at its first scan.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Running {
    /// The supervisor runs, or last ran, this configuration.
    Known(Box<ServiceConfig>),
    /// The supervisor runs the current definition, though nothing recorded it.
    AsDesired,
    /// A supervisor runs, and nothing shows that it runs the definition.
    Unknown,
    /// Nothing was ever launched or applied.
    Nothing,
}

/// Find out what the supervisor of `name`, whose definition is enabled, runs.
///
/// The records tell, unless the supervisor itself reports another command: it
/// was then started by hand after the one they describe. A damaged record tells
/// nothing, and neither is it trusted. One of a disabled service is older than a
/// supervisor that was launched and never disabled, and a supervisor that was
/// disabled is replaced, whether or not that was recorded.
///
/// # Errors
///
/// Returns a failure to read the recorded state or to ask the supervisor, which
/// leaves the decision to the next scan.
pub(super) async fn running_configuration(
    name: &str,
    desired: &ServiceConfig,
    service: Option<&RuntimeService>,
    runtime: &Path,
    snapshots: &DefinitionSnapshots,
) -> Result<Running, ServiceFailureKind> {
    let applied = snapshots.load_applied(name);
    let Some(service) = service else {
        // It may have been disabled, which the records need not know.
        if supervisor_is_active(&runtime.join(name))? {
            return Err(ServiceFailureKind::ActiveWithoutControl);
        }
        return match applied {
            Ok(Some(applied)) => Ok(Running::Known(applied.into())),
            Ok(None) => Ok(Running::Nothing),
            Err(error) if record_is_damaged(&error) => Ok(Running::Nothing),
            Err(error) => Err(error.into()),
        };
    };
    let (applied, launched) = match (applied, snapshots.load_launched(name)) {
        (Ok(applied), Ok(launched)) => (applied, launched),
        (Err(error), _) | (_, Err(error)) if record_is_damaged(&error) => {
            return Ok(Running::Unknown);
        }
        (Err(error), _) | (_, Err(error)) => return Err(error.into()),
    };
    let status = status(service).await?.status;
    let ownership = status.as_ref().map(|status| status.ownership);
    if matches!(ownership, Some(Ownership::Disabled | Ownership::Released)) {
        return Ok(Running::Unknown);
    }
    let applied =
        applied.filter(|applied| applied.enabled || ownership != Some(Ownership::Manager));
    let recorded = recorded_configuration(desired, applied, launched);
    let reported = status
        .map(|status| status.command)
        .filter(|command| !command.is_empty());
    Ok(confirm_running(desired, recorded, reported.as_deref()))
}

/// Hold what is recorded against the command the supervisor reports.
///
/// The command is all a supervisor tells about its configuration, so for one
/// without a record a different command is the only difference to be seen.
pub(super) fn confirm_running(
    desired: &ServiceConfig,
    recorded: Option<Running>,
    reported: Option<&[String]>,
) -> Running {
    let runs = |config: &ServiceConfig| {
        reported.is_none_or(|reported| reported == reported_command(&config.command))
    };
    match recorded {
        // A disabled record describes the last desired state. It need not
        // match what an operator ran under that definition.
        Some(Running::Known(known)) if !known.enabled || runs(&known) => Running::Known(known),
        Some(Running::AsDesired) if runs(desired) => Running::AsDesired,
        None if desired.enabled && reported.is_some() && runs(desired) => Running::AsDesired,
        _ => Running::Unknown,
    }
}

/// Decide from the records alone; `None` when there is none.
///
/// A launch is published before it is made and recorded as applied after it, so
/// where the two differ the launch is what runs.
pub(super) fn recorded_configuration(
    desired: &ServiceConfig,
    applied: Option<ServiceConfig>,
    launched: Option<ServiceConfig>,
) -> Option<Running> {
    match (applied, launched) {
        // Disabling only stops the service, so the launch stays older.
        (Some(applied), _) if !applied.enabled => Some(Running::Known(applied.into())),
        (Some(applied), Some(launched)) if launch_form(&applied) == launch_form(&launched) => {
            Some(Running::Known(applied.into()))
        }
        (_, Some(launched)) if launch_form(desired) == launch_form(&launched) => {
            Some(Running::AsDesired)
        }
        (_, Some(launched)) => Some(Running::Known(launched.into())),
        (Some(applied), None) => Some(Running::Known(applied.into())),
        (None, None) => None,
    }
}
