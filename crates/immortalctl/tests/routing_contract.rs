//! Black-box contract for exhaustive control-operation routing.

#[path = "../../immortal-core/tests/support/command.rs"]
mod command;
#[path = "../../immortal-core/tests/support/test_directory.rs"]
mod test_directory;

use std::{error::Error, ffi::OsStr, path::Path};

use immortal_core::exit::ExitClass;

use crate::command::{require_status, run};
use crate::test_directory::TestDirectory;

fn main() -> Result<(), Box<dyn Error>> {
    let binary = Path::new(env!("CARGO_BIN_EXE_immortalctl"));
    let runtime = TestDirectory::new("routing")?;

    prove_startup_routes(binary, runtime.path())?;
    prove_control_routes(binary, runtime.path())
}

fn prove_startup_routes(binary: &Path, runtime: &Path) -> Result<(), Box<dyn Error>> {
    let help = run(binary, &[OsStr::new("--help")])?;
    require_status(help.status, ExitClass::Success, "help")?;

    // `-h` was the Go alias for `hup`, so asking the installed binary for help
    // used to signal a named service instead. It must display help and reach
    // no supervisor at all.
    let short_help = run(binary, &[OsStr::new("-h"), OsStr::new("api")])?;
    require_status(short_help.status, ExitClass::Success, "short help")?;
    if !String::from_utf8_lossy(&short_help.stdout).contains("Usage: immortalctl") {
        return Err("-h must display help rather than signal a service".into());
    }

    let subcommand_help = run(binary, &[OsStr::new("halt"), OsStr::new("--help")])?;
    require_status(
        subcommand_help.status,
        ExitClass::Success,
        "subcommand help",
    )?;

    let invalid = run(binary, &[OsStr::new("--definitely-invalid")])?;
    require_status(invalid.status, ExitClass::Usage, "invalid arguments")?;

    let status = run(binary, &[OsStr::new("--runtime-dir"), runtime.as_os_str()])?;
    require_status(status.status, ExitClass::Success, "default status route")
}

fn prove_control_routes(binary: &Path, runtime: &Path) -> Result<(), Box<dyn Error>> {
    for operation in ["start", "stop", "restart", "once", "exit", "halt"] {
        let output = run(
            binary,
            &[
                OsStr::new("--runtime-dir"),
                runtime.as_os_str(),
                OsStr::new(operation),
                OsStr::new("missing"),
            ],
        )?;
        require_status(output.status, ExitClass::NotFound, operation)?;
    }

    let signal = run(
        binary,
        &[
            OsStr::new("--runtime-dir"),
            runtime.as_os_str(),
            OsStr::new("signal"),
            OsStr::new("term"),
            OsStr::new("missing"),
        ],
    )?;
    require_status(signal.status, ExitClass::NotFound, "signal")
}
