//! Filesystem entry edge-case repository fixture.

use std::path::{Path, PathBuf};

use super::git_repository::{INITIAL_TIMESTAMP, TARGET_TIMESTAMP, require_case_sensitive_paths};
use super::{FixtureRepository, GitRepository, Result};

/// Edge cases represented by [`edge_case_fixture`].
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum EdgeCase {
    /// A blob containing NUL and non-text bytes.
    Binary,
    /// A path present in the parent and absent in the target.
    Deletion,
    /// A path moved without changing its bytes.
    Rename,
    /// A regular file whose executable bit changes.
    ModeChange,
    /// Text containing CRLF line endings.
    CrLf,
    /// A path containing non-ASCII Unicode characters.
    UnicodePath,
    /// A gitlink pointing at a commit in a nested temporary repository.
    Submodule,
    /// A zero-byte regular file.
    EmptyFile,
    /// A symbolic link entry.
    Symlink,
    /// A deterministic 100 MiB blob.
    LargeBlob,
    /// Two regular files whose names differ only by case.
    CaseOnlyPaths,
}

/// The complete filesystem edge-case catalog.
pub const EDGE_CASES: &[EdgeCase] = &[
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
];

/// Return the complete filesystem edge-case catalog.
#[must_use]
pub fn edge_cases() -> &'static [EdgeCase] {
    EDGE_CASES
}

/// Paths used by the edge-case fixture.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct EdgeCasePaths {
    /// Binary blob path.
    pub binary: PathBuf,
    /// Deleted parent path.
    pub deleted: PathBuf,
    /// Rename source path in the parent.
    pub renamed_from: PathBuf,
    /// Rename destination path in the target.
    pub renamed_to: PathBuf,
    /// Executable-bit path.
    pub mode_changed: PathBuf,
    /// CRLF text path.
    pub crlf: PathBuf,
    /// Unicode path.
    pub unicode: PathBuf,
    /// Gitlink path.
    pub submodule: PathBuf,
    /// Empty-file path.
    pub empty: PathBuf,
    /// Symlink path.
    pub symlink: PathBuf,
    /// 100 MiB blob path.
    pub large_blob: PathBuf,
    /// The two case-only paths.
    pub case_only: [PathBuf; 2],
}

impl Default for EdgeCasePaths {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("binary/data.bin"),
            deleted: PathBuf::from("deleted/removed.txt"),
            renamed_from: PathBuf::from("renames/before.txt"),
            renamed_to: PathBuf::from("renames/after.txt"),
            mode_changed: PathBuf::from("scripts/run.sh"),
            crlf: PathBuf::from("text/crlf.txt"),
            unicode: PathBuf::from("unicode/naïve-文件.txt"),
            submodule: PathBuf::from("vendor/nested"),
            empty: PathBuf::from("empty/zero.dat"),
            symlink: PathBuf::from("links/empty-link"),
            large_blob: PathBuf::from("large/blob-100m.bin"),
            case_only: [
                PathBuf::from("case/Name.txt"),
                PathBuf::from("case/name.txt"),
            ],
        }
    }
}

/// The repository containing all filesystem edge cases.
#[derive(Debug)]
pub struct EdgeCaseFixture {
    fixture: FixtureRepository,
    nested: GitRepository,
    paths: EdgeCasePaths,
}

impl EdgeCaseFixture {
    /// Access the fixture repository and its commit ids.
    #[must_use]
    pub fn fixture(&self) -> &FixtureRepository {
        &self.fixture
    }

    /// Access the nested repository used by the gitlink.
    #[must_use]
    pub fn nested_repository(&self) -> &GitRepository {
        &self.nested
    }

    /// Return paths identifying each edge case.
    #[must_use]
    pub fn paths(&self) -> &EdgeCasePaths {
        &self.paths
    }
}

/// Build the repository containing every edge case listed in [`EDGE_CASES`].
///
/// # Errors
///
/// Returns [`crate::Error`] if the temporary repositories, filesystem entries, or
/// Git commits cannot be created.
pub fn edge_case_fixture() -> Result<EdgeCaseFixture> {
    let repository = GitRepository::new()?;
    require_case_sensitive_paths(&repository)?;
    let paths = EdgeCasePaths::default();

    repository.write_file(&paths.deleted, b"this file is removed in the target\n")?;
    repository.write_file(
        &paths.renamed_from,
        b"the bytes stay the same across the rename\n",
    )?;
    repository.write_file(&paths.mode_changed, b"#!/bin/sh\necho fixture\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: edge cases base", INITIAL_TIMESTAMP)?;

    repository.remove_file(&paths.deleted)?;
    repository.rename(&paths.renamed_from, &paths.renamed_to)?;
    repository.set_executable(&paths.mode_changed)?;
    repository.write_file(&paths.binary, &[0, 1, 2, 3, 0, 255, 128, 13, 10])?;
    repository.write_file(&paths.crlf, b"first\r\nsecond\r\n")?;
    repository.write_file(&paths.unicode, "Unicode path\n".as_bytes())?;
    repository.write_file(&paths.empty, &[])?;
    repository.write_file(PathBuf::from("empty/empty-target.txt"), b"target\n")?;
    repository.symlink(Path::new("../empty/empty-target.txt"), &paths.symlink)?;
    repository.write_repeated(&paths.large_blob, b'G', 100 * 1024 * 1024)?;
    repository.write_file(&paths.case_only[0], b"upper\n")?;
    repository.write_file(&paths.case_only[1], b"lower\n")?;

    let nested = GitRepository::new()?;
    nested.write_file(Path::new("README"), b"nested fixture\n")?;
    nested.add_all()?;
    let nested_commit = nested.commit_at("fixture: nested commit", INITIAL_TIMESTAMP)?;

    repository.add_all()?;
    repository.stage_gitlink(&paths.submodule, &nested_commit)?;
    let target = repository.commit_at("fixture: edge cases target", TARGET_TIMESTAMP)?;
    Ok(EdgeCaseFixture {
        fixture: FixtureRepository::new(repository, base, target),
        nested,
        paths,
    })
}
