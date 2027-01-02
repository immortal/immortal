//! Which supervisors an operation is for: the runtime roots to search, and the
//! target among them.
//!
//! An automatic root that is unsafe or cannot be read is reported and skipped,
//! so it does not hide the services of the other one. A name found in both is
//! ambiguous, never guessed.

use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
};

use immortal_core::runtime::{
    MAX_RUNTIME_SERVICES, RuntimeRootError, RuntimeService, discover, discover_user,
    system_runtime_root, user_runtime_root,
};
use serde::Serialize;

use super::super::{ActionError, ControlAction, RuntimeDiscovery, RuntimeScope, Target};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum RuntimeOrigin {
    System,
    User,
    Custom,
}

impl RuntimeOrigin {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Custom => "custom",
        }
    }
}

pub(super) struct ScopedService {
    pub(super) origin: RuntimeOrigin,
    pub(super) service: RuntimeService,
}

struct DiscoveryRoot {
    origin: RuntimeOrigin,
    path: PathBuf,
    user_owned: bool,
    optional: bool,
}

pub(super) fn discover_selected(
    action: &ControlAction,
    diagnostics: &mut impl Write,
) -> Result<(Vec<ScopedService>, bool), ActionError> {
    let (roots, user_error) = discovery_roots(&action.discovery);
    let user_failed = user_error.is_some();
    if let Some(error) = user_error {
        writeln!(diagnostics, "ignored user runtime root: {error}").map_err(ActionError::Output)?;
    }
    let (services, discovery_failed) = discover_from_roots(roots, diagnostics)?;
    Ok((services, user_failed || discovery_failed))
}

fn discover_from_roots(
    roots: Vec<DiscoveryRoot>,
    diagnostics: &mut impl Write,
) -> Result<(Vec<ScopedService>, bool), ActionError> {
    let mut services = Vec::new();
    let mut failed = false;
    for root in roots {
        let discovery = if root.user_owned {
            discover_user(&root.path)
        } else {
            discover(&root.path)
        };
        let discovery = match discovery {
            Ok(discovery) => discovery,
            Err(error) if root.optional && runtime_root_missing(&error) => continue,
            Err(error) if root.optional => {
                writeln!(
                    diagnostics,
                    "{}: ignored {} runtime root: {error}",
                    root.path.display(),
                    root.origin.name()
                )
                .map_err(ActionError::Output)?;
                failed = true;
                continue;
            }
            Err(error) => return Err(ActionError::Runtime(error)),
        };
        for problem in discovery.problems {
            writeln!(
                diagnostics,
                "{}: ignored {} runtime entry: {}",
                problem.path.display(),
                root.origin.name(),
                problem.kind
            )
            .map_err(ActionError::Output)?;
        }
        let remaining = MAX_RUNTIME_SERVICES.saturating_sub(services.len());
        if discovery.services.len() > remaining {
            return Err(ActionError::ServiceLimit);
        }
        services.extend(
            discovery
                .services
                .into_values()
                .map(|service| ScopedService {
                    origin: root.origin,
                    service,
                }),
        );
    }
    Ok((services, failed))
}

fn discovery_roots(discovery: &RuntimeDiscovery) -> (Vec<DiscoveryRoot>, Option<io::Error>) {
    discovery_roots_with(discovery, user_runtime_root)
}

fn discovery_roots_with(
    discovery: &RuntimeDiscovery,
    resolve_user_root: impl FnOnce() -> io::Result<PathBuf>,
) -> (Vec<DiscoveryRoot>, Option<io::Error>) {
    match discovery {
        RuntimeDiscovery::Custom(path) => (
            vec![DiscoveryRoot {
                origin: RuntimeOrigin::Custom,
                path: path.clone(),
                user_owned: false,
                optional: false,
            }],
            None,
        ),
        RuntimeDiscovery::Automatic(scope) => {
            let mut roots = Vec::with_capacity(2);
            if matches!(scope, RuntimeScope::All | RuntimeScope::System) {
                roots.push(DiscoveryRoot {
                    origin: RuntimeOrigin::System,
                    path: system_runtime_root().to_owned(),
                    user_owned: false,
                    optional: true,
                });
            }
            let mut user_error = None;
            if matches!(scope, RuntimeScope::All | RuntimeScope::User) {
                match resolve_user_root() {
                    Ok(path) => roots.push(DiscoveryRoot {
                        origin: RuntimeOrigin::User,
                        path,
                        user_owned: true,
                        optional: true,
                    }),
                    // No home means no user services, like a missing root.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => user_error = Some(error),
                }
            }
            (roots, user_error)
        }
    }
}

fn runtime_root_missing(error: &RuntimeRootError) -> bool {
    error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn select_targets(
    services: Vec<ScopedService>,
    target: &Target,
    discovery_failed: bool,
) -> Result<Vec<ScopedService>, ActionError> {
    let Target::Service(name) = target else {
        return Ok(services);
    };
    let matches: Vec<ScopedService> = services
        .into_iter()
        .filter(|service| service.service.name == *name)
        .collect();
    match matches.len() {
        0 if discovery_failed => Err(ActionError::PartialFailure),
        0 => Err(ActionError::ServiceNotFound(name.clone())),
        1 => Ok(matches),
        _ => Err(ActionError::AmbiguousService(name.clone())),
    }
}

#[cfg(test)]
mod tests;
