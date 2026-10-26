//! Hunk provenance audits for foreign verification and guarded undo.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};

    use gitmonger_core::{ApplyOptions, Hunk, Plan, PlanFormat, VerifyOptions, model};
    use gitmonger_fixtures::{GitRepository, RustCrateFixture};
    use gitmonger_vcs::{RefEdit, Storage, Writer};

    fn files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut result = BTreeMap::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                result.extend(files(&path)?);
            } else {
                let bytes = fs::read(&path)?;
                result.insert(path, bytes);
            }
        }
        Ok(result)
    }

    fn hunk_plan(fixture: &RustCrateFixture) -> Plan {
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let report =
            gitmonger_core::hunks(fixture.fixture().repository().path(), &plan.meta.target)
                .expect("hunks");
        let spine = report
            .paths
            .iter()
            .find(|path| path.path == "src/lib.rs")
            .expect("spine path");
        assert_eq!(spine.hunks.len(), plan.units.len());
        for (unit, hunk) in plan.units.iter_mut().zip(&spine.hunks) {
            unit.paths.retain(|path| path != "src/lib.rs");
            unit.hunks.push(Hunk {
                path: "src/lib.rs".to_owned(),
                index: hunk.index,
                fingerprint: hunk.fingerprint.clone(),
                lines: None,
            });
        }
        plan
    }

    fn replace_plan_ref(repository: &GitRepository, plan: &Plan) -> Result<(), Box<dyn Error>> {
        use gitmonger_vcs::VcsBackend;

        let target_ref = format!("refs/gitmonger/plans/{}", plan.meta.target);
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let previous = writer
            .ref_value(&target_ref)?
            .ok_or("published plan ref is missing")?;
        let committer = writer.runner()?;
        let text = model::to_toml(plan)?;
        let provenance = writer.store_plan(&plan.meta.target, &text, &committer)?;
        writer.edit_refs(
            &[RefEdit {
                name: target_ref,
                expected: Some(previous),
                new: Some(provenance),
            }],
            &committer,
        )?;
        Ok(())
    }

    #[test]
    fn hunk_apply_verifies_provenance_and_undo_restores_source() {
        let result: Result<(), Box<dyn Error>> = (|| {
            let fixture = gitmonger_fixtures::rust_crate_fixture()?;
            let repository = fixture.fixture().repository();
            let plan = hunk_plan(&fixture);
            let original_files = files(repository.path())?;
            let applied = gitmonger_core::apply(
                repository.path(),
                &plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;

            let before_verify = files(repository.path())?;
            let report = gitmonger_core::verify(
                repository.path(),
                &format!("{}..{}", plan.meta.base, applied.head),
                &plan.meta.target,
                &VerifyOptions::default(),
            )?;
            assert!(
                !report
                    .findings
                    .iter()
                    .any(|finding| finding.code == "verify.plan_drift")
            );
            assert_eq!(files(repository.path())?, before_verify);

            let undone = gitmonger_core::undo(repository.path(), true)?;
            assert!(undone.applied);
            assert_eq!(repository.head_oid()?, plan.meta.target);
            assert_eq!(files(repository.path())?, original_files);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn wrong_hunk_grouping_drifts_and_refuses_undo_without_worktree_changes() {
        let result: Result<(), Box<dyn Error>> = (|| {
            let fixture = gitmonger_fixtures::rust_crate_fixture()?;
            let repository = fixture.fixture().repository();
            let plan = hunk_plan(&fixture);
            let applied = gitmonger_core::apply(
                repository.path(),
                &plan,
                &ApplyOptions {
                    write: true,
                    ..ApplyOptions::default()
                },
            )?;

            let mut wrong = plan.clone();
            let first = wrong.units[0].hunks.clone();
            let second = wrong.units[1].hunks.clone();
            wrong.units[0].hunks = second;
            wrong.units[1].hunks = first;
            replace_plan_ref(repository, &wrong)?;

            let before_verify = files(repository.path())?;
            let report = gitmonger_core::verify(
                repository.path(),
                &format!("{}..{}", plan.meta.base, applied.head),
                &plan.meta.target,
                &VerifyOptions::default(),
            )?;
            assert!(
                report
                    .findings
                    .iter()
                    .any(|finding| finding.code == "verify.plan_drift")
            );
            assert_eq!(files(repository.path())?, before_verify);

            let error = gitmonger_core::undo(repository.path(), true)
                .expect_err("wrong grouping must refuse undo");
            assert_eq!(error.code(), "repo.undo_no_completed_backup");
            assert_eq!(repository.head_oid()?, applied.head);
            assert_eq!(files(repository.path())?, before_verify);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
