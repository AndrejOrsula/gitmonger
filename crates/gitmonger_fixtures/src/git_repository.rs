//! Isolated temporary Git repositories and filesystem operations.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::process::{GIT_LIMITS, capture};
use super::{Error, Result};
use tempfile::{NamedTempFile, TempDir, tempdir};

const AUTHOR_NAME: &str = "gitmonger fixture";
const AUTHOR_EMAIL: &str = "fixture@gitmonger.invalid";
const CHUNK: [u8; 8192] = [b'G'; 8192];
pub(super) const INITIAL_TIMESTAMP: i64 = 1_700_000_000;
pub(super) const TARGET_TIMESTAMP: i64 = INITIAL_TIMESTAMP + 1;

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
        let output = capture(&mut command, GIT_LIMITS, b"")?;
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

pub(super) fn path_to_git(path: &Path) -> Result<String> {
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

pub(super) fn require_case_sensitive_paths(repository: &GitRepository) -> Result<()> {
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
