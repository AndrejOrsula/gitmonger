//! Review regressions for conservative dependency-root resolution.

use std::collections::BTreeSet;

use gitmonger_core::model::{Meta, Plan, Policy, Timestamps, Unit};
use gitmonger_core::order::{Analysis, PathDependency};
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

    assert_eq!(analysis.dependencies, [] as [PathDependency; 0]);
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
    assert!(edges.is_empty(), "edges: {edges:?}");
    assert!(
        !analysis
            .findings
            .iter()
            .any(|finding| finding.path.as_deref() == Some("main.c")),
        "findings: {:?}",
        analysis.findings
    );
}

#[test]
fn rust_explicit_binary_root_resolves_its_modules_without_library_edges() {
    let repository = GitRepository::new().expect("repository");
    for (path, source) in [
        (
            "Cargo.toml",
            b"[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\nautobins = false\n\n[lib]\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"tool\"\npath = \"src/bin/tool.rs\"\n".as_slice(),
        ),
        ("src/lib.rs", b"pub mod helper;\n".as_slice()),
        ("src/helper.rs", b"pub fn value() -> u8 { 11 }\n".as_slice()),
        ("src/bin/tool.rs", b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value(); }\n".as_slice()),
        ("src/bin/helper.rs", b"pub fn value() -> u8 { 2 }\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("fixture file");
    }
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file(
            "src/bin/tool.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value() + 1; }\n",
        )
        .expect("binary consumer");
    repository
        .write_file("src/bin/helper.rs", b"pub fn value() -> u8 { 3 }\n")
        .expect("binary helper");
    repository
        .write_file("src/helper.rs", b"pub fn value() -> u8 { 12 }\n")
        .expect("library helper");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    assert!(
        analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "src/bin/tool.rs"
                && dependency.prerequisite == "src/bin/helper.rs"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
    assert!(
        !analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "src/bin/tool.rs" && dependency.prerequisite == "src/helper.rs"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
    assert!(
        !analysis.findings.iter().any(|finding| {
            finding.code == "order.unresolved" && finding.path.as_deref() == Some("src/bin/tool.rs")
        }),
        "findings: {:?}; dependencies: {:?}",
        analysis.findings,
        analysis.dependencies
    );
}

#[test]
fn rust_implicit_binary_root_uses_the_cargo_bin_target_directory() {
    let repository = GitRepository::new().expect("repository");
    for (path, source) in [
        (
            "Cargo.toml",
            b"[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n".as_slice(),
        ),
        ("src/lib.rs", b"pub mod helper;\n".as_slice()),
        ("src/helper.rs", b"pub fn value() -> u8 { 11 }\n".as_slice()),
        (
            "src/bin/tool.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value(); }\n".as_slice(),
        ),
        (
            "src/bin/helper.rs",
            b"pub fn value() -> u8 { 2 }\n".as_slice(),
        ),
    ] {
        repository.write_file(path, source).expect("fixture file");
    }
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file(
            "src/bin/tool.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value() + 1; }\n",
        )
        .expect("binary consumer");
    repository
        .write_file("src/bin/helper.rs", b"pub fn value() -> u8 { 3 }\n")
        .expect("binary helper");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    assert!(
        analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "src/bin/tool.rs"
                && dependency.prerequisite == "src/bin/helper.rs"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
    assert!(
        !analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "src/bin/tool.rs" && dependency.prerequisite == "src/helper.rs"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
}

#[test]
fn rust_default_main_uses_its_root_when_library_path_is_custom() {
    let repository = GitRepository::new().expect("repository");
    for (path, source) in [
        (
            "Cargo.toml",
            b"[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\npath = \"library/lib.rs\"\n".as_slice(),
        ),
        ("library/lib.rs", b"pub mod helper;\n".as_slice()),
        ("library/helper.rs", b"pub fn value() -> u8 { 11 }\n".as_slice()),
        (
            "src/main.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value(); }\n".as_slice(),
        ),
        ("src/helper.rs", b"pub fn value() -> u8 { 2 }\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("fixture file");
    }
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file(
            "src/main.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value() + 1; }\n",
        )
        .expect("binary consumer");
    repository
        .write_file("src/helper.rs", b"pub fn value() -> u8 { 3 }\n")
        .expect("binary helper");
    repository
        .write_file("library/helper.rs", b"pub fn value() -> u8 { 12 }\n")
        .expect("library helper");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    for start_line in [0, 1] {
        assert!(
            analysis.dependencies.iter().any(|dependency| {
                dependency.consumer == "src/main.rs"
                    && dependency.prerequisite == "src/helper.rs"
                    && dependency.start_line == start_line
            }),
            "dependencies: {:?}",
            analysis.dependencies
        );
    }
    assert!(
        !analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "src/main.rs" && dependency.prerequisite == "library/helper.rs"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
    assert!(
        !analysis.findings.iter().any(|finding| {
            finding.code == "order.unresolved" && finding.path.as_deref() == Some("src/main.rs")
        }),
        "findings: {:?}; dependencies: {:?}",
        analysis.findings,
        analysis.dependencies
    );
}

#[test]
fn rust_does_not_infer_virtual_workspace_disabled_lib_or_deep_bin_roots() {
    let repository = GitRepository::new().expect("repository");
    for (path, source) in [
        ("Cargo.toml", b"[workspace]\nmembers = [\"member\"]\n".as_slice()),
        ("src/bin/tool.rs", b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value(); }\n".as_slice()),
        ("src/bin/helper.rs", b"pub fn value() -> u8 { 1 }\n".as_slice()),
        ("member/Cargo.toml", b"[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2024\"\nautolib = false\n".as_slice()),
        ("member/src/lib.rs", b"mod helper;\nuse crate::helper::value;\npub fn run() { let _ = value(); }\n".as_slice()),
        ("member/src/helper.rs", b"pub fn value() -> u8 { 2 }\n".as_slice()),
        ("member/src/bin/tool/nested/main.rs", b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value(); }\n".as_slice()),
        ("member/src/bin/tool/nested/helper.rs", b"pub fn value() -> u8 { 3 }\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("fixture file");
    }
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    for (path, source) in [
        (
            "src/bin/tool.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value() + 1; }\n"
                .as_slice(),
        ),
        (
            "src/bin/helper.rs",
            b"pub fn value() -> u8 { 4 }\n".as_slice(),
        ),
        (
            "member/src/lib.rs",
            b"mod helper;\nuse crate::helper::value;\npub fn run() { let _ = value() + 1; }\n"
                .as_slice(),
        ),
        (
            "member/src/helper.rs",
            b"pub fn value() -> u8 { 5 }\n".as_slice(),
        ),
        (
            "member/src/bin/tool/nested/main.rs",
            b"mod helper;\nuse crate::helper::value;\nfn main() { let _ = value() + 1; }\n"
                .as_slice(),
        ),
        (
            "member/src/bin/tool/nested/helper.rs",
            b"pub fn value() -> u8 { 6 }\n".as_slice(),
        ),
    ] {
        repository.write_file(path, source).expect("target file");
    }
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    assert!(
        !analysis.dependencies.iter().any(|dependency| {
            matches!(
                dependency.consumer.as_str(),
                "src/bin/tool.rs" | "member/src/lib.rs" | "member/src/bin/tool/nested/main.rs"
            )
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
}

#[test]
fn go_resolution_does_not_cross_a_nested_module_boundary() {
    let repository = GitRepository::new().expect("repository");
    for (path, source) in [
        ("go.mod", b"module example.test/root\n\ngo 1.22\n".as_slice()),
        (
            "nested/go.mod",
            b"module example.test/nested\n\ngo 1.22\n".as_slice(),
        ),
        ("main.go", b"package main\nimport \"example.test/root/nested/model\"\nfunc main() { model.Value() }\n".as_slice()),
        ("nested/model/m.go", b"package model\nfunc Value() int { return 1 }\n".as_slice()),
    ] {
        repository.write_file(path, source).expect("fixture file");
    }
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file("main.go", b"package main\nimport \"example.test/root/nested/model\"\nfunc main() { _ = model.Value() }\n")
        .expect("consumer");
    repository
        .write_file(
            "nested/model/m.go",
            b"package model\nfunc Value() int { return 2 }\n",
        )
        .expect("nested module source");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");

    assert!(
        !analysis.dependencies.iter().any(|dependency| {
            dependency.consumer == "main.go" && dependency.prerequisite == "nested/model/m.go"
        }),
        "dependencies: {:?}",
        analysis.dependencies
    );
}

#[test]
fn oversized_order_unit_count_is_rejected_before_assignment_bounds() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("README", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_file("changed.py", b"value = 1\n")
        .expect("target file");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");
    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");
    let mut plan = Plan {
        meta: Meta {
            target,
            base: "auto".into(),
            timestamps: Timestamps::default(),
            schedule: None,
        },
        policy: Policy::default(),
        units: vec![Unit {
            message: "unit".into(),
            body: None,
            paths: vec!["x".repeat(gitmonger_core::limits::MAX_PLAN_PATH_BYTES + 1)],
            hunks: Vec::new(),
        }],
    };
    plan.units.resize(
        gitmonger_core::limits::MAX_SPLIT_COMMITS + 1,
        Unit {
            message: "unit".into(),
            body: None,
            paths: Vec::new(),
            hunks: Vec::new(),
        },
    );

    let error = analysis.report(&plan).expect_err("unit limit is early");

    assert_eq!(error.code(), "order.resources");
    assert!(error.to_string().contains("plan exceeds 100000 units"));
}
