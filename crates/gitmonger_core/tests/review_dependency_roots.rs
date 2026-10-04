//! Review regressions for conservative dependency-root resolution.

use std::collections::BTreeSet;

use gitmonger_core::order::Analysis;
use gitmonger_fixtures::GitRepository;

#[test]
fn python_relative_import_above_top_level_has_no_repository_edge() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file("pkg/api.py", b"from ..pkg import value\n")
        .expect("consumer");
    repository
        .write_file("pkg.py", b"value = 1\n")
        .expect("candidate");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    assert_eq!(
        analysis.dependencies,
        [] as [gitmonger_core::order::PathDependency; 0]
    );
    assert!(analysis.findings.iter().any(|finding| {
        finding.code == "order.unresolved"
            && finding.path.as_deref() == Some("pkg/api.py")
            && finding.message.contains("..pkg")
    }));
}

#[test]
fn python_relative_import_keeps_namespace_edge_inside_known_src_root() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file(
            "src/pkg/api.py",
            b"from .child import value\nfrom ..pkg import value\n",
        )
        .expect("consumer");
    repository
        .write_file("src/pkg/child.py", b"value = 1\n")
        .expect("namespace child");
    repository
        .write_file("src/pkg.py", b"value = 2\n")
        .expect("above-root candidate");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    let edges = analysis
        .dependencies
        .iter()
        .map(|dependency| {
            (
                dependency.consumer.as_str(),
                dependency.prerequisite.as_str(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        edges,
        BTreeSet::from([("src/pkg/api.py", "src/pkg/child.py")])
    );
    assert!(analysis.findings.iter().any(|finding| {
        finding.code == "order.unresolved"
            && finding.path.as_deref() == Some("src/pkg/api.py")
            && finding.message.contains("..pkg")
    }));
}

#[test]
fn python_nested_src_package_uses_its_explicit_parent_package() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    for (path, source) in [
        ("pkg/__init__.py", b"".as_slice()),
        ("pkg/src/__init__.py", b"".as_slice()),
        ("pkg/src/api.py", b"from ..helper import value\n".as_slice()),
        ("pkg/helper.py", b"value = 1\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("package file");
    }
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    let edges = analysis
        .dependencies
        .iter()
        .map(|dependency| {
            (
                dependency.consumer.as_str(),
                dependency.prerequisite.as_str(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(edges, BTreeSet::from([("pkg/src/api.py", "pkg/helper.py")]));
}

#[test]
fn top_level_src_package_marker_allows_relative_imports_within_src() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    for (path, source) in [
        ("src/__init__.py", b"".as_slice()),
        ("src/api.py", b"from .helper import value\n".as_slice()),
        ("src/helper.py", b"value = 1\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("package file");
    }
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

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
        BTreeSet::from([("src/api.py", "src/helper.py")])
    );
}

#[test]
fn absolute_quoted_c_include_is_external_even_when_repository_path_matches() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file(
            "main.c",
            b"#include \"/foo.h\"\nint main(void) { return 0; }\n",
        )
        .expect("consumer");
    repository
        .write_file("foo.h", b"#define VALUE 1\n")
        .expect("candidate");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    let edges = analysis
        .dependencies
        .iter()
        .map(|dependency| {
            (
                dependency.consumer.as_str(),
                dependency.prerequisite.as_str(),
            )
        })
        .collect::<BTreeSet<_>>();
    assert!(edges.is_empty());
    assert!(
        !analysis
            .findings
            .iter()
            .any(|finding| finding.path.as_deref() == Some("main.c"))
    );
}
