//! range replay, attribution, and provenance acceptance.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {

    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use gitmonger_core::{ApplyOptions, Plan, Timestamps, VerifyOptions, check_repository, model};
    use gitmonger_fixtures::ranges::range_fixture;

    fn files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut result = BTreeMap::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                result.extend(files(&path)?);
            } else {
                let contents = fs::read(&path)?;
                result.insert(path, contents);
            }
        }
        Ok(result)
    }

    fn plan(base: &str, head: &str) -> Plan {
        Plan {
            meta: model::Meta {
                target: format!("{base}..{head}"),
                base: base.to_owned(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: model::Policy {
                sign: Some(false),
                ..model::Policy::default()
            },
            units: vec![
                model::Unit {
                    message: "add net range path".to_owned(),
                    body: None,
                    paths: vec!["net-added.txt".to_owned()],
                    hunks: Vec::new(),
                },
                model::Unit {
                    message: "update re-added path".to_owned(),
                    body: None,
                    paths: vec!["delete-readd.txt".to_owned()],
                    hunks: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn range_preview_preserves_files_and_replays_net_tree() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        let before = files(repository.path()).expect("before files");
        let report = gitmonger_core::apply(repository.path(), &plan, &ApplyOptions::default())
            .expect("preview");

        assert!(!report.applied);
        assert_eq!(report.source, fixture.head);
        assert_eq!(report.base, fixture.base);
        assert_eq!(
            report.tree,
            repository.tree_oid(&fixture.head).expect("head tree")
        );
        assert_eq!(files(repository.path()).expect("after files"), before);
        assert_eq!(report.commits.first().expect("first unit").oid.len(), 40);
    }

    #[test]
    fn range_apply_uses_range_base_as_first_parent_and_publishes_head_tree() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        let report = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("range apply");
        let first = report.commits.first().expect("first unit");
        let parents = repository
            .git(&["rev-list", "--parents", "-n", "1", &first.oid])
            .expect("first parent");
        assert_eq!(
            parents.split_whitespace().nth(1),
            Some(fixture.base.as_str())
        );
        assert_eq!(repository.head_oid().expect("published head"), report.head);
        assert_eq!(
            repository.tree_oid("HEAD").expect("published tree"),
            repository.tree_oid(&fixture.head).expect("source tree")
        );
    }

    #[test]
    fn range_authors_are_rejected_or_selected_before_writes() {
        let fixture = range_fixture(true).expect("range fixture");
        let repository = fixture.repository;
        let mut multi_plan = plan(&fixture.base, &fixture.head);
        let before = repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .expect("refs");
        let error = gitmonger_core::apply(
            repository.path(),
            &multi_plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("multiple authors require policy");
        assert_eq!(error.code(), "repo.range_multi_author");
        assert_eq!(error.exit_code(), 5);
        assert_eq!(
            repository
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .expect("refs after rejection"),
            before
        );

        for (policy, expected) in [
            (
                Some("head"),
                "Range Author One <range-one@gitmonger.invalid>",
            ),
            (
                Some("base"),
                "gitmonger fixture <fixture@gitmonger.invalid>",
            ),
            (
                Some("Literal Range <literal@gitmonger.invalid>"),
                "Literal Range <literal@gitmonger.invalid>",
            ),
        ] {
            let selected_fixture = range_fixture(true).expect("selected range fixture");
            let selected_repository = selected_fixture.repository;
            let mut selected_plan = plan(&selected_fixture.base, &selected_fixture.head);
            selected_plan.policy.author = policy.map(str::to_owned);
            let report = gitmonger_core::apply(
                selected_repository.path(),
                &selected_plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )
            .expect("selected author apply");
            let first = report.commits.first().expect("first unit");
            let author = selected_repository
                .git(&["show", "-s", "--format=%an <%ae>", &first.oid])
                .expect("generated author");
            assert_eq!(author.trim(), expected);
        }

        multi_plan.policy.author = Some("not an identity".to_owned());
        let error = gitmonger_core::apply(repository.path(), &multi_plan, &ApplyOptions::default())
            .expect_err("malformed author policy");
        assert_eq!(error.code(), "plan.author");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn range_trailer_union_is_inherited_or_denied_for_every_unit() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        let report = gitmonger_core::apply(repository.path(), &plan, &ApplyOptions::default())
            .expect("preview");
        for commit in &report.commits {
            assert_eq!(
                commit
                    .message
                    .matches("Co-Authored-By: Contributor One")
                    .count(),
                1
            );
            assert_eq!(
                commit
                    .message
                    .matches("Co-Authored-By: Contributor Two")
                    .count(),
                1
            );
        }

        let mut required = plan.clone();
        required.policy.require_trailers = vec!["Co-Authored-By".to_owned()];
        assert!(
            check_repository(repository.path(), &required)
                .expect("required inherited trailer check")
                .ok()
        );

        let mut denied = plan;
        denied.policy.deny_trailers = vec!["co-authored-by".to_owned()];
        let report = gitmonger_core::apply(repository.path(), &denied, &ApplyOptions::default())
            .expect("denied preview");
        assert!(report.commits.iter().all(|commit| {
            !commit
                .message
                .to_ascii_lowercase()
                .contains("co-authored-by:")
        }));
    }

    #[test]
    fn range_provenance_verifies_and_undo_restores_original_head() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        let report = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("range apply");

        let provenance_path = format!("refs/gitmonger/plans/{}:plan.toml", fixture.head);
        let provenance = repository
            .git(&["show", provenance_path.as_str()])
            .expect("range provenance");
        let stored =
            model::parse(&provenance, gitmonger_core::PlanFormat::Toml).expect("stored range plan");
        assert_eq!(
            stored.meta.target,
            format!("{}..{}", fixture.base, fixture.head)
        );

        let output_range = format!("{}..{}", fixture.base, report.head);
        let verification = gitmonger_core::verify(
            repository.path(),
            &output_range,
            &fixture.head,
            &VerifyOptions::default(),
        )
        .expect("verify output range");
        assert!(
            !verification
                .findings
                .iter()
                .any(|finding| { finding.code == "verify.plan_drift" }),
            "{:?}",
            verification.findings
        );

        let undo_report = gitmonger_core::undo(repository.path(), true).expect("undo");
        assert!(undo_report.applied);
        assert_eq!(repository.head_oid().expect("restored head"), fixture.head);
    }

    #[test]
    fn published_range_prefix_requires_acknowledgement_before_writes() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        repository
            .git(&[
                "update-ref",
                "refs/remotes/shared/main",
                fixture.commits.first().expect("first source commit"),
            ])
            .expect("published prefix");
        let before = files(repository.path()).expect("before files");
        let error = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("published prefix requires acknowledgement");
        assert_eq!(error.exit_code(), 5);
        assert_eq!(files(repository.path()).expect("after files"), before);
        let report = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                published: true,
                ..ApplyOptions::default()
            },
        )
        .expect("acknowledged preview");
        assert!(!report.applied);
    }

    #[test]
    fn range_trailer_expansion_is_bounded_before_materialization() {
        let fixture = range_fixture(false).expect("range fixture");
        let mut plan = plan(&fixture.base, &fixture.head);
        let backend = gitmonger_vcs::GitBackend::open(fixture.repository.path()).expect("backend");
        let mut snapshot = backend
            .inspect(&plan.meta.target, &plan.meta.base)
            .expect("snapshot");
        let source = snapshot
            .range
            .as_mut()
            .expect("range")
            .commits
            .first_mut()
            .expect("source");
        source.message = format!(
            "source\n\nCo-Authored-By: {} <coauthor@example.invalid>\n",
            "x".repeat(16 * 1024)
        );
        let oversized = gitmonger_core::check(&plan, &snapshot);
        assert!(
            oversized
                .findings
                .iter()
                .any(|finding| finding.code == "repo.resources")
        );

        let source = snapshot
            .range
            .as_mut()
            .expect("range")
            .commits
            .first_mut()
            .expect("source");
        source.message = "source\n\n".to_owned();
        for index in 0..1022 {
            use std::fmt::Write as _;
            writeln!(
                source.message,
                "Co-Authored-By: Contributor {index} <contributor-{index}@example.invalid>"
            )
            .expect("message");
        }
        let unit = plan.units.first().expect("unit").clone();
        plan.units = vec![unit; 1200];
        let expanded = gitmonger_core::check(&plan, &snapshot);
        assert!(
            expanded
                .findings
                .iter()
                .any(|finding| finding.code == "repo.resources"
                    && finding.message.contains("64 MiB"))
        );
    }

    #[test]
    fn single_commit_author_override_remains_unsupported() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = fixture.repository;
        let mut single = plan(&fixture.base, &fixture.head);
        single.meta.target = fixture.head.clone();
        single.meta.base = "auto".to_owned();
        single.policy.author = Some("head".to_owned());
        let report = check_repository(repository.path(), &single).expect("single check");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "plan.unsupported_policy"
                && finding.severity == gitmonger_core::Severity::Error
        }));
    }
}
