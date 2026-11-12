#![forbid(unsafe_code)]

//! object and reference writing checks.

use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::process::{Command, Stdio};

use gitmonger_fixtures::{GitRepository, skip_without_host_tool};
use gitmonger_vcs::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, RefEdit, SignMode, Storage, VcsBackend,
    Writer,
};
use tempfile::{NamedTempFile, TempDir, tempdir};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

/// The commit-object size the writer's own reads accept.
const COMMIT_LIMIT: u64 = 16 * 1024 * 1024;
/// The remote-tracking references one publication check lists.
const REMOTE_REF_LIMIT: usize = 65_536;
/// The tree-object size replay loads.
const TREE_LIMIT: u64 = 16 * 1024 * 1024;
/// The paths, and bytes of path text, one replay tree build accepts.
const REPLAY_PATH_LIMIT: usize = 1_000_000;
const REPLAY_PATH_BYTES: usize = 64 * 1024 * 1024;

fn fixture_with_file_changes() -> Result<(GitRepository, String, String)> {
    let repository = GitRepository::new()?;
    repository.write_file("keep.txt", b"keep\n")?;
    repository.write_file("changed.txt", b"base\n")?;
    repository.write_file("deleted.txt", b"gone\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("changed.txt", b"target\n")?;
    repository.remove_file("deleted.txt")?;
    repository.write_file("added.txt", b"added\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    Ok((repository, base, target))
}

fn configure_ssh_signer(repository: &GitRepository) -> Result<TempDir> {
    let home = tempdir()?;
    let private_key = home.path().join("signing-key");
    let private_key_text = private_key
        .to_str()
        .ok_or("signing-key path is not UTF-8")?;
    let output = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "gitmonger writer",
            "-f",
            private_key_text,
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let public_key = fs::read_to_string(private_key.with_extension("pub"))?;
    let allowed_signers = home.path().join("allowed-signers");
    fs::write(
        &allowed_signers,
        format!("fixture@gitmonger.invalid namespaces=\"git\" {public_key}"),
    )?;
    let allowed_signers_text = allowed_signers
        .to_str()
        .ok_or("allowed-signers path is not UTF-8")?;
    repository.git(&["config", "gpg.format", "ssh"])?;
    repository.git(&["config", "user.signingKey", private_key_text])?;
    repository.git(&["config", "gpg.ssh.allowedSignersFile", allowed_signers_text])?;
    repository.git(&["config", "commit.gpgSign", "true"])?;
    Ok(home)
}

fn object_size(repository: &GitRepository, oid: &str) -> Result<u64> {
    Ok(repository.git(&["cat-file", "-s", oid])?.trim().parse()?)
}

fn object_ids(repository: &GitRepository) -> Result<BTreeSet<String>> {
    Ok(repository
        .git(&[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ])?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Return a newline-terminated message that makes a commit `bytes` long, given
/// a `probe`-byte commit with the same headers and `probe_message`.
fn sized_message(bytes: u64, probe: u64, probe_message: &str) -> Result<String> {
    let headers = probe
        .checked_sub(u64::try_from(probe_message.len())?)
        .ok_or("probe commit is shorter than its message")?;
    let length = usize::try_from(
        bytes
            .checked_sub(headers)
            .ok_or("headers exceed the size")?,
    )?;
    let mut message = "x".repeat(length.checked_sub(1).ok_or("message would be empty")?);
    message.push('\n');
    Ok(message)
}

/// Write a commit object with Git, bypassing the writer's size checks.
fn write_raw_commit(
    repository: &GitRepository,
    tree: &str,
    parent: &str,
    message: &str,
) -> Result<String> {
    let identity = "Fixture Author <fixture@example.invalid> 1700000000 +0000";
    let file = NamedTempFile::new()?;
    fs::write(
        file.path(),
        format!(
            "tree {tree}\nparent {parent}\nauthor {identity}\ncommitter {identity}\n\n{message}"
        ),
    )?;
    let path = file.path().to_str().ok_or("raw commit path is not UTF-8")?;
    Ok(repository
        .git(&["hash-object", "-t", "commit", "-w", path])?
        .trim()
        .to_owned())
}

fn signed_spec(source: &CommitRecord, sign: SignMode) -> CommitSpec {
    CommitSpec {
        tree: source.tree.clone(),
        parents: vec![source.oid.clone()],
        author: source.author.clone(),
        committer: source.committer.clone(),
        message: "writer: signed payload\n".to_owned(),
        extra_headers: Vec::new(),
        sign,
    }
}

#[test]
fn unsigned_overlay_and_persistent_writes_match_target_tree() {
    let result = (|| -> Result {
        let (repository, base, target) = fixture_with_file_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let paths = [
            "added.txt".to_owned(),
            "changed.txt".to_owned(),
            "deleted.txt".to_owned(),
        ];

        let mut memory = Writer::open(repository.path(), Storage::Memory)?;
        let overlay_tree = memory.build_tree(&base_tree, &target_tree, &paths)?;
        assert_eq!(overlay_tree, target_tree);
        assert_eq!(memory.read_tree(&overlay_tree)?.len(), 3);
        let changed_blob = memory
            .read_tree(&overlay_tree)?
            .into_iter()
            .find(|(name, _)| name == "changed.txt")
            .ok_or("changed blob missing")?
            .1
            .oid;
        assert_eq!(memory.read_blob(&changed_blob)?, b"target\n");

        // The full selection rebuilds the fixture's existing target tree, so
        // finding that tree proves nothing. A partial selection gives a tree
        // no commit holds: absent after the memory build, present after the
        // persistent one.
        let partial = ["added.txt".to_owned()];
        let exists = |tree: &str| {
            repository
                .git(&["cat-file", "-e", &format!("{tree}^{{tree}}")])
                .is_ok()
        };
        let memory_partial = memory.build_tree(&base_tree, &target_tree, &partial)?;
        assert!(!exists(&memory_partial), "memory storage wrote a tree");

        let mut persistent = Writer::open(repository.path(), Storage::Persistent)?;
        let persistent_tree = persistent.build_tree(&base_tree, &target_tree, &paths)?;
        assert_eq!(persistent_tree, target_tree);
        let persistent_partial = persistent.build_tree(&base_tree, &target_tree, &partial)?;
        assert_eq!(persistent_partial, memory_partial);
        assert!(
            exists(&persistent_partial),
            "persistent storage did not write the tree"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn file_directory_replacement_rejects_unassigned_content() {
    let result = (|| -> Result {
        let repository = GitRepository::new()?;
        repository.write_file("node/keep.txt", b"keep\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("node/keep.txt")?;
        fs::remove_dir(repository.path().join("node"))?;
        repository.write_file("node", b"file\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = writer
            .build_tree(&base_tree, &target_tree, &["node".to_owned()])
            .expect_err("directory replacement must not drop an unassigned leaf");
        assert_eq!(error.code(), "replay.path_conflict");
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        assert_eq!(
            writer.build_tree(
                &base_tree,
                &target_tree,
                &["node".to_owned(), "node/keep.txt".to_owned()],
            )?,
            target_tree
        );

        let reverse = GitRepository::new()?;
        reverse.write_file("node", b"file\n")?;
        reverse.add_all()?;
        let reverse_base = reverse.commit_at("base", 1_700_000_000)?;
        reverse.remove_file("node")?;
        reverse.write_file("node/keep.txt", b"keep\n")?;
        reverse.write_file("node/unassigned.txt", b"unassigned\n")?;
        reverse.add_all()?;
        let reverse_target = reverse.commit_at("target", 1_700_000_001)?;
        let reverse_base_tree = reverse.tree_oid(&reverse_base)?;
        let reverse_target_tree = reverse.tree_oid(&reverse_target)?;
        let mut writer = Writer::open(reverse.path(), Storage::Memory)?;
        let error = writer
            .build_tree(
                &reverse_base_tree,
                &reverse_target_tree,
                &["node".to_owned(), "node/keep.txt".to_owned()],
            )
            .expect_err("directory replacement must not omit an unassigned target leaf");
        assert_eq!(error.code(), "replay.path_conflict");
        assert_eq!(
            writer.build_tree(
                &reverse_base_tree,
                &reverse_target_tree,
                &[
                    "node".to_owned(),
                    "node/keep.txt".to_owned(),
                    "node/unassigned.txt".to_owned(),
                ],
            )?,
            reverse_target_tree
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn refs_use_compare_and_swap_and_memory_rejects_edits() {
    let result = (|| -> Result {
        let (repository, base, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let name = "refs/gitmonger/test".to_owned();
        writer.edit_refs(
            &[RefEdit {
                name: name.clone(),
                expected: None,
                new: Some(base.clone()),
            }],
            &writer.runner()?,
        )?;
        assert_eq!(writer.ref_value(&name)?.as_deref(), Some(base.as_str()));

        let stale = writer.edit_refs(
            &[RefEdit {
                name: name.clone(),
                expected: Some(target.clone()),
                new: Some(target.clone()),
            }],
            &writer.runner()?,
        );
        assert_eq!(
            stale.expect_err("stale CAS must fail").code(),
            "repo.ref_prepare"
        );

        writer.edit_refs(
            &[RefEdit {
                name: name.clone(),
                expected: Some(base),
                new: None,
            }],
            &writer.runner()?,
        )?;
        assert_eq!(writer.ref_value(&name)?, None);

        let mut memory = Writer::open(repository.path(), Storage::Memory)?;
        let error = memory
            .edit_refs(
                &[RefEdit {
                    name,
                    expected: None,
                    new: Some(target),
                }],
                &memory.runner()?,
            )
            .expect_err("memory refs must never persist");
        assert_eq!(error.code(), "repo.unsupported");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn memory_commit_is_readable_by_its_full_object_id() {
    let result = (|| -> Result {
        let (repository, _base, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let source = writer.read_commit(&target)?;
        let oid = writer.commit(&CommitSpec {
            tree: source.tree.clone(),
            parents: source.parents.clone(),
            author: source.author.clone(),
            committer: source.committer.clone(),
            message: source.message.clone(),
            extra_headers: source.extra_headers.clone(),
            sign: SignMode::Off,
        })?;
        assert_eq!(writer.tree_of(&oid)?, source.tree);
        assert_eq!(writer.read_commit(&oid)?.oid, oid);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn unsigned_commit_preserves_extra_headers_and_encoding() {
    let result = (|| -> Result {
        let (repository, _base, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let source = writer.read_commit(&target)?;
        let extra_headers = vec![
            ("encoding".to_owned(), b"UTF-8".to_vec()),
            ("x-gitmonger".to_owned(), b"first\nsecond\n".to_vec()),
        ];
        let oid = writer.commit(&CommitSpec {
            tree: source.tree,
            parents: source.parents,
            author: source.author,
            committer: source.committer,
            message: source.message,
            extra_headers: extra_headers.clone(),
            sign: SignMode::Off,
        })?;
        assert_eq!(writer.read_commit(&oid)?.extra_headers, extra_headers);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn writer_signing_modes_create_readable_good_ssh_signatures() {
    if skip_without_host_tool(
        "writer_signing_modes_create_readable_good_ssh_signatures",
        &["ssh-keygen"],
    ) {
        return;
    }
    let result = (|| -> Result {
        let (repository, _base, target) = fixture_with_file_changes()?;
        let _signing_home = configure_ssh_signer(&repository)?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        assert!(writer.signing_default()?);
        let source = writer.read_commit(&target)?;

        let native = signed_spec(&source, SignMode::Native);
        let native_oid = writer.commit(&native)?;
        let native_record = writer.read_commit(&native_oid)?;
        assert_eq!(native_record.tree, native.tree);
        assert_eq!(native_record.parents, native.parents);
        assert_eq!(native_record.author, native.author);
        assert_eq!(native_record.committer, native.committer);
        assert_eq!(native_record.message, native.message);
        assert!(
            native_record
                .extra_headers
                .iter()
                .any(|(name, _)| name == "gpgsig")
        );
        assert_eq!(writer.signature_state(&native_oid)?, 'G');

        let git_binary = signed_spec(&source, SignMode::GitBinary);
        let git_binary_oid = writer.commit(&git_binary)?;
        let git_binary_record = writer.read_commit(&git_binary_oid)?;
        assert_eq!(git_binary_record.tree, git_binary.tree);
        assert_eq!(git_binary_record.parents, git_binary.parents);
        assert_eq!(git_binary_record.author, git_binary.author);
        assert_eq!(git_binary_record.committer, git_binary.committer);
        assert_eq!(git_binary_record.message, git_binary.message);
        assert!(
            git_binary_record
                .extra_headers
                .iter()
                .any(|(name, _)| name == "gpgsig")
        );
        assert_eq!(writer.signature_state(&git_binary_oid)?, 'G');
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn plan_storage_tree_contains_only_plan_blob() {
    let result = (|| -> Result {
        let (repository, base, _target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let runner = writer.runner()?;
        let oid = writer.store_plan(&base, "[meta]\ntarget = \"x\"\n", &runner)?;
        let record = writer.read_commit(&oid)?;
        let entries = writer.read_tree(&record.tree)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "plan.toml");
        assert_eq!(
            writer.read_blob(&entries[0].1.oid)?,
            b"[meta]\ntarget = \"x\"\n"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn plan_storage_writes_no_object_when_its_commit_is_refused() {
    let result = (|| -> Result {
        let (repository, base, _target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let runner = writer.runner()?;
        let probe_text = "[meta]\n";
        let probe = object_size(&repository, &writer.store_plan(&base, probe_text, &runner)?)?;
        // The plan blob and its tree fit; the commit carrying the plan as its
        // message is one byte over the limit.
        let mut text = sized_message(COMMIT_LIMIT, probe, probe_text)?;
        text.insert(0, 'x');
        let before = object_ids(&repository)?;
        let Err(error) = writer.store_plan(&base, &text, &runner) else {
            return Err("a plan commit above the limit was written".into());
        };
        assert_eq!(object_ids(&repository)?, before);
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(
            error.message(),
            format!(
                "plan commit has {} bytes; limit is {COMMIT_LIMIT} bytes",
                COMMIT_LIMIT + 1
            )
        );
        // A parent that does not resolve is refused before any write too.
        let missing = "1".repeat(base.len());
        assert!(
            writer
                .store_plan(&missing, "[meta]\nparent = \"missing\"\n", &runner)
                .is_err()
        );
        assert_eq!(object_ids(&repository)?, before);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn open_reports_missing_repository_with_stable_code() {
    let result = (|| -> Result {
        let directory = tempdir()?;
        let Err(error) = Writer::open(directory.path(), Storage::Persistent) else {
            return Err("plain directory unexpectedly opened".into());
        };
        assert_eq!(error.code(), "repo.no_repository");
        assert_ne!(error.message(), "");
        assert!(matches!(error, BackendError::Repository { .. }));
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn signing_ignores_ambient_repository_and_object_redirects() {
    if skip_without_host_tool(
        "signing_ignores_ambient_repository_and_object_redirects",
        &["ssh-keygen"],
    ) {
        return;
    }
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let _keys = configure_ssh_signer(&repository)?;
        let redirected = tempdir()?;
        let objects = redirected.path().join("objects");
        fs::create_dir(&objects)?;
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", "writer_signing_redirect_child", "--nocapture"])
            .env("GITMONGER_WRITER_TEST_REPO", repository.path())
            .env("GITMONGER_WRITER_TEST_TARGET", target)
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                repository.path().join(".git/objects"),
            )
            .env("GIT_NAMESPACE", "gitmonger-redirect-test")
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fs::read_dir(&objects)?.count(),
            0,
            "signing wrote to redirected storage"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn writer_signing_redirect_child() {
    let result: Result = (|| {
        let Some(path) = std::env::var_os("GITMONGER_WRITER_TEST_REPO") else {
            return Ok(());
        };
        let target = std::env::var("GITMONGER_WRITER_TEST_TARGET")?;
        let mut writer = Writer::open(std::path::Path::new(&path), Storage::Persistent)?;
        assert_eq!(writer.state()?.head.as_deref(), Some(target.as_str()));
        let source = writer.read_commit(&target)?;
        for mode in [SignMode::Native, SignMode::GitBinary] {
            let oid = writer.commit(&signed_spec(&source, mode))?;
            assert_eq!(writer.read_commit(&oid)?.tree, source.tree);
            assert_eq!(writer.signature_state(&oid)?, 'G');
        }
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn oversized_commit_read_returns_resource_error() {
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let tree = repository.tree_oid(&target)?;
        let oid = write_raw_commit(&repository, &tree, &target, &"x".repeat(16 * 1024 * 1024))?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let Err(error) = writer.read_commit(&oid) else {
            return Err("oversized commit was accepted".into());
        };
        assert_eq!(error.code(), "repo.resources");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn unsigned_commit_writes_stop_at_the_read_limit() {
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let source = writer.read_commit(&target)?;
        let mut spec = signed_spec(&source, SignMode::Off);
        let probe = object_size(&repository, &writer.commit(&spec)?)?;
        spec.message = sized_message(COMMIT_LIMIT, probe, &spec.message)?;
        let at_limit = writer.commit(&spec)?;
        assert_eq!(object_size(&repository, &at_limit)?, COMMIT_LIMIT);
        assert_eq!(writer.read_commit(&at_limit)?.message, spec.message);

        let before = object_ids(&repository)?;
        spec.message.insert(0, 'x');
        let Err(error) = writer.commit(&spec) else {
            return Err("a commit above the limit was written".into());
        };
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(
            error.message(),
            format!(
                "commit object has {} bytes; limit is {COMMIT_LIMIT} bytes",
                COMMIT_LIMIT + 1
            )
        );
        // Text alone above the limit is refused before a commit object is built.
        spec.message = "x".repeat(usize::try_from(COMMIT_LIMIT)? + 1);
        let Err(error) = writer.commit(&spec) else {
            return Err("oversized commit text was written".into());
        };
        assert_eq!(error.code(), "repo.resources");
        assert!(
            error
                .message()
                .starts_with("commit message, identities and headers have "),
            "{error}"
        );
        assert_eq!(object_ids(&repository)?, before);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn signed_commit_writes_count_the_signature_against_the_read_limit() {
    if skip_without_host_tool(
        "signed_commit_writes_count_the_signature_against_the_read_limit",
        &["ssh-keygen"],
    ) {
        return;
    }
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let _signing_home = configure_ssh_signer(&repository)?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let source = writer.read_commit(&target)?;
        let unsigned = signed_spec(&source, SignMode::Off);
        let unsigned_probe = object_size(&repository, &writer.commit(&unsigned)?)?;
        for mode in [SignMode::Native, SignMode::GitBinary] {
            let mut spec = signed_spec(&source, mode);
            let signed_probe = object_size(&repository, &writer.commit(&spec)?)?;
            assert!(signed_probe > unsigned_probe + 1, "{mode:?}");

            spec.message = sized_message(COMMIT_LIMIT, signed_probe, &unsigned.message)?;
            let at_limit = writer.commit(&spec)?;
            assert_eq!(
                object_size(&repository, &at_limit)?,
                COMMIT_LIMIT,
                "{mode:?}"
            );
            assert_eq!(writer.read_commit(&at_limit)?.message, spec.message);
            assert_eq!(writer.signature_state(&at_limit)?, 'G', "{mode:?}");

            // One more byte: the payload to sign fits, the signed object does not.
            spec.message.insert(0, 'x');
            let refs = repository.git(&["for-each-ref"])?;
            let before = object_ids(&repository)?;
            let Err(error) = writer.commit(&spec) else {
                return Err(format!("{mode:?} returned a signed commit above the limit").into());
            };
            assert_eq!(error.code(), "repo.resources", "{mode:?}: {error}");
            let created = object_ids(&repository)?
                .difference(&before)
                .cloned()
                .collect::<Vec<_>>();
            if mode == SignMode::Native {
                assert_eq!(
                    error.message(),
                    format!(
                        "commit object has {} bytes; limit is {COMMIT_LIMIT} bytes",
                        COMMIT_LIMIT + 1
                    )
                );
                assert_eq!(created, [] as [String; 0]);
            } else {
                // Git wrote the object; the bounded read refused it before
                // its OID was returned, so it stays unreachable.
                let [created] = created.as_slice() else {
                    return Err(format!("Git signing created {created:?}").into());
                };
                assert_eq!(object_size(&repository, created)?, COMMIT_LIMIT + 1);
                assert_eq!(
                    error.message(),
                    format!(
                        "commit or tag `{created}` has {} bytes; limit is {COMMIT_LIMIT} bytes",
                        COMMIT_LIMIT + 1
                    )
                );
            }
            assert_eq!(repository.git(&["for-each-ref"])?, refs, "{mode:?}");

            // A payload to sign above the limit never reaches a signer.
            spec.message = sized_message(COMMIT_LIMIT + 1, unsigned_probe, &unsigned.message)?;
            let before = object_ids(&repository)?;
            let Err(error) = writer.commit(&spec) else {
                return Err(format!("{mode:?} signed a payload above the limit").into());
            };
            assert_eq!(error.code(), "repo.resources", "{mode:?}: {error}");
            assert_eq!(
                error.message(),
                format!(
                    "commit payload to sign has {} bytes; limit is {COMMIT_LIMIT} bytes",
                    COMMIT_LIMIT + 1
                )
            );
            assert_eq!(object_ids(&repository)?, before, "{mode:?}");
        }
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn generic_bounded_blob_read_enforces_limit() {
    let result: Result = (|| {
        fn bounded<B: VcsBackend>(
            backend: &B,
            oid: &str,
            limit: usize,
        ) -> std::result::Result<Vec<u8>, BackendError> {
            backend.read_blob_bounded(oid, limit)
        }
        let (repository, _, target) = fixture_with_file_changes()?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let source = writer.read_commit(&target)?;
        let entry = writer
            .read_tree(&source.tree)?
            .into_iter()
            .find(|(path, _)| path == "changed.txt")
            .ok_or("missing changed.txt")?
            .1;
        assert_eq!(bounded(&writer, &entry.oid, 7)?, b"target\n");
        assert_eq!(
            bounded(&writer, &entry.oid, 6)
                .expect_err("blob too large")
                .code(),
            "repo.resources"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn bounded_ref_listing_refuses_references_beyond_limit() {
    let result: Result = (|| {
        let (repository, base, target) = fixture_with_file_changes()?;
        for (name, oid) in [
            ("refs/test/bounded/a", &base),
            ("refs/test/bounded/b", &target),
            ("refs/test/bounded/nested/c", &base),
            ("refs/test/bounded-sibling", &target),
            ("refs/test/other/d", &base),
        ] {
            repository.git(&["update-ref", name, oid])?;
        }
        let prefix = "refs/test/bounded/";
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let exact = writer.refs_bounded(prefix, 3)?;
        let names = exact
            .iter()
            .map(|value| value.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "refs/test/bounded/a",
                "refs/test/bounded/b",
                "refs/test/bounded/nested/c"
            ]
        );
        assert_eq!(exact, writer.refs(prefix)?);

        let error = writer
            .refs_bounded(prefix, 2)
            .expect_err("three refs exceed a limit of two");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains(prefix), "{error}");
        assert!(error.message().contains("more than 2 "), "{error}");
        let error = writer
            .refs_bounded(prefix, 0)
            .expect_err("any ref exceeds a limit of zero");
        assert_eq!(error.code(), "repo.resources");

        // Symbolic refs are not returned, but they still count toward the limit.
        repository.git(&["symbolic-ref", "refs/test/bounded/sym", "refs/heads/main"])?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = writer
            .refs_bounded(prefix, 3)
            .expect_err("a symbolic fourth ref exceeds a limit of three");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(writer.refs_bounded(prefix, 4)?, exact);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

fn write_loose_object(repository: &GitRepository, oid: &str, body: &[u8]) -> Result {
    let mut compressed =
        gix::zlib::stream::deflate::Write::new(Vec::new(), gix::zlib::Compression::BEST_SPEED);
    compressed.write_all(body)?;
    compressed.flush()?;
    let object_dir = repository.path().join(".git/objects").join(&oid[..2]);
    fs::create_dir_all(&object_dir)?;
    fs::write(object_dir.join(&oid[2..]), compressed.into_inner())?;
    Ok(())
}

#[test]
fn bounded_tree_read_checks_header_before_decoding() {
    let result: Result = (|| {
        let repository = GitRepository::new()?;
        let path = repository.path().join("oversized-tree");
        fs::write(&path, vec![b'x'; 4096])?;
        let oid = repository.git(&[
            "hash-object",
            "--literally",
            "-w",
            "-t",
            "tree",
            "oversized-tree",
        ])?;
        fs::remove_file(path)?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = writer
            .read_tree_bounded(oid.trim(), 1024)
            .expect_err("oversized tree must be rejected before decode");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("4096"), "{error}");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn bounded_tree_read_checks_header_before_materializing_object() {
    let result: Result = (|| {
        let repository = GitRepository::new()?;
        let oid = "0123456789012345678901234567890123456789";
        write_loose_object(&repository, oid, b"tree 16777217\0short")?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = writer
            .read_tree_bounded(oid, 1024)
            .expect_err("declared oversized tree must be rejected from its header");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("16777217"), "{error}");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn inspection_rejects_oversized_target_and_sampled_ancestor() {
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let source = writer.read_commit(&target)?;
        let mut spec = signed_spec(&source, SignMode::Off);
        let oversized = write_raw_commit(
            &repository,
            &source.tree,
            &target,
            &"x".repeat(16 * 1024 * 1024),
        )?;
        let backend = gitmonger_vcs::GitBackend::open(repository.path())?;
        let Err(error) = backend.inspect(&oversized, "auto") else {
            return Err("oversized target was accepted".into());
        };
        assert_eq!(error.code(), "repo.resources");
        spec.message = "Small child".into();
        spec.parents = vec![oversized];
        let child = writer.commit(&spec)?;
        let Err(error) = backend.inspect(&child, &target) else {
            return Err("oversized sampled ancestor was accepted".into());
        };
        assert_eq!(error.code(), "repo.resources");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn annotated_tag_depth_is_bounded_for_reads_and_inspection() {
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let mut previous = target.clone();
        for depth in 1..=64 {
            let name = format!("nested-{depth}");
            repository.git(&["tag", "-a", "-m", "nested tag", &name, &previous])?;
            previous = name;
        }
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let inspector = gitmonger_vcs::GitBackend::open(repository.path())?;
        assert_eq!(writer.read_commit(&previous)?.oid, target);
        assert_eq!(inspector.inspect(&previous, "auto")?.target, target);
        repository.git(&["tag", "-a", "-m", "one too many", "nested-65", &previous])?;
        assert_eq!(
            writer
                .read_commit("nested-65")
                .expect_err("tag limit")
                .code(),
            "repo.resources"
        );
        assert_eq!(
            inspector
                .inspect("nested-65", "auto")
                .expect_err("tag limit")
                .code(),
            "repo.resources"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

/// Run Git with `input` on stdin and return its stdout.
fn git_with_input(repository: &GitRepository, args: &[&str], input: &[u8]) -> Result<String> {
    let mut child = repository
        .command()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("git stdin was not piped")?
        .write_all(input)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Write a commit object with any number of parents through Git.
fn write_commit_with_parents(
    repository: &GitRepository,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String> {
    let identity = "Fixture Author <fixture@example.invalid> 1700000000 +0000";
    let mut body = format!("tree {tree}\n");
    for parent in parents {
        writeln!(body, "parent {parent}")?;
    }
    write!(
        body,
        "author {identity}\ncommitter {identity}\n\n{message}\n"
    )?;
    Ok(git_with_input(
        repository,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        body.as_bytes(),
    )?
    .trim()
    .to_owned())
}

#[test]
fn published_lists_exactly_the_remote_refs_that_contain_the_target() {
    let result: Result = (|| {
        let (repository, base, target) = fixture_with_file_changes()?;
        let tree = repository.tree_oid(&base)?;
        let side = write_commit_with_parents(&repository, &tree, &[&base], "side")?;
        // The first parent's history misses the target; the second has it.
        let merged = write_commit_with_parents(&repository, &tree, &[&side, &target], "merge")?;
        for (name, oid) in [
            ("refs/remotes/origin/main", &target),
            ("refs/remotes/origin/side", &side),
            ("refs/remotes/origin/merged", &merged),
            ("refs/remotes/upstream/old", &base),
        ] {
            repository.git(&["update-ref", name, oid])?;
        }
        repository.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        assert_eq!(
            writer.published(&target, "refs/heads/main")?.remote_refs,
            ["refs/remotes/origin/main", "refs/remotes/origin/merged"]
        );
        assert_eq!(
            writer.published(&base, "refs/heads/main")?.remote_refs,
            [
                "refs/remotes/origin/main",
                "refs/remotes/origin/merged",
                "refs/remotes/origin/side",
                "refs/remotes/upstream/old",
            ]
        );
        assert_eq!(
            writer.published(&merged, "refs/heads/main")?.remote_refs,
            ["refs/remotes/origin/merged"]
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn published_treats_shallow_commits_as_history_roots() {
    let result: Result = (|| {
        let (origin, base, target) = fixture_with_file_changes()?;
        let clone = GitRepository::new()?;
        let source = origin.path().to_str().ok_or("origin path is not UTF-8")?;
        clone.git(&[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            source,
            "main:refs/remotes/origin/main",
        ])?;
        // The shallow boundary's parent is absent from the clone.
        if clone.git(&["cat-file", "-e", &base]).is_ok() {
            return Err("the shallow fetch copied the base commit".into());
        }
        let tree = clone.tree_oid(&target)?;
        let local = write_commit_with_parents(&clone, &tree, &[&target], "local")?;
        let writer = Writer::open(clone.path(), Storage::Memory)?;
        assert_eq!(
            writer.published(&local, "refs/heads/main")?.remote_refs,
            [] as [String; 0]
        );
        assert_eq!(
            writer.published(&target, "refs/heads/main")?.remote_refs,
            ["refs/remotes/origin/main"]
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn published_refuses_more_remote_refs_than_the_limit() {
    let result: Result = (|| {
        let (repository, base, target) = fixture_with_file_changes()?;
        let mut input = String::new();
        for index in 0..REMOTE_REF_LIMIT {
            writeln!(input, "create refs/remotes/origin/branch-{index:05} {base}")?;
        }
        git_with_input(&repository, &["update-ref", "--stdin"], input.as_bytes())?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        assert_eq!(
            writer.published(&target, "refs/heads/main")?.remote_refs,
            [] as [String; 0]
        );
        assert_eq!(
            writer
                .published(&base, "refs/heads/main")?
                .remote_refs
                .len(),
            REMOTE_REF_LIMIT
        );

        // A symbolic reference counts toward the limit too.
        repository.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/branch-00000",
        ])?;
        let writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = writer
            .published(&target, "refs/heads/main")
            .expect_err("one reference beyond the limit must refuse");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(
            error.message(),
            format!(
                "more than {REMOTE_REF_LIMIT} references exist under `refs/remotes/`; the limit \
                 is {REMOTE_REF_LIMIT}"
            )
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn tree_builds_check_tree_headers_before_loading() {
    let result: Result = (|| {
        let (repository, base, target) = fixture_with_file_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        // A loose tree whose header declares one byte beyond the limit; its
        // body is too short to load, so only a header check can refuse it.
        let oversized = "0123456789012345678901234567890123456789";
        write_loose_object(
            &repository,
            oversized,
            format!("tree {}\0short", TREE_LIMIT + 1).as_bytes(),
        )?;
        let nested = git_with_input(
            &repository,
            &["mktree", "--missing"],
            format!("040000 tree {oversized}\tdir\n").as_bytes(),
        )?;
        let nested = nested.trim();
        let paths = ["changed.txt".to_owned()];
        let hunk = HunkEdit {
            path: "added.txt".to_owned(),
            mode: 0o100_644,
            bytes: Some(b"added\n".to_vec()),
        };
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        for (role, result) in [
            (
                "base tree",
                writer.build_tree(oversized, &target_tree, &paths),
            ),
            (
                "target tree",
                writer.build_tree(&base_tree, oversized, &paths),
            ),
            (
                "base tree",
                writer.build_tree_with_hunks(
                    oversized,
                    &target_tree,
                    &paths,
                    std::slice::from_ref(&hunk),
                ),
            ),
            (
                "target tree",
                writer.build_tree_with_hunks(
                    &base_tree,
                    oversized,
                    &paths,
                    std::slice::from_ref(&hunk),
                ),
            ),
            (
                "subtree",
                writer.build_tree(nested, &target_tree, &["dir/file.txt".to_owned()]),
            ),
        ] {
            let error = result.expect_err("an oversized tree must be refused");
            assert_eq!(error.code(), "repo.resources", "{error}");
            assert_eq!(
                error.message(),
                format!(
                    "{role} `{oversized}` has {} bytes; limit is {TREE_LIMIT} bytes",
                    TREE_LIMIT + 1
                )
            );
        }
        // A path through a blob ends the lookup without loading the blob.
        let error = writer
            .build_tree(&base_tree, &target_tree, &["keep.txt/child".to_owned()])
            .expect_err("a path below a blob conflicts");
        assert_eq!(error.code(), "replay.path_conflict", "{error}");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn tree_builds_refuse_paths_beyond_the_replay_budget() {
    let result: Result = (|| {
        let (repository, base, target) = fixture_with_file_changes()?;
        let base_tree = repository.tree_oid(&base)?;
        let target_tree = repository.tree_oid(&target)?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let count_error = format!("replay names more than {REPLAY_PATH_LIMIT} paths");
        let bytes_error = format!("replay paths exceed {REPLAY_PATH_BYTES} bytes of path text");

        let mut paths = vec!["changed.txt".to_owned(); REPLAY_PATH_LIMIT];
        let hunk = HunkEdit {
            path: "added.txt".to_owned(),
            mode: 0o100_644,
            bytes: Some(b"added\n".to_vec()),
        };
        let error = writer
            .build_tree_with_hunks(
                &base_tree,
                &target_tree,
                &paths,
                std::slice::from_ref(&hunk),
            )
            .expect_err("paths and hunk edits together exceed the count");
        assert_eq!(error.code(), "repo.resources", "{error}");
        assert_eq!(error.message(), count_error);
        paths.push("changed.txt".to_owned());
        let error = writer
            .build_tree(&base_tree, &target_tree, &paths)
            .expect_err("paths exceed the count");
        assert_eq!(error.code(), "repo.resources", "{error}");
        assert_eq!(error.message(), count_error);
        drop(paths);

        let long = vec!["a".repeat(REPLAY_PATH_BYTES + 1)];
        let error = writer
            .build_tree(&base_tree, &target_tree, &long)
            .expect_err("path text exceeds the bytes");
        assert_eq!(error.code(), "repo.resources", "{error}");
        assert_eq!(error.message(), bytes_error);
        drop(long);
        let long_hunk = HunkEdit {
            path: "a".repeat(REPLAY_PATH_BYTES),
            ..hunk
        };
        let error = writer
            .build_tree_with_hunks(
                &base_tree,
                &target_tree,
                &["b".to_owned()],
                std::slice::from_ref(&long_hunk),
            )
            .expect_err("path and hunk text together exceed the bytes");
        assert_eq!(error.code(), "repo.resources", "{error}");
        assert_eq!(error.message(), bytes_error);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn commits_drop_mixed_case_signature_headers_from_bytes_and_output() {
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let source = writer.read_commit(&target)?;
        let mut spec = signed_spec(&source, SignMode::Off);
        spec.extra_headers = vec![
            ("x-gitmonger".to_owned(), b"kept".to_vec()),
            ("GpgSig".to_owned(), b"stale".to_vec()),
            // Larger than a commit object may be: dropped headers do not count.
            (
                "GPGSIG-SHA256".to_owned(),
                vec![b'x'; usize::try_from(COMMIT_LIMIT)? + 1],
            ),
        ];
        let oid = writer.commit(&spec)?;
        assert_eq!(
            writer.read_commit(&oid)?.extra_headers,
            [("x-gitmonger".to_owned(), b"kept".to_vec())]
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn signing_modes_replace_mixed_case_signature_headers() {
    if skip_without_host_tool(
        "signing_modes_replace_mixed_case_signature_headers",
        &["ssh-keygen"],
    ) {
        return;
    }
    let result: Result = (|| {
        let (repository, _, target) = fixture_with_file_changes()?;
        let _signing_home = configure_ssh_signer(&repository)?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let source = writer.read_commit(&target)?;
        for mode in [SignMode::Native, SignMode::GitBinary] {
            let mut spec = signed_spec(&source, mode);
            spec.extra_headers = vec![
                ("GpgSig".to_owned(), b"stale".to_vec()),
                ("gpgSIG-sha256".to_owned(), b"stale".to_vec()),
            ];
            let oid = writer.commit(&spec)?;
            let record = writer.read_commit(&oid)?;
            let [(name, value)] = record.extra_headers.as_slice() else {
                return Err(format!("{mode:?} headers: {:?}", record.extra_headers).into());
            };
            assert_eq!(name, "gpgsig", "{mode:?}");
            assert_ne!(value.as_slice(), b"stale", "{mode:?}");
            assert_eq!(writer.signature_state(&oid)?, 'G', "{mode:?}");
        }
        // Git signing still refuses headers it cannot preserve.
        let mut spec = signed_spec(&source, SignMode::GitBinary);
        spec.extra_headers = vec![
            ("GPGSIG".to_owned(), b"stale".to_vec()),
            ("x-gitmonger".to_owned(), b"kept".to_vec()),
        ];
        let error = writer
            .commit(&spec)
            .expect_err("Git signing cannot keep extra headers");
        assert_eq!(error.code(), "repo.unsupported", "{error}");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
