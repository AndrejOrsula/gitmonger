//! Host-tool lookup and executable test-tool creation.

use std::fs;
#[cfg(unix)]
use std::io;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
use super::Result;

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
/// Returns [`crate::Error::Io`] if the shell cannot be started or fed, cannot write a
/// new file at `path`, or the mode cannot be changed.
#[cfg(unix)]
pub fn write_executable(path: &Path, contents: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // `set -C` refuses to replace an existing file, like `File::create_new`.
    // An empty `input` leaves stdin at `/dev/null`, which `cat` copies as empty.
    let mut command = Command::new("sh");
    command
        .args(["-c", "set -C && cat > \"$1\"", "sh"])
        .arg(path);
    let output = crate::process::capture(&mut command, crate::process::GIT_LIMITS, contents)?;
    if !output.status.success() {
        let message = format!(
            "could not write {}: shell {}",
            path.display(),
            output.status
        );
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
        #[cfg(unix)]
        {
            let mut directories = std::env::split_paths(&path);
            directories.any(|directory| is_executable_file(&directory.join(program)))
        }
        #[cfg(not(unix))]
        {
            std::env::split_paths(&path)
                .filter(|directory| !directory.as_os_str().is_empty())
                .any(|directory| is_executable_file(&directory.join(program)))
        }
    })
}

/// Decide whether a test that needs a host tool must skip.
///
/// `programs` lists alternatives, such as `python3` and `python`: a test
/// that needs several tools calls this once for each. Returns `false` when
/// any of `programs` is found by [`host_tool_available`]. Otherwise prints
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

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::{host_tool_available, write_executable};

    const CHILD_MARKER: &str = "GITMONGER_EMPTY_PATH_CHILD";
    const CHILD_SUCCESS_MARKER: &str = "GITMONGER_EMPTY_PATH_LOOKUP_PASSED";
    const TOOL: &str = "gitmonger-cwd-path-tool";

    #[test]
    fn empty_path_component_finds_tool_in_child_current_directory() {
        if std::env::var_os(CHILD_MARKER).is_some() {
            assert!(host_tool_available(TOOL));
            println!("{CHILD_SUCCESS_MARKER}");
            return;
        }

        let directory = tempfile::tempdir().expect("temporary directory");
        write_executable(&directory.path().join(TOOL), b"#!/bin/sh\n").expect("write executable");
        let mut child = Command::new(std::env::current_exe().expect("test executable"));
        child
            .args([
                "--exact",
                "host_tools::tests::empty_path_component_finds_tool_in_child_current_directory",
                "--nocapture",
            ])
            .current_dir(directory.path())
            .env(CHILD_MARKER, "1")
            .env("PATH", ":");
        let output = crate::process::capture(&mut child, crate::process::GIT_LIMITS, b"")
            .expect("run isolated lookup process");
        assert!(
            output.status.success(),
            "child lookup failed; stdout: {}; stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(CHILD_SUCCESS_MARKER),
            "child test did not report a successful lookup; stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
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
