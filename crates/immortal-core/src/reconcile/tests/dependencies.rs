//! Dependency plans: independent groups, and the services nothing can start.

use std::{
    collections::BTreeMap,
    error::Error,
    fs, io,
    time::{Duration, Instant},
};

use super::{
    super::{DependencyError, ScanLimits, UnresolvableService, dependency_plan, scan_directory},
    definitions,
};
use crate::{config::parse_str, reconcile::DEFAULT_MAX_DEFINITIONS, test_directory::TestDirectory};

#[test]
fn dependency_plan_groups_independent_services() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("database.yml"),
        "version: 2\ncommand: [database]\n",
    )?;
    fs::write(
        directory.path().join("cache.yml"),
        "version: 2\ncommand: [cache]\n",
    )?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [api]\nrequires: [database, cache]\n",
    )?;
    fs::write(
        directory.path().join("worker.yml"),
        "version: 2\ncommand: [worker]\nrequires: [database]\n",
    )?;
    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    let desired = definitions(&scan);

    let plan = dependency_plan(&desired);
    assert_eq!(
        plan.waves,
        [
            vec!["cache".to_owned(), "database".to_owned()],
            vec!["api".to_owned(), "worker".to_owned()],
        ]
    );
    assert_eq!(plan.unresolvable, []);
    Ok(())
}

#[test]
fn dependency_plan_isolates_missing_disabled_and_cyclic_services() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [api]\nrequires: [database]\n",
    )?;
    fs::write(
        directory.path().join("web.yml"),
        "version: 2\ncommand: [web]\n",
    )?;
    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    let mut desired = definitions(&scan);

    // A missing requirement excludes only its dependent; `web` still starts.
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["web".to_owned()]]);
    assert_eq!(
        plan.unresolvable,
        [UnresolvableService {
            service: "api".to_owned(),
            reason: DependencyError::Unavailable {
                dependency: "database".to_owned()
            },
        }]
    );

    // A disabled requirement is treated exactly like a missing one.
    let mut database = desired
        .get("api")
        .ok_or_else(|| io::Error::other("api fixture missing"))?
        .clone();
    database.enabled = false;
    database.command = vec!["database".to_owned()];
    database.requires.clear();
    desired.insert("database".to_owned(), database);
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["web".to_owned()]]);
    assert_eq!(
        plan.unresolvable,
        [UnresolvableService {
            service: "api".to_owned(),
            reason: DependencyError::Unavailable {
                dependency: "database".to_owned()
            },
        }]
    );

    // A transitive dependent of an unresolvable service is excluded too, so it
    // never waits in an unreachable wave.
    let mut edge = desired
        .get("web")
        .ok_or_else(|| io::Error::other("web fixture missing"))?
        .clone();
    edge.command = vec!["edge".to_owned()];
    edge.requires = vec!["api".to_owned()];
    desired.insert("edge".to_owned(), edge);
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["web".to_owned()]]);
    assert_eq!(
        plan.unresolvable,
        [
            UnresolvableService {
                service: "api".to_owned(),
                reason: DependencyError::Unavailable {
                    dependency: "database".to_owned()
                },
            },
            UnresolvableService {
                service: "edge".to_owned(),
                reason: DependencyError::Blocked {
                    dependency: "api".to_owned()
                },
            },
        ]
    );
    Ok(())
}

#[test]
fn dependency_plan_isolates_cycles_and_self_requirements() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [api]\nrequires: [worker]\n",
    )?;
    fs::write(
        directory.path().join("web.yml"),
        "version: 2\ncommand: [web]\n",
    )?;
    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    let mut desired = definitions(&scan);
    let mut worker = desired
        .get("api")
        .ok_or_else(|| io::Error::other("api fixture missing"))?
        .clone();
    worker.command = vec!["worker".to_owned()];
    worker.requires = vec!["api".to_owned()];
    desired.insert("worker".to_owned(), worker);

    let cycle = vec!["api".to_owned(), "worker".to_owned()];
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["web".to_owned()]]);
    assert_eq!(
        plan.unresolvable,
        [
            UnresolvableService {
                service: "api".to_owned(),
                reason: DependencyError::Cycle {
                    services: cycle.clone().into()
                },
            },
            UnresolvableService {
                service: "worker".to_owned(),
                reason: DependencyError::Cycle {
                    services: cycle.into()
                },
            },
        ]
    );

    // A service requiring itself is a one-member cycle, not a fatal scan error.
    desired.remove("worker");
    let api = desired
        .get_mut("api")
        .ok_or_else(|| io::Error::other("api fixture missing"))?;
    api.requires = vec!["api".to_owned()];
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["web".to_owned()]]);
    assert_eq!(
        plan.unresolvable,
        [UnresolvableService {
            service: "api".to_owned(),
            reason: DependencyError::Cycle {
                services: vec!["api".to_owned()].into()
            },
        }]
    );
    Ok(())
}

/// Regression: a service that only required a member of a cycle was reported
/// as one itself, which sent the operator to the wrong definition.
#[test]
fn only_the_members_of_a_cycle_are_reported_as_one() -> Result<(), Box<dyn Error>> {
    let mut desired = BTreeMap::new();
    for (name, requires) in [
        ("a", "b"),
        ("b", "a"),
        // Between two cycles, in neither.
        ("between", "b"),
        ("c", "d, between"),
        ("d", "c"),
        ("edge", "c"),
        ("free", ""),
    ] {
        let source = format!("version: 2\ncommand: [/bin/true]\nrequires: [{requires}]\n");
        desired.insert(name.to_owned(), parse_str(&source)?);
    }
    let plan = dependency_plan(&desired);
    assert_eq!(plan.waves, [vec!["free".to_owned()]]);
    let reasons: Vec<String> = plan
        .unresolvable
        .iter()
        .map(|excluded| format!("{}: {}", excluded.service, excluded.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            "a: dependency cycle among: a, b",
            "b: dependency cycle among: a, b",
            "between: requires service `b`, which cannot start",
            "c: dependency cycle among: c, d",
            "d: dependency cycle among: c, d",
            "edge: requires service `c`, which cannot start",
        ]
    );
    Ok(())
}

/// Regression: every service behind a cycle walked the whole chain again, so a
/// full directory took longer to plan than the scans are apart.
#[test]
fn a_long_chain_behind_a_cycle_is_planned_at_once() -> Result<(), Box<dyn Error>> {
    let mut desired = BTreeMap::new();
    let mut config = parse_str("version: 2\ncommand: [/bin/true]\n")?;
    for index in 0..DEFAULT_MAX_DEFINITIONS {
        let required = usize::saturating_sub(index, 1);
        config.requires = vec![format!("s{required:05}")];
        desired.insert(format!("s{index:05}"), config.clone());
    }
    let started = Instant::now();
    let plan = dependency_plan(&desired);
    assert!(started.elapsed() < Duration::from_secs(5));
    let cycles = plan
        .unresolvable
        .iter()
        .filter(|excluded| matches!(excluded.reason, DependencyError::Cycle { .. }));
    assert_eq!(cycles.count(), 1);
    assert_eq!(plan.unresolvable.len(), DEFAULT_MAX_DEFINITIONS);

    // Closed to one ring, each member is reported, but does not name all others.
    config.requires = vec![format!("s{:05}", DEFAULT_MAX_DEFINITIONS.saturating_sub(1))];
    desired.insert("s00000".to_owned(), config);
    let plan = dependency_plan(&desired);
    assert_eq!(plan.unresolvable.len(), DEFAULT_MAX_DEFINITIONS);
    for excluded in &plan.unresolvable {
        let reason = excluded.reason.to_string();
        assert!(reason.ends_with(" more") && reason.len() < 200, "{reason}");
    }
    Ok(())
}
