//! apply policy regression tests against isolated Git repositories.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::fs;

    use gitmonger_core::{
        ApplyOptions, ApplyTrailer, Meta, Plan, Policy, Severity, Signer, Timestamps, Unit,
    };
    use gitmonger_fixtures::GitRepository;

    const BASE_TIMESTAMP: i64 = 1_700_000_000;
    const TARGET_TIMESTAMP: i64 = BASE_TIMESTAMP + 1;

    fn split_repository() -> (GitRepository, String, String) {
        let repository = GitRepository::new().expect("temporary repository");
        repository.write_file("a.txt", b"base a\n").expect("base a");
        repository.write_file("b.txt", b"base b\n").expect("base b");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIMESTAMP)
            .expect("base commit");

        repository
            .write_file("a.txt", b"target a\n")
            .expect("target a");
        repository
            .write_file("b.txt", b"target b\n")
            .expect("target b");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("fixture: target", TARGET_TIMESTAMP)
            .expect("target commit");
        (repository, base, target)
    }

    fn split_plan(base: &str, target: &str) -> Plan {
        Plan {
            meta: Meta {
                target: target.to_owned(),
                base: base.to_owned(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy {
                sign: Some(false),
                ..Policy::default()
            },
            units: vec![
                Unit {
                    message: "first".to_owned(),
                    body: None,
                    paths: vec!["a.txt".to_owned()],
                    hunks: Vec::new(),
                },
                Unit {
                    message: "second".to_owned(),
                    body: None,
                    paths: vec!["b.txt".to_owned()],
                    hunks: Vec::new(),
                },
            ],
        }
    }

    fn ref_state(repository: &GitRepository) -> String {
        let head = repository.head_oid().expect("HEAD");
        let refs = repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .expect("references");
        format!("{head}\n{refs}")
    }

    fn object_state(repository: &GitRepository) -> String {
        repository
            .git(&["count-objects", "-v"])
            .expect("object database state")
    }

    fn configure_identity(repository: &GitRepository, name: &str, email: &str) {
        repository
            .git(&["config", "user.name", name])
            .expect("runner name");
        repository
            .git(&["config", "user.email", email])
            .expect("runner email");
    }

    fn configure_missing_signing_key(repository: &GitRepository) {
        repository
            .git(&["config", "commit.gpgSign", "true"])
            .expect("enable signing");
        repository
            .git(&["config", "gpg.format", "openpgp"])
            .expect("OpenPGP format");
        repository
            .git(&[
                "config",
                "user.signingKey",
                "0000000000000000000000000000000000000000",
            ])
            .expect("missing signing key");
    }

    fn configure_upstream(repository: &GitRepository, target: &str) {
        repository
            .git(&["update-ref", "refs/remotes/origin/main", target])
            .expect("upstream remote ref");
        repository
            .git(&["config", "remote.origin.url", "origin"])
            .expect("remote URL");
        repository
            .git(&[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ])
            .expect("remote fetch mapping");
        repository
            .git(&["config", "branch.main.remote", "origin"])
            .expect("upstream remote");
        repository
            .git(&["config", "branch.main.merge", "refs/heads/main"])
            .expect("upstream branch");
    }

    fn assert_source_identity(repository: &GitRepository, oid: &str) {
        let commit = repository
            .git(&["cat-file", "commit", oid])
            .expect("generated commit");
        assert!(commit.contains(&format!(
            "author gitmonger fixture <fixture@gitmonger.invalid> {TARGET_TIMESTAMP} +0000\n"
        )));
        assert!(commit.contains(&format!(
            "committer gitmonger fixture <fixture@gitmonger.invalid> {TARGET_TIMESTAMP} +0000\n"
        )));
    }

    #[test]
    fn preserve_timestamps_keep_source_identities_and_hashes_independent_of_runner() {
        let (first, first_base, first_target) = split_repository();
        let (second, second_base, second_target) = split_repository();
        assert_eq!(first_base, second_base);
        assert_eq!(first_target, second_target);

        configure_identity(&first, "runner one", "runner-one@gitmonger.invalid");
        configure_identity(&second, "runner two", "runner-two@gitmonger.invalid");
        let first_report = gitmonger_core::apply(
            first.path(),
            &split_plan(&first_base, &first_target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("first persistent replay");
        let second_report = gitmonger_core::apply(
            second.path(),
            &split_plan(&second_base, &second_target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("second persistent replay");

        let first_oids: Vec<_> = first_report
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect();
        let second_oids: Vec<_> = second_report
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect();
        assert_eq!(first_oids, second_oids);
        assert_eq!(first_report.head, second_report.head);
        for commit in &first_report.commits {
            assert_source_identity(&first, &commit.oid);
        }
        for commit in &second_report.commits {
            assert_source_identity(&second, &commit.oid);
        }
    }

    #[test]
    fn invalid_schedule_is_rejected_before_repository_writes() {
        let (repository, base, target) = split_repository();
        let schedule_directory = tempfile::tempdir().expect("schedule directory");
        fs::write(
            schedule_directory.path().join("schedule.toml"),
            "[[entry]]\nunit = 1\ndate = \"2023-11-14T22:13:20Z\"\n\n[[entry]]\nunit = 1\ndate = \"2023-11-14T22:13:21Z\"\n",
        )
        .expect("invalid schedule");
        let mut plan = split_plan(&base, &target);
        plan.meta.timestamps = Timestamps::Schedule;
        plan.meta.schedule = Some("schedule.toml".to_owned());
        let before_refs = ref_state(&repository);
        let before_objects = object_state(&repository);

        let error = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                plan_directory: Some(schedule_directory.path().to_owned()),
                ..ApplyOptions::default()
            },
        )
        .expect_err("duplicate schedule unit");

        assert_eq!(error.code(), "plan.schedule");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(ref_state(&repository), before_refs);
        assert_eq!(object_state(&repository), before_objects);
        assert!(error.run_ref.is_none());
    }

    #[test]
    fn oversized_schedule_is_rejected_during_preview() {
        const MAX_SCHEDULE_BYTES: usize = 16 * 1024 * 1024;

        let (repository, base, target) = split_repository();
        let directory = tempfile::tempdir().expect("schedule directory");
        let mut schedule = String::from(
            "[[entry]]\nunit = 1\ndate = \"2023-11-14T22:13:20Z\"\n\n[[entry]]\nunit = 2\ndate = \"2023-11-14T22:13:21Z\"\n",
        );
        schedule.extend(std::iter::repeat_n(
            ' ',
            MAX_SCHEDULE_BYTES + 1 - schedule.len(),
        ));
        fs::write(directory.path().join("schedule.toml"), schedule).expect("oversized schedule");

        let mut plan = split_plan(&base, &target);
        plan.meta.timestamps = Timestamps::Schedule;
        plan.meta.schedule = Some("schedule.toml".to_owned());

        let error = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                plan_directory: Some(directory.path().to_owned()),
                ..ApplyOptions::default()
            },
        )
        .expect_err("preview must reject schedule input beyond its byte limit");

        assert_eq!(error.code(), "plan.schedule");
        assert!(error.to_string().contains("exceeds 16777216-byte limit"));
    }

    #[test]
    fn authored_schedule_preserves_each_offset_in_actual_commit_headers() {
        let (repository, base, target) = split_repository();
        let directory = tempfile::tempdir().expect("schedule directory");
        fs::write(
            directory.path().join("schedule.toml"),
            "[[entry]]\nunit = 1\ndate = \"2024-01-01T01:00:00+01:00\"\n\n[[entry]]\nunit = 2\ndate = \"2024-01-01T00:00:01Z\"\n",
        )
        .expect("schedule");
        let mut plan = split_plan(&base, &target);
        plan.meta.timestamps = Timestamps::Schedule;
        plan.meta.schedule = Some("schedule.toml".into());
        let report = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                plan_directory: Some(directory.path().to_owned()),
                ..ApplyOptions::default()
            },
        )
        .expect("scheduled replay");
        for (commit, date) in report
            .commits
            .iter()
            .zip(["1704067200 +0100", "1704067201 +0000"])
        {
            let raw = repository
                .git(&["cat-file", "commit", &commit.oid])
                .expect("commit");
            for role in ["author", "committer"] {
                assert!(
                    raw.contains(&format!(
                        "{role} gitmonger fixture <fixture@gitmonger.invalid> {date}\n"
                    )),
                    "{raw}"
                );
            }
        }
        assert_eq!(report.commits.len(), 2);
    }

    #[test]
    fn non_parent_base_is_rejected_before_writing_objects_or_refs() {
        let (repository, base, target) = split_repository();
        let tree = repository
            .git(&["rev-parse", &format!("{base}^{{tree}}")])
            .expect("base tree");
        let unrelated = repository
            .git(&["commit-tree", tree.trim(), "-m", "Unrelated base"])
            .expect("unrelated base object");
        let before_refs = ref_state(&repository);
        let before_objects = object_state(&repository);
        let error = gitmonger_core::apply(
            repository.path(),
            &split_plan(unrelated.trim(), &target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("single-commit replay must use its actual parent");
        assert_eq!(error.exit_code(), 5);
        assert_eq!(ref_state(&repository), before_refs);
        assert_eq!(object_state(&repository), before_objects);
    }

    #[test]
    fn unborn_current_branch_is_rejected_before_writing_objects_or_refs() {
        let (repository, base, target) = split_repository();
        repository
            .git(&["symbolic-ref", "HEAD", "refs/heads/unborn"])
            .expect("unborn HEAD");
        repository
            .git(&["read-tree", "--empty"])
            .expect("empty index");
        fs::remove_file(repository.path().join("a.txt")).expect("remove fixture a");
        fs::remove_file(repository.path().join("b.txt")).expect("remove fixture b");
        let refs = || {
            repository
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .expect("refs")
        };
        let before_refs = refs();
        let before_objects = object_state(&repository);
        let error = gitmonger_core::apply(
            repository.path(),
            &split_plan(&base, &target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("target must be current branch HEAD");
        assert_eq!(error.exit_code(), 5);
        assert_eq!(refs(), before_refs);
        assert_eq!(object_state(&repository), before_objects);
    }

    #[test]
    fn missing_schedule_file_is_a_plan_error_before_any_write() {
        let (repository, base, target) = split_repository();
        let directory = tempfile::tempdir().expect("schedule directory");
        let mut plan = split_plan(&base, &target);
        plan.meta.timestamps = Timestamps::Schedule;
        plan.meta.schedule = Some("missing.toml".into());
        let before_refs = ref_state(&repository);
        let before_objects = object_state(&repository);
        let error = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                plan_directory: Some(directory.path().to_owned()),
                ..ApplyOptions::default()
            },
        )
        .expect_err("missing schedule must fail before writes");
        assert_eq!(error.code(), "plan.schedule");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(ref_state(&repository), before_refs);
        assert_eq!(object_state(&repository), before_objects);
    }

    #[test]
    fn signoff_and_split_from_produce_exact_commit_messages() {
        let (repository, base, target) = split_repository();
        configure_identity(&repository, "Release Runner", "runner@gitmonger.invalid");
        let mut plan = split_plan(&base, &target);
        plan.policy.signoff = true;
        plan.units[0].body = Some("Reason.\n\nReviewed-by: Reviewer".to_owned());

        let report = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                trailer: Some(ApplyTrailer::SplitFrom),
                ..ApplyOptions::default()
            },
        )
        .expect("persistent replay with trailers");

        assert_eq!(
            report.commits[0].message,
            format!(
                "first\n\nReason.\n\nReviewed-by: Reviewer\nSigned-off-by: Release Runner <runner@gitmonger.invalid>\nSplit-from: {target}\n"
            )
        );
        assert_eq!(
            report.commits[1].message,
            format!(
                "second\n\nSigned-off-by: Release Runner <runner@gitmonger.invalid>\nSplit-from: {target}\n"
            )
        );
        for commit in &report.commits {
            let raw = repository
                .git(&["cat-file", "commit", &commit.oid])
                .expect("stored commit");
            let message = raw
                .split_once("\n\n")
                .expect("commit header/message separator")
                .1;
            assert_eq!(message, commit.message);
        }
    }

    #[test]
    fn upstream_publication_warns_but_shared_publication_requires_acknowledgement() {
        let (upstream_repository, upstream_base, upstream_target) = split_repository();
        configure_upstream(&upstream_repository, &upstream_target);
        let upstream_report = gitmonger_core::apply(
            upstream_repository.path(),
            &split_plan(&upstream_base, &upstream_target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("upstream-only publication is allowed");
        let warning = upstream_report
            .findings
            .iter()
            .find(|finding| finding.code == "repo.target_published")
            .expect("publication finding");
        assert_eq!(warning.severity, Severity::Warn);

        let (shared_repository, shared_base, shared_target) = split_repository();
        configure_upstream(&shared_repository, &shared_target);
        shared_repository
            .git(&["update-ref", "refs/remotes/team/main", &shared_target])
            .expect("second remote ref");
        let before = ref_state(&shared_repository);
        let error = gitmonger_core::apply(
            shared_repository.path(),
            &split_plan(&shared_base, &shared_target),
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("shared publication requires acknowledgement");
        assert_eq!(error.code(), "plan.invalid");
        assert_eq!(error.exit_code(), 5);
        assert!(error.findings.iter().any(|finding| {
            finding.code == "repo.target_published" && finding.severity == Severity::Error
        }));
        assert_eq!(ref_state(&shared_repository), before);
        assert!(error.run_ref.is_none());
    }

    fn assert_missing_signing_key_failure(repository: &GitRepository, plan: &Plan, label: &str) {
        let before = ref_state(repository);
        let error = gitmonger_core::apply(
            repository.path(),
            plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("missing signing key must fail");

        assert_eq!(error.exit_code(), 5, "{label}");
        assert!(
            error.code().starts_with("repo."),
            "{label}: {}",
            error.code()
        );
        assert!(!error.to_string().is_empty(), "{label}");
        assert_eq!(ref_state(repository), before, "{label}");
        assert!(error.run_ref.is_none(), "{label}");
    }

    #[test]
    fn missing_native_signing_key_fails_without_branch_move_or_unsigned_output() {
        let (repository, base, target) = split_repository();
        configure_missing_signing_key(&repository);
        let mut plan = split_plan(&base, &target);
        plan.policy.sign = None;
        assert_missing_signing_key_failure(&repository, &plan, "native default");
    }

    #[test]
    fn missing_git_signing_key_fails_without_branch_move_or_unsigned_output() {
        let (repository, base, target) = split_repository();
        configure_missing_signing_key(&repository);
        let mut plan = split_plan(&base, &target);
        plan.policy.sign = Some(true);
        plan.policy.signer = Signer::Git;
        assert_missing_signing_key_failure(&repository, &plan, "Git signer");
    }
}
