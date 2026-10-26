//! Cargo command-line recognition, metadata argv rewriting, and target
//! directory resolution.

use std::env;
use std::path::Path;
use std::path::PathBuf;

use super::paths;

/// Return whether this Cargo invocation can safely receive an owned target
/// directory without changing its authored command-line behavior.
#[must_use]
pub(in crate::gate) fn can_isolate_target_dir(argv: &[String]) -> bool {
    let Some(invocation) = CargoInvocation::parse(argv) else {
        return false;
    };
    match explicit_target_dir(argv) {
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => return false,
    }
    !has_config_override(argv, &invocation)
}

#[must_use]
pub(in crate::gate) fn is_cargo_gate(argv: &[String]) -> bool {
    CargoInvocation::parse(argv).is_some()
}

#[must_use]
fn has_config_override(argv: &[String], invocation: &CargoInvocation) -> bool {
    let mut index = 1_usize;
    while let Some(argument) = argv.get(index) {
        if argument == "--" {
            break;
        }
        if argument == "--config" || argument.starts_with("--config=") {
            return true;
        }
        if index == invocation.command_index {
            index = index.saturating_add(1);
        } else if option_takes_value(argument) && !argument.contains('=') {
            index = index.saturating_add(2);
        } else {
            index = index.saturating_add(1);
        }
    }
    false
}

#[derive(Clone, Debug)]
pub(super) struct CargoInvocation {
    command_index: usize,
}

impl CargoInvocation {
    pub(super) fn parse(argv: &[String]) -> Option<Self> {
        let executable = argv.first()?;
        let basename = Path::new(executable).file_name()?.to_str()?;
        if basename != "cargo" && basename != "cargo.exe" {
            return None;
        }

        let mut index = 1_usize;
        if argv
            .get(index)
            .is_some_and(|argument| argument.starts_with('+') && argument.len() > 1)
        {
            index = index.saturating_add(1);
        }

        while let Some(argument) = argv.get(index) {
            if matches!(argument.as_str(), "check" | "test" | "build") {
                return Some(Self {
                    command_index: index,
                });
            }
            if argument == "--" || !argument.starts_with('-') {
                return None;
            }
            if option_takes_value(argument) && !argument.contains('=') {
                index = index.saturating_add(2);
            } else {
                index = index.saturating_add(1);
            }
        }
        None
    }
}

#[must_use]
fn option_takes_value(argument: &str) -> bool {
    matches!(
        argument,
        "--manifest-path"
            | "--config"
            | "--target-dir"
            | "--color"
            | "--jobs"
            | "-j"
            | "-Z"
            | "--features"
            | "-F"
            | "--package"
            | "-p"
            | "--exclude"
            | "--target"
            | "--profile"
            | "--timings"
            | "--message-format"
            | "--bin"
            | "--example"
            | "--test"
            | "--bench"
            | "--artifact-dir"
            | "--index"
            | "--registry"
            | "--root"
    )
}

#[must_use]
pub(super) fn resolve_target_dir(
    repository: &Path,
    argv: &[String],
    metadata_target_dir: Option<&Path>,
    metadata_reason: Option<&str>,
    target_dir_override: Option<&Path>,
) -> (Option<PathBuf>, Option<String>) {
    if let Some(target_dir) = target_dir_override {
        return (Some(paths::resolve_path(repository, target_dir)), None);
    }
    match explicit_target_dir(argv) {
        Ok(Some(value)) => return (Some(paths::resolve_path(repository, value)), None),
        Ok(None) => {}
        Err(reason) => return (None, Some(reason.to_owned())),
    }
    if let Some(value) = env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        return (
            Some(paths::resolve_path(repository, Path::new(&value))),
            None,
        );
    }

    let Some(target_dir) = metadata_target_dir else {
        return (
            None,
            Some(
                metadata_reason
                    .unwrap_or("Cargo metadata did not report a target directory")
                    .to_owned(),
            ),
        );
    };
    if target_dir.as_os_str().is_empty() {
        return (
            None,
            Some("Cargo metadata did not report a target directory".to_owned()),
        );
    }
    (Some(paths::resolve_path(repository, target_dir)), None)
}

pub(super) fn metadata_argv(
    argv: &[String],
    invocation: &CargoInvocation,
) -> Result<Vec<String>, &'static str> {
    let capacity = argv
        .len()
        .checked_add(5)
        .ok_or("Cargo metadata probe argv length overflow")?;
    let mut metadata = Vec::new();
    metadata
        .try_reserve(capacity)
        .map_err(|_| "Cargo metadata probe argv allocation failed")?;
    if let Some(executable) = argv.first() {
        metadata.push(executable.clone());
    }
    if let Some(toolchain) = argv.get(1).filter(|argument| argument.starts_with('+')) {
        metadata.push(toolchain.clone());
    }
    metadata.extend([
        "metadata".to_owned(),
        "--format-version=1".to_owned(),
        "--locked".to_owned(),
        "--offline".to_owned(),
    ]);

    let mut index = 1_usize;
    if argv
        .get(index)
        .is_some_and(|argument| argument.starts_with('+'))
    {
        index = index.saturating_add(1);
    }
    while index < argv.len() {
        let Some(argument) = argv.get(index) else {
            break;
        };
        if argument == "--" {
            break;
        }
        if index == invocation.command_index {
            index = index.saturating_add(1);
            continue;
        }
        if argument == "--manifest-path" || argument == "--config" {
            let Some(value) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo metadata probe option is missing its value");
            };
            metadata.push(argument.clone());
            metadata.push(value.clone());
            index = index.saturating_add(2);
            continue;
        } else if argument == "--features" || argument == "-F" {
            let Some(value) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo feature probe option is missing its value");
            };
            if value.starts_with('-') {
                index = index.saturating_add(2);
                continue;
            }
            metadata.push(argument.clone());
            metadata.push(value.clone());
            index = index.saturating_add(2);
            continue;
        } else if matches!(
            argument.as_str(),
            "--all-features" | "--no-default-features"
        ) || argument.starts_with("--features=")
            || (argument.starts_with("-F") && argument.len() > 2)
            || argument.starts_with("--manifest-path=")
            || argument.starts_with("--config=")
        {
            metadata.push(argument.clone());
        }
        index = if option_takes_value(argument) && !argument.contains('=') {
            index.saturating_add(2)
        } else {
            index.saturating_add(1)
        };
    }
    Ok(metadata)
}

fn explicit_target_dir(argv: &[String]) -> Result<Option<&Path>, &'static str> {
    let mut index = 0_usize;
    let mut value = None;
    while let Some(argument) = argv.get(index) {
        if argument == "--" {
            break;
        }
        if argument == "--target-dir" {
            let Some(argument) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo --target-dir is missing its path");
            };
            if argument.is_empty() {
                return Err("Cargo --target-dir has an empty path");
            }
            value = Some(Path::new(argument));
            index = index.saturating_add(2);
        } else if let Some(inline) = argument.strip_prefix("--target-dir=") {
            if inline.is_empty() {
                return Err("Cargo --target-dir has an empty path");
            }
            value = Some(Path::new(inline));
            index = index.saturating_add(1);
        } else if option_takes_value(argument) && !argument.contains('=') {
            index = index.saturating_add(2);
        } else {
            index = index.saturating_add(1);
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{CargoInvocation, can_isolate_target_dir, explicit_target_dir, metadata_argv};

    #[test]
    fn recognizes_only_direct_cargo_build_commands() {
        assert!(CargoInvocation::parse(&["cargo".into(), "check".into()]).is_some());
        assert!(
            CargoInvocation::parse(&[
                "/opt/rust/bin/cargo".into(),
                "+nightly".into(),
                "test".into(),
            ])
            .is_some()
        );
        assert!(CargoInvocation::parse(&["cargo".into(), "build".into()]).is_some());
        assert!(CargoInvocation::parse(&["cargo".into(), "run".into()]).is_none());
        assert!(CargoInvocation::parse(&["cargo-wrapper".into(), "check".into()]).is_none());
    }

    #[test]
    fn option_values_and_separator_are_not_reinterpreted_as_probe_options() {
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--features".to_owned(),
            "--target-dir".to_owned(),
            "--".to_owned(),
            "--target-dir".to_owned(),
            "ignored".to_owned(),
        ];
        let target = explicit_target_dir(&argv);
        assert!(target.is_ok());
        assert!(target.ok().flatten().is_none());
        let invocation = CargoInvocation::parse(&argv);
        assert!(invocation.is_some());
        let invocation = invocation.unwrap_or(CargoInvocation {
            command_index: usize::MAX,
        });
        let metadata = metadata_argv(&argv, &invocation);
        assert!(metadata.is_ok());
        let metadata = metadata.unwrap_or_default();
        assert!(!metadata.iter().any(|argument| argument == "--target-dir"));
    }

    #[test]
    fn only_unambiguous_cargo_target_selection_can_be_isolated() {
        assert!(can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--locked".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--target-dir".into(),
            "shared".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--config".into(),
            "build.target-dir=shared".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "--config=some-config.toml".into(),
            "check".into(),
        ]));
    }
}
