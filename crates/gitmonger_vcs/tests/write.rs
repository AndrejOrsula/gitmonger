#![forbid(unsafe_code)]

//! object and reference writing checks.

use std::error::Error as StdError;
use std::fs;
use std::process::Command;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{
    BackendError, CommitRecord, CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer,
};
use tempfile::{TempDir, tempdir};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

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

        let mut persistent = Writer::open(repository.path(), Storage::Persistent)?;
        let persistent_tree = persistent.build_tree(&base_tree, &target_tree, &paths)?;
        assert_eq!(persistent_tree, target_tree);
        let persisted = repository.git(&["cat-file", "-e", &format!("{persistent_tree}^{{tree}}")]);
        assert!(persisted.is_ok());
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
fn open_reports_missing_repository_with_stable_code() {
    let result = (|| -> Result {
        let directory = tempdir()?;
        let Err(error) = Writer::open(directory.path(), Storage::Persistent) else {
            return Err("plain directory unexpectedly opened".into());
        };
        assert_eq!(error.code(), "repo.no_repository");
        assert!(!error.message().is_empty());
        assert!(matches!(error, BackendError::Repository { .. }));
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
