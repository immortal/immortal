//! Checked daemon executor entry point.
//!
//! `run_daemon` performs only preparation before entering the checked daemonize
//! sequence. The parent returns after the startup handshake; the detached child
//! acquires any requested control ownership, starts the broker and runtime, and
//! reports initialization failure through the daemon startup channel before
//! exiting. Tokio is not created until after fork and descriptor setup finish.

use std::path::Path;

use super::{
    ControlSetup, DAEMON_STARTUP_TIMEOUT, DaemonRunOutcome, Daemonized, ExecutorError,
    ServiceConfig, StartupReporter, SupervisorOrigin, daemonize, prepare_execution, run_prepared,
};

/// Detach one fully materialized service before creating Tokio or the broker.
///
/// The original invoker returns only after the detached child has acquired any
/// configured runtime ownership, started the broker and runtime, and bound the
/// authenticated control listener. The detached child continues supervision, and
/// reports in its status what `origin` makes of its ownership.
///
/// # Errors
///
/// Returns preparation or checked daemon errors to the original invoker. The
/// detached child reports initialization failures through the startup channel.
pub fn run_daemon(
    config: &ServiceConfig,
    control_directory: Option<&Path>,
    origin: SupervisorOrigin,
) -> Result<DaemonRunOutcome, ExecutorError> {
    crate::process::prepare_child_policy()?;
    let commands = prepare_execution(config, control_directory.is_some())?;
    // The detached child can report only an errno. Whatever keeps it from
    // owning the directory, most often a supervisor already running there, is
    // found here first, where the reason can be told in words.
    if let Some(directory) = control_directory {
        drop(ControlSetup::acquire(directory, origin)?);
    }
    match daemonize(DAEMON_STARTUP_TIMEOUT)? {
        Daemonized::Parent { .. } => Ok(DaemonRunOutcome::Parent),
        Daemonized::Daemon(notifier) => {
            let mut startup = StartupReporter::Daemon(Some(notifier));
            let execution = (|| {
                let control = control_directory
                    .map(|directory| ControlSetup::acquire(directory, origin))
                    .transpose()?;
                run_prepared(config, control, commands, &mut startup)
            })();
            if let Err(error) = &execution {
                startup.fail_if_pending(error);
            }
            execution.map(DaemonRunOutcome::Daemon)
        }
    }
}
