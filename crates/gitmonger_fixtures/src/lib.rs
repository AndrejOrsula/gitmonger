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

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::string::FromUtf8Error;

use tempfile::{NamedTempFile, TempDir, tempdir};
use thiserror::Error as ThisError;

const AUTHOR_NAME: &str = "gitmonger fixture";
const AUTHOR_EMAIL: &str = "fixture@gitmonger.invalid";
const INITIAL_TIMESTAMP: i64 = 1_700_000_000;
const TARGET_TIMESTAMP: i64 = INITIAL_TIMESTAMP + 1;
const CHUNK: [u8; 8192] = [b'G'; 8192];

/// Errors returned while constructing or inspecting a fixture repository.
#[derive(Debug, ThisError)]
pub enum Error {
    /// An operating-system operation failed.
    #[error("fixture I/O failed: {0}")]
    Io(#[from] io::Error),
    /// A Git command returned a non-zero status.
    #[error(
        "git command `{command}` failed with status {status:?}\nstdout: {stdout}\nstderr: {stderr}"
    )]
    Git {
        /// The argument vector rendered as a command line.
        command: String,
        /// The process exit code, if the process returned normally.
        status: Option<i32>,
        /// Captured standard output.
        stdout: String,
        /// Captured standard error.
        stderr: String,
    },
    /// Git returned bytes that were not UTF-8 where text was expected.
    #[error("git output was not UTF-8: {0}")]
    Utf8(#[from] FromUtf8Error),
    /// A path was not repository-relative or would traverse a symlink.
    #[error("fixture path is not allowed: {0}")]
    InvalidPath(PathBuf),
    /// The host cannot represent a requested filesystem feature.
    #[error("fixture requires unsupported host feature: {0}")]
    Unsupported(&'static str),
}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Create an executable file at `path` without this process ever holding a
/// writable descriptor to it.
///
/// Test binaries run tests on many threads, and a child forked by one thread
/// holds a copy of every descriptor open at that instant until it execs.
/// Executing a file while such a copy is still open for writing fails with
/// `ETXTBSY` ("Text file busy"), so a fake tool written by this process with
/// `fs::write` can intermittently fail to start under load. Here a `sh` child
/// creates and writes the file; only the mode change, which needs no
/// descriptor, happens in this process.
///
/// # Errors
///
/// Returns [`Error::Io`] if the shell cannot be started or fed, cannot write a
/// new file at `path`, or the mode cannot be changed.
#[cfg(unix)]
pub fn write_executable(path: &Path, contents: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    // `set -C` refuses to replace an existing file, like `File::create_new`.
    let mut child = Command::new("sh")
        .args(["-c", "set -C && cat > \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("shell stdin is unavailable"))
        .and_then(|mut stdin| stdin.write_all(contents));
    let status = child.wait()?;
    written?;
    if !status.success() {
        let message = format!("could not write {}: shell {status}", path.display());
        return Err(io::Error::other(message).into());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Return whether `program` names an executable file that a `PATH` search
/// finds.
///
/// A `program` with more than one path component is checked as given. Hosts
/// other than Unix also try each `PATHEXT` extension.
#[must_use]
pub fn host_tool_available(program: &str) -> bool {
    let program = Path::new(program);
    if program.components().count() != 1 {
        return is_executable_file(program);
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path)
            .filter(|directory| !directory.as_os_str().is_empty())
            .any(|directory| is_executable_file(&directory.join(program)))
    })
}

/// Decide whether a test that needs a host tool must skip.
///
/// Returns `false` when any of `programs` is found by
/// [`host_tool_available`]. Otherwise prints
/// `skipping <test>: host tool not found on PATH: <programs>` to standard
/// error and returns `true`, and the caller returns before asserting. The
/// test then passes on a host without the tool and keeps every assertion on
/// a host with it.
#[must_use]
pub fn skip_without_host_tool(test: &str, programs: &[&str]) -> bool {
    if programs.iter().any(|program| host_tool_available(program)) {
        return false;
    }
    eprintln!(
        "skipping {test}: host tool not found on PATH: {}",
        programs.join(" or ")
    );
    true
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    if fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return true;
    }
    let extensions = std::env::var_os("PATHEXT").map_or_else(
        || String::from(".COM;.EXE;.BAT;.CMD"),
        |value| value.to_string_lossy().into_owned(),
    );
    extensions
        .split(';')
        .filter(|extension| !extension.is_empty())
        .any(|extension| {
            let mut candidate = path.as_os_str().to_owned();
            candidate.push(extension);
            fs::metadata(candidate).is_ok_and(|metadata| metadata.is_file())
        })
}

/// A temporary Git repository with isolated configuration.
///
/// The directory is removed when the value is dropped.  It is intentionally
/// not `Clone`: one owner controls the lifetime of the repository and its
/// objects.
#[derive(Debug)]
pub struct GitRepository {
    tempdir: TempDir,
    global_config: NamedTempFile,
    template: TempDir,
}

impl GitRepository {
    /// Create an empty repository on the `main` branch.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the temporary directories cannot be created or a
    /// Git initialization command fails.
    pub fn new() -> Result<Self> {
        let repository_tempdir = tempdir()?;
        let global_config = NamedTempFile::new()?;
        let template = tempdir()?;
        let repository = Self {
            tempdir: repository_tempdir,
            global_config,
            template,
        };
        let template_path = repository
            .template
            .path()
            .to_str()
            .ok_or(Error::Unsupported("UTF-8 Git init template path"))?;
        repository.run_git(&[
            "-c",
            "init.defaultBranch=main",
            "init",
            "--quiet",
            "--template",
            template_path,
        ])?;
        repository.run_git(&["config", "core.autocrlf", "false"])?;
        repository.run_git(&["config", "core.filemode", "true"])?;
        repository.run_git(&["config", "core.quotePath", "false"])?;
        repository.run_git(&["config", "commit.gpgSign", "false"])?;
        repository.run_git(&["config", "user.name", AUTHOR_NAME])?;
        repository.run_git(&["config", "user.email", AUTHOR_EMAIL])?;
        Ok(repository)
    }

    /// Return the temporary repository's working-copy path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.tempdir.path()
    }

    /// Create a Git command preconfigured for this repository.
    ///
    /// The returned command has the repository as its working directory and
    /// clears inherited `GIT_*` variables before installing this fixture's
    /// isolated config. Callers may add arguments, stdin, and extra
    /// environment values before spawning it.
    #[must_use]
    pub fn command(&self) -> Command {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.global_config.path())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("TZ", "UTC");
        command
    }

    /// Run a Git command in this repository and return UTF-8 stdout.
    ///
    /// The argument list is passed directly to Git.  No shell is involved.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if Git fails or emits non-UTF-8 stdout.
    pub fn git(&self, args: &[&str]) -> Result<String> {
        self.run_git(args)
    }

    /// Return the object id currently checked out at `HEAD`.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if `HEAD` cannot be resolved by Git.
    pub fn head_oid(&self) -> Result<String> {
        self.rev_parse("HEAD")
    }

    /// Resolve a revision or object name to its full object id.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if Git rejects the revision or emits non-UTF-8
    /// output.
    pub fn rev_parse(&self, revision: &str) -> Result<String> {
        let output = self.run_git(&["rev-parse", "--verify", revision])?;
        let oid = output.trim();
        if oid.is_empty() {
            return Err(Error::Git {
                command: format!("rev-parse --verify {revision}"),
                status: Some(0),
                stdout: output,
                stderr: String::new(),
            });
        }
        Ok(oid.to_owned())
    }

    /// Resolve the tree object for a revision.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the revision cannot be resolved.
    pub fn tree_oid(&self, revision: &str) -> Result<String> {
        self.rev_parse(&format!("{revision}^{{tree}}"))
    }

    /// Write bytes at a repository-relative path, creating parent folders.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// the file cannot be written.
    pub fn write_file(&self, relative: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
        let path = self.path_for_mutation(relative.as_ref(), true)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = File::create(path)?;
        file.write_all(bytes)?;
        Ok(())
    }

    /// Write a repeated byte without allocating the complete file in memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// the file cannot be written.
    pub fn write_repeated(&self, relative: impl AsRef<Path>, byte: u8, length: u64) -> Result<()> {
        let path = self.path_for_mutation(relative.as_ref(), true)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        let chunk = if byte == b'G' { CHUNK } else { [byte; 8192] };
        let mut remaining = length;
        while remaining > 0 {
            let chunk_length = u64::try_from(chunk.len())
                .map_err(|_| Error::Unsupported("fixture write chunk size"))?;
            let count = usize::try_from(remaining.min(chunk_length))
                .map_err(|_| Error::Unsupported("fixture write chunk size"))?;
            let bytes = chunk
                .get(..count)
                .ok_or(Error::Unsupported("fixture write chunk size"))?;
            file.write_all(bytes)?;
            remaining -=
                u64::try_from(count).map_err(|_| Error::Unsupported("fixture write chunk size"))?;
        }
        Ok(())
    }

    /// Remove a repository-relative file or symlink if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// removal fails for a reason other than the path being absent.
    pub fn remove_file(&self, relative: impl AsRef<Path>) -> Result<()> {
        let path = self.path_for_mutation(relative.as_ref(), false)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Rename two repository-relative filesystem paths.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// the rename fails.
    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
        let from = self.path_for_mutation(from.as_ref(), false)?;
        let to = self.path_for_mutation(to.as_ref(), false)?;
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(from, to)?;
        Ok(())
    }

    /// Create a symlink at a repository-relative path.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// the symlink cannot be created.
    #[cfg(unix)]
    pub fn symlink(&self, target: &Path, link: impl AsRef<Path>) -> Result<()> {
        use std::os::unix::fs::symlink;

        let link = self.path_for_mutation(link.as_ref(), false)?;
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent)?;
        }
        symlink(target, link)?;
        Ok(())
    }

    /// Create a symlink at a repository-relative path.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] on hosts without symlink support.
    #[cfg(not(unix))]
    pub fn symlink(&self, _target: &Path, _link: impl AsRef<Path>) -> Result<()> {
        Err(Error::Unsupported("symbolic links"))
    }

    /// Mark a repository-relative file executable.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] for an unsafe path or [`Error::Io`] if
    /// metadata or permissions cannot be changed.
    #[cfg(unix)]
    pub fn set_executable(&self, relative: impl AsRef<Path>) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let path = self.path_for_mutation(relative.as_ref(), true)?;
        let mut permissions = fs::metadata(&path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
        Ok(())
    }

    /// Mark a repository-relative file executable.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the path is unsafe or Git cannot update the
    /// index.
    #[cfg(not(unix))]
    pub fn set_executable(&self, relative: impl AsRef<Path>) -> Result<()> {
        let path = path_to_git(relative.as_ref())?;
        self.run_git(&["update-index", "--chmod=+x", &path])?;
        Ok(())
    }

    /// Stage all tracked and untracked paths.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if Git cannot update the index.
    pub fn add_all(&self) -> Result<()> {
        self.run_git(&["add", "--all", "--", "."])?;
        Ok(())
    }

    /// Stage a gitlink entry pointing at an existing commit object.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the path is unsafe or Git rejects the gitlink.
    pub fn stage_gitlink(&self, relative: impl AsRef<Path>, commit: &str) -> Result<()> {
        let path = path_to_git(relative.as_ref())?;
        let cacheinfo = format!("160000,{commit},{path}");
        self.run_git(&["update-index", "--add", "--cacheinfo", &cacheinfo])?;
        Ok(())
    }

    /// Commit the index at a fixed Unix timestamp and return the new commit id.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if Git cannot create the commit or its id cannot be
    /// read.
    pub fn commit_at(&self, message: &str, timestamp: i64) -> Result<String> {
        let date = format!("@{timestamp} +0000");
        self.run_git_with_env(
            &[
                "commit",
                "--quiet",
                "--no-verify",
                "--allow-empty",
                "-m",
                message,
            ],
            &[
                ("GIT_AUTHOR_NAME", AUTHOR_NAME),
                ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_NAME", AUTHOR_NAME),
                ("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL),
                ("GIT_COMMITTER_DATE", &date),
            ],
        )?;
        self.head_oid()
    }

    fn path_for(&self, relative: &Path) -> Result<PathBuf> {
        validate_relative_path(relative)?;
        Ok(self.path().join(relative))
    }

    fn path_for_mutation(&self, relative: &Path, reject_final_symlink: bool) -> Result<PathBuf> {
        let path = self.path_for(relative)?;
        let mut current = self.path().to_path_buf();
        let mut components = relative
            .components()
            .filter(|component| matches!(component, Component::Normal(_)))
            .peekable();
        while let Some(Component::Normal(component)) = components.next() {
            current.push(component);
            let is_final = components.peek().is_none();
            match fs::symlink_metadata(&current) {
                Ok(metadata)
                    if metadata.file_type().is_symlink() && (!is_final || reject_final_symlink) =>
                {
                    return Err(Error::InvalidPath(relative.to_owned()));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(path)
    }

    fn run_git(&self, args: &[&str]) -> Result<String> {
        self.run_git_with_env(args, &[])
    }

    fn run_git_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String> {
        let mut command = self.command();
        command.args(args);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let output = command.output()?;
        if !output.status.success() {
            return Err(Error::Git {
                command: format_command(args),
                status: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(String::from_utf8(output.stdout)?)
    }
}

fn format_command(args: &[&str]) -> String {
    args.iter()
        .map(|argument| {
            if argument.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '/' | '.')
            }) {
                (*argument).to_owned()
            } else {
                format!("{argument:?}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn validate_relative_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(Error::InvalidPath(path.to_owned()));
    }
    Ok(())
}

fn path_to_git(path: &Path) -> Result<String> {
    validate_relative_path(path)?;
    let mut value = String::new();
    for component in path.components() {
        let component = match component {
            Component::Normal(component) => component,
            Component::CurDir => continue,
            _ => return Err(Error::InvalidPath(path.to_owned())),
        };
        if !value.is_empty() {
            value.push('/');
        }
        value.push_str(
            component
                .to_str()
                .ok_or_else(|| Error::InvalidPath(path.to_owned()))?,
        );
    }
    if value.is_empty() {
        return Err(Error::InvalidPath(path.to_owned()));
    }
    Ok(value)
}

fn require_case_sensitive_paths(repository: &GitRepository) -> Result<()> {
    let lower = Path::new(".gitmonger-case-probe");
    let upper = Path::new(".GITMONGER-CASE-PROBE");
    repository.write_file(lower, b"lower")?;
    repository.write_file(upper, b"upper")?;
    let lower_bytes = fs::read(repository.path().join(lower))?;
    let upper_bytes = fs::read(repository.path().join(upper))?;
    repository.remove_file(lower)?;
    repository.remove_file(upper)?;
    if lower_bytes != b"lower" || upper_bytes != b"upper" {
        return Err(Error::Unsupported("case-sensitive paths"));
    }
    Ok(())
}

/// A repository plus the parent and target commits used by a fixture.
#[derive(Debug)]
pub struct FixtureRepository {
    repository: GitRepository,
    base: String,
    target: String,
}

impl FixtureRepository {
    fn new(repository: GitRepository, base: String, target: String) -> Self {
        Self {
            repository,
            base,
            target,
        }
    }

    /// Access the temporary Git repository.
    #[must_use]
    pub fn repository(&self) -> &GitRepository {
        &self.repository
    }

    /// Return the temporary Git repository's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.repository.path()
    }

    /// Return the parent commit id.
    #[must_use]
    pub fn base_oid(&self) -> &str {
        &self.base
    }

    /// Return the target commit id.
    #[must_use]
    pub fn target_oid(&self) -> &str {
        &self.target
    }

    /// Return the target tree id.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the target revision cannot be resolved by Git.
    pub fn target_tree_oid(&self) -> Result<String> {
        self.repository.tree_oid(&self.target)
    }
}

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
/// Returns [`Error`] if the temporary repositories, filesystem entries, or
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

/// One unit of a reference plan.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PlanUnit {
    /// Commit subject used by the reference plan.
    pub message: String,
    /// Paths assigned to this unit.
    pub paths: Vec<PathBuf>,
}

/// A reference plan paired with a fixture repository.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ReferencePlan {
    /// Parent commit id named by the plan.
    pub base_oid: String,
    /// Target commit id named by the plan.
    pub target_oid: String,
    /// Ordered plan units.
    pub units: Vec<PlanUnit>,
}

impl ReferencePlan {
    /// Render the plan in the repository's TOML plan format.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidPath`] if a unit contains a path that cannot be
    /// represented as a repository-relative UTF-8 Git path.
    pub fn to_toml(&self) -> Result<String> {
        let mut plan = format!(
            "[meta]\ntarget = \"{}\"\nbase = \"{}\"\ntimestamps = \"preserve\"\n\n[policy]\nsign = false\n\n",
            toml_string(&self.target_oid),
            toml_string(&self.base_oid),
        );
        for unit in &self.units {
            plan.push_str("[[unit]]\n");
            plan.push_str("message = \"");
            plan.push_str(&toml_string(&unit.message));
            plan.push_str("\"\npaths = [");
            for (index, path) in unit.paths.iter().enumerate() {
                if index > 0 {
                    plan.push_str(", ");
                }
                let path = path_to_git(path)?;
                plan.push('"');
                plan.push_str(&toml_string(&path));
                plan.push('"');
            }
            plan.push_str("]\n\n");
        }
        Ok(plan)
    }
}

fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\u{08}' => escaped.push_str("\\b"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\u{0c}' => escaped.push_str("\\f"),
            '\r' => escaped.push_str("\\r"),
            character if character <= '\u{1f}' || character == '\u{7f}' => {
                push_toml_unicode_escape(&mut escaped, character as u32);
            }
            character => escaped.push(character),
        }
    }
    escaped
}

fn push_toml_unicode_escape(value: &mut String, code: u32) {
    value.push_str("\\u");
    for shift in [12, 8, 4, 0] {
        value.push(char::from_digit((code >> shift) & 0x0f, 16).unwrap_or('0'));
    }
}

/// The 68-unit, 86-path fixture used by replay tests.
#[derive(Debug)]
pub struct BlobFixture {
    fixture: FixtureRepository,
    plan: ReferencePlan,
    plan_toml: String,
    paths: Vec<PathBuf>,
}

impl BlobFixture {
    /// Access the fixture repository and its commit ids.
    #[must_use]
    pub fn fixture(&self) -> &FixtureRepository {
        &self.fixture
    }

    /// Access the structured 68-unit reference plan.
    #[must_use]
    pub fn plan(&self) -> &ReferencePlan {
        &self.plan
    }

    /// Return the reference plan as TOML.
    #[must_use]
    pub fn reference_plan(&self) -> &str {
        &self.plan_toml
    }

    /// Return the 86 changed paths in plan order.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

/// Build the 68-unit, 86-path replay fixture.
///
/// # Errors
///
/// Returns [`Error`] if the temporary repository or its Git commits cannot be
/// created.
pub fn blob_fixture() -> Result<BlobFixture> {
    let repository = GitRepository::new()?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: 68-unit base", INITIAL_TIMESTAMP)?;

    let mut units = Vec::with_capacity(68);
    let mut paths = Vec::with_capacity(86);
    for unit_number in 1..=68 {
        let mut unit_paths = Vec::with_capacity(if unit_number <= 18 { 2 } else { 1 });
        let first = if unit_number <= 18 {
            PathBuf::from(format!("changes/unit-{unit_number:02}-a.txt"))
        } else {
            PathBuf::from(format!("changes/unit-{unit_number:02}.txt"))
        };
        let first_contents = format!("fixture unit {unit_number:02}, path a\n");
        repository.write_file(&first, first_contents.as_bytes())?;
        paths.push(first.clone());
        unit_paths.push(first);
        if unit_number <= 18 {
            let second = PathBuf::from(format!("changes/unit-{unit_number:02}-b.txt"));
            let second_contents = format!("fixture unit {unit_number:02}, path b\n");
            repository.write_file(&second, second_contents.as_bytes())?;
            paths.push(second.clone());
            unit_paths.push(second);
        }
        units.push(PlanUnit {
            message: format!("feat(fixture): add unit {unit_number:02}"),
            paths: unit_paths,
        });
    }
    repository.add_all()?;
    let target = repository.commit_at("fixture: 68-unit target", TARGET_TIMESTAMP)?;
    let plan = ReferencePlan {
        base_oid: base.clone(),
        target_oid: target.clone(),
        units,
    };
    let plan_toml = plan.to_toml()?;
    Ok(BlobFixture {
        fixture: FixtureRepository::new(repository, base, target),
        plan,
        plan_toml,
        paths,
    })
}

/// A compilable Rust crate whose root declares three modules.
#[derive(Debug)]
pub struct RustCrateFixture {
    fixture: FixtureRepository,
    manifest: PathBuf,
    root: PathBuf,
    modules: [PathBuf; 3],
    plan_toml: String,
}

impl RustCrateFixture {
    /// Access the fixture repository and its commit ids.
    #[must_use]
    pub fn fixture(&self) -> &FixtureRepository {
        &self.fixture
    }

    /// Return the absolute Cargo manifest path.
    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.manifest
    }

    /// Return the absolute `lib.rs` path.
    #[must_use]
    pub fn lib_path(&self) -> &Path {
        &self.root
    }

    /// Return the three module paths relative to the repository root.
    #[must_use]
    pub fn module_paths(&self) -> &[PathBuf; 3] {
        &self.modules
    }

    /// Return a file-level plan with the crate root last.
    ///
    /// This is complete at file granularity but deliberately vacuous under a
    /// Rust gate until the root is introduced. The positive plan groups each
    /// module with the matching root hunk instead.
    #[must_use]
    pub fn reference_plan(&self) -> &str {
        &self.plan_toml
    }
}

/// Build the compilable three-module Rust crate fixture.
///
/// # Errors
///
/// Returns [`Error`] if the temporary repository or its Git commits cannot be
/// created.
pub fn rust_crate_fixture() -> Result<RustCrateFixture> {
    let repository = GitRepository::new()?;

    let manifest = PathBuf::from("Cargo.toml");
    let root = PathBuf::from("src/lib.rs");
    let alpha = PathBuf::from("src/alpha.rs");
    let beta = PathBuf::from("src/beta.rs");
    let gamma = PathBuf::from("src/gamma.rs");
    let modules = [alpha.clone(), beta.clone(), gamma.clone()];
    repository.write_file(
        &manifest,
        b"[package]\nname = \"fixture-three-modules\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[lib]\npath = \"src/lib.rs\"\n",
    )?;
    repository.write_file(".gitignore", b"/target/\n")?;
    repository.write_file(
        "Cargo.lock",
        b"# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"fixture-three-modules\"\nversion = \"0.1.0\"\n",
    )?;
    repository.write_file(
        &root,
        b"// Alpha module.\n\n// Beta module.\n\n// Gamma module.\n\n// Public API.\npub fn value() -> String { String::new() }\n",
    )?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: rust crate base", INITIAL_TIMESTAMP)?;
    repository.write_file(&alpha, b"pub fn alpha() -> &'static str { \"alpha\" }\n")?;
    repository.write_file(
        &beta,
        b"pub fn beta() -> &'static str { super::alpha::alpha() }\n",
    )?;
    repository.write_file(
        &gamma,
        b"pub fn gamma() -> String { format!(\"{}-gamma\", super::beta::beta()) }\n",
    )?;
    repository.write_file(
        &root,
        b"// Alpha module.\npub mod alpha;\n\n// Beta module.\npub mod beta;\n\n// Gamma module.\npub mod gamma;\n\n// Public API.\npub fn value() -> String { gamma::gamma() }\n",
    )?;
    repository.add_all()?;
    let target = repository.commit_at("fixture: rust crate target", TARGET_TIMESTAMP)?;
    let plan = ReferencePlan {
        base_oid: base.clone(),
        target_oid: target,
        units: vec![
            PlanUnit {
                message: "feat(fixture): add alpha module".to_owned(),
                paths: vec![alpha],
            },
            PlanUnit {
                message: "feat(fixture): add beta module".to_owned(),
                paths: vec![beta],
            },
            PlanUnit {
                message: "feat(fixture): add gamma module".to_owned(),
                paths: vec![gamma],
            },
            PlanUnit {
                message: "feat(fixture): declare crate modules".to_owned(),
                paths: vec![root.clone()],
            },
        ],
    };
    let plan_toml = plan.to_toml()?;
    let path = repository.path().to_owned();
    Ok(RustCrateFixture {
        fixture: FixtureRepository::new(repository, base, plan.target_oid.clone()),
        manifest: path.join(manifest),
        root: path.join(root),
        modules,
        plan_toml,
    })
}

/// A directed import edge, from importer to imported file.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ImportEdge {
    /// The file containing the import.
    pub importer: PathBuf,
    /// The imported file.
    pub imported: PathBuf,
}

/// The expected nodes and edges for the mixed-language DAG fixture.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ImportDag {
    /// Files that participate in the graph.
    pub nodes: Vec<PathBuf>,
    /// Directed importer-to-imported edges.
    pub edges: Vec<ImportEdge>,
}

/// A fixture with a known import DAG spanning Rust and Python files.
#[derive(Debug)]
pub struct ImportDagFixture {
    fixture: FixtureRepository,
    dag: ImportDag,
}

impl ImportDagFixture {
    /// Access the fixture repository and its commit ids.
    #[must_use]
    pub fn fixture(&self) -> &FixtureRepository {
        &self.fixture
    }

    /// Return the expected import graph.
    #[must_use]
    pub fn dag(&self) -> &ImportDag {
        &self.dag
    }
}

/// Build the mixed Rust/Python import DAG fixture.
///
/// # Errors
///
/// Returns [`Error`] if the temporary repository or its Git commits cannot be
/// created.
pub fn import_dag_fixture() -> Result<ImportDagFixture> {
    let repository = GitRepository::new()?;
    repository.write_file("python/__init__.py", b"# Fixture package.\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: import DAG base", INITIAL_TIMESTAMP)?;

    let rust_root = PathBuf::from("src/lib.rs");
    let rust_model = PathBuf::from("src/model.rs");
    let rust_storage = PathBuf::from("src/storage.rs");
    let rust_api = PathBuf::from("src/api.rs");
    let python_model = PathBuf::from("python/model.py");
    let python_storage = PathBuf::from("python/storage.py");
    let python_api = PathBuf::from("python/api.py");
    repository.write_file(
        Path::new("Cargo.toml"),
        b"[package]\nname = \"fixture-import-dag\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n",
    )?;
    repository.write_file(
        &rust_root,
        b"pub mod api;\npub mod model;\npub mod storage;\n",
    )?;
    repository.write_file(&rust_model, b"pub struct Record { pub value: String }\n")?;
    repository.write_file(
        &rust_storage,
        b"use crate::model::Record;\npub fn load() -> Record { Record { value: String::from(\"fixture\") } }\n",
    )?;
    repository.write_file(
        &rust_api,
        b"use crate::storage::load;\npub fn value() -> String { load().value }\n",
    )?;
    repository.write_file(
        &python_model,
        b"class Record:\n    def __init__(self, value):\n        self.value = value\n",
    )?;
    repository.write_file(
        &python_storage,
        b"from .model import Record\n\ndef load():\n    return Record(\"fixture\")\n",
    )?;
    repository.write_file(
        &python_api,
        b"from .storage import load\n\ndef value():\n    return load().value\n",
    )?;
    repository.add_all()?;
    let target = repository.commit_at("fixture: import DAG target", TARGET_TIMESTAMP)?;

    let nodes = vec![
        rust_root.clone(),
        rust_model.clone(),
        rust_storage.clone(),
        rust_api.clone(),
        python_model.clone(),
        python_storage.clone(),
        python_api.clone(),
    ];
    let edges = vec![
        ImportEdge {
            importer: rust_root.clone(),
            imported: rust_api.clone(),
        },
        ImportEdge {
            importer: rust_root.clone(),
            imported: rust_model.clone(),
        },
        ImportEdge {
            importer: rust_root,
            imported: rust_storage.clone(),
        },
        ImportEdge {
            importer: rust_storage.clone(),
            imported: rust_model,
        },
        ImportEdge {
            importer: rust_api,
            imported: rust_storage,
        },
        ImportEdge {
            importer: python_storage.clone(),
            imported: python_model,
        },
        ImportEdge {
            importer: python_api,
            imported: python_storage,
        },
    ];
    Ok(ImportDagFixture {
        fixture: FixtureRepository::new(repository, base, target),
        dag: ImportDag { nodes, edges },
    })
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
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
        let output = Command::new("cargo")
            .args([
                "check",
                "--locked",
                "--offline",
                "--quiet",
                "--manifest-path",
            ])
            .arg(fixture.manifest_path())
            .env("CARGO_NET_OFFLINE", "true")
            .output()?;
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
        let output = Command::new("cargo")
            .args(["check", "--locked", "--offline", "--quiet"])
            .current_dir(repository.path())
            .output()?;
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
        let author = repository.git(&["show", "-s", "--format=%an <%ae> %aI", &commit])?;
        assert_eq!(
            author.trim(),
            "gitmonger fixture <fixture@gitmonger.invalid> 2023-11-14T22:13:20+00:00"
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

        let directory = tempdir()?;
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
        let outside = tempdir()?;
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
        let outside = tempdir()?;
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
        let outside = tempdir()?;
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
