//! A termination signal stays in force when the service's stop hook fails.
//!
//! An operator whose stop failed is told so and can ask again. Whoever sent
//! TERM is not, so the supervisor itself tries again, at a bounded pace, until
//! the hook has ended the service.

use std::{error::Error, fs, path::Path};

use immortal_core::{
    exit::ExitClass,
    process::{ProcessId, ProcessSignal, SignalTarget, signal},
    status::ServiceState,
};

use crate::control_client::{assert_status, wait_for_occurrences, wait_for_state};
use crate::fixtures::{ChildGuard, ConfigFile, RuntimeDirectory, spawn_immortal};
use crate::{COMMAND_TIMEOUT, path_str};

/// Regression: TERM was forgotten when the stop hook exited nonzero, timed
/// out, or succeeded without ending the service, and the supervisor went on.
pub(crate) fn prove_a_termination_outlasts_failed_stop_hooks(
    binary: &Path,
) -> Result<(), Box<dyn Error>> {
    let runtime = RuntimeDirectory::new_named("stop-retry")?;
    let (mode, hits, stop) = (
        runtime.root().join("mode"),
        runtime.root().join("hits"),
        runtime.root().join("stop"),
    );
    fs::write(&mode, "fail\n")?;
    fs::write(&hits, "")?;
    let config = ConfigFile::new(
        "stop-retry",
        &format!(
            "version: 2\ncommand: [/bin/sh, -c, '(while [ ! -e \"$STOP\" ]; do /bin/sleep 0.02; done) & exit 0']\nenvironment:\n  MODE: '{}'\n  HITS: '{}'\n  STOP: '{}'\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command:\n      - /bin/sh\n      - -c\n      - |\n          read -r mode < \"$MODE\"\n          echo \"hook $mode\" >> \"$HITS\"\n          case $mode in\n            fail) exit 1 ;;\n            timeout) exec /bin/sleep 10 ;;\n            open) exit 0 ;;\n          esac\n          : > \"$STOP\"\n    timeout_seconds: 1\n  reload:\n    command: [/bin/true]\n    timeout_seconds: 1\n  lifetime_timeout_seconds: 1\n",
            path_str(&mode)?,
            path_str(&hits)?,
            path_str(&stop)?,
        ),
    )?;
    let supervisor = ChildGuard::new(spawn_immortal(binary, &config, runtime.service())?);
    runtime.wait_for_socket(COMMAND_TIMEOUT)?;
    wait_for_state(runtime.socket(), ServiceState::Ready, None, COMMAND_TIMEOUT)?;

    let process = ProcessId::try_from(i32::try_from(supervisor.id())?)?;
    signal(SignalTarget::Process(process), ProcessSignal::Terminate)?;
    // Each hook notes its mode once it has read it, so the next can be set.
    for (current, next) in [("fail", "timeout"), ("timeout", "open"), ("open", "end")] {
        wait_for_occurrences(&hits, &format!("hook {current}"), 1, COMMAND_TIMEOUT)?;
        fs::write(&mode, format!("{next}\n"))?;
    }
    assert_status(
        supervisor.wait(COMMAND_TIMEOUT)?,
        ExitClass::Success,
        "termination after failed stop hooks",
    )?;
    let hits = fs::read_to_string(&hits)?;
    if hits != "hook fail\nhook timeout\nhook open\nhook end\n" {
        return Err(format!("the stop hook was not retried at its pace: {hits:?}").into());
    }
    Ok(())
}
