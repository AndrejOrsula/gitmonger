use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};

pub(crate) fn cli<S: AsRef<OsStr>>(repository: &Path, args: &[S]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .output()
}
