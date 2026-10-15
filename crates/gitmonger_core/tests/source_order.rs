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
    fn python_package_exports_and_dynamic_members_do_not_make_speculative_edges() {
        let repository = GitRepository::new().expect("repository");
        for (path, source) in [
            ("app.py", "value = 0\n"),
            ("dynamic_app.py", "value = 0\n"),
            ("assigned_app.py", "value = 0\n"),
            ("imported_app.py", "value = 0\n"),
            ("mutation_app.py", "value = 0\n"),
            ("reexport_app.py", "value = 0\n"),
            ("pkg/__init__.py", "class Foo: pass\n"),
            ("reexport_pkg/__init__.py", "from . import Foo as Alias\n"),
            (
                "dynamic_pkg/__init__.py",
                "def __getattr__(name): return 1\n",
            ),
            ("assigned_pkg/__init__.py", "__getattr__ = lambda name: 1\n"),
            (
                "imported_pkg/__init__.py",
                "from implementation import resolver as __getattr__\n",
            ),
            (
                "mutation_pkg/__init__.py",
                "globals().update({'Widget': object()})\n",
            ),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("base source");
        }
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("app.py", "from pkg import Foo\n"),
            ("pkg/Foo.py", "value = 1\n"),
            ("dynamic_app.py", "from dynamic_pkg import Widget\n"),
            ("dynamic_pkg/Widget.py", "value = 2\n"),
            ("assigned_app.py", "from assigned_pkg import Widget\n"),
            ("assigned_pkg/Widget.py", "value = 3\n"),
            ("imported_app.py", "from imported_pkg import Widget\n"),
            ("imported_pkg/Widget.py", "value = 4\n"),
            ("mutation_app.py", "from mutation_pkg import Widget\n"),
            ("mutation_pkg/Widget.py", "value = 5\n"),
            ("reexport_app.py", "from reexport_pkg import Alias\n"),
            ("reexport_pkg/Foo.py", "value = 6\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("target source");
        }
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target commit");

        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        assert!(!analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "app.py" && dependency.prerequisite == "pkg/Foo.py"
        }));
        assert!(!analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "dynamic_app.py"
                && dependency.prerequisite == "dynamic_pkg/Widget.py"
        }));
        for (consumer, prerequisite) in [
            ("dynamic_app.py", "dynamic_pkg/Widget.py"),
            ("assigned_app.py", "assigned_pkg/Widget.py"),
            ("imported_app.py", "imported_pkg/Widget.py"),
            ("mutation_app.py", "mutation_pkg/Widget.py"),
        ] {
            assert!(!analysis.dependencies.iter().any(|dependency| {
                dependency.consumer == consumer && dependency.prerequisite == prerequisite
            }));
            assert!(
                analysis.findings.iter().any(|finding| {
                    finding.code == "order.unresolved"
                        && finding.path.as_deref() == Some(consumer)
                        && finding.message.contains("dynamic package exports")
                }),
                "findings: {:?}",
                analysis.findings
            );
        }
        assert!(
            analysis.dependencies.iter().any(|dependency| {
                dependency.consumer == "reexport_app.py"
                    && dependency.prerequisite == "reexport_pkg/Foo.py"
            }),
            "dependencies: {:?}; findings: {:?}",
            analysis.dependencies,
            analysis.findings
        );
        let report = order(repository.path(), &plan(&target, &["app.py", "pkg/Foo.py"]))
            .expect("ordering report");
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "order.forward_reference")
        );
    }

    #[test]
    fn python_empty_package_and_namespace_members_resolve_real_children() {
        let repository = GitRepository::new().expect("repository");
        for (path, source) in [
            ("plain_app.py", "value = 0\n"),
            ("plain_pkg/__init__.py", "# no exports\n"),
            ("ns/client.py", "value = 0\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("base source");
        }
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("plain_app.py", "from plain_pkg import Child\n"),
            ("plain_pkg/Child.py", "value = 1\n"),
            ("ns/client.py", "from . import child\n"),
            ("ns/child.py", "value = 2\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("target source");
        }
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target commit");
        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        let dependencies = analysis
            .dependencies
            .iter()
            .map(|dependency| {
                (
                    dependency.consumer.as_str(),
                    dependency.prerequisite.as_str(),
                )
            })
            .collect::<BTreeSet<_>>();
        assert!(
            dependencies.contains(&("plain_app.py", "plain_pkg/Child.py")),
            "dependencies: {dependencies:?}; findings: {:?}; paths: {:?}",
            analysis.findings,
            analysis.catalog.paths.keys().collect::<Vec<_>>()
        );
        assert!(
            dependencies.contains(&("ns/client.py", "ns/child.py")),
            "dependencies: {dependencies:?}; findings: {:?}",
            analysis.findings
        );
    }

    #[test]
    fn python_stub_importers_prefer_stubs_and_runtime_importers_ignore_them() {
        let repository = GitRepository::new().expect("repository");
        for (path, source) in [
            ("pkg/consumer.pyi", "value: int\n"),
            ("pkg/__init__.py", "# package\n"),
            ("runtime.py", "value = 0\n"),
            ("runpkg/__init__.py", "# package\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("base source");
        }
        repository.add_all().expect("stage base");
        repository
            .commit_at("Base", 1_700_000_000)
            .expect("base commit");
        for (path, source) in [
            ("pkg/consumer.pyi", "from .dep import value\n"),
            ("pkg/dep.py", "value = 1\n"),
            ("pkg/dep.pyi", "value: int\n"),
            ("runtime.py", "from runpkg import OnlyStub\n"),
            ("runpkg/OnlyStub.pyi", "value: int\n"),
        ] {
            repository
                .write_file(path, source.as_bytes())
                .expect("target source");
        }
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("Target", 1_700_000_001)
            .expect("target commit");
        let analysis = gitmonger_core::order::Analysis::read(repository.path(), &target, "auto")
            .expect("analysis");
        assert!(
            analysis.dependencies.iter().any(|dependency| {
                dependency.consumer == "pkg/consumer.pyi"
                    && dependency.prerequisite == "pkg/dep.pyi"
            }),
            "dependencies: {:?}; findings: {:?}",
            analysis.dependencies,
            analysis.findings
        );
        assert!(!analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "pkg/consumer.pyi" && dependency.prerequisite == "pkg/dep.py"
        }));
        assert!(!analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "runtime.py" && dependency.prerequisite == "runpkg/OnlyStub.pyi"
        }));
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
