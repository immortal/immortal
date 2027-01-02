//! What the records say a supervisor runs, and what a pass does about it.

use std::error::Error;

use immortal_core::{config::ServiceConfig, reconcile::ReconcileAction};

use super::{
    DesiredPlan, Running, confirm_running, desired_plan, launch_form, recorded_configuration,
};

fn config(program: &str) -> Result<ServiceConfig, Box<dyn Error>> {
    Ok(ServiceConfig::for_command(vec![program.to_owned()])?)
}

fn disabled(program: &str) -> Result<ServiceConfig, Box<dyn Error>> {
    let mut config = config(program)?;
    config.enabled = false;
    Ok(config)
}

/// Regression: a supervisor without a record was taken for running the current
/// definition, so a change made meanwhile was never applied.
#[test]
fn an_interrupted_launch_is_what_runs() -> Result<(), Box<dyn Error>> {
    let (old, launched, newest) = (config("/old")?, config("/launched")?, config("/newest")?);

    for applied in [None, Some(old.clone())] {
        assert_eq!(
            recorded_configuration(&newest, applied.clone(), Some(launch_form(&launched))),
            Some(Running::Known(launch_form(&launched).into()))
        );
        assert_eq!(
            recorded_configuration(&launched, applied, Some(launch_form(&launched))),
            Some(Running::AsDesired)
        );
    }
    Ok(())
}

#[test]
fn a_finished_launch_keeps_what_was_applied() -> Result<(), Box<dyn Error>> {
    let mut applied = config("/api")?;
    applied.requires = vec!["database".to_owned()];
    applied.restart.exit_when_done = true;
    assert_eq!(
        recorded_configuration(&applied, Some(applied.clone()), Some(launch_form(&applied))),
        Some(Running::Known(applied.clone().into()))
    );
    assert_eq!(
        recorded_configuration(&applied, Some(applied.clone()), None),
        Some(Running::Known(applied.into()))
    );

    // Disabling stops the service without a launch of its own.
    let stopped = disabled("/api")?;
    assert_eq!(
        recorded_configuration(
            &config("/api")?,
            Some(stopped.clone()),
            Some(launch_form(&config("/api")?))
        ),
        Some(Running::Known(stopped.into()))
    );
    assert_eq!(recorded_configuration(&config("/api")?, None, None), None);
    Ok(())
}

#[test]
fn a_supervisor_without_evidence_is_brought_to_its_definition() -> Result<(), Box<dyn Error>> {
    assert_eq!(
        desired_plan(true, &config("/api")?, None),
        DesiredPlan::Apply(ReconcileAction::Restart)
    );
    assert_eq!(
        desired_plan(true, &disabled("/api")?, None),
        DesiredPlan::Apply(ReconcileAction::Stop)
    );
    Ok(())
}

/// Regression: a service whose supervisor ended while the deletion of its
/// definition was being confirmed was launched again, then halted.
#[test]
fn a_missing_definition_starts_nothing() {
    for action in [ReconcileAction::Start, ReconcileAction::Restart] {
        assert_eq!(
            DesiredPlan::Apply(action).while_defined(false),
            DesiredPlan::Keep
        );
        assert_eq!(
            DesiredPlan::Apply(action).while_defined(true),
            DesiredPlan::Apply(action)
        );
    }
    assert_eq!(
        DesiredPlan::Apply(ReconcileAction::Stop).while_defined(false),
        DesiredPlan::Apply(ReconcileAction::Stop)
    );
}

/// Regression: a supervisor started by hand with another command was taken for
/// the recorded one.
#[test]
fn a_reported_command_overrules_the_record() -> Result<(), Box<dyn Error>> {
    let desired = config("/api")?;
    let recorded = config("/old")?;
    let known = || Some(Running::Known(recorded.clone().into()));
    let (api, old, other) = (
        ["/api".to_owned()],
        ["/old".to_owned()],
        ["/other".to_owned()],
    );

    assert_eq!(
        confirm_running(&desired, known(), Some(&other)),
        Running::Unknown
    );
    assert_eq!(
        Some(confirm_running(&desired, known(), Some(&old))),
        known()
    );
    assert_eq!(
        Some(confirm_running(&desired, known(), None)),
        known(),
        "a supervisor that does not answer keeps its record"
    );
    let as_desired = || Some(Running::AsDesired);
    assert_eq!(
        confirm_running(&desired, as_desired(), Some(&other)),
        Running::Unknown
    );
    assert_eq!(
        confirm_running(&desired, as_desired(), Some(&api)),
        Running::AsDesired
    );

    // Without a record the command is the only evidence there is.
    assert_eq!(
        confirm_running(&desired, None, Some(&api)),
        Running::AsDesired
    );
    assert_eq!(
        confirm_running(&desired, None, Some(&other)),
        Running::Unknown
    );
    assert_eq!(confirm_running(&desired, None, None), Running::Unknown);
    Ok(())
}

/// Regression: a service an operator started by hand while its definition was
/// disabled was stopped at the next scan.
#[test]
fn a_disabled_service_started_by_hand_is_kept() -> Result<(), Box<dyn Error>> {
    let desired = disabled("/api")?;
    let (api, other) = (["/api".to_owned()], ["/other".to_owned()]);
    for reported in [&api, &other] {
        assert_eq!(
            confirm_running(&desired, None, Some(reported)),
            Running::ByHand
        );
    }
    for recorded in [config("/api")?, desired.clone()] {
        assert_eq!(
            confirm_running(
                &desired,
                Some(Running::Known(recorded.into())),
                Some(&other)
            ),
            Running::ByHand
        );
    }

    // One the manager launched is known, and disabling it still stops it.
    let launched = config("/api")?;
    assert_eq!(
        confirm_running(
            &desired,
            Some(Running::Known(launched.clone().into())),
            Some(&api)
        ),
        Running::Known(launched.clone().into())
    );
    assert_eq!(
        desired_plan(true, &desired, Some(&launched)),
        DesiredPlan::Apply(ReconcileAction::Stop)
    );
    // Once kept it is recorded as disabled, and enabling it applies the definition.
    assert_eq!(
        desired_plan(true, &desired, Some(&desired)),
        DesiredPlan::Keep
    );
    assert_eq!(
        desired_plan(true, &launched, Some(&desired)),
        DesiredPlan::Apply(ReconcileAction::Restart)
    );
    Ok(())
}

/// Regression: a change the supervisor never sees restarted its service.
#[test]
fn what_only_the_manager_reads_restarts_nothing() -> Result<(), Box<dyn Error>> {
    let running = config("/api")?;
    let mut changed = running.clone();
    changed.requires = vec!["database".to_owned()];
    changed.restart.exit_when_done = true;
    assert_eq!(
        desired_plan(true, &changed, Some(&running)),
        DesiredPlan::Adopt
    );
    assert_eq!(
        desired_plan(false, &changed, Some(&running)),
        DesiredPlan::Apply(ReconcileAction::Start)
    );
    changed.enabled = false;
    assert_eq!(
        desired_plan(true, &changed, Some(&running)),
        DesiredPlan::Apply(ReconcileAction::Stop)
    );
    Ok(())
}
