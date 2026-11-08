#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Deterministic repositories used by gitmonger tests.
//!
//! The fixtures are created in temporary directories and are deliberately
//! built through the `git` binary.  Each repository has an isolated config,
//! fixed identity, fixed dates, and no hooks, so its object ids do not depend
//! on the developer's global Git configuration.

pub mod docs;
pub mod ranges;

mod error;
mod fixture_repository;
mod git_repository;
mod host_tools;
mod process;

pub use error::{Error, Result};
pub use fixture_repository::FixtureRepository;
pub use git_repository::GitRepository;
#[cfg(unix)]
pub use host_tools::write_executable;
pub use host_tools::{host_tool_available, skip_without_host_tool};
pub use process::{GIT_LIMITS, Limits, capture};

mod blob;
mod edge_case;
mod import_dag;
mod reference_plan;
mod rust_crate;

pub use blob::{BlobFixture, blob_fixture};
pub use edge_case::{
    EDGE_CASES, EdgeCase, EdgeCaseFixture, EdgeCasePaths, edge_case_fixture, edge_cases,
};
pub use import_dag::{ImportDag, ImportDagFixture, ImportEdge, import_dag_fixture};
pub use reference_plan::{PlanUnit, ReferencePlan};
pub use rust_crate::{RustCrateFixture, rust_crate_fixture};

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::git_repository::INITIAL_TIMESTAMP;
    use super::process::{CARGO_LIMITS, capture};
    use super::*;

    #[test]
    fn edge_case_catalog_is_complete() {
        assert_eq!(
            edge_cases(),
            &[
                EdgeCase::Binary,
                EdgeCase::Deletion,
                EdgeCase::Rename,
                EdgeCase::ModeChange,
                EdgeCase::CrLf,
                EdgeCase::UnicodePath,
                EdgeCase::Submodule,
                EdgeCase::EmptyFile,
                EdgeCase::Symlink,
                EdgeCase::LargeBlob,
                EdgeCase::CaseOnlyPaths,
            ]
        );
    }

    #[test]
    fn blob_fixture_has_68_units_and_86_paths() -> Result<()> {
        let fixture = blob_fixture()?;
        assert_eq!(fixture.plan().units.len(), 68);
        assert_eq!(fixture.paths().len(), 86);
        assert_eq!(
            fixture
                .plan()
                .units
                .iter()
                .map(|unit| unit.paths.len())
                .sum::<usize>(),
            86
        );
        let changed = fixture.fixture().repository().git(&[
            "diff",
            "--name-only",
            fixture.fixture().base_oid(),
            fixture.fixture().target_oid(),
        ])?;
        assert_eq!(changed.lines().count(), 86);
        assert_eq!(fixture.fixture().base_oid(), fixture.plan().base_oid);
        assert_eq!(fixture.fixture().target_oid(), fixture.plan().target_oid);
        assert!(fixture.reference_plan().contains("[[unit]]"));
        Ok(())
    }

    #[test]
    fn blob_fixture_is_deterministic() -> Result<()> {
        let first = blob_fixture()?;
        let second = blob_fixture()?;
        assert_eq!(
            first.fixture().target_tree_oid()?,
            second.fixture().target_tree_oid()?
        );
        assert_eq!(first.reference_plan(), second.reference_plan());
        Ok(())
    }

    // The fixture creates a symbolic link, which needs a Unix host.
    #[cfg(unix)]
    #[test]
    fn edge_case_fixture_preserves_git_entry_kinds() -> Result<()> {
        let fixture = edge_case_fixture()?;
        let repository = fixture.fixture().repository();
        let paths = fixture.paths();
        let diff = repository.git(&[
            "diff",
            "--raw",
            "--find-renames",
            fixture.fixture().base_oid(),
            fixture.fixture().target_oid(),
        ])?;
        assert!(diff.contains("deleted/removed.txt"));
        assert!(diff.contains("renames/before.txt") && diff.contains("renames/after.txt"));
        assert!(diff.contains("100644 100755"));

        let target_tree = repository.git(&["ls-tree", "-r", fixture.fixture().target_oid()])?;
        assert!(target_tree.contains("120000 blob") && target_tree.contains("links/empty-link"));
        assert!(target_tree.contains("160000 commit") && target_tree.contains("vendor/nested"));
        assert!(target_tree.contains(paths.unicode.to_string_lossy().as_ref()));
        assert!(target_tree.contains(paths.case_only[0].to_string_lossy().as_ref()));
        assert!(target_tree.contains(paths.case_only[1].to_string_lossy().as_ref()));

        let large_spec = format!(
            "{}:{}",
            fixture.fixture().target_oid(),
            paths.large_blob.display()
        );
        let large_size = repository.git(&["cat-file", "-s", &large_spec])?;
        assert_eq!(large_size.trim(), (100 * 1024 * 1024).to_string());
        Ok(())
    }

    #[test]
    fn rust_fixture_compiles_and_declares_three_modules() -> Result<()> {
        let fixture = rust_crate_fixture()?;
        let root = fs::read_to_string(fixture.lib_path())?;
        assert_eq!(root.matches("pub mod ").count(), 3);
        let mut command = Command::new("cargo");
        command
            .args([
                "check",
                "--locked",
                "--offline",
                "--quiet",
                "--manifest-path",
            ])
            .arg(fixture.manifest_path())
            .env("CARGO_NET_OFFLINE", "true");
        let output = capture(&mut command, CARGO_LIMITS, b"")?;
        assert!(
            output.status.success(),
            "cargo check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fixture
                .fixture()
                .repository()
                .git(&["status", "--porcelain"])?
                .is_empty(),
            "target Cargo gate changed tracked or unignored files"
        );
        Ok(())
    }

    #[test]
    fn rust_fixture_base_passes_locked_gate_and_spine_has_four_hunks() -> Result<()> {
        let fixture = rust_crate_fixture()?;
        let repository = fixture.fixture().repository();
        repository.git(&["checkout", "--detach", fixture.fixture().base_oid()])?;
        let mut command = Command::new("cargo");
        command
            .args(["check", "--locked", "--offline", "--quiet"])
            .current_dir(repository.path());
        let output = capture(&mut command, CARGO_LIMITS, b"")?;
        assert!(
            output.status.success(),
            "base Cargo gate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let patch = repository.git(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "-U0",
            fixture.fixture().base_oid(),
            fixture.fixture().target_oid(),
            "--",
            "src/lib.rs",
        ])?;
        assert_eq!(
            patch.lines().filter(|line| line.starts_with("@@ ")).count(),
            4
        );
        Ok(())
    }

    #[test]
    fn import_dag_fixture_has_expected_edges() -> Result<()> {
        let fixture = import_dag_fixture()?;
        assert_eq!(fixture.dag().nodes.len(), 7);
        assert_eq!(fixture.dag().edges.len(), 7);
        assert!(
            fixture
                .dag()
                .edges
                .iter()
                .any(|edge| edge.importer == Path::new("src/api.rs")
                    && edge.imported == Path::new("src/storage.rs"))
        );
        assert!(
            fixture
                .dag()
                .edges
                .iter()
                .any(|edge| edge.importer == Path::new("python/api.py")
                    && edge.imported == Path::new("python/storage.py"))
        );
        Ok(())
    }

    #[test]
    fn git_repository_isolated_from_global_identity() -> Result<()> {
        let repository = GitRepository::new()?;
        repository.write_file(Path::new("file"), b"content")?;
        repository.add_all()?;
        let commit = repository.commit_at("fixture: deterministic", INITIAL_TIMESTAMP)?;
        // Raw dates read the same on every Git; strict ISO renders UTC as `+00:00`
        // on older Git and as `Z` on newer Git.
        let author = repository.git(&[
            "show",
            "-s",
            "--date=raw",
            "--format=%an <%ae> %ad",
            &commit,
        ])?;
        assert_eq!(
            author.trim(),
            "gitmonger fixture <fixture@gitmonger.invalid> 1700000000 +0000"
        );
        Ok(())
    }

    #[test]
    fn git_repository_uses_an_empty_init_template() -> Result<()> {
        let repository = GitRepository::new()?;
        let hooks = repository.path().join(".git/hooks");
        match fs::read_dir(hooks) {
            Ok(mut entries) => assert!(entries.next().is_none()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn host_tool_lookup_requires_an_executable_file() -> Result<()> {
        const MISSING: &str = "gitmonger-fixture-missing-host-tool";
        assert!(host_tool_available("sh"));
        assert!(!host_tool_available(MISSING));
        assert!(!skip_without_host_tool("lookup test", &[MISSING, "sh"]));
        assert!(skip_without_host_tool("lookup test", &[MISSING]));
        assert!(skip_without_host_tool("lookup test", &[]));

        let directory = tempfile::tempdir()?;
        let plain = directory.path().join("plain");
        fs::write(&plain, b"#!/bin/sh\n")?;
        let executable = directory.path().join("tool");
        write_executable(&executable, b"#!/bin/sh\n")?;
        let missing = directory.path().join(MISSING);
        for (path, expected) in [(&plain, false), (&executable, true), (&missing, false)] {
            let path = path.to_str().ok_or(Error::InvalidPath(path.clone()))?;
            assert_eq!(host_tool_available(path), expected, "{path}");
        }
        assert!(!host_tool_available(&directory.path().to_string_lossy()));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_file_rejects_symlink_parent_escape() -> Result<()> {
        let repository = GitRepository::new()?;
        let outside = tempfile::tempdir()?;
        repository.symlink(outside.path(), "link")?;

        assert!(matches!(
            repository.write_file("link/escaped", b"outside"),
            Err(Error::InvalidPath(_))
        ));
        assert!(!outside.path().join("escaped").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_helpers_reject_final_symlink_escape() -> Result<()> {
        let repository = GitRepository::new()?;
        let outside = tempfile::tempdir()?;
        let external_file = outside.path().join("file");
        fs::write(&external_file, b"original")?;
        repository.symlink(&external_file, "link")?;

        assert!(matches!(
            repository.write_file("link", b"changed"),
            Err(Error::InvalidPath(_))
        ));
        assert!(matches!(
            repository.write_repeated("link", b'X', 3),
            Err(Error::InvalidPath(_))
        ));
        assert_eq!(fs::read(external_file)?, b"original");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn mutating_helpers_reject_symlink_parents_but_accept_symlink_endpoints() -> Result<()> {
        let repository = GitRepository::new()?;
        let outside = tempfile::tempdir()?;
        let external_file = outside.path().join("file");
        fs::write(&external_file, b"outside")?;
        repository.symlink(outside.path(), "link")?;
        repository.write_file("source", b"inside")?;

        assert!(matches!(
            repository.remove_file("link/file"),
            Err(Error::InvalidPath(_))
        ));
        assert!(matches!(
            repository.rename("link/file", "moved"),
            Err(Error::InvalidPath(_))
        ));
        assert!(matches!(
            repository.rename("source", "link/moved"),
            Err(Error::InvalidPath(_))
        ));
        assert!(matches!(
            repository.symlink(Path::new("target"), "link/new-link"),
            Err(Error::InvalidPath(_))
        ));
        assert!(matches!(
            repository.set_executable("link/file"),
            Err(Error::InvalidPath(_))
        ));
        assert!(fs::symlink_metadata(outside.path().join("new-link")).is_err());
        assert_eq!(fs::read(&external_file)?, b"outside");
        assert_eq!(fs::read(repository.path().join("source"))?, b"inside");

        repository.symlink(&external_file, "endpoint")?;
        repository.remove_file("endpoint")?;
        repository.symlink(&external_file, "endpoint")?;
        repository.rename("endpoint", "renamed-endpoint")?;
        assert!(
            fs::symlink_metadata(repository.path().join("renamed-endpoint"))?
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(external_file)?, b"outside");
        Ok(())
    }

    #[test]
    fn reference_plan_rejects_invalid_paths() {
        let plan = ReferencePlan {
            base_oid: "base".to_owned(),
            target_oid: "target".to_owned(),
            units: vec![PlanUnit {
                message: "invalid path".to_owned(),
                paths: vec![PathBuf::from("../escape")],
            }],
        };
        assert!(matches!(
            plan.to_toml(),
            Err(Error::InvalidPath(path)) if path == Path::new("../escape")
        ));
    }

    #[test]
    fn reference_plan_escapes_toml_controls_and_preserves_backslashes() -> Result<()> {
        let plan = ReferencePlan {
            base_oid: "base".to_owned(),
            target_oid: "target".to_owned(),
            units: vec![PlanUnit {
                message: "line\tbreak\nnext\0".to_owned(),
                paths: vec![PathBuf::from(r"literal\name")],
            }],
        };
        let rendered = plan.to_toml()?;
        assert!(rendered.contains(r#"message = "line\tbreak\nnext\u0000""#));
        assert!(rendered.contains(r#"paths = ["literal\\name"]"#));
        Ok(())
    }
}
