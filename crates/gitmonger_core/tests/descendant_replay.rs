//! descendant replay acceptance against disposable Git repositories.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error as StdError;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use gitmonger_core::{
        ApplyOptions, CacheMode, GateOptions, GateStage, Plan, PlanFormat, Signer, Timestamps,
        VerifyOptions, model,
    };
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::GitBackend;
    use tempfile::TempDir;

    const BASE_TIME: i64 = 1_700_000_000;

    const PASS_GATE: &str = r#"
import subprocess
import sys
from pathlib import Path

if subprocess.check_output(["git", "status", "--porcelain"], text=True):
    raise SystemExit(19)
with Path(sys.argv[1]).open("a", encoding="utf-8") as log:
    log.write(subprocess.check_output(["git", "rev-parse", "HEAD"], text=True))
"#;

    const FAIL_SUFFIX_GATE: &str = r#"
import subprocess
import sys
from pathlib import Path

if subprocess.check_output(["git", "status", "--porcelain"], text=True):
    raise SystemExit(19)
if Path("new.txt").exists():
    with Path(sys.argv[1]).open("a", encoding="utf-8") as log:
        log.write("descendant\n")
    raise SystemExit(17)
"#;

    #[derive(Debug, Clone, Eq, PartialEq)]
    struct CommitMetadata {
        oid: String,
        tree: String,
        parents: Vec<String>,
        author: String,
        committer: String,
        message: String,
        signature: Option<char>,
    }

    #[derive(Debug, Eq, PartialEq)]
    struct RepositoryState {
        files: BTreeMap<PathBuf, Vec<u8>>,
        refs: String,
        objects: String,
    }

    struct ReparentFixture {
        repository: GitRepository,
        base: String,
        target: String,
        target_tree: String,
        original_head: String,
        original_tree: String,
        original_files: BTreeMap<PathBuf, Vec<u8>>,
        suffix: Vec<CommitMetadata>,
    }

    fn files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn StdError>> {
        fn visit(
            root: &Path,
            directory: &Path,
            result: &mut BTreeMap<PathBuf, Vec<u8>>,
        ) -> Result<(), Box<dyn StdError>> {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let path = entry.path();
                if path.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    visit(root, &path, result)?;
                } else if entry.file_type()?.is_file() {
                    result.insert(path.strip_prefix(root)?.to_owned(), fs::read(path)?);
                }
            }
            Ok(())
        }

        let mut result = BTreeMap::new();
        visit(root, root, &mut result)?;
        Ok(result)
    }

    fn repository_state(repository: &GitRepository) -> Result<RepositoryState, Box<dyn StdError>> {
        Ok(RepositoryState {
            files: files(repository.path())?,
            refs: repository.git(&["for-each-ref", "--format=%(refname) %(objectname)"])?,
            objects: repository.git(&["count-objects", "-v"])?,
        })
    }

    fn commit_metadata(
        repository: &GitRepository,
        oid: &str,
    ) -> Result<CommitMetadata, Box<dyn StdError>> {
        let raw = repository.git(&["cat-file", "commit", oid])?;
        let (headers, message) = raw
            .split_once("\n\n")
            .ok_or("commit has no message separator")?;
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        let mut committer = None;
        for line in headers.lines() {
            if let Some(value) = line.strip_prefix("tree ") {
                tree = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("parent ") {
                parents.push(value.to_owned());
            } else if let Some(value) = line.strip_prefix("author ") {
                author = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("committer ") {
                committer = Some(value.to_owned());
            }
        }
        let signature = repository
            .git(&["show", "-s", "--format=%G?", oid])?
            .trim()
            .chars()
            .next();
        Ok(CommitMetadata {
            oid: oid.to_owned(),
            tree: tree.ok_or("commit has no tree")?,
            parents,
            author: author.ok_or("commit has no author")?,
            committer: committer.ok_or("commit has no committer")?,
            message: message.to_owned(),
            signature,
        })
    }

    fn fixture(descendants: usize) -> Result<ReparentFixture, Box<dyn StdError>> {
        if !(1..=2).contains(&descendants) {
            return Err("fixture requires one or two descendants".into());
        }
        let repository = GitRepository::new()?;
        repository.write_file("a.txt", b"base-a\n")?;
        repository.write_file("b.txt", b"base-b\n")?;
        repository.add_all()?;
        let base = repository.commit_at("fixture: base", BASE_TIME)?;

        repository.write_file("a.txt", b"target-a\n")?;
        repository.write_file("b.txt", b"target-b\n")?;
        repository.add_all()?;
        let target = repository.commit_at("fixture: target", BASE_TIME + 1)?;
        let target_tree = repository.tree_oid(&target)?;

        let mut suffix = Vec::new();
        for index in 0..descendants {
            if index == 0 {
                repository.write_file("a.txt", b"descendant-a\n")?;
                repository.write_file("new.txt", b"new-one\n")?;
            } else {
                repository.write_file("b.txt", b"descendant-b\n")?;
                repository.write_file("new.txt", b"new-two\n")?;
            }
            repository.add_all()?;
            let message = format!("fixture: descendant {}\n\nretained body", index + 1);
            let offset = i64::try_from(index)?;
            let oid = repository.commit_at(&message, BASE_TIME + 2 + offset)?;
            suffix.push(commit_metadata(&repository, &oid)?);
        }
        let original_head = repository.head_oid()?;
        let original_tree = repository.tree_oid("HEAD")?;
        let original_files = files(repository.path())?;
        Ok(ReparentFixture {
            repository,
            base,
            target,
            target_tree,
            original_head,
            original_tree,
            original_files,
            suffix,
        })
    }

    fn plan(fixture: &ReparentFixture) -> Plan {
        Plan {
            meta: model::Meta {
                target: fixture.target.clone(),
                base: fixture.base.clone(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: model::Policy {
                sign: Some(false),
                ..model::Policy::default()
            },
            units: vec![
                model::Unit {
                    message: "split a".to_owned(),
                    body: None,
                    paths: vec!["a.txt".to_owned()],
                    hunks: Vec::new(),
                },
                model::Unit {
                    message: "split b".to_owned(),
                    body: None,
                    paths: vec!["b.txt".to_owned()],
                    hunks: Vec::new(),
                },
            ],
        }
    }

    fn signed_plan(fixture: &ReparentFixture) -> Plan {
        let mut plan = plan(fixture);
        plan.policy.sign = Some(true);
        plan.policy.signer = Signer::Git;
        plan
    }

    fn regrouped_plan(fixture: &ReparentFixture) -> Plan {
        Plan {
            meta: model::Meta {
                target: fixture.target.clone(),
                base: fixture.base.clone(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: model::Policy {
                sign: Some(false),
                ..model::Policy::default()
            },
            units: vec![model::Unit {
                message: "regrouped a and b".to_owned(),
                body: Some("second application has a distinct authored message".to_owned()),
                paths: vec!["a.txt".to_owned(), "b.txt".to_owned()],
                hunks: Vec::new(),
            }],
        }
    }

    fn configure_ssh_signer(repository: &GitRepository) -> Result<TempDir, Box<dyn StdError>> {
        let signer_home = tempfile::tempdir()?;
        let private_key = signer_home.path().join("signing-key");
        let private_key_text = private_key
            .to_str()
            .ok_or("signing key path is not UTF-8")?;
        let status = Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "gitmonger reparent test",
                "-f",
                private_key_text,
            ])
            .status()?;
        if !status.success() {
            return Err("ssh-keygen failed".into());
        }
        let public_key = fs::read_to_string(private_key.with_extension("pub"))?;
        let allowed_signers = signer_home.path().join("allowed-signers");
        fs::write(
            &allowed_signers,
            format!("fixture@gitmonger.invalid namespaces=\"git\" {public_key}"),
        )?;
        let allowed_signers_text = allowed_signers
            .to_str()
            .ok_or("allowed signers path is not UTF-8")?;
        repository.git(&["config", "gpg.format", "ssh"])?;
        repository.git(&["config", "user.signingKey", private_key_text])?;
        repository.git(&["config", "gpg.ssh.allowedSignersFile", allowed_signers_text])?;
        Ok(signer_home)
    }

    fn gate(argv: &str, log: &Path) -> GateOptions {
        GateOptions {
            argv: vec![
                "python3".to_owned(),
                "-c".to_owned(),
                argv.to_owned(),
                log.to_string_lossy().into_owned(),
            ],
            keep_going: false,
            cache: CacheMode::Bypass,
            timeout: None,
        }
    }

    #[derive(Clone, Copy)]
    enum ReparentReportMode {
        Preview,
        PersistentUnsigned,
        PersistentSigned,
    }

    fn assert_reparent_report(
        fixture: &ReparentFixture,
        report: &gitmonger_core::ApplyReport,
        mode: ReparentReportMode,
    ) {
        let expected_signature = match mode {
            ReparentReportMode::Preview | ReparentReportMode::PersistentUnsigned => None,
            ReparentReportMode::PersistentSigned => Some('G'),
        };
        let result = (|| -> Result<(), Box<dyn StdError>> {
            assert_eq!(report.original_head, fixture.original_head);
            assert_eq!(report.original_tree, fixture.original_tree);
            assert_eq!(report.split_tree, fixture.target_tree);
            assert_eq!(report.commits.len(), 2);
            assert_eq!(
                report.split_head,
                report.commits.last().ok_or("split commit")?.oid
            );
            assert_eq!(report.descendants.len(), fixture.suffix.len());
            assert!(report.split_head.len() >= 40);
            for (descendant, original) in report.descendants.iter().zip(&fixture.suffix) {
                assert_eq!(descendant.source_oid, original.oid);
                assert_eq!(descendant.tree, original.tree);
                assert_eq!(descendant.message, original.message);
                assert_eq!(descendant.signature, expected_signature);
                if !matches!(mode, ReparentReportMode::Preview) {
                    let actual = commit_metadata(&fixture.repository, &descendant.oid)?;
                    assert_eq!(actual.tree, original.tree);
                    assert_eq!(actual.message, original.message);
                    assert_eq!(actual.author, original.author);
                    assert_eq!(actual.committer, original.committer);
                    assert_eq!(actual.signature, expected_signature.or(original.signature));
                }
            }
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    fn assert_reparent_parents(fixture: &ReparentFixture, report: &gitmonger_core::ApplyReport) {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let mut expected_parent = report.split_head.clone();
            for descendant in &report.descendants {
                let actual = commit_metadata(&fixture.repository, &descendant.oid)?;
                assert_eq!(actual.parents, [expected_parent.clone()]);
                expected_parent.clone_from(&descendant.oid);
            }
            assert_eq!(fixture.repository.head_oid()?, expected_parent);
            assert_eq!(
                fixture.repository.rev_parse("refs/heads/main")?,
                expected_parent
            );
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn preview_and_persistent_reparent_preserve_one_descendant() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(1)?;
            let authored_plan = plan(&fixture);
            let before = repository_state(&fixture.repository)?;
            let preview = gitmonger_core::apply(
                fixture.repository.path(),
                &authored_plan,
                &ApplyOptions::default(),
            )?;
            assert!(!preview.applied);
            assert_eq!(repository_state(&fixture.repository)?, before);
            assert_reparent_report(&fixture, &preview, ReparentReportMode::Preview);

            let report = gitmonger_core::apply(
                fixture.repository.path(),
                &authored_plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;
            assert!(report.applied);
            assert_reparent_report(&fixture, &report, ReparentReportMode::PersistentUnsigned);
            assert_reparent_parents(&fixture, &report);
            assert_eq!(fixture.repository.tree_oid("HEAD")?, fixture.original_tree);
            assert_eq!(
                fixture.repository.tree_oid(&report.split_head)?,
                fixture.target_tree
            );
            assert_eq!(
                fixture
                    .repository
                    .rev_parse(report.backup_ref.as_deref().ok_or("backup")?)?,
                fixture.original_head
            );

            let receipt = report.reparent_ref.clone().ok_or("reparent receipt")?;
            let receipt_parent =
                fixture
                    .repository
                    .git(&["rev-list", "--parents", "-n", "1", &receipt])?;
            assert_eq!(
                receipt_parent.split_whitespace().nth(1),
                Some(fixture.original_head.as_str())
            );
            let receipt_plan = format!("{receipt}:plan.toml");
            let stored = fixture.repository.git(&["show", &receipt_plan])?;
            let stored_plan = model::parse(&stored, PlanFormat::Toml)?;
            assert_eq!(stored_plan.meta.target, fixture.target);

            let final_head = report
                .descendants
                .last()
                .map_or(report.split_head.as_str(), |descendant| {
                    descendant.oid.as_str()
                });
            let verification = gitmonger_core::verify(
                fixture.repository.path(),
                &format!("{}..{final_head}", fixture.base),
                &fixture.original_head,
                &VerifyOptions::default(),
            )?;
            assert!(!verification.matches);
            assert!(
                verification
                    .findings
                    .iter()
                    .all(|finding| finding.code == "verify.signature")
            );
            assert_eq!(verification.summary.paths, 2);
            assert_eq!(verification.summary.assigned, 2);

            let undone = gitmonger_core::undo(fixture.repository.path(), true)?;
            assert!(undone.applied);
            assert_eq!(fixture.repository.head_oid()?, fixture.original_head);
            assert_eq!(files(fixture.repository.path())?, fixture.original_files);

            let pruned = gitmonger_core::backups(
                fixture.repository.path(),
                /* prune */ true,
                0,
                /* write */ true,
            )?;
            assert!(pruned.applied);
            for prefix in [
                "refs/gitmonger/backup/",
                "refs/gitmonger/run/",
                "refs/gitmonger/reparents/",
            ] {
                assert_eq!(
                    fixture
                        .repository
                        .git(&["for-each-ref", "--format=%(refname)", prefix])?
                        .trim(),
                    ""
                );
            }
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn prune_keeps_older_undoable_pair_beside_newer_mismatched_pair() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(1)?;
            let report = gitmonger_core::apply(
                fixture.repository.path(),
                &plan(&fixture),
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;
            let backup_ref = report.backup_ref.as_deref().ok_or("backup")?;
            let run_ref = report.run_ref.as_deref().ok_or("run")?;
            let (backup_namespace, existing_slot) =
                backup_ref.rsplit_once('/').ok_or("backup slot")?;
            let existing_slot = existing_slot.parse::<u64>()?;
            let imported_slot = existing_slot.checked_add(1).ok_or("slot overflow")?;
            let (run_namespace, run_slot) = run_ref.rsplit_once('/').ok_or("run slot")?;
            assert_eq!(run_slot.parse::<u64>()?, existing_slot);
            let backup_branch = backup_namespace
                .strip_prefix("refs/gitmonger/backup/")
                .ok_or("backup namespace")?;
            let run_branch = run_namespace
                .strip_prefix("refs/gitmonger/run/")
                .ok_or("run namespace")?;
            assert_eq!(backup_branch, run_branch);
            let imported_backup = format!("{backup_namespace}/{imported_slot}");
            let imported_run = format!("{run_namespace}/{imported_slot}");
            assert_ne!(imported_slot, existing_slot);
            fixture
                .repository
                .git(&["update-ref", &imported_backup, &fixture.original_head])?;
            fixture
                .repository
                .git(&["update-ref", &imported_run, &report.split_head])?;
            assert_ne!(
                fixture.repository.tree_oid(&imported_backup)?,
                fixture.repository.tree_oid(&imported_run)?,
                "imported pair must have mismatched trees"
            );

            let pruned = gitmonger_core::backups(
                fixture.repository.path(),
                /* prune */ true,
                1,
                /* write */ true,
            )?;
            assert!(pruned.applied);
            assert!(!pruned.removed.iter().any(|name| name == backup_ref));
            assert!(!pruned.removed.iter().any(|name| name == run_ref));
            assert_eq!(
                fixture.repository.rev_parse(backup_ref)?,
                fixture.original_head
            );

            let undone = gitmonger_core::undo(fixture.repository.path(), true)?;
            assert!(undone.applied);
            assert_eq!(fixture.repository.head_oid()?, fixture.original_head);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn signed_reparent_recreates_good_descendant_signatures() {
        if gitmonger_fixtures::skip_without_host_tool(
            "signed_reparent_recreates_good_descendant_signatures",
            &["ssh-keygen"],
        ) {
            return;
        }
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(1)?;
            assert!(
                fixture
                    .suffix
                    .iter()
                    .all(|descendant| descendant.signature == Some('N'))
            );
            let _signer_home = configure_ssh_signer(&fixture.repository)?;
            let report = gitmonger_core::apply(
                fixture.repository.path(),
                &signed_plan(&fixture),
                &ApplyOptions {
                    write: true,
                    require_good_signature: true,
                    ..ApplyOptions::default()
                },
            )?;
            assert!(report.applied);
            assert_reparent_report(&fixture, &report, ReparentReportMode::PersistentSigned);
            assert!(
                report
                    .commits
                    .iter()
                    .all(|commit| commit.signature == Some('G'))
            );
            assert!(
                report
                    .descendants
                    .iter()
                    .all(|descendant| descendant.signature == Some('G'))
            );

            let final_head = report
                .descendants
                .last()
                .map_or(report.split_head.as_str(), |descendant| {
                    descendant.oid.as_str()
                });
            let verification = gitmonger_core::verify(
                fixture.repository.path(),
                &format!("{}..{final_head}", fixture.base),
                &fixture.original_head,
                &VerifyOptions {
                    require_good_signature: true,
                    ..VerifyOptions::default()
                },
            )?;
            assert!(verification.matches, "{:?}", verification.findings);
            assert_eq!(verification.findings, [] as [gitmonger_core::Finding; 0]);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn second_reparent_after_undo_verifies_its_own_receipt() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(1)?;
            let first = gitmonger_core::apply(
                fixture.repository.path(),
                &plan(&fixture),
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;
            assert!(first.applied);
            assert_ne!(first.head, fixture.original_head);

            let undone = gitmonger_core::undo(fixture.repository.path(), true)?;
            assert!(undone.applied);
            assert_eq!(fixture.repository.head_oid()?, fixture.original_head);

            let second = gitmonger_core::apply(
                fixture.repository.path(),
                &regrouped_plan(&fixture),
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;
            assert!(second.applied);
            assert_eq!(second.source, fixture.target);
            assert_eq!(second.original_head, fixture.original_head);
            assert_eq!(second.split_tree, fixture.target_tree);
            assert_ne!(second.head, first.head);

            let receipt = second.reparent_ref.clone().ok_or("second receipt")?;
            let stored = fixture
                .repository
                .git(&["show", &format!("{receipt}:plan.toml")])?;
            let stored_plan = model::parse(&stored, PlanFormat::Toml)?;
            assert_eq!(stored_plan.units.len(), 1);
            let stored_unit = stored_plan.units.first().ok_or("stored unit")?;
            assert_eq!(stored_unit.message, "regrouped a and b");
            assert_eq!(stored_unit.paths, ["a.txt", "b.txt"]);

            let verification = gitmonger_core::verify(
                fixture.repository.path(),
                &format!("{}..{}", fixture.base, second.head),
                &fixture.original_head,
                &VerifyOptions::default(),
            )?;
            assert_eq!(verification.head, second.head);
            assert!(!verification.matches);
            assert!(
                verification
                    .findings
                    .iter()
                    .all(|finding| finding.code == "verify.signature")
            );
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn two_descendants_are_gated_as_a_preserved_suffix() {
        if gitmonger_fixtures::skip_without_host_tool(
            "two_descendants_are_gated_as_a_preserved_suffix",
            &["python3"],
        ) {
            return;
        }
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(2)?;
            let directory = tempfile::tempdir()?;
            let log = directory.path().join("pass.log");
            let report = gitmonger_core::apply(
                fixture.repository.path(),
                &plan(&fixture),
                &ApplyOptions {
                    write: true,
                    gate: Some(gate(PASS_GATE, &log)),
                    ..ApplyOptions::default()
                },
            )?;
            let gate = report.gate.as_ref().ok_or("gate report")?;
            assert!(gate.restored);
            assert_eq!(gate.runs.len(), 6);
            assert!(
                gate.runs
                    .iter()
                    .any(|run| matches!(run.stage, GateStage::Descendant { .. }))
            );
            assert_reparent_parents(&fixture, &report);
            assert_eq!(fixture.repository.tree_oid("HEAD")?, fixture.original_tree);
            assert_eq!(fs::read_to_string(log)?.lines().count(), 6);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn failing_descendant_gate_restores_the_original_checkout() {
        if gitmonger_fixtures::skip_without_host_tool(
            "failing_descendant_gate_restores_the_original_checkout",
            &["python3"],
        ) {
            return;
        }
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(2)?;
            let before = repository_state(&fixture.repository)?;
            let directory = tempfile::tempdir()?;
            let log = directory.path().join("fail.log");
            let mut suffix_gate = gate(FAIL_SUFFIX_GATE, &log);
            suffix_gate.keep_going = true;
            let error = gitmonger_core::apply(
                fixture.repository.path(),
                &plan(&fixture),
                &ApplyOptions {
                    write: true,
                    gate: Some(suffix_gate),
                    ..ApplyOptions::default()
                },
            )
            .expect_err("suffix gate failure");
            assert_eq!(error.exit_code(), 3);
            let gate = error.gate.ok_or("gate report")?;
            assert!(gate.restored);
            assert_eq!(
                gate.runs
                    .iter()
                    .filter(|run| matches!(run.stage, GateStage::Descendant { .. }))
                    .count(),
                2
            );
            assert_eq!(fixture.repository.head_oid()?, fixture.original_head);
            assert_eq!(files(fixture.repository.path())?, fixture.original_files);
            assert_eq!(repository_state(&fixture.repository)?.files, before.files);
            assert_eq!(fs::read_to_string(log)?, "descendant\ndescendant\n");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn merge_and_unrelated_suffixes_are_refused_before_writes() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let merge = fixture(1)?;
            merge
                .repository
                .git(&["checkout", "--quiet", "-b", "side", &merge.target])?;
            merge.repository.write_file("side.txt", b"side\n")?;
            merge.repository.add_all()?;
            merge.repository.commit_at("side", BASE_TIME + 10)?;
            merge.repository.git(&["checkout", "--quiet", "main"])?;
            merge
                .repository
                .git(&["merge", "--quiet", "--no-ff", "--no-edit", "side"])?;
            assert!(
                GitBackend::open(merge.repository.path())?
                    .inspect(&merge.target, "auto")?
                    .descendants
                    .is_none()
            );
            let merge_before = repository_state(&merge.repository)?;
            let merge_error = gitmonger_core::apply(
                merge.repository.path(),
                &plan(&merge),
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )
            .expect_err("merge suffix");
            assert_eq!(merge_error.exit_code(), 5);
            assert_eq!(repository_state(&merge.repository)?, merge_before);

            let unrelated = GitRepository::new()?;
            unrelated.write_file("a.txt", b"base\n")?;
            unrelated.add_all()?;
            let base = unrelated.commit_at("base", BASE_TIME)?;
            unrelated.write_file("a.txt", b"main\n")?;
            unrelated.add_all()?;
            unrelated.commit_at("main", BASE_TIME + 1)?;
            unrelated.git(&["checkout", "--quiet", "-b", "side", &base])?;
            unrelated.write_file("a.txt", b"side\n")?;
            unrelated.add_all()?;
            let target = unrelated.commit_at("side target", BASE_TIME + 2)?;
            unrelated.git(&["checkout", "--quiet", "main"])?;
            assert!(
                GitBackend::open(unrelated.path())?
                    .inspect(&target, "auto")?
                    .descendants
                    .is_none()
            );
            let unrelated_before = repository_state(&unrelated)?;
            let unrelated_plan = plan_from_ids(&base, &target);
            let unrelated_error = gitmonger_core::apply(
                unrelated.path(),
                &unrelated_plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )
            .expect_err("unrelated target");
            assert_eq!(unrelated_error.exit_code(), 5);
            assert_eq!(repository_state(&unrelated)?, unrelated_before);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    fn plan_from_ids(base: &str, target: &str) -> Plan {
        Plan {
            meta: model::Meta {
                target: target.to_owned(),
                base: base.to_owned(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: model::Policy {
                sign: Some(false),
                ..model::Policy::default()
            },
            units: vec![model::Unit {
                message: "split a".to_owned(),
                body: None,
                paths: vec!["a.txt".to_owned()],
                hunks: Vec::new(),
            }],
        }
    }

    #[test]
    fn dirty_worktree_is_refused_before_reparent_writes() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            let fixture = fixture(1)?;
            fixture.repository.write_file("dirty.txt", b"dirty\n")?;
            let before = repository_state(&fixture.repository)?;
            let error = gitmonger_core::apply(
                fixture.repository.path(),
                &plan(&fixture),
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )
            .expect_err("dirty worktree");
            assert_eq!(error.exit_code(), 5);
            assert_eq!(repository_state(&fixture.repository)?, before);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn deleting_or_tampering_with_receipt_refuses_undo() {
        let result = (|| -> Result<(), Box<dyn StdError>> {
            for delete in [true, false] {
                let fixture = fixture(1)?;
                let report = gitmonger_core::apply(
                    fixture.repository.path(),
                    &plan(&fixture),
                    &ApplyOptions {
                        write: true,
                        ..ApplyOptions::default()
                    },
                )?;
                let receipt = report.reparent_ref.clone().ok_or("reparent receipt")?;
                if delete {
                    fixture.repository.git(&["update-ref", "-d", &receipt])?;
                } else {
                    fixture
                        .repository
                        .git(&["update-ref", &receipt, &fixture.base])?;
                    let verification = gitmonger_core::verify(
                        fixture.repository.path(),
                        &format!("{}..{}", fixture.base, report.head),
                        &fixture.original_head,
                        &VerifyOptions::default(),
                    )?;
                    assert!(verification.findings.iter().any(|finding| {
                        finding.code == "verify.plan_drift" || finding.code == "verify.reparent"
                    }));
                }
                let head = fixture.repository.head_oid()?;
                let error = gitmonger_core::undo(fixture.repository.path(), true)
                    .expect_err("tampered receipt");
                assert_eq!(error.exit_code(), 5);
                assert_eq!(fixture.repository.head_oid()?, head);
            }
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
