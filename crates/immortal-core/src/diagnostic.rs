//! Best-effort diagnostics on standard error.
//!
//! The supervisor, its process broker, and the log adapter report survivable
//! conditions on standard error: a broker answer that is late, a group guard
//! that was slow to release, output that no logger read, a log file that cannot
//! be rotated. Such a report must never end or delay the work itself, which
//! rules out two ordinary ways to write one:
//!
//! - `eprintln!` panics when the write fails, as it does once the reader of a
//!   foreground supervisor's standard error has gone away (`EPIPE`) or the
//!   descriptor was closed.
//! - A plain write waits for as long as a full pipe or a stopped terminal is not
//!   read. A broker that waits there cannot end, nor can its supervisor.
//!
//! So a report waits only for a moment, and a failed or refused write is ignored:
//! the condition being reported is handled either way. The descriptor is never
//! made nonblocking, because other programs share it, and that it had room is no
//! promise, because one of them may take it first. The write is therefore made by
//! a thread of its own, which is left behind if it does not return:
//!
//! ```text
//! no room within the time   -> drop the report
//! write on a thread         -> done, or still waiting when the time is over
//! a thread is still waiting -> drop every further report until it returns
//! ```
//!
//! Looking for room first keeps that thread a rare exception. It holds no lock
//! while it waits, not even the one the standard library takes for its own
//! standard error, so the broker may go on creating processes beside it. A process
//! created meanwhile has a copy of the flag but not the thread, so the flag names
//! the process it belongs to.

use std::{
    fmt,
    io::{self, Write},
    os::fd::{AsFd, BorrowedFd},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};

/// How long one report may take.
const PATIENCE: Duration = Duration::from_millis(250);
/// The process that is writing a report, also by a thread that was left behind,
/// or [`NOBODY`].
static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
const NOBODY: u32 = 0;

/// Write one diagnostic line to standard error, unless that fails or there is no
/// room for it within a moment.
pub fn report(message: fmt::Arguments<'_>) {
    report_to(StandardError, &WRITING, message);
}

/// Standard error without the lock of [`io::Stderr`]. A thread left behind would
/// keep that from everyone, and from every process created meanwhile.
struct StandardError;

impl AsFd for StandardError {
    fn as_fd(&self) -> BorrowedFd<'_> {
        rustix::stdio::stderr()
    }
}

impl Write for StandardError {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(rustix::io::write(self, bytes)?)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write one diagnostic line to `writer` under the same terms. No two reports
/// that share `writing` are written at once.
fn report_to<W>(mut writer: W, writing: &'static AtomicU32, message: fmt::Arguments<'_>)
where
    W: Write + AsFd + Send + 'static,
{
    let deadline = Instant::now() + PATIENCE;
    let process = std::process::id();
    if !has_room(&writer, deadline) || writing.swap(process, Ordering::AcqRel) == process {
        return;
    }
    let line = format!("{message}\n");
    let (finished, wait) = mpsc::channel();
    let written = thread::Builder::new().spawn(move || {
        let _ = writer.write_all(line.as_bytes());
        writing.store(NOBODY, Ordering::Release);
        let _ = finished.send(());
    });
    let Ok(thread) = written else {
        writing.store(NOBODY, Ordering::Release);
        return;
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if wait.recv_timeout(left).is_ok() {
        // It has nothing left to do, and the caller may fork next.
        let _ = thread.join();
    }
}

/// Whether a write would not wait, as known before `deadline`.
///
/// An error condition counts as room, because the write then fails at once.
fn has_room<W: AsFd>(writer: &W, deadline: Instant) -> bool {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: left.subsec_nanos().into(),
        };
        let mut polled = [PollFd::new(writer, PollFlags::OUT)];
        match poll(&mut polled, Some(&timeout)) {
            Ok(ready) => return ready > 0,
            // A child that ended meanwhile; the time left is counted anew.
            Err(Errno::INTR) if !left.is_zero() => {}
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        io::{self, Read, Write},
        os::{
            fd::{AsFd, BorrowedFd},
            unix::net::UnixStream,
        },
        sync::{
            atomic::{AtomicU32, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    use super::{NOBODY, StandardError, report_to};

    /// A descriptor with room that another writer takes before this one writes.
    struct TakenRoom {
        descriptor: UnixStream,
        release: mpsc::Receiver<()>,
    }

    impl AsFd for TakenRoom {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.descriptor.as_fd()
        }
    }

    impl Write for TakenRoom {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.release.recv();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Regression: diagnostics written with `eprintln!` panicked once standard
    /// error was a pipe whose reader had gone, ending supervision over a report.
    #[test]
    fn a_failed_diagnostic_write_is_ignored() -> Result<(), Box<dyn Error>> {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        let (reader, writer) = io::pipe()?;
        drop(reader);
        report_to(writer, &WRITING, format_args!("still waiting"));
        Ok(())
    }

    /// Regression: a report to a full pipe that nobody read never returned.
    #[test]
    fn a_report_does_not_wait_for_a_reader() -> Result<(), Box<dyn Error>> {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        let (_reader, mut writer) = UnixStream::pair()?;
        writer.set_nonblocking(true)?;
        while writer.write(&[b'x'; 1024]).is_ok() {}
        writer.set_nonblocking(false)?;
        report_to(writer, &WRITING, format_args!("nobody reads this"));
        assert!(
            WRITING.load(Ordering::Acquire) == NOBODY,
            "a thread was left behind without need"
        );
        Ok(())
    }

    /// Regression: a report that had found room waited for ever when another
    /// writer took that room first.
    #[test]
    fn a_report_that_loses_its_room_is_left_behind() -> Result<(), Box<dyn Error>> {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        let (_reader, descriptor) = UnixStream::pair()?;
        let (release, released) = mpsc::channel();
        let taken = TakenRoom {
            descriptor,
            release: released,
        };
        let started = Instant::now();
        report_to(taken, &WRITING, format_args!("first"));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(WRITING.load(Ordering::Acquire), std::process::id());

        // The next one is dropped instead of leaving another thread behind.
        let (mut reader, writer) = UnixStream::pair()?;
        report_to(writer, &WRITING, format_args!("second"));
        let mut received = String::new();
        reader.read_to_string(&mut received)?;
        assert_eq!(received, "");

        drop(release);
        let deadline = Instant::now() + Duration::from_secs(10);
        while WRITING.load(Ordering::Acquire) != NOBODY {
            assert!(Instant::now() < deadline, "reports never resumed");
            std::thread::yield_now();
        }
        Ok(())
    }

    /// Regression: a broker created while its supervisor had left a thread behind
    /// inherited the flag without the thread, and never reported anything.
    #[test]
    fn a_flag_inherited_from_another_process_is_ignored() -> Result<(), Box<dyn Error>> {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        WRITING.store(std::process::id().wrapping_add(1), Ordering::Release);
        let (mut reader, writer) = io::pipe()?;
        report_to(writer, &WRITING, format_args!("from the child"));
        let mut received = String::new();
        reader.read_to_string(&mut received)?;
        assert_eq!(received, "from the child\n");
        assert_eq!(WRITING.load(Ordering::Acquire), NOBODY);
        Ok(())
    }

    /// Regression: a thread left behind held the lock of the standard library, and
    /// a broker created meanwhile found it locked for ever.
    #[test]
    fn a_report_needs_no_lock() {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        let locked = io::stderr().lock();
        report_to(StandardError, &WRITING, format_args!("beside the lock"));
        let writing = WRITING.load(Ordering::Acquire);
        drop(locked);
        assert_eq!(writing, NOBODY);
    }

    #[test]
    fn a_long_report_arrives_whole() -> Result<(), Box<dyn Error>> {
        static WRITING: AtomicU32 = AtomicU32::new(NOBODY);
        let (mut reader, writer) = io::pipe()?;
        let message = "long ".repeat(300);
        report_to(writer, &WRITING, format_args!("{message}"));
        let mut received = String::new();
        reader.read_to_string(&mut received)?;
        assert_eq!(received, format!("{message}\n"));
        Ok(())
    }
}
