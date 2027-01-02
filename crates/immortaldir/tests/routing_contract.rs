//! Black-box contract for directory-action startup and routing.

#[path = "../../immortal-core/tests/support/command.rs"]
mod command;
#[path = "../../immortal-core/tests/support/test_directory.rs"]
mod test_directory;

use std::{error::Error, ffi::OsStr, fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use immortal_core::exit::ExitClass;

use crate::command::{require_status, run};
use crate::test_directory::TestDirectory;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> Result<(), Box<dyn Error>> {
    let binary = Path::new(env!("CARGO_BIN_EXE_immortaldir"));
    let root = TestDirectory::new("routing")?;
    let definitions = root.path().join("definitions");
    let runtime = root.path().join("runtime");
    fs::create_dir(&definitions)?;
    fs::set_permissions(&definitions, fs::Permissions::from_mode(0o755))?;
    fs::create_dir(&runtime)?;
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))?;
    fs::write(
        definitions.join("api.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;

    let output = run(
        binary,
        &[
            OsStr::new("--runtime-dir"),
            runtime.as_os_str(),
            OsStr::new("--once"),
            OsStr::new("--dry-run"),
            definitions.as_os_str(),
        ],
    )?;
    require_status(output.status, ExitClass::Success, "reconcile route")?;
    if output.stdout != b"START\tapi\n" {
        return Err(format!(
            "unexpected reconciliation plan: {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
        .into());
    }

    // The named binary must carry a skipped invalid definition through to its
    // exit status while still printing the valid plan.
    fs::write(definitions.join("broken.yml"), "version: 2\ncommand: [\n")?;
    let skipped = run(
        binary,
        &[
            OsStr::new("--runtime-dir"),
            runtime.as_os_str(),
            OsStr::new("--once"),
            OsStr::new("--dry-run"),
            definitions.as_os_str(),
        ],
    )?;
    require_status(
        skipped.status,
        ExitClass::Configuration,
        "dry run with an invalid definition",
    )?;
    if skipped.stdout != b"START\tapi\n" {
        return Err(format!(
            "unexpected plan beside an invalid definition: {:?}",
            String::from_utf8_lossy(&skipped.stdout)
        )
        .into());
    }

    // A name whose control socket path cannot exist is an invalid definition
    // in a dry and in a real pass, and the real pass records nothing for it.
    fs::remove_file(definitions.join("broken.yml"))?;
    fs::remove_file(definitions.join("api.yml"))?;
    let long = definitions.join(format!("{}.yml", "n".repeat(200)));
    fs::write(&long, "version: 2\ncommand: [/bin/true]\n")?;
    for dry in [true, false] {
        let mut arguments = vec![
            OsStr::new("--runtime-dir"),
            runtime.as_os_str(),
            OsStr::new("--once"),
            definitions.as_os_str(),
        ];
        if dry {
            arguments.push(OsStr::new("--dry-run"));
        }
        let rejected = run(binary, &arguments)?;
        require_status(
            rejected.status,
            ExitClass::Configuration,
            "a name too long for its control socket",
        )?;
        if !String::from_utf8_lossy(&rejected.stderr).contains("the service name is too long") {
            return Err("a name that is too long was not explained".into());
        }
    }
    fs::remove_file(long)?;

    let absent = root.path().join("absent");
    let unsafe_root = run(
        binary,
        &[
            OsStr::new("--runtime-dir"),
            absent.as_os_str(),
            OsStr::new("--once"),
            definitions.as_os_str(),
        ],
    )?;
    require_status(
        unsafe_root.status,
        ExitClass::Configuration,
        "missing runtime root",
    )?;

    let invalid = run(binary, &[])?;
    require_status(invalid.status, ExitClass::Usage, "missing directory")
}
