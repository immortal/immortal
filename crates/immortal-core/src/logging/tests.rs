//! Facade-spanning logging behavior tests.

use std::error::Error;

use super::{LoggingPlan, OutputStream};
use crate::config::parse_str;

#[test]
fn file_and_logger_normalize_to_combined_route_and_shared_sink() -> Result<(), Box<dyn Error>> {
    let config = parse_str(
        "version: 2\ncommand: [/bin/true]\nlog:\n  file: /tmp/out.log\nlogger: [/usr/bin/logger, -t, service]\n",
    )?;
    let plan = LoggingPlan::from_config(&config.logging)?;
    assert_eq!(plan.local_files.len(), 1);
    let route = plan.local_files.first().ok_or("file route missing")?;
    assert_eq!(route.stream, OutputStream::Combined);
    assert_eq!(
        plan.logger,
        Some(vec![
            "/usr/bin/logger".to_owned(),
            "-t".to_owned(),
            "service".to_owned()
        ])
    );
    Ok(())
}

#[test]
fn explicit_streams_create_independent_local_routes() -> Result<(), Box<dyn Error>> {
    let config = parse_str(
        "version: 2\ncommand: [/bin/true]\nlog:\n  stdout:\n    file: /tmp/out.log\n  stderr:\n    file: /tmp/err.log\n",
    )?;
    let plan = LoggingPlan::from_config(&config.logging)?;
    assert_eq!(plan.local_files.len(), 2);
    assert_eq!(
        plan.local_files.first().map(|value| value.stream),
        Some(OutputStream::Stdout)
    );
    assert_eq!(
        plan.local_files.get(1).map(|value| value.stream),
        Some(OutputStream::Stderr)
    );
    assert_eq!(plan.logger, None);
    Ok(())
}
