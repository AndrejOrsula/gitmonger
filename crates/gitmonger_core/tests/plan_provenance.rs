//! plan provenance ancestry checks.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {

    use gitmonger_core::{ApplyOptions, Plan, Timestamps, VerifyOptions, apply, model, verify};
    use gitmonger_fixtures::ranges::range_fixture;
    use gitmonger_vcs::{CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer};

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

    fn replace_provenance(
        repository: &gitmonger_fixtures::GitRepository,
        target: &str,
        parents: Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut backend = Writer::open(repository.path(), Storage::Persistent)?;
        let name = format!("refs/gitmonger/plans/{target}");
        let previous = backend
            .ref_value(&name)?
            .ok_or("published provenance ref is missing")?;
        let template = backend.read_commit(&previous)?;
        let replacement = backend.commit(&CommitSpec {
            tree: template.tree,
            parents,
            author: template.author,
            committer: template.committer,
            message: template.message,
            extra_headers: template.extra_headers,
            sign: SignMode::Off,
        })?;
        let committer = backend.runner()?;
        backend.edit_refs(
            &[RefEdit {
                name,
                expected: Some(previous),
                new: Some(replacement),
            }],
            &committer,
        )?;
        Ok(())
    }

    fn has_plan_drift(report: &gitmonger_core::VerifyReport) -> bool {
        report
            .findings
            .iter()
            .any(|finding| finding.code == "verify.plan_drift")
    }

    #[test]
    fn provenance_requires_a_bounded_single_parent_chain_to_target() {
        for (label, parents, expected_drift) in [
            ("missing parent", Vec::new(), true),
            ("wrong parent", vec!["base".to_owned()], true),
            (
                "multiple parents",
                vec!["target".to_owned(), "base".to_owned()],
                true,
            ),
        ] {
            let fixture = range_fixture(false).expect("range fixture");
            let repository = &fixture.repository;
            let plan = plan(&fixture.base, &fixture.head);
            let applied = apply(
                repository.path(),
                &plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )
            .expect("range apply");
            let parents = parents
                .into_iter()
                .map(|parent| match parent.as_str() {
                    "target" => fixture.head.clone(),
                    "base" => fixture.base.clone(),
                    _ => parent,
                })
                .collect();
            replace_provenance(repository, &fixture.head, parents).expect("replace provenance");

            let report = verify(
                repository.path(),
                &format!("{}..{}", fixture.base, applied.head),
                &fixture.head,
                &VerifyOptions::default(),
            )
            .expect("verify output range");
            assert_eq!(
                has_plan_drift(&report),
                expected_drift,
                "{label}: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn chained_provenance_descending_to_target_passes() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = &fixture.repository;
        let plan = plan(&fixture.base, &fixture.head);
        let applied = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect("range apply");
        let plan_ref = applied.plan_ref.as_deref().expect("plan ref");
        let first = {
            let backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
            backend
                .ref_value(plan_ref)
                .expect("plan ref value")
                .expect("plan oid")
        };
        replace_provenance(repository, &fixture.head, vec![first]).expect("chain provenance");

        let report = verify(
            repository.path(),
            &format!("{}..{}", fixture.base, applied.head),
            &fixture.head,
            &VerifyOptions::default(),
        )
        .expect("verify output range");
        assert!(!has_plan_drift(&report), "{:?}", report.findings);
    }
}
