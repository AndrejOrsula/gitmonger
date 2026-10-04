//! Dependency diagnostics against real endpoint objects.

#[cfg(test)]
mod tests {
    use gitmonger_core::{Meta, Plan, Policy, Timestamps, Unit, order::order};
    use gitmonger_fixtures::GitRepository;
    use std::collections::BTreeSet;

    fn plan(target: &str, paths: &[&str]) -> Plan {
        Plan {
            meta: Meta {
                target: target.into(),
                base: "auto".into(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: paths
                .iter()
                .map(|path| Unit {
                    message: format!("Update {path}"),
                    body: None,
                    paths: vec![(*path).into()],
                    hunks: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn extraction_matches_the_recorded_mixed_language_dag() {
        let fixture = gitmonger_fixtures::import_dag_fixture().expect("DAG fixture");
        let analysis = gitmonger_core::order::Analysis::read(
            fixture.fixture().path(),
            fixture.fixture().target_oid(),
            "auto",
        )
        .expect("analysis");
        let actual = analysis
            .dependencies
            .iter()
            .map(|dependency| {
                (
                    dependency.consumer.as_str(),
                    dependency.prerequisite.as_str(),
                )
            })
            .collect::<BTreeSet<_>>();
        let expected = fixture
            .dag()
            .edges
            .iter()
            .map(|edge| {
                (
                    edge.importer.to_str().expect("fixture path"),
                    edge.imported.to_str().expect("fixture path"),
                )
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn rust_macro_expression_dependency_is_observed() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("Rust fixture");
        let analysis = gitmonger_core::order::Analysis::read(
            fixture.fixture().path(),
            fixture.fixture().target_oid(),
            "auto",
        )
        .expect("analysis");
        assert!(
            analysis
                .dependencies
                .iter()
                .any(|dependency| dependency.consumer == "src/gamma.rs"
                    && dependency.prerequisite == "src/beta.rs")
        );
        assert!(
            analysis
                .dependencies
                .iter()
                .any(|dependency| dependency.consumer == "src/lib.rs"
                    && dependency.prerequisite == "src/gamma.rs"
                    && !dependency.declaration)
        );
    }

    #[test]
    fn python_spine_import_hunks_keep_their_dependency_edges() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("pkg/__init__.py", b"# Package.\n")
            .expect("base");
        repository.add_all().expect("stage");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("pkg/__init__.py", b"# Package.\nfrom .dep import value\n")
            .expect("spine");
        repository
            .write_file("pkg/dep.py", b"value = 42\n")
            .expect("dependency");
        repository.add_all().expect("stage");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target");
        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        let hunk = analysis
            .catalog
            .paths
            .get("pkg/__init__.py")
            .expect("spine path")
            .info
            .hunks
            .first()
            .expect("import hunk");
        let mut input = plan(&target, &["pkg/__init__.py", "pkg/dep.py"]);
        let unit = input.units.first_mut().expect("first unit");
        unit.paths.clear();
        unit.hunks.push(gitmonger_core::Hunk {
            path: "pkg/__init__.py".into(),
            index: hunk.index,
            fingerprint: hunk.fingerprint.clone(),
            lines: None,
        });
        let report = analysis.report(&input).expect("report");
        assert_eq!(report.exit_code(), 2);
        assert_eq!(report.suggested_order, [2, 1]);
        assert!(
            report
                .edges
                .iter()
                .any(|edge| edge.before == 2 && edge.after == 1)
        );
    }

    #[test]
    fn ambiguous_python_candidates_warn_without_inventing_edges() {
        let repository = GitRepository::new().expect("repository");
        repository.write_file("README", b"base\n").expect("base");
        repository.add_all().expect("stage");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("main.py", "import candidate\nimport candidate.missing\n"),
            ("candidate.py", "value = 1\n"),
            ("candidate/__init__.py", "value = 2\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("source");
        }
        repository.add_all().expect("stage");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target");
        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        assert_eq!(
            analysis.dependencies,
            [] as [gitmonger_core::order::PathDependency; 0]
        );
        assert!(
            analysis
                .findings
                .iter()
                .any(|finding| finding.code == "order.unresolved"
                    && finding.message.contains("multiple endpoint candidates"))
        );
    }

    #[test]
    fn python_absolute_imports_ignore_sibling_candidates() {
        let repository = GitRepository::new().expect("repository");
        repository.write_file("README", b"base\n").expect("base");
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("pkg/main.py", "import candidate\n"),
            ("pkg/candidate.py", "value = 1\n"),
            ("candidate.py", "value = 2\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("source");
        }
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target");

        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        assert_eq!(
            analysis
                .dependencies
                .iter()
                .map(|dependency| {
                    (
                        dependency.consumer.as_str(),
                        dependency.prerequisite.as_str(),
                    )
                })
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([("pkg/main.py", "candidate.py")])
        );
    }

    #[test]
    fn python_absolute_import_roots_are_ambiguous_conservatively() {
        let repository = GitRepository::new().expect("repository");
        repository.write_file("README", b"base\n").expect("base");
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("pkg/main.py", "import candidate\n"),
            ("candidate.py", "value = 1\n"),
            ("src/candidate.py", "value = 2\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("source");
        }
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target");

        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        assert_eq!(
            analysis.dependencies,
            [] as [gitmonger_core::order::PathDependency; 0]
        );
        assert!(analysis.findings.iter().any(|finding| {
            finding.code == "order.unresolved"
                && finding.message.contains("multiple endpoint candidates")
                && finding.message.contains("candidate.py")
                && finding.message.contains("src/candidate.py")
        }));
    }

    #[test]
    fn imports_are_read_from_objects_and_forward_references_name_units() {
        let repository = GitRepository::new().expect("repository");
        repository.write_file("README", b"base\n").expect("base");
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("commit base");
        repository
            .write_file(
                "a.py",
                b"from z import value\n\ndef result():\n    return value\n",
            )
            .expect("consumer");
        repository
            .write_file("z.py", b"value = 42\n")
            .expect("provider");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("commit target");
        let input = plan(&target, &["a.py", "z.py"]);
        let report = order(repository.path(), &input).expect("report");
        assert_eq!(report.exit_code(), 2);
        assert_eq!(report.suggested_order, [2, 1]);
        assert!(report.findings.iter().any(|finding| finding.code == "order.forward_reference" && finding.unit == Some(1)));
        assert_eq!(repository.head_oid().expect("head"), target);
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
        assert_eq!(input.units.first().expect("first").paths, ["a.py"]);
        repository
            .write_file("a.py", b"# working copy has no imports\n")
            .expect("dirty bytes");
        let dirty = order(repository.path(), &input).expect("dirty report");
        assert_eq!(dirty.edges, report.edges);
        assert!(
            dirty
                .findings
                .iter()
                .any(|finding| finding.code == "repo.dirty")
        );
    }

    #[test]
    fn cycles_report_complete_components_without_losing_downstream_nodes() {
        let repository = GitRepository::new().expect("repository");
        repository.write_file("README", b"base\n").expect("base");
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, bytes) in [
            ("a.py", "import b\n"),
            ("b.py", "import a\n"),
            ("c.py", "import b\n"),
        ] {
            repository
                .write_file(path, bytes.as_bytes())
                .expect("module");
        }
        repository.add_all().expect("stage modules");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("commit target");
        let report =
            order(repository.path(), &plan(&target, &["c.py", "b.py", "a.py"])).expect("report");
        assert_eq!(report.cycles, [vec![2, 3]]);
        assert_eq!(report.suggested_order, [2, 3, 1]);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "order.cycle")
        );
    }

    #[test]
    fn deleted_dependency_requires_its_consumer_update_first() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("a.py", b"from z import value\n")
            .expect("consumer");
        repository
            .write_file("z.py", b"value = 42\n")
            .expect("provider");
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("commit base");
        repository
            .write_file("a.py", b"value = 0\n")
            .expect("updated consumer");
        repository.remove_file("z.py").expect("remove provider");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target");
        let report = order(repository.path(), &plan(&target, &["z.py", "a.py"])).expect("report");
        assert_eq!(report.exit_code(), 2);
        assert_eq!(report.suggested_order, [2, 1]);
        assert!(
            report
                .edges
                .iter()
                .any(|edge| edge.deletion && edge.before == 2 && edge.after == 1)
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "order.forward_reference"
                    && finding.unit == Some(1)
                    && finding.path.as_deref() == Some("z.py"))
        );
    }
}
