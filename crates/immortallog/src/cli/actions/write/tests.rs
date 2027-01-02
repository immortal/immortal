use std::{
    error::Error,
    fs,
    io::{self, Cursor, Write},
    time::{Duration, UNIX_EPOCH},
};

use immortal_core::logging::{RotatingFile, RotationPolicy};

use super::{LogSink, copy_stream, timestamp_prefix};
use crate::test_directory::TestDirectory;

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

#[test]
fn passthrough_preserves_original_partial_lines() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("write")?;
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
    let directory = TestDirectory::new("write")?;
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

    let directory = TestDirectory::new("write")?;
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
    let directory = TestDirectory::new("write")?;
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
