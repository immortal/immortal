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
mod tests {
    use std::{
        error::Error,
        fs,
        io::{self, Cursor, Write},
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, UNIX_EPOCH},
    };

    use immortal_core::logging::{RotatingFile, RotationPolicy};

    use super::{LogSink, copy_stream, timestamp_prefix};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Result<Self, Box<dyn Error>> {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "immortallog-action-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    /// Regression: every time before 1970 was written as 1970.
    #[test]
    fn a_time_before_1970_is_negative() {
        let quarter = Duration::from_millis(250);
        for (time, expected) in [
            (UNIX_EPOCH + quarter, "[0.250000000] "),
            (UNIX_EPOCH - quarter, "[-0.250000000] "),
            (UNIX_EPOCH - Duration::from_secs(90), "[-90.000000000] "),
        ] {
            assert_eq!(timestamp_prefix(time), expected);
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ignored = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn passthrough_preserves_original_partial_lines() -> Result<(), Box<dyn Error>> {
        let directory = TestDirectory::new()?;
        let path = directory.path().join("api.log");
        let mut sink = RotatingFile::open(&path, RotationPolicy::default())?;
        let original = b"first line\npartial";
        let mut input = Cursor::new(original);
        let mut output = Vec::new();
        copy_stream(&mut input, &mut sink, Some(&mut output), false)?;

        assert_eq!(fs::read(path)?, original);
        assert_eq!(output, original);
        Ok(())
    }

    #[test]
    fn timestamping_is_line_oriented_without_changing_passthrough() -> Result<(), Box<dyn Error>> {
        let directory = TestDirectory::new()?;
        let path = directory.path().join("api.log");
        let mut sink = RotatingFile::open(&path, RotationPolicy::default())?;
        let original = b"one\ntwo\npartial";
        let mut input = Cursor::new(original);
        let mut output = Vec::new();
        copy_stream(&mut input, &mut sink, Some(&mut output), true)?;

        let file = String::from_utf8(fs::read(path)?)?;
        assert_eq!(file.matches("] ").count(), 3);
        assert!(file.contains("] one\n"));
        assert!(file.contains("] two\n"));
        assert!(file.ends_with("] partial"));
        assert_eq!(output, original);
        Ok(())
    }

    #[test]
    fn input_read_failure_is_propagated() -> Result<(), Box<dyn Error>> {
        struct BrokenReader;

        impl io::Read for BrokenReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("injected read failure"))
            }
        }

        let directory = TestDirectory::new()?;
        let path = directory.path().join("api.log");
        let mut sink = RotatingFile::open(&path, RotationPolicy::default())?;
        let mut reader = BrokenReader;
        assert!(copy_stream::<_, _, io::Sink>(&mut reader, &mut sink, None, false).is_err());
        Ok(())
    }

    #[test]
    fn sink_and_sync_failures_are_propagated() {
        struct BrokenSink {
            fail_sync: bool,
        }

        impl LogSink for BrokenSink {
            fn write_all(&mut self, _bytes: &[u8]) -> io::Result<()> {
                if self.fail_sync {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "injected disk-full failure",
                    ))
                }
            }

            fn write_parts(&mut self, parts: &[&[u8]]) -> io::Result<()> {
                for part in parts {
                    self.write_all(part)?;
                }
                Ok(())
            }

            fn finish(&mut self) -> io::Result<()> {
                if self.fail_sync {
                    Err(io::Error::other("injected sync failure"))
                } else {
                    Ok(())
                }
            }

            fn take_warning(&mut self) -> Option<io::Error> {
                None
            }
        }

        let mut input = Cursor::new(b"record");
        let mut write_failure = BrokenSink { fail_sync: false };
        let mut output = Vec::new();
        assert!(copy_stream(&mut input, &mut write_failure, Some(&mut output), false).is_err());
        assert_eq!(output, b"record", "the logger still gets what was read");

        let mut input = Cursor::new(b"record");
        let mut sync_failure = BrokenSink { fail_sync: true };
        assert!(copy_stream::<_, _, io::Sink>(&mut input, &mut sync_failure, None, false).is_err());
    }

    /// Regression: a prompt or progress line stayed in this process until its
    /// line ended, and was lost when the adapter was killed.
    #[test]
    fn an_unfinished_line_is_flushed_downstream_at_once() -> Result<(), Box<dyn Error>> {
        #[derive(Default)]
        struct Counting {
            unflushed: usize,
            flushes: usize,
        }

        impl Write for Counting {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.unflushed += bytes.len();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.unflushed = 0;
                self.flushes += 1;
                Ok(())
            }
        }

        let mut input = io::Read::chain(Cursor::new(b"Progress: 10%"), Cursor::new(b" 20%"));
        let mut output = Counting::default();
        copy_stream(
            &mut input,
            &mut BrokenSink::default(),
            Some(&mut output),
            false,
        )?;
        assert_eq!((output.unflushed, output.flushes), (0, 2));
        Ok(())
    }

    #[test]
    fn downstream_broken_pipe_is_propagated() {
        struct BrokenPipe;

        impl Write for BrokenPipe {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected downstream close",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut input = Cursor::new(b"record");
        let mut sink = BrokenSink::default();
        let mut downstream = BrokenPipe;
        let error = copy_stream(&mut input, &mut sink, Some(&mut downstream), false)
            .err()
            .map(|error| error.kind());
        assert_eq!(error, Some(io::ErrorKind::BrokenPipe));
    }

    #[test]
    fn huge_partial_line_is_streamed_without_a_line_buffer() -> Result<(), Box<dyn Error>> {
        let directory = TestDirectory::new()?;
        let path = directory.path().join("huge.log");
        let mut sink = RotatingFile::open(&path, RotationPolicy::default())?;
        let original = vec![b'x'; 1024 * 1024 + 17];
        let mut input = Cursor::new(&original);
        let mut output = Vec::new();
        copy_stream(&mut input, &mut sink, Some(&mut output), true)?;

        let file = fs::read(path)?;
        assert!(file.len() > original.len());
        assert!(file.ends_with(&original));
        assert_eq!(output, original);
        Ok(())
    }

    #[derive(Default)]
    struct BrokenSink(Vec<u8>);

    impl LogSink for BrokenSink {
        fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }

        fn write_parts(&mut self, parts: &[&[u8]]) -> io::Result<()> {
            for part in parts {
                self.write_all(part)?;
            }
            Ok(())
        }

        fn finish(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn take_warning(&mut self) -> Option<io::Error> {
            None
        }
    }
}
