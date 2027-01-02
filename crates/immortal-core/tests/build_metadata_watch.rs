#[path = "../build_support.rs"]
mod build_support;
#[path = "support/test_directory.rs"]
mod test_directory;

use std::{fs, io, path::PathBuf};

use crate::test_directory::TestDirectory;

#[test]
fn normal_repository_watches_head_ref_and_packed_refs() -> io::Result<()> {
    let directory = TestDirectory::new("build-metadata")?;
    let git = directory.path().join(".git");
    let reference = git.join("refs/heads/rust");
    fs::create_dir_all(
        reference.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "reference has no parent")
        })?,
    )?;
    fs::write(git.join("HEAD"), "ref: refs/heads/rust\n")?;
    fs::write(&reference, "0123456789abcdef\n")?;
    fs::write(git.join("packed-refs"), "# pack-refs\n")?;

    let paths = build_support::git_watch_paths(directory.path());
    assert!(paths.contains(&git.join("HEAD")));
    assert!(paths.contains(&reference));
    assert!(paths.contains(&git.join("packed-refs")));
    Ok(())
}

#[test]
fn linked_worktree_resolves_common_refs() -> io::Result<()> {
    let directory = TestDirectory::new("build-metadata")?;
    let workspace = directory.path().join("worktree");
    let common = directory.path().join("repository/.git");
    let git = common.join("worktrees/rust");
    let reference = common.join("refs/heads/rust");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&git)?;
    fs::create_dir_all(
        reference.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "reference has no parent")
        })?,
    )?;
    fs::write(
        workspace.join(".git"),
        format!("gitdir: {}\n", git.display()),
    )?;
    fs::write(git.join("commondir"), "../..\n")?;
    fs::write(git.join("HEAD"), "ref: refs/heads/rust\n")?;
    fs::write(&reference, "0123456789abcdef\n")?;

    let paths = build_support::git_watch_paths(&workspace);
    assert!(paths.contains(&workspace.join(".git")));
    assert!(paths.contains(&git.join("commondir")));
    assert!(paths.contains(&git.join("HEAD")));
    assert!(paths.contains(&reference));
    Ok(())
}

#[test]
fn packaged_source_without_git_metadata_has_no_watch_paths() -> io::Result<()> {
    let directory = TestDirectory::new("build-metadata")?;
    assert_eq!(
        build_support::git_watch_paths(directory.path()),
        Vec::<PathBuf>::new()
    );
    Ok(())
}

#[test]
fn malformed_and_oversized_git_pointers_are_bounded() -> io::Result<()> {
    let directory = TestDirectory::new("build-metadata")?;
    let marker = directory.path().join(".git");
    fs::write(&marker, "not-a-git-pointer\nsecond-line\n")?;
    let malformed_paths = build_support::git_watch_paths(directory.path());
    assert_eq!(malformed_paths.first(), Some(&marker));
    assert_eq!(malformed_paths.len(), 1);

    fs::write(&marker, vec![b'x'; 4_097])?;
    let oversized_paths = build_support::git_watch_paths(directory.path());
    assert_eq!(oversized_paths.first(), Some(&marker));
    assert_eq!(oversized_paths.len(), 1);
    Ok(())
}
