//! No output is lost, split, or misfiled by rotation or by other programs.

use std::{
    error::Error,
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use super::super::{
    FileAge, MAX_ROTATED_NAME_BYTES, Progress, RotatingFile, RotationPolicy, Step, archives, prune,
    put_back, remaining,
};
use super::{TestDirectory, archive_contents};

fn sized(max_bytes: u64, keep: usize) -> RotationPolicy {
    RotationPolicy {
        max_bytes: Some(max_bytes),
        keep: Some(keep),
        ..RotationPolicy::default()
    }
}

/// Make the pending retry due now.
fn expire_delay(sink: &mut RotatingFile) -> Result<(), Box<dyn Error>> {
    sink.deferred
        .as_mut()
        .ok_or("no rotation failure is waiting")?
        .retry_at = Instant::now();
    Ok(())
}

/// Regression: a rotation that failed ended the adapter with the bytes it had
/// already read, and did so again at every restart.
#[test]
fn a_failed_rotation_keeps_every_byte_and_is_retried() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 5))?;
    sink.write_all(b"one\n")?;
    assert!(sink.take_warning().is_none());

    // No archive name can be allocated, whoever runs the test.
    sink.archive_sequence = u64::MAX;
    sink.write_all(b"two\n")?;
    sink.write_all(b"six\n")?;
    let notice = "immortallog: log rotation failed and will be retried: \
                  log archive sequence is exhausted\n";
    let expected = format!("one\n{notice}two\nsix\n");
    assert_eq!(fs::read_to_string(&path)?, expected);
    assert!(
        sink.take_warning()
            .is_some_and(|error| error.to_string().contains("sequence is exhausted"))
    );
    assert!(sink.take_warning().is_none(), "one failure is one report");
    assert!(sink.finish().is_err(), "the end still says it never worked");

    sink.archive_sequence = 0;
    expire_delay(&mut sink)?;
    sink.write_all(b"ten\n")?;
    assert_eq!(fs::read(&path)?, b"ten\n");
    assert_eq!(
        archive_contents(directory.path(), "api.log")?,
        [expected.into_bytes()]
    );
    sink.finish()?;
    Ok(())
}

/// Regression: in a directory that could not be written, every rotation ended
/// the adapter. The rename itself fails here, as it does for a user who may
/// write the log but not its directory.
#[test]
fn an_unwritable_directory_costs_no_output() -> Result<(), Box<dyn Error>> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 5))?;
    sink.write_all(b"one\n")?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555))?;
    let written = sink.write_all(b"two\nsix\n");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))?;
    written?;

    let contents = fs::read_to_string(&path)?;
    assert!(contents.starts_with("one\nimmortallog: log rotation failed"));
    assert!(contents.ends_with("\ntwo\nsix\n"));
    expire_delay(&mut sink)?;
    sink.write_all(b"ten\n")?;
    assert_eq!(fs::read(&path)?, b"ten\n");
    Ok(())
}

/// A retention failure comes after the new file is in place: output goes on
/// there, and the archive that was made is kept.
#[test]
fn a_retention_failure_after_the_rename_costs_no_output() -> Result<(), Box<dyn Error>> {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 1))?;
    sink.write_all(b"one\n")?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o311))?;
    let written = sink.write_all(b"two\n");
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755))?;
    written?;
    assert!(sink.take_warning().is_some());
    assert!(fs::read_to_string(&path)?.ends_with("two\n"));
    Ok(())
}

/// Regression: after logrotate or an operator renamed or removed the file,
/// output went on into the old one, and the next rotation failed.
#[test]
fn a_renamed_removed_or_truncated_file_is_followed() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let moved = directory.path().join("api.log.1");
    let mut sink = RotatingFile::open(&path, sized(8, 5))?;
    sink.write_all(b"one\n")?;
    fs::rename(&path, &moved)?;
    sink.write_all(b"two\n")?;
    assert_eq!(fs::read(&moved)?, b"one\n");
    assert_eq!(fs::read(&path)?, b"two\n");

    fs::remove_file(&path)?;
    sink.write_all(b"six\n")?;
    assert_eq!(fs::read(&path)?, b"six\n");

    fs::write(&path, b"")?;
    sink.write_all(b"1234567\n")?;
    assert_eq!(fs::read(&path)?, b"1234567\n");
    assert!(archives(&path)?.is_empty(), "the length was learned again");
    sink.finish()?;
    Ok(())
}

/// Regression: an adapter kept writing into the archive another one had made
/// of their shared file, and retention then deleted that output.
#[test]
fn two_adapters_on_one_file_lose_nothing() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut quiet = RotatingFile::open(&path, sized(8, 1))?;
    let mut busy = RotatingFile::open(&path, sized(8, 1))?;
    for _ in 0..8 {
        busy.write_all(b"busy...\n")?;
    }
    quiet.write_all(b"quiet\n")?;
    assert_eq!(fs::read(&path)?, b"quiet\n");
    Ok(())
}

/// Regression: archives made while the clock was ahead sorted after every new
/// one, so retention deleted each new archive at once and kept the old.
#[test]
fn a_clock_that_stepped_back_does_not_cost_the_newest_archive() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let future = directory.path().join("api.log.@9000000000000000000.1.1");
    fs::write(&future, b"old\n")?;
    let mut sink = RotatingFile::open(&path, sized(4, 2))?;
    for line in [b"one\n", b"two\n", b"six\n"] {
        sink.write_all(line)?;
    }
    assert!(!future.exists());
    assert_eq!(
        archive_contents(directory.path(), "api.log")?,
        [b"one\n".to_vec(), b"two\n".to_vec()]
    );
    Ok(())
}

/// Regression: the link itself was renamed, and new output went to a plain
/// file beside it instead of where the link pointed.
#[test]
fn rotation_keeps_a_symlinked_destination() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let data = directory.path().join("data");
    fs::create_dir(&data)?;
    let link = directory.path().join("api.log");
    symlink(data.join("real.log"), &link)?;
    let mut sink = RotatingFile::open(&link, sized(4, 5))?;
    sink.write_all(b"one\ntwo\n")?;

    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(fs::read(data.join("real.log"))?, b"two\n");
    let found = archives(&link)?;
    assert_eq!(found.len(), 1);
    assert!(
        found
            .iter()
            .all(|archive| archive.path().parent().and_then(Path::file_name)
                == Some("data".as_ref()))
    );
    Ok(())
}

/// Regression: one read larger than the limit was written whole, and a read
/// that ended inside a line could leave its halves in two files.
#[test]
fn files_hold_whole_lines_within_the_limit() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(10, 50))?;
    sink.write_all(b"1\n22\n333\n4444\n55555\n")?;
    sink.write_all(b"half")?;
    sink.write_all(b" line\n")?;
    sink.write_all(b"longer than any file may be\n")?;
    sink.write_all(b"end\n")?;

    let mut files = archive_contents(directory.path(), "api.log")?;
    files.push(fs::read(&path)?);
    assert_eq!(
        files,
        [
            b"1\n22\n333\n".to_vec(),
            b"4444\n".to_vec(),
            b"55555\nhalf line\n".to_vec(),
            b"longer than any file may be\n".to_vec(),
            b"end\n".to_vec(),
        ]
    );
    Ok(())
}

#[test]
fn a_stream_without_line_ends_is_still_bounded() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(1024, 50))?;
    let chunk = vec![b'x'; 16 * 1024];
    for _ in 0..16 {
        sink.write_all(&chunk)?;
    }
    let found = archives(&path)?;
    assert!(found.len() >= 3);
    assert!(
        found
            .iter()
            .all(|archive| archive.byte_length() <= 66 * 1024)
    );
    Ok(())
}

#[test]
fn a_name_with_no_room_for_archives_is_refused() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let longest = directory.path().join("x".repeat(MAX_ROTATED_NAME_BYTES));
    let mut sink = RotatingFile::open(&longest, sized(1, 5))?;
    sink.write_all(b"a\nb\n")?;
    assert!(sink.take_warning().is_none());

    let longer = directory
        .path()
        .join("x".repeat(MAX_ROTATED_NAME_BYTES + 1));
    assert!(RotatingFile::open(&longer, sized(1, 5)).is_err());
    assert!(RotatingFile::open(&longer, RotationPolicy::default()).is_ok());

    let link = directory.path().join("short.log");
    symlink(&longer, &link)?;
    assert!(
        RotatingFile::open(&link, sized(1, 5)).is_err(),
        "the name that counts is the one the link leads to"
    );
    Ok(())
}

/// Regression: age was looked at only when a read happened to end with a line.
/// A writer that puts the line end first never did, and its file grew for ever.
#[test]
fn age_rotates_a_stream_whose_reads_never_end_a_line() -> Result<(), Box<dyn Error>> {
    for max_bytes in [None, Some(1 << 20)] {
        let directory = TestDirectory::new("logging")?;
        let path = directory.path().join("api.log");
        let policy = RotationPolicy {
            max_bytes,
            max_age: Some(Duration::from_hours(1)),
            keep: Some(5),
            ..RotationPolicy::default()
        };
        let mut sink = RotatingFile::open(&path, policy)?;
        sink.write_all(b"\none")?;
        sink.write_all(b"\ntwo")?;
        assert!(archives(&path)?.is_empty(), "it is not due yet");

        sink.age = FileAge::since(SystemTime::UNIX_EPOCH);
        sink.write_all(b"\nthree")?;
        assert_eq!(
            archive_contents(directory.path(), "api.log")?,
            [b"\none\ntwo\n".to_vec()]
        );
        assert_eq!(fs::read(&path)?, b"three");
    }
    Ok(())
}

/// A stream without any line end is rotated by age too, once the open line is
/// long enough to be cut.
#[test]
fn age_rotates_a_stream_without_line_ends() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let policy = RotationPolicy {
        max_age: Some(Duration::from_hours(1)),
        keep: Some(5),
        ..RotationPolicy::default()
    };
    let mut sink = RotatingFile::open(&path, policy)?;
    let block = vec![b'x'; 40 * 1024];
    sink.write_all(&block)?;
    sink.age = FileAge::since(SystemTime::UNIX_EPOCH);
    sink.write_all(&block)?;
    assert!(archives(&path)?.is_empty());
    sink.write_all(&block)?;
    assert_eq!(archives(&path)?.len(), 1);
    assert_eq!(fs::read(&path)?, block);
    Ok(())
}

/// Regression: what a full disk refused was dropped with the adapter. The rest
/// of a write is now kept, neither repeated nor skipped.
#[test]
fn a_full_disk_leaves_exactly_the_unwritten_rest() -> Result<(), Box<dyn Error>> {
    let mut written = Vec::new();
    let mut rest: &[u8] = b"0123456789";
    let attempts = [
        Ok(4),
        Err(io::ErrorKind::StorageFull.into()),
        Err(io::ErrorKind::Interrupted.into()),
        Ok(1),
        Err(io::ErrorKind::QuotaExceeded.into()),
        Ok(5),
    ];
    let mut waits = 0;
    for attempt in attempts {
        let accepted = *attempt.as_ref().unwrap_or(&0);
        written.extend_from_slice(rest.get(..accepted).ok_or("attempt is too long")?);
        match remaining(rest, attempt)? {
            Progress::Wrote(left) => rest = left,
            Progress::Full(_) => waits += 1,
        }
    }
    assert_eq!(
        (written.as_slice(), rest.len(), waits),
        (&b"0123456789"[..], 0, 2)
    );
    assert!(remaining(b"x", Err(io::ErrorKind::BrokenPipe.into())).is_err());
    assert!(remaining(b"x", Ok(0)).is_err());
    Ok(())
}

/// Regression: with the log file removed and its path unusable, output went to
/// the removed file and was lost without an error.
#[test]
fn a_removed_file_gets_no_output_until_its_path_is_usable() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, RotationPolicy::default())?;
    sink.write_all(b"first\n")?;
    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    sink.follow_live_file();
    assert!(sink.unreachable);

    std::thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let writer = scope.spawn(move || sink.write_all(b"second\n"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!writer.is_finished(), "nothing would keep the line yet");
        fs::remove_dir(&path)?;
        writer.join().map_err(|_| "the writer panicked")??;
        assert_eq!(fs::read(&path)?, b"second\n");
        Ok(())
    })
}

/// Regression: only the link's own name was checked while its target did not
/// exist yet, so a log that could never be rotated was accepted.
#[test]
fn a_dangling_link_to_a_name_too_long_to_rotate_is_refused() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let link = directory.path().join("api.log");
    std::os::unix::fs::symlink("x".repeat(MAX_ROTATED_NAME_BYTES + 1), &link)?;
    let policy = RotationPolicy {
        max_bytes: Some(1),
        ..RotationPolicy::default()
    };
    assert!(RotatingFile::open(&link, policy).is_err());
    Ok(())
}

/// Regression: without the file a link leads to, its archives were looked for
/// beside the link and none was listed.
#[test]
fn archives_behind_a_dangling_link_are_found() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let logs = directory.path().join("logs");
    fs::create_dir(&logs)?;
    let link = directory.path().join("api.log");
    symlink("logs/real.log", &link)?;
    let mut sink = RotatingFile::open(&link, sized(4, 5))?;
    sink.write_all(b"one\ntwo\n")?;
    fs::remove_file(logs.join("real.log"))?;
    assert_eq!(archives(&link)?.len(), 1);
    Ok(())
}

/// Regression: after the file with the note was renamed away, the next failure
/// left no trace in the new one.
#[test]
fn a_new_file_gets_its_own_failure_note() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 5))?;
    sink.defer(Step::Cleanup, &io::Error::other("test"));
    sink.note_failure()?;
    fs::rename(&path, directory.path().join("moved"))?;
    sink.write_all(b"a\n")?;
    sink.defer(Step::Rotation, &io::Error::other("test"));
    sink.note_failure()?;
    assert!(fs::read_to_string(&path)?.contains("log rotation failed"));
    assert_eq!(sink.bytes_written, fs::metadata(&path)?.len());
    Ok(())
}

/// Regression: one archive that could not be removed kept all the others, and
/// the directory grew for ever.
#[test]
fn an_archive_that_cannot_be_removed_does_not_keep_the_others() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(2, 9))?;
    sink.write_all(b"1\n2\n3\n4\n5\n")?;
    let all = archives(&path)?;
    assert_eq!(all.len(), 4);
    let stuck = all.first().ok_or("no archive")?.path().to_owned();
    let pruned = prune(&all, sized(2, 1), |archive| {
        if archive == stuck {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        fs::remove_file(archive)
    });
    assert!(pruned.is_err(), "the failure is still reported");
    let left: Vec<_> = archives(&path)?
        .iter()
        .map(|archive| archive.path().to_owned())
        .collect();
    let newest = all.last().ok_or("no archive")?.path().to_owned();
    assert_eq!(left, [stuck, newest]);
    Ok(())
}

/// Regression: a cleanup that failed after a complete rotation held the next
/// rotation back, and the file outgrew its limit.
#[test]
fn a_failed_cleanup_does_not_delay_the_next_rotation() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 5))?;
    sink.defer(Step::Cleanup, &io::Error::other("test"));
    sink.write_all(b"one\ntwo\n")?;
    assert_eq!(archives(&path)?.len(), 1);
    sink.finish()?;
    Ok(())
}

/// Regression: a chain of as many links as the system follows worked only
/// while the file at its end existed.
#[test]
fn the_longest_chain_of_links_may_dangle() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let link = |number: usize| directory.path().join(format!("link{number}"));
    symlink("missing.log", link(1))?;
    let most = crate::platform::MAX_SYMBOLIC_LINKS;
    for number in 2..=most + 1 {
        symlink(format!("link{}", number - 1), link(number))?;
    }
    assert_eq!(
        super::super::resolve_link(&link(most))?,
        directory.path().join("missing.log")
    );
    assert!(super::super::resolve_link(&link(most + 1)).is_err());
    Ok(())
}

/// Regression: while an archive could not be removed, every new file began with
/// the same note, which took the room of the service's own lines.
#[test]
fn a_lasting_cleanup_failure_is_noted_in_one_file() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let path = directory.path().join("api.log");
    let mut sink = RotatingFile::open(&path, sized(4, 9))?;
    let failure = || io::Error::other("test");
    let notes = |sink: &RotatingFile| -> io::Result<usize> {
        Ok(fs::read_to_string(sink.path())?
            .matches("immortallog:")
            .count())
    };
    for _ in 0..3 {
        // Each time a new file is in place and the cleanup failed again.
        assert!(sink.finish_rotation(Err(failure())).is_err());
        sink.defer(Step::Cleanup, &failure());
        sink.note_failure()?;
    }
    assert_eq!(notes(&sink)?, 1);
    // The rotation itself failing is news, once in each file.
    sink.defer(Step::Rotation, &failure());
    sink.note_failure()?;
    sink.note_failure()?;
    assert_eq!(notes(&sink)?, 2);
    assert!(sink.finish_rotation(Err(failure())).is_err());
    sink.defer(Step::Rotation, &failure());
    sink.note_failure()?;
    assert_eq!(notes(&sink)?, 3);
    // A cleanup that worked makes the next failure news again.
    for expected in [4, 5] {
        sink.finish_rotation(Ok(())).map_err(|error| error.1)?;
        for _ in 0..2 {
            sink.defer(Step::Cleanup, &failure());
            sink.note_failure()?;
        }
        assert_eq!(notes(&sink)?, expected);
    }
    Ok(())
}

/// Regression: a rotation that could not create its new file renamed the old one
/// back over what another adapter had written there meanwhile.
#[test]
fn a_rotation_taken_back_replaces_no_file() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("logging")?;
    let (live, archive) = (
        directory.path().join("api.log"),
        directory.path().join("archive"),
    );
    fs::write(&archive, "first\n")?;
    put_back(&archive, &live)?;
    assert_eq!(fs::read(&live)?, b"first\n");
    assert!(!archive.exists());

    fs::rename(&live, &archive)?;
    fs::write(&live, "other\n")?;
    assert_eq!(
        put_back(&archive, &live).err().map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    assert_eq!(fs::read(&live)?, b"other\n");
    assert_eq!(fs::read(&archive)?, b"first\n");
    Ok(())
}
