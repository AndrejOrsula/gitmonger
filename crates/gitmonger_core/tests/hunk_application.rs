//! Spine hunk replay, gate reachability and preflight acceptance.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use gitmonger_core::{ApplyOptions, CacheMode, GateOptions, Hunk, Plan, PlanFormat, model};
    use gitmonger_fixtures::RustCrateFixture;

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

    fn plan(fixture: &RustCrateFixture) -> Plan {
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let report =
            gitmonger_core::hunks(fixture.fixture().repository().path(), &plan.meta.target)
                .expect("hunk report");
        let spine = report
            .paths
            .iter()
            .find(|path| path.path == "src/lib.rs")
            .expect("spine");
        assert_eq!(spine.hunks.len(), 4);
        assert_eq!(plan.units.len(), 4);
        for (unit, hunk) in plan.units.iter_mut().zip(&spine.hunks) {
            unit.paths.retain(|path| path != "src/lib.rs");
            unit.hunks.push(Hunk {
                path: "src/lib.rs".into(),
                index: hunk.index,
                fingerprint: hunk.fingerprint.clone(),
                lines: None,
            });
        }
        plan
    }

    #[test]
    fn spine_preview_preserves_repository_and_explains_only_assigned_lines() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan(&fixture);
        let before = files(repository.path()).expect("original files");
        let check = gitmonger_core::check_repository(repository.path(), &plan).expect("check");
        assert!(check.ok(), "{check:?}");
        let explained = gitmonger_core::explain(repository.path(), &plan).expect("explain");
        for (index, unit) in explained.units.iter().enumerate() {
            let root = unit
                .paths
                .iter()
                .find(|path| path.path == "src/lib.rs")
                .expect("root stats");
            assert_eq!(root.additions, Some(1));
            assert_eq!(root.deletions, Some(usize::from(index == 3)));
        }
        let report = gitmonger_core::apply(repository.path(), &plan, &ApplyOptions::default())
            .expect("preview");
        assert_eq!(report.commits.len(), 4);
        assert_eq!(
            report.tree,
            repository
                .tree_oid(fixture.fixture().target_oid())
                .expect("tree")
        );
        assert_eq!(files(repository.path()).expect("after files"), before);
    }

    #[test]
    fn replayed_spine_series_has_four_independently_compiling_commits() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let plan = plan(&fixture);
        let report = gitmonger_core::apply(repository.path(), &plan, &gated_options())
            .expect("persistent replay");
        assert_eq!(report.commits.len(), 4);
        assert_eq!(repository.head_oid().expect("published head"), report.head);
        assert_eq!(
            report.tree,
            repository
                .tree_oid(fixture.fixture().target_oid())
                .expect("source tree")
        );
        let gate = report.gate.expect("gate evidence");
        assert!(gate.restored);
        assert_eq!(gate.runs.len(), 6);
        assert!(gate.runs.iter().all(|run| {
            run.result
                .as_ref()
                .is_some_and(|result| result.status.success)
        }));
        assert!(
            !gate
                .findings
                .iter()
                .any(|finding| matches!(finding.code.as_str(), "gate.unprobed" | "gate.vacuous")),
            "{:?}",
            gate.findings
        );
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    fn gated_options() -> ApplyOptions {
        ApplyOptions {
            write: true,
            gate: Some(GateOptions {
                argv: ["cargo", "check", "--locked", "--offline", "--quiet"]
                    .map(String::from)
                    .into(),
                keep_going: false,
                cache: CacheMode::Bypass,
                timeout: None,
            }),
            ..ApplyOptions::default()
        }
    }

    #[test]
    fn root_last_file_plan_is_rejected_as_vacuous_and_restored() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let head = repository.head_oid().expect("source");
        let root = fs::read(repository.path().join("src/lib.rs")).expect("root");
        let error = gitmonger_core::apply(repository.path(), &plan, &gated_options())
            .expect_err("vacuous gate");
        assert_eq!(error.exit_code(), 3, "{error:?}");
        assert!(
            error
                .findings
                .iter()
                .any(|finding| finding.code == "gate.vacuous"
                    && finding.path.as_deref() == Some("src/alpha.rs")
                    && finding.unit == Some(1)),
            "{error:?}"
        );
        assert!(error.gate.expect("gate report").restored);
        assert_eq!(repository.head_oid().expect("restored head"), head);
        assert_eq!(
            fs::read(repository.path().join("src/lib.rs")).expect("restored root"),
            root
        );
    }

    #[test]
    fn stale_spine_fingerprint_fails_before_any_repository_write() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan = plan(&fixture);
        plan.units
            .first_mut()
            .expect("unit")
            .hunks
            .first_mut()
            .expect("hunk")
            .fingerprint = "00000000".into();
        let before = files(repository.path()).expect("original files");
        let error = gitmonger_core::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("stale preflight");
        assert_eq!(error.exit_code(), 2);
        assert!(
            error
                .findings
                .iter()
                .any(|finding| finding.code == "hunk.stale")
        );
        assert_eq!(files(repository.path()).expect("after files"), before);
    }
}
