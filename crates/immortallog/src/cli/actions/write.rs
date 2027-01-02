//! Streaming file-adapter execution.
//!
//! The handler copies stdin through the rotating core sink and optionally
//! preserves the original bytes on stdout. Timestamping remains line-oriented
//! without buffering unbounded records, and all writes are synchronized before
//! successful completion. Every chunk read is offered downstream even when the
//! local copy fails, and a failed rotation is reported without ending the copy.

use std::{
    io::{self, Read, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use immortal_core::{diagnostic, logging::RotatingFile};

use super::{ActionError, WriteAction};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Stream stdin into one rotating destination.
///
/// # Errors
///
/// Returns an error for destination, input, output, or sync failure, and at the
/// end of input for a rotation that still fails.
pub fn execute(action: &WriteAction) -> Result<(), ActionError> {
    let mut sink =
        RotatingFile::open(&action.file, action.rotation).map_err(ActionError::Adapter)?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    if action.passthrough {
        let stdout = io::stdout();
        let mut output = stdout.lock();
        copy_stream(&mut input, &mut sink, Some(&mut output), action.timestamp)
            .map_err(ActionError::Adapter)
    } else {
        copy_stream::<_, _, io::Sink>(&mut input, &mut sink, None, action.timestamp)
            .map_err(ActionError::Adapter)
    }
}

trait LogSink {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn write_parts(&mut self, parts: &[&[u8]]) -> io::Result<()>;
    fn follow_live_file(&mut self) {}
    fn finish(&mut self) -> io::Result<()>;
    fn take_warning(&mut self) -> Option<io::Error>;
}

impl LogSink for RotatingFile {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        Self::write_all(self, bytes)
    }

    fn write_parts(&mut self, parts: &[&[u8]]) -> io::Result<()> {
        Self::write_parts(self, parts)
    }

    fn follow_live_file(&mut self) {
        Self::follow_live_file(self);
    }

    fn finish(&mut self) -> io::Result<()> {
        Self::finish(self)
    }

    fn take_warning(&mut self) -> Option<io::Error> {
        Self::take_warning(self)
    }
}

fn copy_stream<R, S, W>(
    input: &mut R,
    sink: &mut S,
    mut passthrough: Option<&mut W>,
    timestamp: bool,
) -> io::Result<()>
where
    R: Read,
    S: LogSink,
    W: Write,
{
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES].into_boxed_slice();
    let mut line_start = true;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let bytes = buffer
            .get(..count)
            .ok_or_else(|| io::Error::other("input returned an invalid byte count"))?;
        let written = if timestamp {
            write_timestamped(sink, bytes, &mut line_start)
        } else {
            sink.write_all(bytes)
        };
        // Standard output holds an unfinished line back until it is flushed,
        // and would take it along if this process died.
        let passed = passthrough.as_deref_mut().map_or(Ok(()), |output| {
            output.write_all(bytes)?;
            output.flush()
        });
        if let Some(warning) = sink.take_warning() {
            diagnostic::report(format_args!("immortallog: {warning}"));
        }
        // A full disk explains more than the next logger being gone.
        written?;
        passed?;
    }
    sink.finish()
}

fn write_timestamped<S>(sink: &mut S, bytes: &[u8], line_start: &mut bool) -> io::Result<()>
where
    S: LogSink,
{
    sink.follow_live_file();
    for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
        if *line_start {
            let prefix = timestamp_prefix(SystemTime::now());
            sink.write_parts(&[prefix.as_bytes(), segment])?;
        } else {
            sink.write_parts(&[segment])?;
        }
        *line_start = segment.ends_with(b"\n");
    }
    Ok(())
}

/// The time in seconds since 1970, negative before it.
fn timestamp_prefix(now: SystemTime) -> String {
    let (sign, distance) = match now.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => ("", elapsed),
        Err(before) => ("-", before.duration()),
    };
    format!(
        "[{sign}{}.{:09}] ",
        distance.as_secs(),
        distance.subsec_nanos()
    )
}

#[cfg(test)]
mod tests;
