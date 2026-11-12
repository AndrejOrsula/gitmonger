#![forbid(unsafe_code)]

//! bounded hunk tree writes.

use std::error::Error as StdError;
use std::fs;
use std::path::Path;
use std::process::Stdio;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{HunkEdit, Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

fn fixture_with_hunk_changes() -> Result<(GitRepository, String, String)> {
    let repository = GitRepository::new()?;
    repository.write_file("src/lib.rs", b"pub fn first() {}\npub fn second() {}\n")?;
    repository.write_file("keep.txt", b"unassigned base content\n")?;
    repository.write_file("delete.txt", b"remove me\n")?;
    repository.write_file("run.sh", b"#!/bin/sh\necho base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: base", 1_700_000_000)?;

    repository.write_file(
        "src/lib.rs",
        b"pub fn first() { 1 }\npub fn second() { 2 }\n",
    )?;
    repository.remove_file("delete.txt")?;
    repository.write_file("added.txt", b"target addition\n")?;
    repository.write_file("run.sh", b"#!/bin/sh\necho target\n")?;
    repository.set_executable("run.sh")?;
    repository.add_all()?;
    let target = repository.commit_at("fixture: target", 1_700_000_001)?;
    Ok((repository, base, target))
}

fn run_with_index(repository: &GitRepository, index: &Path, args: &[String]) -> Result<String> {
    let output = repository
        .command()
        .env("GIT_INDEX_FILE", index)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed with {}: {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn hash_blob(repository: &GitRepository, bytes: &[u8]) -> Result<String> {
    use std::io::Write as _;

    let mut child = repository
        .command()
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("git hash-object stdin was unavailable".into());
    };
    stdin.write_all(bytes)?;
    drop(stdin);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "git hash-object failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn oracle_tree(
    repository: &GitRepository,
    base_tree: &str,
    updates: &[(&str, u32, &[u8])],
    deletes: &[&str],
) -> Result<String> {
    let directory = tempfile::tempdir()?;
    let index = directory.path().join("index");
    run_with_index(
        repository,
        &index,
        &["read-tree".to_owned(), base_tree.to_owned()],
    )?;
    for (path, mode, bytes) in updates {
        let blob = hash_blob(repository, bytes)?;
        let cacheinfo = format!("{mode:o},{blob},{path}");
        run_with_index(
            repository,
            &index,
            &[
                "update-index".to_owned(),
                "--add".to_owned(),
                "--cacheinfo".to_owned(),
                cacheinfo,
            ],
        )?;
    }
    for path in deletes {
        run_with_index(
            repository,
            &index,
            &[
                "update-index".to_owned(),
                "--remove".to_owned(),
                (*path).to_owned(),
            ],
        )?;
    }
    run_with_index(repository, &index, &["write-tree".to_owned()])
}

fn tree_entry(repository: &GitRepository, tree: &str, path: &str) -> Result<Option<(u32, String)>> {
    let output = repository.git(&["ls-tree", "-r", tree, "--", path])?;
    let Some(line) = output.lines().next() else {
        return Ok(None);
    };
    let mut fields = line.split_whitespace();
    let mode = u32::from_str_radix(fields.next().ok_or("ls-tree mode missing")?, 8)?;
    let _kind = fields.next().ok_or("ls-tree object kind missing")?;
    let oid = fields.next().ok_or("ls-tree object id missing")?.to_owned();
    Ok(Some((mode, oid)))
}

#[test]
fn memory_and_persistent_hunk_trees_match_hash_oracle_without_refs_or_index_writes() {
    let result = (|| -> Result {
        let (repository, base, target) = fixture_with_hunk_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let first = b"pub fn first() { 1 }\npub fn second() {}\n".to_vec();
        let paths = vec!["added.txt".to_owned()];
        let hunks = vec![HunkEdit {
            path: "src/lib.rs".to_owned(),
            mode: 0o100_644,
            bytes: Some(first.clone()),
        }];
        let original_head = repository.head_oid()?;
        let original_index = fs::read(repository.path().join(".git/index"))?;

        // The Git oracle writes its tree and blobs, so it runs in a twin of
        // the fixture: the repository under test must receive the expected
        // objects from the persistent writer alone.
        let (oracle_repository, _, _) = fixture_with_hunk_changes()?;
        let expected = oracle_tree(
            &oracle_repository,
            &base_tree,
            &[
                ("added.txt", 0o100_644, b"target addition\n"),
                ("src/lib.rs", 0o100_644, first.as_slice()),
            ],
            &[],
        )?;
        let object = format!("{expected}^{{tree}}");

        let mut memory = Writer::open(repository.path(), Storage::Memory)?;
        let memory_tree = memory.build_tree_with_hunks(&base_tree, &target_tree, &paths, &hunks)?;
        assert_eq!(memory_tree, expected);
        let (_, memory_blob) = tree_entry(&oracle_repository, &expected, "src/lib.rs")?
            .ok_or("memory hunk blob missing")?;
        assert_eq!(memory.read_blob(&memory_blob)?, first);
        assert!(
            repository.git(&["cat-file", "-e", &object]).is_err(),
            "the expected tree exists before the persistent write"
        );

        let mut persistent = Writer::open(repository.path(), Storage::Persistent)?;
        let persistent_tree =
            persistent.build_tree_with_hunks(&base_tree, &target_tree, &paths, &hunks)?;
        assert_eq!(persistent_tree, expected);
        repository.git(&["cat-file", "-e", &object])?;
        assert_eq!(repository.head_oid()?, original_head);
        assert_eq!(
            fs::read(repository.path().join(".git/index"))?,
            original_index
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn hunk_add_delete_and_executable_mode_reconstruct_target() {
    let result = (|| -> Result {
        let (repository, base, target) = fixture_with_hunk_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let tree = writer.build_tree_with_hunks(
            &base_tree,
            &target_tree,
            &["src/lib.rs".to_owned()],
            &[
                HunkEdit {
                    path: "added.txt".to_owned(),
                    mode: 0o100_644,
                    bytes: Some(b"target addition\n".to_vec()),
                },
                HunkEdit {
                    path: "delete.txt".to_owned(),
                    mode: 0o100_644,
                    bytes: None,
                },
                HunkEdit {
                    path: "run.sh".to_owned(),
                    mode: 0o100_755,
                    bytes: Some(b"#!/bin/sh\necho target\n".to_vec()),
                },
            ],
        )?;
        assert_eq!(tree, target_tree);
        assert_eq!(
            tree_entry(&repository, &tree, "run.sh")?.map(|entry| entry.0),
            Some(0o100_755)
        );
        assert_eq!(tree_entry(&repository, &tree, "delete.txt")?, None);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn hunk_path_conflicts_do_not_overwrite_unassigned_content() {
    let result = (|| -> Result {
        let (repository, base, target) = fixture_with_hunk_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;

        let error = writer
            .build_tree_with_hunks(
                &base_tree,
                &target_tree,
                &["src/lib.rs".to_owned()],
                &[HunkEdit {
                    path: "src/lib.rs".to_owned(),
                    mode: 0o100_644,
                    bytes: Some(b"invented\n".to_vec()),
                }],
            )
            .expect_err("hunk and whole-path edits must not overlap");
        assert_eq!(error.code(), "replay.path_conflict");

        let error = writer
            .build_tree_with_hunks(
                &base_tree,
                &target_tree,
                &[],
                &[
                    HunkEdit {
                        path: "src/lib.rs".to_owned(),
                        mode: 0o100_644,
                        bytes: Some(b"one\n".to_vec()),
                    },
                    HunkEdit {
                        path: "src/lib.rs".to_owned(),
                        mode: 0o100_644,
                        bytes: Some(b"two\n".to_vec()),
                    },
                ],
            )
            .expect_err("duplicate hunk paths must not overwrite one another");
        assert_eq!(error.code(), "replay.path_conflict");

        let conflict_repository = GitRepository::new()?;
        conflict_repository.write_file("node", b"blob ancestor\n")?;
        conflict_repository.add_all()?;
        let conflict_base = conflict_repository.commit_at("base", 1_700_000_000)?;
        conflict_repository.write_file("node", b"target blob\n")?;
        conflict_repository.add_all()?;
        let conflict_target = conflict_repository.commit_at("target", 1_700_000_001)?;
        let conflict_base_tree = conflict_repository.tree_oid(&conflict_base)?;
        let conflict_target_tree = conflict_repository.tree_oid(&conflict_target)?;
        let mut conflict_writer = Writer::open(conflict_repository.path(), Storage::Memory)?;
        let error = conflict_writer
            .build_tree_with_hunks(
                &conflict_base_tree,
                &conflict_target_tree,
                &[],
                &[HunkEdit {
                    path: "node/child".to_owned(),
                    mode: 0o100_644,
                    bytes: Some(b"must not clobber node\n".to_vec()),
                }],
            )
            .expect_err("blob ancestors must reject nested hunk writes");
        assert_eq!(error.code(), "replay.path_conflict");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
