#![forbid(unsafe_code)]
#![allow(clippy::panic_in_result_fn)]
//! Read-only Git inspection acceptance tests.

use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::fs;
use std::path::{Path, PathBuf};

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{Error, GitBackend};

type FileState = Vec<(PathBuf, Vec<u8>)>;

fn file_state(root: &Path) -> Result<FileState, Box<dyn StdError>> {
    fn visit(
        root: &Path,
        path: &Path,
        files: &mut Vec<(PathBuf, Vec<u8>)>,
    ) -> Result<(), Box<dyn StdError>> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                visit(root, &path, files)?;
            } else if file_type.is_file() {
                files.push((path.strip_prefix(root)?.to_owned(), fs::read(path)?));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(root, root, &mut files)?;
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn path_set<'a>(paths: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    paths.into_iter().collect()
}

#[test]
fn inspect_discovers_nested_repositories_and_peels_annotated_tags() -> Result<(), Box<dyn StdError>>
{
    let repository = GitRepository::new()?;
    repository.write_file("node", b"file\n")?;
    repository.write_file("nested/keep.txt", b"keep\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;

    repository.remove_file("node")?;
    repository.write_file("node/child", b"child\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    repository.git(&["tag", "-a", "target-tag", "-m", "tag", &target])?;

    let before = file_state(repository.path())?;
    let nested = repository.path().join("nested");
    let snapshot = GitBackend::open(nested)?.inspect("target-tag", "auto")?;
    let after = file_state(repository.path())?;

    assert_eq!(before, after, "inspection must not modify repository files");
    assert_eq!(
        snapshot.target, target,
        "annotated target tag must be peeled"
    );
    assert_eq!(
        snapshot.base, base,
        "auto base must select the target parent"
    );
    assert_eq!(snapshot.head.as_deref(), Some(target.as_str()));
    assert_eq!(snapshot.branch.as_deref(), Some("refs/heads/main"));
    assert_eq!(snapshot.parent_count, 1);
    assert!(!snapshot.dirty);
    assert_eq!(snapshot.subjects, ["target", "base"]);
    assert_eq!(snapshot.renames, [] as [(String, String); 0]);
    assert_eq!(
        path_set(snapshot.changes.iter().map(|change| change.path.as_str())),
        path_set(["node", "node/child"]),
    );

    let node = snapshot
        .changes
        .iter()
        .find(|change| change.path == "node")
        .ok_or("missing file-to-directory deletion")?;
    assert!(node.before.is_some());
    assert!(node.after.is_none());
    let child = snapshot
        .changes
        .iter()
        .find(|change| change.path == "node/child")
        .ok_or("missing file-to-directory addition")?;
    assert!(child.before.is_none());
    assert!(child.after.is_some());
    assert!(
        snapshot
            .changes
            .iter()
            .all(|change| !change.path.ends_with('/') && change.path != "nested")
    );

    let git_output = repository.git(&["diff", "--name-only", &base, &target])?;
    let git_paths = git_output.lines().collect::<BTreeSet<_>>();
    assert_eq!(
        path_set(snapshot.changes.iter().map(|change| change.path.as_str())),
        git_paths,
        "reported paths must match Git for a file-to-directory change"
    );
    Ok(())
}

#[test]
fn inspect_file_to_directory_changes_match_git_paths_in_reverse() -> Result<(), Box<dyn StdError>> {
    let repository = GitRepository::new()?;
    repository.write_file("node/child", b"child\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.remove_file("node/child")?;
    fs::remove_dir(repository.path().join("node"))?;
    repository.write_file("node", b"file\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;

    let snapshot = GitBackend::open(repository.path())?.inspect(&target, &base)?;
    let git_output = repository.git(&["diff", "--name-only", &base, &target])?;
    let git_paths = git_output.lines().collect::<BTreeSet<_>>();
    assert_eq!(
        path_set(snapshot.changes.iter().map(|change| change.path.as_str())),
        git_paths,
        "reported paths must match Git for a directory-to-file change"
    );

    let node = snapshot
        .changes
        .iter()
        .find(|change| change.path == "node")
        .ok_or("missing directory-to-file addition")?;
    assert!(node.before.is_none());
    assert!(node.after.is_some());
    let child = snapshot
        .changes
        .iter()
        .find(|change| change.path == "node/child")
        .ok_or("missing directory-to-file deletion")?;
    assert!(child.before.is_some());
    assert!(child.after.is_none());
    Ok(())
}

#[test]
fn inspect_reports_rename_as_two_leaf_changes() -> Result<(), Box<dyn StdError>> {
    let repository = GitRepository::new()?;
    repository.write_file("old/name.txt", b"same bytes\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.rename("old/name.txt", "new/name.txt")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;

    let snapshot = GitBackend::open(repository.path())?.inspect(&target, &base)?;

    assert_eq!(
        snapshot.renames,
        [("old/name.txt".into(), "new/name.txt".into())]
    );
    assert_eq!(
        snapshot
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect::<Vec<_>>(),
        ["new/name.txt", "old/name.txt"],
    );
    assert!(
        snapshot
            .changes
            .iter()
            .any(|change| change.path == "old/name.txt"
                && change.before.is_some()
                && change.after.is_none())
    );
    assert!(
        snapshot
            .changes
            .iter()
            .any(|change| change.path == "new/name.txt"
                && change.before.is_none()
                && change.after.is_some())
    );
    Ok(())
}

#[test]
fn inspect_reports_dirty_worktree_index_and_untracked_without_writes()
-> Result<(), Box<dyn StdError>> {
    let repository = GitRepository::new()?;
    repository.write_file("tracked.txt", b"base\n")?;
    repository.write_file(".gitignore", b"ignored.txt\n")?;
    repository.add_all()?;
    let commit = repository.commit_at("base", 1_700_000_000)?;
    let backend = GitBackend::open(repository.path())?;

    let clean = backend.inspect(&commit, &commit)?;
    assert!(!clean.dirty);

    repository.write_file("ignored.txt", b"ignored\n")?;
    assert!(!backend.inspect(&commit, &commit)?.dirty);

    repository.write_file("tracked.txt", b"worktree\n")?;
    assert!(backend.inspect(&commit, &commit)?.dirty);

    repository.add_all()?;
    assert!(backend.inspect(&commit, &commit)?.dirty);

    repository.write_file("untracked.txt", b"untracked\n")?;
    assert!(backend.inspect(&commit, &commit)?.dirty);

    let before = file_state(repository.path())?;
    let _ = backend.inspect(&commit, &commit)?;
    let after = file_state(repository.path())?;
    assert_eq!(
        before, after,
        "inspection must leave worktree and index unchanged"
    );
    Ok(())
}

#[test]
fn inspect_errors_are_stable_and_explicit() -> Result<(), Box<dyn StdError>> {
    let repository = GitRepository::new()?;
    repository.write_file("file.txt", b"content\n")?;
    repository.add_all()?;
    let root = repository.commit_at("root", 1_700_000_000)?;
    let backend = GitBackend::open(repository.path())?;

    let root_error = backend.inspect(&root, "auto").expect_err("root auto base");
    assert_eq!(root_error.code(), "repo.root_target");
    assert_ne!(root_error.message(), "");

    let invalid = backend
        .inspect("does-not-exist", "auto")
        .expect_err("invalid target");
    assert_eq!(invalid.code(), "repo.invalid_revision");

    let range = backend.inspect("HEAD..HEAD", "auto").expect_err("range");
    assert_eq!(range.code(), "repo.invalid_range");

    let no_repository = GitBackend::open(repository.path().join("missing"))
        .err()
        .ok_or("missing repository unexpectedly opened")?;
    assert_eq!(no_repository.code(), "repo.no_repository");
    assert!(matches!(no_repository, Error::NoRepository { .. }));
    Ok(())
}
