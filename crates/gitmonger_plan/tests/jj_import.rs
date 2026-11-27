//! Read-only Jujutsu resolution and print-only script regressions.
#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]

#[cfg(unix)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use gitmonger_core::{Meta, Plan, Policy, Timestamps, Unit};
    use gitmonger_fixtures::GitRepository;
    use gitmonger_plan::jj::{self, JjError};
    use tempfile::{TempDir, tempdir};

    fn repository() -> (GitRepository, String) {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("base.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("base stage");
        repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository.write_file("a.txt", b"a\n").expect("a file");
        repository.write_file("b.txt", b"b\n").expect("b file");
        repository.add_all().expect("target stage");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        (repository, target)
    }

    fn renamed_repository() -> (GitRepository, String) {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("old.txt", b"same\n")
            .expect("old file");
        repository.add_all().expect("base stage");
        repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository.rename("old.txt", "new.txt").expect("rename");
        repository.add_all().expect("target stage");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        (repository, target)
    }

    fn fake_jj(output: &str) -> (TempDir, PathBuf) {
        let directory = tempdir().expect("fake executable directory");
        let path = directory.path().join("jj");
        let script = format!("#!/bin/sh\nprintf '%b' {output:?}\n");
        gitmonger_fixtures::write_executable(&path, script.as_bytes()).expect("fake script");
        (directory, path)
    }

    fn plan(target: &str) -> Plan {
        Plan {
            meta: Meta {
                target: target.into(),
                base: "auto".into(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![
                Unit {
                    message: "first unit".into(),
                    body: None,
                    paths: vec!["a.txt".into()],
                    hunks: Vec::new(),
                },
                Unit {
                    message: "last unit".into(),
                    body: None,
                    paths: vec!["b.txt".into()],
                    hunks: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn resolve_is_read_only_and_validates_git_commit() {
        let (repository, target) = repository();
        let refs_before = repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .expect("refs before");
        let file_before = fs::read(repository.path().join("a.txt")).expect("file before");
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));

        let resolved = jj::resolve_change(repository.path(), "jjchange", &executable)
            .expect("change resolution");

        assert_eq!(resolved.change_id, "jjchange");
        assert_eq!(resolved.commit_id, target);
        assert_eq!(
            repository
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .expect("refs after"),
            refs_before
        );
        assert_eq!(
            fs::read(repository.path().join("a.txt")).expect("file after"),
            file_before
        );
    }

    #[test]
    fn script_contains_split_remainder_and_final_audit() {
        let (repository, target) = repository();
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));
        let report = jj::script(repository.path(), &plan(&target), &executable).expect("script");

        assert_eq!(report.change_id, "jjchange");
        assert_eq!(report.commit_id, target);
        assert_eq!(report.units, 2);
        assert_eq!(
            report.metadata_policy,
            "jj configuration; gitmonger apply policies are not applied"
        );
        assert!(
            report.script.contains(
                "split --revision 'jjchange' --insert-before 'jjchange' --message 'first unit' -- 'root-file:\"a.txt\"'"
            ),
            "first unit should split the selected path before the change"
        );
        let mut body_plan = plan(&target);
        body_plan.units[0].body = Some("body text".into());
        let body_report =
            jj::script(repository.path(), &body_plan, &executable).expect("body script");
        assert!(
            body_report
                .script
                .contains("--message 'first unit\n\nbody text'"),
            "unit body should follow the message after a blank line"
        );
        assert!(
            report
                .script
                .contains("describe 'jjchange' --message 'last unit'"),
            "last unit should describe the original change"
        );
        assert!(
            report
                .script
                .contains("test \"$(git rev-parse --verify HEAD)\" = \"$original_target\""),
            "generated script should guard the original HEAD"
        );
        assert!(
            report
                .script
                .contains("test -z \"$(git status --porcelain --untracked-files=normal)\""),
            "generated script should require a clean worktree"
        );
        assert!(
            report.script.contains(
                "gitmonger verify \"$base..$rewrittenhead\" --against \"$original_target\""
            ),
            "generated script should audit the rewritten range against the original target"
        );
    }

    #[test]
    fn signed_metadata_is_refused_with_an_unsigned_export_path() {
        let (repository, target) = repository();
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));
        let mut plan = plan(&target);
        plan.policy.sign = Some(true);

        let error = jj::script(repository.path(), &plan, &executable).expect_err("sign policy");
        assert!(matches!(
            &error,
            JjError::Unsupported {
                field: "policy.sign"
            }
        ));
        assert!(
            error
                .to_string()
                .contains("native `apply` for signed commits")
        );
        assert!(error.to_string().contains("`policy.sign = false`"));

        plan.policy.sign = Some(false);
        let report = jj::script(repository.path(), &plan, &executable)
            .expect("explicit unsigned legacy export");
        assert_eq!(report.units, 2);

        plan.policy.signoff = true;
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("signoff cannot be silently dropped");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "policy.signoff"
            }
        ));
    }

    #[test]
    fn timestamps_and_schedule_are_rejected_for_jj_export() {
        let (repository, target) = repository();
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));
        let mut plan = plan(&target);

        plan.meta.timestamps = Timestamps::Now;
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("generated timestamps cannot be exported");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "meta.timestamps"
            }
        ));

        plan.meta.timestamps = Timestamps::Preserve;
        plan.meta.schedule = Some("timestamps.txt".into());
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("timestamp schedule cannot be exported");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "meta.schedule"
            }
        ));
    }

    #[test]
    fn unsupported_signer_gate_and_author_are_rejected_for_jj_export() {
        let (repository, target) = repository();
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));
        let mut plan = plan(&target);

        plan.policy.signer = gitmonger_core::Signer::Git;
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("Git signing is not applied by jj export");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "policy.signer"
            }
        ));

        plan.policy.signer = gitmonger_core::Signer::Gix;
        plan.policy.gate = vec!["cargo".into(), "test".into()];
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("Gitmonger gates are not applied by jj export");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "policy.gate"
            }
        ));

        plan.policy.gate.clear();
        plan.policy.author = Some("Example <example@example.com>".into());
        let error = jj::script(repository.path(), &plan, &executable)
            .expect_err("author policy is not applied by jj export");
        assert!(matches!(
            error,
            JjError::Unsupported {
                field: "policy.author"
            }
        ));
    }

    #[test]
    fn multiple_resolution_records_are_rejected() {
        let (repository, target) = repository();
        let (_directory, executable) =
            fake_jj(&format!("jjchange {target}\\njjchange2 {target}\\n"));

        let error = jj::resolve_change(repository.path(), "jjchange", &executable)
            .expect_err("multiple records");
        assert!(
            matches!(&error, JjError::ResolutionOutput { .. }),
            "unexpected resolve error: {error:?}"
        );
    }

    #[test]
    fn rename_coupling_is_checked_before_script_output() {
        let (repository, target) = renamed_repository();
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));
        let mut split = plan(&target);
        split.units[0].paths = vec!["old.txt".into()];
        split.units[1].paths = vec!["new.txt".into()];

        let error = jj::script(repository.path(), &split, &executable).expect_err("split rename");
        assert!(matches!(error, JjError::InvalidPlan { .. }));
    }

    #[test]
    fn detached_jj_style_head_is_allowed_when_git_target_is_head() {
        let (repository, target) = repository();
        repository
            .git(&["checkout", "--detach", &target])
            .expect("detach target");
        let (_directory, executable) = fake_jj(&format!("jjchange {target}\\n"));

        let report =
            jj::script(repository.path(), &plan(&target), &executable).expect("detached jj export");
        assert_eq!(report.commit_id, target);
    }
}
