//! End-to-end probe tests over real Cargo invocations and the cache.

use super::CargoInvocation;
use crate::gate::cache;
use crate::gate::process;
use crate::gate::process::{ProcessResult, ProcessStatus};
use std::collections::BTreeSet;
use std::fs;
use std::time::Duration;

#[test]
fn standalone_cargo_probe_does_not_claim_ambient_target_ownership() {
    let repository = tempfile::tempdir().expect("temporary repository");
    let snapshot = super::capture_before(repository.path(), &["cargo".into(), "check".into()])
        .expect("snapshot");
    let evidence = snapshot.after(repository.path()).expect("evidence");
    assert!(!evidence.complete);
    assert_eq!(
        evidence.reason.as_deref(),
        Some("Rust reachability requires a session-owned Cargo target directory")
    );
}

#[test]
fn cache_entries_from_shared_target_attribution_are_rejected() {
    let argv = ["cargo".to_owned(), "check".to_owned()];
    let old_hash = gitmonger_vcs::hash::sha256(
        std::iter::once(b"gitmonger-gate-argv-v1\0".as_slice()).chain(
            argv.iter()
                .flat_map(|argument| [argument.as_bytes(), b"\0".as_slice()]),
        ),
    )
    .expect("old gate identity");
    let host = cache::HostFingerprint {
        rustc_release: "1.92.0".to_owned(),
        rustc_commit_hash: "ded5c06cf21d2b93bffd5d884aa6e96934ee4234".to_owned(),
        rustc_host: "x86_64-unknown-linux-gnu".to_owned(),
        build_env_sha256: "0".repeat(64),
    };
    let old_entry = cache::new(
        old_hash,
        host.clone(),
        0,
        ProcessResult {
            status: ProcessStatus {
                code: Some(0),
                success: true,
                signal: None,
            },
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        },
        Vec::new(),
    );
    let old_note = cache::encode(&old_entry).expect("old cache note");
    let current_hash = crate::gate::argv_hash(&argv).expect("current gate identity");
    assert!(cache::decode(&old_note, &current_hash, &host).is_none());
}

#[test]
fn cargo_probe_accepts_only_fresh_sources_from_the_fixture() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let fixture = gitmonger_fixtures::rust_crate_fixture()?;
        let repository = fixture.fixture().repository();
        repository.git(&[
            "checkout",
            "--quiet",
            "--detach",
            fixture.fixture().base_oid(),
        ])?;
        let target_dir = tempfile::tempdir()?;
        let target_dir = target_dir.path().to_owned();
        let argv = vec![
            String::from("cargo"),
            String::from("check"),
            String::from("--all-targets"),
            String::from("--locked"),
            String::from("--offline"),
            String::from("--target-dir"),
            target_dir.to_string_lossy().into_owned(),
        ];

        let base = process::run(repository.path(), &argv)?;
        assert!(base.status.success, "{base:?}");
        repository.git(&[
            "checkout",
            "--quiet",
            "--detach",
            fixture.fixture().target_oid(),
        ])?;
        let target = process::run(repository.path(), &argv)?;
        assert!(target.status.success, "{target:?}");
        let snapshot = super::capture_before_with_target_dir(
            repository.path(),
            &argv,
            Some(&target_dir),
            Duration::from_secs(10),
        )?;
        let stale = snapshot.clone().after(repository.path())?;
        assert!(!stale.complete);
        assert!(stale.sources.is_empty());

        repository.git(&[
            "checkout",
            "--quiet",
            "--detach",
            fixture.fixture().base_oid(),
        ])?;
        repository.write_file(
            "src/alpha.rs",
            b"pub fn alpha() -> &'static str { \"unreachable\" }\n",
        )?;
        let gate = process::run(repository.path(), &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let evidence = snapshot.after_for_paths(repository.path(), &["src/alpha.rs".into()])?;
        assert!(evidence.complete);
        assert!(evidence.sources.contains("src/lib.rs"));
        assert!(!evidence.sources.contains("src/alpha.rs"));
        assert!(
            evidence.negative_paths.contains("src/alpha.rs"),
            "{evidence:?}"
        );
        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            &["src/alpha.rs".to_owned()],
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.vacuous");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn workspace_absence_is_unknown_when_a_member_target_is_cached() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let repository = tempfile::tempdir()?;
        let root = repository.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\"]\nresolver = \"2\"\n",
        )?;
        for member in ["a", "b", "c"] {
            let package = root.join("crates").join(member);
            fs::create_dir_all(package.join("src"))?;
            fs::write(
                package.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"pkg_{member}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                ),
            )?;
            fs::write(package.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n")?;
        }
        let target_dir = tempfile::tempdir()?;
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--target-dir".to_owned(),
            target_dir.path().to_string_lossy().into_owned(),
        ];
        let lock = process::run(
            root,
            &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
        )?;
        assert!(lock.status.success, "{lock:?}");
        let baseline = process::run(root, &argv)?;
        assert!(baseline.status.success, "{baseline:?}");

        let snapshot = super::capture_before_with_target_dir(
            root,
            &argv,
            Some(target_dir.path()),
            Duration::from_secs(10),
        )?;
        fs::write(
            root.join("crates/c/src/lib.rs"),
            "pub fn value() -> u8 { 2 }\n",
        )?;
        let gate = process::run(root, &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let paths = [
            "crates/a/src/lib.rs".to_owned(),
            "crates/b/src/lib.rs".to_owned(),
            "crates/c/src/lib.rs".to_owned(),
        ];
        let evidence = snapshot.after_for_paths(root, &paths)?;
        assert!(evidence.complete, "{evidence:?}");
        assert_eq!(evidence.sources, BTreeSet::from([paths[2].clone()]));
        assert!(evidence.negative_paths.is_empty(), "{evidence:?}");

        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            &paths,
        );
        assert_eq!(findings.len(), 2);
        assert!(
            findings
                .iter()
                .all(|finding| finding.code == "gate.unprobed")
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn cross_package_import_does_not_prove_another_target_fresh() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let repository = tempfile::tempdir()?;
        let root = repository.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\"]\nresolver = \"2\"\n",
        )?;
        for member in ["a", "b", "c"] {
            let package = root.join("crates").join(member);
            fs::create_dir_all(package.join("src"))?;
            let features = if member == "a" {
                "\n[features]\nextra = []\n"
            } else {
                ""
            };
            fs::write(
                package.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"pkg_{member}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{features}"
                ),
            )?;
            let source = match member {
                "a" => {
                    "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n"
                }
                "c" => {
                    "#[path = \"../../a/src/lib.rs\"] mod imported_a;\npub fn value() -> u8 { imported_a::value() }\n"
                }
                _ => "pub fn value() -> u8 { 1 }\n",
            };
            fs::write(package.join("src/lib.rs"), source)?;
        }
        fs::write(
            root.join("crates/a/src/alternate.rs"),
            "pub fn alternate() -> u8 { 2 }\n",
        )?;
        let target_dir = tempfile::tempdir()?;
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            "--features".to_owned(),
            "pkg_a/extra".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--target-dir".to_owned(),
            target_dir.path().to_string_lossy().into_owned(),
        ];
        let lock = process::run(
            root,
            &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
        )?;
        assert!(lock.status.success, "{lock:?}");
        let baseline = process::run(root, &argv)?;
        assert!(baseline.status.success, "{baseline:?}");
        let snapshot = super::capture_before_with_target_dir(
            root,
            &argv,
            Some(target_dir.path()),
            Duration::from_secs(10),
        )?;
        fs::write(
            root.join("crates/c/src/lib.rs"),
            "#[path = \"../../a/src/lib.rs\"] mod imported_a;\npub fn value() -> u8 { imported_a::value() + 1 }\n",
        )?;
        let gate = process::run(root, &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let orphan = "crates/a/src/alternate.rs".to_owned();
        let paths = [orphan.clone()];
        let evidence = snapshot.after_for_paths(root, &paths)?;
        assert!(evidence.complete, "{evidence:?}");
        assert!(evidence.sources.contains("crates/a/src/lib.rs"));
        assert!(!evidence.sources.contains(&orphan));
        assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            &paths,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.unprobed");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn shared_target_root_does_not_prove_package_scope_fresh() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let repository = tempfile::tempdir()?;
        let root = repository.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/c\"]\nresolver = \"2\"\n",
        )?;
        fs::create_dir_all(root.join("crates/a/src"))?;
        fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n",
        )?;
        fs::write(
            root.join("crates/a/src/lib.rs"),
            "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n",
        )?;
        fs::write(
            root.join("crates/a/src/alternate.rs"),
            "pub fn alternate() -> u8 { 2 }\n",
        )?;
        fs::create_dir_all(root.join("crates/c"))?;
        fs::write(
            root.join("crates/c/Cargo.toml"),
            "[package]\nname = \"pkg_c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"../a/src/lib.rs\"\n",
        )?;
        let target_dir = tempfile::tempdir()?;
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "-p".to_owned(),
            "pkg_c".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--target-dir".to_owned(),
            target_dir.path().to_string_lossy().into_owned(),
        ];
        let lock = process::run(
            root,
            &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
        )?;
        assert!(lock.status.success, "{lock:?}");
        let baseline = process::run(root, &argv)?;
        assert!(baseline.status.success, "{baseline:?}");
        let snapshot = super::capture_before_with_target_dir(
            root,
            &argv,
            Some(target_dir.path()),
            Duration::from_secs(10),
        )?;
        assert_eq!(snapshot.packages.len(), 2);
        assert!(
            snapshot
                .packages
                .iter()
                .all(|package| package.target_roots.contains("crates/a/src/lib.rs"))
        );
        fs::write(
            root.join("crates/a/src/lib.rs"),
            "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 3 }\n",
        )?;
        let gate = process::run(root, &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let orphan = "crates/a/src/alternate.rs".to_owned();
        let evidence = snapshot.after_for_paths(root, std::slice::from_ref(&orphan))?;
        assert!(evidence.complete, "{evidence:?}");
        assert!(evidence.sources.contains("crates/a/src/lib.rs"));
        assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            std::slice::from_ref(&orphan),
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.unprobed");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn unlisted_nested_manifest_is_not_owned_by_root_package() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let repository = tempfile::tempdir()?;
        let root = repository.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"root_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n")?;
        fs::create_dir_all(root.join("tools/nested/src"))?;
        fs::write(
            root.join("tools/nested/Cargo.toml"),
            "[package]\nname = \"nested_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        fs::write(
            root.join("tools/nested/src/lib.rs"),
            "pub fn nested() -> u8 { 1 }\n",
        )?;
        let target_dir = tempfile::tempdir()?;
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--target-dir".to_owned(),
            target_dir.path().to_string_lossy().into_owned(),
        ];
        let lock = process::run(
            root,
            &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
        )?;
        assert!(lock.status.success, "{lock:?}");
        let baseline = process::run(root, &argv)?;
        assert!(baseline.status.success, "{baseline:?}");
        let snapshot = super::capture_before_with_target_dir(
            root,
            &argv,
            Some(target_dir.path()),
            Duration::from_secs(10),
        )?;
        fs::write(root.join("src/lib.rs"), "pub fn value() -> u8 { 2 }\n")?;
        let gate = process::run(root, &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let nested = "tools/nested/src/lib.rs".to_owned();
        let paths = [nested.clone()];
        let evidence = snapshot.after_for_paths(root, &paths)?;
        assert!(evidence.complete, "{evidence:?}");
        assert!(!evidence.negative_paths.contains(&nested), "{evidence:?}");
        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            &paths,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.unprobed");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn external_path_dependency_include_does_not_prove_workspace_target_fresh() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let repository = tempfile::tempdir()?;
        let root = repository.path();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"root_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nfoo = []\n[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
        )?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("src/lib.rs"), "pub fn root() {}\n")?;
        fs::create_dir_all(root.join("crates/a/src"))?;
        fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n",
        )?;
        fs::write(
            root.join("crates/a/src/lib.rs"),
            "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n",
        )?;
        fs::write(
            root.join("crates/a/src/alternate.rs"),
            "pub fn alternate() -> u8 { 2 }\n",
        )?;
        let external = tempfile::tempdir()?;
        let external_root = external.path();
        fs::create_dir_all(external_root.join("src"))?;
        fs::write(
            external_root.join("Cargo.toml"),
            "[package]\nname = \"external\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        let included_root = root.join("crates/a/src/lib.rs");
        let external_source = format!(
            "#[path = {:?}] mod included_a;\npub fn value() -> u8 {{ included_a::value() }}\n",
            included_root.to_string_lossy()
        );
        let external_manifest_path = external_root.to_string_lossy().replace('\\', "/");
        fs::write(external_root.join("src/lib.rs"), &external_source)?;
        fs::create_dir_all(root.join("crates/b/src"))?;
        fs::write(
            root.join("crates/b/Cargo.toml"),
            format!(
                "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nexternal = {{ path = {external_manifest_path:?}, optional = true }}\n[features]\nfoo = [\"dep:external\"]\n"
            ),
        )?;
        fs::write(
            root.join("crates/b/src/lib.rs"),
            "pub fn value() -> u8 { external::value() }\n",
        )?;
        let target_dir = tempfile::tempdir()?;
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--features".to_owned(),
            "foo".to_owned(),
            "-p".to_owned(),
            "pkg_b".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--target-dir".to_owned(),
            target_dir.path().to_string_lossy().into_owned(),
        ];
        let lock = process::run(
            root,
            &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
        )?;
        assert!(lock.status.success, "{lock:?}");
        let baseline = process::run(root, &argv)?;
        assert!(baseline.status.success, "{baseline:?}");
        let snapshot = super::capture_before_with_target_dir(
            root,
            &argv,
            Some(target_dir.path()),
            Duration::from_secs(10),
        )?;
        assert!(
            snapshot
                .packages
                .iter()
                .any(|package| package.target_roots.contains("crates/a/src/lib.rs")),
            "workspace target root missing from metadata scopes"
        );
        let invocation = CargoInvocation::parse(&argv)
            .ok_or("could not parse the fixture's Cargo gate command")?;
        let metadata = super::metadata::cargo_metadata(
            root,
            &argv,
            &invocation,
            None,
            Duration::from_secs(10),
        )
        .map_err(|reason| format!("Cargo metadata was unavailable: {reason}"))?;
        assert!(
            metadata
                .packages
                .iter()
                .any(|package| package.manifest_path == external_root.join("Cargo.toml")),
            "resolved dependency target was omitted from bounded Cargo metadata"
        );
        let selected_package = metadata
            .packages
            .iter()
            .find(|package| package.manifest_path == root.join("crates/b/Cargo.toml"))
            .ok_or("selected workspace package was absent from Cargo metadata")?;
        let external_package = metadata
            .packages
            .iter()
            .find(|package| package.manifest_path == external_root.join("Cargo.toml"))
            .ok_or("external path dependency was absent from Cargo metadata")?;
        let dependency_is_resolved = metadata
            .resolve
            .as_ref()
            .and_then(|resolve| {
                resolve
                    .nodes
                    .iter()
                    .find(|node| node.id == selected_package.id)
            })
            .is_some_and(|node| {
                node.deps
                    .iter()
                    .any(|dependency| dependency.pkg == external_package.id)
            });
        assert!(
            dependency_is_resolved,
            "feature metadata did not resolve pkg_b/foo's external dependency"
        );
        let external_target =
            super::paths::target_source_identity(root, &external_root.join("src/lib.rs"))
                .ok_or("external target source path could not be represented")?;
        assert!(
            snapshot
                .packages
                .iter()
                .all(|package| !package.target_roots.contains(&external_target)),
            "external dependency was incorrectly assigned workspace package scope"
        );
        assert!(snapshot.target_roots.contains(&external_target));
        assert_eq!(snapshot.packages.len(), 3);
        fs::write(
            external_root.join("src/lib.rs"),
            format!(
                "#[path = {:?}] mod included_a;\npub fn value() -> u8 {{ included_a::value() + 1 }}\n",
                included_root.to_string_lossy()
            ),
        )?;
        let gate = process::run(root, &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let known_roots = &snapshot.target_roots;
        let Some(target_dir) = snapshot.target_dir.as_deref() else {
            return Err("Cargo target directory was not resolved".into());
        };
        let scan = super::dep_info::collect_dep_info(root, target_dir, known_roots)?;
        let attributed_external_dependency = scan.files.iter().any(|(path, current)| {
            super::dep_info::is_fresh(snapshot.before.get(path), current)
                && current.target_roots.as_ref().is_some_and(|roots| {
                    roots
                        == &BTreeSet::from([
                            "crates/a/src/lib.rs".to_owned(),
                            external_target.clone(),
                        ])
                })
        });
        assert!(
            attributed_external_dependency,
            "fresh dep-info did not isolate the workspace root imported by the external crate"
        );
        let orphan = "crates/a/src/alternate.rs".to_owned();
        let paths = [orphan.clone()];
        let evidence = snapshot.after_for_paths(root, &paths)?;
        assert!(evidence.complete, "{evidence:?}");
        assert!(
            evidence.sources.contains("crates/a/src/lib.rs"),
            "{evidence:?}"
        );
        assert!(!evidence.sources.contains(&orphan), "{evidence:?}");
        assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
        let findings = crate::gate::probe::evaluate(
            &[cache::SourceEvidence {
                language: "rust".to_owned(),
                sources: evidence.sources,
                negative_paths: evidence.negative_paths,
                complete: evidence.complete,
                reason: evidence.reason,
            }],
            &paths,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.unprobed");
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn cargo_probe_accepts_body_only_recompilation_with_unchanged_dependencies() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let fixture = gitmonger_fixtures::rust_crate_fixture()?;
        let repository = fixture.fixture().repository();
        repository.git(&[
            "checkout",
            "--quiet",
            "--detach",
            fixture.fixture().target_oid(),
        ])?;
        let target_dir = tempfile::tempdir()?;
        let target_dir = target_dir.path().to_owned();
        let argv = vec![
            String::from("cargo"),
            String::from("check"),
            String::from("--locked"),
            String::from("--offline"),
            String::from("--target-dir"),
            target_dir.to_string_lossy().into_owned(),
        ];

        let baseline = process::run(repository.path(), &argv)?;
        assert!(baseline.status.success, "{baseline:?}");
        let snapshot = super::capture_before_with_target_dir(
            repository.path(),
            &argv,
            Some(&target_dir),
            Duration::from_secs(10),
        )?;
        let source = fs::read_to_string(fixture.lib_path())?;
        let changed = source.replace("gamma::gamma()", "format!(\"{}\", gamma::gamma())");
        if source == changed {
            return Err("fixture root body did not contain the expected call".into());
        }
        repository.write_file("src/lib.rs", changed.as_bytes())?;
        let gate = process::run(repository.path(), &argv)?;
        assert!(gate.status.success, "{gate:?}");
        let evidence = snapshot.after(repository.path())?;
        assert!(evidence.complete);
        assert!(evidence.sources.contains("src/lib.rs"));
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
