//! Services whose stop outlasts the manager's lifecycle deadline.
//!
//! Regression: such a stop was carried out but never recorded, so enabling the
//! service again looked like no change and it stayed down for good. One service
//! answers the stop at once and then runs a slow post-exit command; the other
//! is descriptor-tracked and answers only after its slow stop hook.

use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use immortal_core::status::ServiceState;
use tokio::{
    runtime::Builder,
    time::{Instant, sleep},
};

use super::{
    DEADLINE,
    processes::TestProcess,
    services::{halt_if_present, service_status},
};

const SERVICES: [&str; 2] = ["hook", "tracked"];
/// Longer than the fifteen-second lifecycle deadline, within the hook timeout.
const SLOW_SECONDS: u32 = 17;

pub(super) fn prove_slow_stops(root: &Path) -> Result<(), Box<dyn Error>> {
    let definitions = root.join("slow-definitions");
    let runtime = root.join("slow-runtime");
    for (directory, mode) in [(&definitions, 0o755), (&runtime, 0o700)] {
        fs::create_dir(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    write_definitions(root, &definitions, true)?;
    let tokio = Builder::new_current_thread().enable_all().build()?;
    let mut manager =
        TestProcess::spawn_manager(&std::env::current_exe()?, &definitions, &runtime)?;
    let result = tokio.block_on(async {
        wait_for_ready(&runtime, DEADLINE).await?;
        write_definitions(root, &definitions, false)?;
        // Both are enabled again while the manager still waits for the second
        // stop, so its next scan sees no more of the first than that it is down.
        wait_for(&runtime, "hook", ServiceState::Down, DEADLINE * 2).await?;
        write_definitions(root, &definitions, true)?;
        wait_for_ready(&runtime, DEADLINE * 3).await
    });
    let ended = manager.terminate();
    // A short stop lets the cleanup end within its own deadline.
    fs::write(root.join("quick"), b"")?;
    let cleanup = tokio.block_on(async {
        let mut first_failure = Ok(());
        for name in SERVICES {
            let halted = halt_if_present(&runtime, name).await;
            if first_failure.is_ok() {
                first_failure = halted;
            }
        }
        first_failure
    });
    result.and(ended).and(cleanup)
}

fn write_definitions(root: &Path, definitions: &Path, enabled: bool) -> std::io::Result<()> {
    let slow = format!(
        "test -e {0}/quick || /bin/sleep {SLOW_SECONDS}",
        root.display()
    );
    fs::write(
        definitions.join("hook.yml"),
        format!(
            "version: 2\nenabled: {enabled}\ncommand: [/bin/sleep, '300']\npost_exit:\n  command: [/bin/sh, -c, '{slow}']\n  timeout_seconds: 25\n"
        ),
    )?;
    let stop = root.join("stop-tracked");
    let stop = stop.display();
    fs::write(
        definitions.join("tracked.yml"),
        format!(
            "version: 2\nenabled: {enabled}\ncommand:\n  - /bin/sh\n  - -c\n  - 'rm -f {stop}; (while [ ! -e {stop} ]; do /bin/sleep 0.05; done) & exit 0'\nprocess_mode: descriptor-tracking\ndescriptor_tracking:\n  stop:\n    command: [/bin/sh, -c, '{slow}; : > {stop}']\n    timeout_seconds: 25\n  reload:\n    command: [/usr/bin/true]\n    timeout_seconds: 2\n  lifetime_timeout_seconds: 5\n"
        ),
    )
}

async fn wait_for_ready(runtime: &Path, limit: Duration) -> Result<(), Box<dyn Error>> {
    for name in SERVICES {
        wait_for(runtime, name, ServiceState::Ready, limit).await?;
    }
    Ok(())
}

async fn wait_for(
    runtime: &Path,
    name: &str,
    expected: ServiceState,
    limit: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + limit;
    loop {
        let observed = service_status(runtime, name)
            .await
            .ok()
            .and_then(|(_service, response)| response.status)
            .map(|status| status.state);
        if observed == Some(expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("`{name}` is {observed:?}, not {expected:?}").into());
        }
        sleep(Duration::from_millis(50)).await;
    }
}
