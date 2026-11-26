//! Finds Cargo packages and their workspace paths.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use super::invocation::{self, CargoInvocation};
use super::paths;
use crate::gate::process;
use crate::limits::MAX_CARGO_TARGET_ROOTS;

#[derive(Clone, Debug)]
pub(super) struct PackageScope {
    pub(super) root: String,
    pub(super) target_roots: BTreeSet<String>,
    pub(super) representable: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct CargoMetadata {
    pub(super) target_directory: PathBuf,
    #[serde(default)]
    workspace_members: Vec<String>,
    #[serde(default)]
    pub(super) packages: Vec<CargoPackage>,
    #[cfg(test)]
    pub(super) resolve: Option<CargoResolve>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
pub(super) struct CargoResolve {
    pub(super) nodes: Vec<CargoNode>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
pub(super) struct CargoNode {
    pub(super) id: String,
    #[serde(default)]
    pub(super) deps: Vec<CargoNodeDependency>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
pub(super) struct CargoNodeDependency {
    pub(super) pkg: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct CargoPackage {
    pub(super) id: String,
    pub(super) manifest_path: PathBuf,
    #[serde(default)]
    targets: Vec<CargoTarget>,
}

#[derive(Debug, Deserialize)]
struct CargoTarget {
    src_path: PathBuf,
}

pub(super) fn cargo_metadata(
    repository: &Path,
    argv: &[String],
    invocation: &CargoInvocation,
    target_dir_override: Option<&Path>,
    timeout: Duration,
) -> Result<CargoMetadata, String> {
    let metadata_argv = match invocation::metadata_argv(argv, invocation) {
        Ok(argv) => argv,
        Err(reason) => return Err(reason.to_owned()),
    };
    let output = match process::run_with_target_dir(
        repository,
        &metadata_argv,
        target_dir_override,
        Some(timeout),
    ) {
        Ok(supervised) if supervised.timed_out => {
            return Err(format!(
                "Cargo metadata command timed out after {} ms",
                timeout.as_millis()
            ));
        }
        Ok(supervised) => supervised.result,
        Err(error) => return Err(format!("Cargo metadata command failed: {error}")),
    };
    if !output.status.success {
        return Err(format!(
            "Cargo metadata failed with status {}",
            display_status(&output.status)
        ));
    }
    if output.stdout_truncated {
        return Err("Cargo metadata output exceeded its size limit".to_owned());
    }
    match serde_json::from_slice(&output.stdout) {
        Ok(metadata) => Ok(metadata),
        Err(error) => Err(format!("Cargo metadata output was not valid JSON: {error}")),
    }
}

pub(super) fn package_scopes(repository: &Path, metadata: &CargoMetadata) -> Vec<PackageScope> {
    let workspace_members: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    metadata
        .packages
        .iter()
        .filter(|package| workspace_members.contains(package.id.as_str()))
        .filter_map(|package| {
            let manifest_root = package.manifest_path.parent()?;
            let root = if manifest_root == repository {
                String::new()
            } else {
                paths::normalize_source(repository, &manifest_root.to_string_lossy())?
            };
            let mut representable = !package.targets.is_empty()
                && paths::reject_symlink_components(&package.manifest_path).is_ok();
            let mut target_roots = BTreeSet::new();
            for target in &package.targets {
                let Some(target_root) =
                    paths::normalize_source(repository, &target.src_path.to_string_lossy())
                else {
                    representable = false;
                    continue;
                };
                if paths::reject_symlink_components(&target.src_path).is_err() {
                    representable = false;
                }
                if !target_roots.insert(target_root) {
                    representable = false;
                }
            }
            Some(PackageScope {
                root,
                target_roots,
                representable,
            })
        })
        .collect()
}

pub(super) fn cargo_target_roots(
    repository: &Path,
    metadata: &CargoMetadata,
) -> Result<BTreeSet<String>, String> {
    let mut roots = BTreeSet::new();
    for package in &metadata.packages {
        for target in &package.targets {
            if paths::reject_symlink_components(&target.src_path).is_err() {
                return Err(
                    "Cargo metadata target source path crosses a symlink or is unreadable"
                        .to_owned(),
                );
            }
            let Some(root) = paths::target_source_identity(repository, &target.src_path) else {
                return Err("Cargo metadata contained an invalid target source path".to_owned());
            };
            if roots.len() >= MAX_CARGO_TARGET_ROOTS && !roots.contains(&root) {
                return Err(format!(
                    "Cargo metadata listed more than {MAX_CARGO_TARGET_ROOTS} target roots"
                ));
            }
            roots.insert(root);
        }
    }
    Ok(roots)
}

fn display_status(status: &process::ProcessStatus) -> String {
    match (status.code, status.signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::invocation::CargoInvocation;
    use super::cargo_metadata;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn timed_out_cargo_metadata_is_incomplete_and_kills_descendants() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let cargo = repository.path().join("cargo");
        fs::write(
            &cargo,
            "#!/bin/sh\n(sleep 0.4; echo alive > child-finished) &\nsleep 30\n",
        )
        .expect("write fake Cargo");
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))
            .expect("make fake Cargo executable");
        let argv = vec![cargo.to_string_lossy().into_owned(), "check".to_owned()];
        let invocation = CargoInvocation::parse(&argv).expect("Cargo invocation");

        let started = std::time::Instant::now();
        let result = cargo_metadata(
            repository.path(),
            &argv,
            &invocation,
            None,
            Duration::from_millis(100),
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            result
                .as_ref()
                .is_err_and(|reason| reason.contains("timed out")),
            "{result:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !repository.path().join("child-finished").exists(),
            "timed-out metadata probe left a descendant running"
        );
    }
}

#[cfg(test)]
mod scope_tests {
    use super::{CargoMetadata, CargoPackage, CargoTarget, package_scopes};
    use std::fs;

    #[test]
    fn one_unrepresentable_target_invalidates_package_scope() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let manifest = repository.path().join("Cargo.toml");
            fs::write(&manifest, "[package]\nname=\"scope\"\nversion=\"0.1.0\"\n")?;
            fs::create_dir_all(repository.path().join("src"))?;
            fs::write(repository.path().join("src/lib.rs"), "")?;
            let outside = repository.path().join("../outside.rs");
            let metadata = CargoMetadata {
                target_directory: repository.path().join("target"),
                workspace_members: vec!["scope 0.1.0".to_owned()],
                resolve: None,
                packages: vec![CargoPackage {
                    id: "scope 0.1.0".to_owned(),
                    manifest_path: manifest,
                    targets: vec![
                        CargoTarget {
                            src_path: repository.path().join("src/lib.rs"),
                        },
                        CargoTarget { src_path: outside },
                    ],
                }],
            };
            let scopes = package_scopes(repository.path(), &metadata);
            assert_eq!(scopes.len(), 1);
            assert!(!scopes[0].representable);
            assert_eq!(scopes[0].target_roots.len(), 1);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn duplicate_target_roots_in_one_package_are_unrepresentable() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let manifest = repository.path().join("Cargo.toml");
            let target = repository.path().join("src/lib.rs");
            fs::write(&manifest, "[package]\nname=\"scope\"\nversion=\"0.1.0\"\n")?;
            fs::create_dir_all(repository.path().join("src"))?;
            fs::write(&target, "")?;
            let metadata = CargoMetadata {
                target_directory: repository.path().join("target"),
                workspace_members: vec!["scope 0.1.0".to_owned()],
                resolve: None,
                packages: vec![CargoPackage {
                    id: "scope 0.1.0".to_owned(),
                    manifest_path: manifest,
                    targets: vec![
                        CargoTarget {
                            src_path: target.clone(),
                        },
                        CargoTarget { src_path: target },
                    ],
                }],
            };
            let scopes = package_scopes(repository.path(), &metadata);
            assert_eq!(scopes.len(), 1);
            assert!(!scopes[0].representable);
            assert_eq!(scopes[0].target_roots.len(), 1);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
