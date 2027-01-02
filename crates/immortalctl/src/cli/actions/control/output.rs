//! Rendering of control results as a table or as JSON.
//!
//! The table is for people and for `cut`: one line a service, cells separated
//! by tabs, control characters replaced so a command cannot break a line or
//! drive the terminal. JSON carries the same values unchanged and uncolored.

use std::{
    env,
    fmt::Display,
    io::{self, IsTerminal, Write},
};

use super::{
    super::{ActionError, ColorMode, ControlAction, OutputFormat},
    OutputRecord,
};

/// Print the records as the action asks.
pub(super) fn write_output(
    records: &[OutputRecord],
    action: &ControlAction,
) -> Result<(), ActionError> {
    let mut output = io::stdout().lock();
    let colored = match action.color {
        ColorMode::Always => true,
        ColorMode::Never => false,
        // `NO_COLOR` counts when it is set and not empty: https://no-color.org
        ColorMode::Auto => {
            output.is_terminal() && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        }
    };
    render_output(
        &mut output,
        records,
        action.output,
        action.no_header,
        colored,
    )
}

/// The cell with the color of what it says: green for good, red for failed,
/// yellow for anything on its way. Cells are separated by tabs, so the codes
/// shift no column.
fn colored_cell(text: String, colored: bool) -> String {
    let code = match text.as_str() {
        _ if !colored => return text,
        "-" | "down" | "completed" | "exited" => return text,
        "ok" | "ready" => "32",
        "initializing" | "waiting-condition" | "starting" | "running" | "stopping" | "backoff"
        | "paused" => "33",
        _ => "31",
    };
    format!("\u{1b}[{code}m{text}\u{1b}[0m")
}

/// Write the records in `format`, with colors only in the table.
pub(super) fn render_output(
    output: &mut impl Write,
    records: &[OutputRecord],
    format: OutputFormat,
    no_header: bool,
    colored: bool,
) -> Result<(), ActionError> {
    match format {
        OutputFormat::Json => {
            serde_json::to_writer(&mut *output, records).map_err(|error| {
                // A reader that left is no fault of this program.
                if error.is_io() {
                    ActionError::Output(error.into())
                } else {
                    ActionError::Json(error)
                }
            })?;
            writeln!(output).map_err(ActionError::Output)
        }
        OutputFormat::Table => {
            if !no_header {
                writeln!(
                    output,
                    "SCOPE\tSERVICE\tRESULT\tSUPERVISOR\tMAIN\tGENERATION\tDESIRED\tSTATE\tREADINESS\tUP\tDOWN\tSTARTS\tFAILURES\tLAST\tBACKOFF\tLOGGER\tLOGGER_LAST\tCOMMAND\tMESSAGE"
                )
                .map_err(ActionError::Output)?;
            }
            for record in records {
                let command = record.command.as_ref().map(|arguments| {
                    arguments
                        .iter()
                        .map(|argument| format!("{argument:?}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                });
                writeln!(
                    output,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    record.scope.name(),
                    record.service,
                    colored_cell(record.result.clone(), colored),
                    display_option(record.supervisor_pid),
                    display_option(record.main_pid),
                    display_option(record.generation),
                    display_text(record.desired.as_deref()),
                    colored_cell(display_text(record.state.as_deref()), colored),
                    display_text(record.readiness.as_deref()),
                    display_option(record.uptime_seconds),
                    display_option(record.down_seconds),
                    display_option(record.starts),
                    display_option(record.failures),
                    display_text(record.last_result.as_deref()),
                    display_option(record.backoff_seconds),
                    display_text(record.logger.as_deref()),
                    display_text(record.logger_last_result.as_deref()),
                    sanitize(command.as_deref().unwrap_or("-")),
                    sanitize(&record.message),
                )
                .map_err(ActionError::Output)?;
            }
            Ok(())
        }
    }
}

fn display_option(value: Option<impl Display>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn display_text(value: Option<&str>) -> String {
    sanitize(value.unwrap_or("-"))
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}
