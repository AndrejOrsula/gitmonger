//! Conservative path resolution against immutable endpoint trees.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use gitmonger_lang::Diagnostic;
use gitmonger_lang::Language;
use gitmonger_lang::ModuleRef;
use gitmonger_lang::PythonModuleExports;
use gitmonger_lang::ReferenceKind;
use gitmonger_vcs::Snapshot;
use gitmonger_vcs::TreeEntry;
use gitmonger_vcs::VcsBackend;

use super::{BinarySize, OrderError, PathDependency};
use crate::limits::{
    MAX_GO_MODULE_BYTES, MAX_GO_MODULES, MAX_ORDER_BLOB_BYTES, MAX_ORDER_DEPENDENCIES,
    MAX_ORDER_DEPENDENCY_PATH_BYTES, MAX_ORDER_PATH_BYTES, MAX_ORDER_PATHS, MAX_ORDER_SOURCE_BYTES,
    MAX_ORDER_TREE_DEPTH,
};
use crate::{Finding, Severity};

pub(super) fn read<B: VcsBackend>(
    backend: &B,
    snapshot: &Snapshot,
) -> Result<(Vec<PathDependency>, Vec<Finding>), OrderError> {
    if snapshot.changes.len() > MAX_ORDER_PATHS {
        return Err(OrderError::new(
            "order.resources",
            "too many changed paths for dependency analysis",
        ));
    }
    let mut reader = Reader {
        backend,
        changed: snapshot
            .changes
            .iter()
            .map(|change| change.path.as_str())
            .collect(),
        deleted: snapshot
            .changes
            .iter()
            .filter(|change| change.after.is_none())
            .map(|change| change.path.as_str())
            .collect(),
        dependencies: BTreeSet::new(),
        findings: Vec::new(),
        total_bytes: 0,
        dependency_bytes: 0,
        python_exports: BTreeMap::new(),
    };
    reader.endpoint(&snapshot.target_tree, EndpointMode::Target)?;
    if !reader.deleted.is_empty() {
        reader.endpoint(&snapshot.base_tree, EndpointMode::Deletion)?;
    }
    let mut dependencies = Vec::new();
    dependencies
        .try_reserve(reader.dependencies.len())
        .map_err(super::resources)?;
    dependencies.extend(reader.dependencies);
    Ok((dependencies, reader.findings))
}

struct Reader<'changed_paths, B> {
    backend: &'changed_paths B,
    changed: BTreeSet<&'changed_paths str>,
    deleted: BTreeSet<&'changed_paths str>,
    dependencies: BTreeSet<PathDependency>,
    findings: Vec<Finding>,
    total_bytes: usize,
    dependency_bytes: usize,
    python_exports: BTreeMap<String, Option<PythonModuleExports>>,
}

struct ResolutionIndex<'endpoint_paths> {
    paths: BTreeSet<&'endpoint_paths str>,
    modules: BTreeMap<String, String>,
    go_by_directory: BTreeMap<&'endpoint_paths str, Vec<&'endpoint_paths str>>,
    rust_roots: BTreeMap<String, RustTargetRoot>,
    rust_manifests: BTreeSet<String>,
}

struct RustTargetRoot {
    package_dir: String,
    module_dir: String,
}

#[derive(Clone, Copy)]
enum EndpointMode {
    Target,
    Deletion,
}

impl EndpointMode {
    const fn is_deletion(self) -> bool {
        matches!(self, Self::Deletion)
    }
}

#[derive(Clone, Copy)]
enum PythonMatchMode {
    ModuleOrPackage,
    PackageOnly,
}

impl<B: VcsBackend> Reader<'_, B> {
    fn endpoint(&mut self, tree: &str, mode: EndpointMode) -> Result<(), OrderError> {
        self.python_exports.clear();
        let entries = endpoint_entries(self.backend, tree)?;
        let paths: BTreeSet<_> = entries.keys().map(String::as_str).collect();
        let mut go_by_directory = BTreeMap::<&str, Vec<&str>>::new();
        for path in &paths {
            if Path::new(path).extension() == Some(OsStr::new("go")) {
                let files = go_by_directory.entry(parent(path)).or_default();
                files.try_reserve(1).map_err(super::resources)?;
                files.push(path);
            }
        }
        let modules = go_modules(self.backend, &entries, &mut self.total_bytes)?;
        let (rust_roots, rust_manifests) =
            rust_roots(self.backend, &entries, &mut self.total_bytes)?;
        let index = ResolutionIndex {
            paths,
            modules,
            go_by_directory,
            rust_roots,
            rust_manifests,
        };
        for (path, entry) in &entries {
            if self.changed.contains(path.as_str()) && matches!(entry.mode, 0o100_644 | 0o100_755) {
                self.source(path, entry, &index, &entries, mode)?;
            }
        }
        Ok(())
    }

    fn python_member(
        &mut self,
        importer: &str,
        module: &str,
        paths: &BTreeSet<&str>,
        entries: &BTreeMap<String, TreeEntry>,
    ) -> Result<(BTreeSet<String>, Option<String>), OrderError> {
        let importer_stub = python_is_stub(importer);
        let (parent_module, member) = python_member_parts(module);
        let bases = python_bases(importer, parent_module, paths);
        if bases.is_empty() {
            return Ok((BTreeSet::new(), None));
        }
        let mut package_bases = BTreeSet::new();
        let mut initializers = BTreeSet::new();
        for base in &bases {
            let module_file = if importer_stub {
                paths.contains(format!("{base}.pyi").as_str())
                    || paths.contains(format!("{base}.py").as_str())
            } else {
                paths.contains(format!("{base}.py").as_str())
            };
            if module_file {
                continue;
            }
            let init =
                python_module_matches(base, importer_stub, PythonMatchMode::PackageOnly, paths);
            let prefix = format!("{base}/");
            let has_children = paths
                .range(prefix.as_str()..)
                .next()
                .is_some_and(|path| path.starts_with(&prefix));
            if !init.is_empty() || has_children {
                package_bases.insert(base.clone());
                initializers.extend(init);
            }
        }
        if package_bases.len() > 1 {
            return Ok((
                BTreeSet::new(),
                Some(format!(
                    "member reference {module:?} has multiple package roots"
                )),
            ));
        }
        let Some(base) = package_bases.iter().next() else {
            return Ok((BTreeSet::new(), None));
        };
        for initializer in &initializers {
            if !self.python_exports.contains_key(initializer) {
                let entry = entries.get(initializer).ok_or_else(|| {
                    OrderError::new("order.internal", "Python initializer entry disappeared")
                })?;
                let bytes = self
                    .backend
                    .read_blob_bounded(&entry.oid, source_limit(self.total_bytes)?)?;
                account_source_bytes(&mut self.total_bytes, bytes.len())?;
                let parsed =
                    gitmonger_lang::python_module_scope_exports(&bytes).map_err(|error| {
                        OrderError::new("order.extraction", format!("{initializer}: {error}"))
                    })?;
                self.python_exports.insert(initializer.clone(), parsed);
            }
            let exports = match self.python_exports.get(initializer) {
                Some(Some(exports)) => exports,
                Some(None) => {
                    return Ok((
                        BTreeSet::new(),
                        Some(format!(
                            "member reference {module:?} is ambiguous due to dynamic package exports"
                        )),
                    ));
                }
                None => {
                    return Err(OrderError::new(
                        "order.internal",
                        "Python initializer exports disappeared from cache",
                    ));
                }
            };
            if exports
                .attributes
                .binary_search_by(|export| export.as_str().cmp(member))
                .is_ok()
            {
                return Ok((BTreeSet::new(), None));
            }
        }
        let submodule = initializers
            .iter()
            .filter_map(|initializer| self.python_exports.get(initializer))
            .filter_map(Option::as_ref)
            .flat_map(|exports| exports.relative_submodules.iter())
            .find(|submodule| submodule.binding == member)
            .map_or(member, |submodule| submodule.module.as_str());
        let candidate_base = format!("{base}/{submodule}");
        let found = python_module_matches(
            &candidate_base,
            importer_stub,
            PythonMatchMode::ModuleOrPackage,
            paths,
        );
        Ok((found, None))
    }

    fn source(
        &mut self,
        path: &str,
        entry: &TreeEntry,
        index: &ResolutionIndex<'_>,
        entries: &BTreeMap<String, TreeEntry>,
        mode: EndpointMode,
    ) -> Result<(), OrderError> {
        let Some(language) = Language::detect(path) else {
            return Ok(());
        };
        let bytes = self
            .backend
            .read_blob_bounded(&entry.oid, source_limit(self.total_bytes)?)?;
        account_source_bytes(&mut self.total_bytes, bytes.len())?;
        let extraction = gitmonger_lang::extract_deps(path, &bytes)
            .map_err(|error| OrderError::new("order.extraction", format!("{path}: {error}")))?;
        if language == Language::Python
            && matches!(
                path.rsplit('/').next(),
                Some("__init__.py" | "__init__.pyi")
            )
        {
            let exports = gitmonger_lang::python_module_scope_exports(&bytes)
                .map_err(|error| OrderError::new("order.extraction", format!("{path}: {error}")))?;
            self.python_exports.insert(path.to_owned(), exports);
        }
        let gitmonger_lang::Extraction {
            references,
            diagnostics,
            ..
        } = extraction;
        self.extraction_findings(
            path,
            language,
            index.modules.is_empty(),
            &references,
            &diagnostics,
        )?;
        for reference in references {
            let (resolved, local) =
                if language == Language::Python && reference.kind == ReferenceKind::Member {
                    let (resolved, ambiguity) =
                        self.python_member(path, &reference.module, &index.paths, entries)?;
                    if let Some(message) = ambiguity {
                        push_finding(&mut self.findings, path, message)?;
                        continue;
                    }
                    (resolved, false)
                } else {
                    candidates(language, path, &reference, index)
                };
            if resolved.len() > 1 && language != Language::Go {
                push_finding(
                    &mut self.findings,
                    path,
                    format!(
                        "reference {:?} has multiple endpoint candidates: {resolved:?}",
                        reference.module
                    ),
                )?;
                continue;
            }
            if resolved.is_empty() && local {
                push_finding(
                    &mut self.findings,
                    path,
                    format!(
                        "cannot resolve local reference {:?} at line {}",
                        reference.module,
                        reference.start_line + 1
                    ),
                )?;
            }
            for prerequisite in resolved {
                if prerequisite == path
                    || !self.changed.contains(prerequisite.as_str())
                    || (mode.is_deletion() && !self.deleted.contains(prerequisite.as_str()))
                {
                    continue;
                }
                if self.dependencies.len() >= MAX_ORDER_DEPENDENCIES {
                    return Err(OrderError::new(
                        "order.resources",
                        "too many extracted dependencies",
                    ));
                }
                self.dependency_bytes = self
                    .dependency_bytes
                    .checked_add(path.len())
                    .and_then(|bytes| bytes.checked_add(prerequisite.len()))
                    .ok_or_else(|| super::resources("dependency path text overflow"))?;
                if self.dependency_bytes > MAX_ORDER_DEPENDENCY_PATH_BYTES {
                    let limit = BinarySize(MAX_ORDER_DEPENDENCY_PATH_BYTES);
                    let message = format!("dependency path text exceeds {limit}");
                    return Err(super::resources(message));
                }
                self.dependencies.insert(PathDependency {
                    consumer: path.into(),
                    prerequisite,
                    start_line: reference.start_line,
                    end_line: reference.end_line,
                    declaration: reference.kind == ReferenceKind::Declaration,
                    deletion: mode.is_deletion(),
                });
            }
        }
        Ok(())
    }

    fn extraction_findings(
        &mut self,
        path: &str,
        language: Language,
        no_go_modules: bool,
        references: &[ModuleRef],
        diagnostics: &[Diagnostic],
    ) -> Result<(), OrderError> {
        if language == Language::Go && no_go_modules && !references.is_empty() {
            push_finding(
                &mut self.findings,
                path,
                "Go import resolution needs a repository go.mod; module paths were not inferred"
                    .into(),
            )?;
        }
        for diagnostic in diagnostics {
            push_finding(
                &mut self.findings,
                path,
                format!("line {}: {}", diagnostic.start_line + 1, diagnostic.message),
            )?;
        }
        Ok(())
    }
}

fn endpoint_entries<B: VcsBackend>(
    backend: &B,
    tree: &str,
) -> Result<BTreeMap<String, TreeEntry>, OrderError> {
    let mut result = BTreeMap::new();
    let mut pending = vec![(String::new(), tree.to_owned(), 0_usize)];
    let mut visited = 0_usize;
    while let Some((prefix, oid, depth)) = pending.pop() {
        let children = backend.read_tree_bounded(&oid, gitmonger_vcs::limits::MAX_SOURCE_BYTES)?;
        visited = visited
            .checked_add(children.len())
            .ok_or_else(|| super::resources("tree entry count overflow"))?;
        if visited > MAX_ORDER_PATHS || depth > MAX_ORDER_TREE_DEPTH {
            return Err(super::resources(format!(
                "endpoint exceeds {MAX_ORDER_PATHS} tree entries or {MAX_ORDER_TREE_DEPTH} directory \
                 levels"
            )));
        }
        pending
            .try_reserve(children.len())
            .map_err(super::resources)?;
        for (name, entry) in children {
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || name.contains('/')
                || name.contains('\0')
            {
                return Err(OrderError::new(
                    "repo.invalid_path",
                    "tree entry is not a normalized filename",
                ));
            }
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if path.len() > MAX_ORDER_PATH_BYTES {
                return Err(super::resources(format!(
                    "endpoint path exceeds {}",
                    BinarySize(MAX_ORDER_PATH_BYTES)
                )));
            }
            if entry.mode == 0o040_000 {
                pending.push((path, entry.oid, depth + 1));
            } else {
                result.insert(path, entry);
            }
        }
    }
    Ok(result)
}

fn push_finding(
    findings: &mut Vec<Finding>,
    path: &str,
    message: String,
) -> Result<(), OrderError> {
    if findings.len() >= MAX_ORDER_PATHS {
        return Err(OrderError::new(
            "order.resources",
            "too many extraction diagnostics",
        ));
    }
    findings
        .try_reserve(1)
        .map_err(|error| OrderError::new("order.resources", error.to_string()))?;
    findings.push(Finding {
        code: "order.unresolved".into(),
        severity: Severity::Warn,
        path: Some(path.into()),
        unit: None,
        message,
    });
    Ok(())
}

fn go_modules<B: VcsBackend>(
    backend: &B,
    entries: &BTreeMap<String, TreeEntry>,
    total_bytes: &mut usize,
) -> Result<BTreeMap<String, String>, OrderError> {
    let mut result = BTreeMap::new();
    let mut manifests = 0_usize;
    for (path, entry) in entries {
        if path.rsplit('/').next() != Some("go.mod") || !matches!(entry.mode, 0o100_644 | 0o100_755)
        {
            continue;
        }
        manifests += 1;
        if manifests > MAX_GO_MODULES {
            return Err(OrderError::new("order.resources", "too many Go modules"));
        }
        let bytes = backend.read_blob_bounded(
            &entry.oid,
            source_limit(*total_bytes)?.min(MAX_GO_MODULE_BYTES),
        )?;
        account_source_bytes(total_bytes, bytes.len())?;
        if bytes.len() > MAX_GO_MODULE_BYTES {
            return Err(OrderError::new(
                "order.resources",
                format!(
                    "Go module manifest exceeds {}",
                    BinarySize(MAX_GO_MODULE_BYTES)
                ),
            ));
        }
        let Ok(source) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for line in source.lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("module") {
                if let Some(module) = words.next() {
                    result.insert(parent(path).into(), module.trim_matches('"').into());
                }
                break;
            }
        }
    }
    Ok(result)
}

fn rust_roots<B: VcsBackend>(
    backend: &B,
    entries: &BTreeMap<String, TreeEntry>,
    total_bytes: &mut usize,
) -> Result<(BTreeMap<String, RustTargetRoot>, BTreeSet<String>), OrderError> {
    let mut roots = BTreeMap::new();
    let mut manifests_found = BTreeSet::new();
    let mut manifests = 0_usize;
    for (path, entry) in entries {
        if path.rsplit('/').next() != Some("Cargo.toml")
            || !matches!(entry.mode, 0o100_644 | 0o100_755)
        {
            continue;
        }
        manifests += 1;
        if manifests > super::resource::MAX_CARGO_MANIFESTS {
            return Err(super::resources("too many Cargo manifests"));
        }
        let package_dir = parent(path);
        manifests_found.insert(package_dir.to_owned());
        let bytes = backend.read_blob_bounded(
            &entry.oid,
            source_limit(*total_bytes)?.min(super::resource::MAX_CARGO_MANIFEST_BYTES),
        )?;
        account_source_bytes(total_bytes, bytes.len())?;
        if bytes.len() > super::resource::MAX_CARGO_MANIFEST_BYTES {
            return Err(super::resources(format!(
                "Cargo manifest exceeds {}",
                BinarySize(super::resource::MAX_CARGO_MANIFEST_BYTES)
            )));
        }
        let Ok(manifest) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(manifest) = toml::from_str::<toml::Value>(manifest) else {
            continue;
        };
        add_rust_package_roots(package_dir, &manifest, entries, &mut roots);
    }
    Ok((roots, manifests_found))
}

fn add_rust_package_roots(
    package_dir: &str,
    manifest: &toml::Value,
    entries: &BTreeMap<String, TreeEntry>,
    roots: &mut BTreeMap<String, RustTargetRoot>,
) {
    let Some(package) = manifest.get("package") else {
        return;
    };
    if let Some(path) = manifest
        .get("lib")
        .and_then(|target| target.get("path"))
        .and_then(toml::Value::as_str)
        .and_then(|target| join(package_dir, target))
    {
        roots.insert(
            path.clone(),
            RustTargetRoot {
                package_dir: package_dir.into(),
                module_dir: parent(&path).into(),
            },
        );
    } else if package.get("autolib").and_then(toml::Value::as_bool) != Some(false)
        && let Some(path) = join(package_dir, "src/lib.rs")
        && entries.contains_key(&path)
    {
        roots.insert(
            path.clone(),
            RustTargetRoot {
                package_dir: package_dir.into(),
                module_dir: parent(&path).into(),
            },
        );
    }
    if let Some(targets) = manifest.get("bin").and_then(toml::Value::as_array) {
        for target in targets {
            if let Some(path) = target
                .get("path")
                .and_then(toml::Value::as_str)
                .and_then(|target| join(package_dir, target))
            {
                roots.insert(
                    path.clone(),
                    RustTargetRoot {
                        package_dir: package_dir.into(),
                        module_dir: parent(&path).into(),
                    },
                );
            }
        }
    }
    let autobins = package.get("autobins").and_then(toml::Value::as_bool) != Some(false);
    if autobins {
        let main_path = join(package_dir, "src/main.rs");
        let bin_directory = join(package_dir, "src/bin").unwrap_or_default();
        for candidate in entries.keys().filter(|candidate| {
            Some(candidate.as_str()) == main_path.as_deref()
                || candidate.starts_with(&format!("{bin_directory}/"))
        }) {
            let is_bin = Path::new(candidate).extension() == Some(OsStr::new("rs"))
                && (Some(candidate.as_str()) == main_path.as_deref()
                    || candidate.rsplit('/').next() == Some("main.rs")
                        && parent(parent(candidate)) == bin_directory
                    || parent(candidate) == bin_directory);
            if is_bin {
                roots.insert(
                    candidate.clone(),
                    RustTargetRoot {
                        package_dir: package_dir.into(),
                        module_dir: parent(candidate).into(),
                    },
                );
            }
        }
    }
}

fn candidates(
    language: Language,
    path: &str,
    reference: &ModuleRef,
    index: &ResolutionIndex<'_>,
) -> (BTreeSet<String>, bool) {
    match language {
        Language::Rust => rust(
            path,
            reference,
            &index.paths,
            &index.rust_roots,
            &index.rust_manifests,
        ),
        Language::Python => {
            let (resolved, local) =
                python_for_importer(path, &reference.module, python_is_stub(path), &index.paths);
            (resolved, local && reference.kind != ReferenceKind::Member)
        }
        Language::TypeScript => typescript(path, &reference.module, &index.paths),
        Language::Go => go(
            path,
            &reference.module,
            &index.modules,
            &index.go_by_directory,
        ),
        Language::C | Language::Cpp => include(path, &reference.module, &index.paths),
    }
}

fn source_limit(total_bytes: usize) -> Result<usize, OrderError> {
    MAX_ORDER_SOURCE_BYTES
        .checked_sub(total_bytes)
        .map(|remaining| remaining.min(MAX_ORDER_BLOB_BYTES))
        .ok_or_else(|| super::resources("dependency analysis source budget overflow"))
}

fn account_source_bytes(total_bytes: &mut usize, bytes: usize) -> Result<(), OrderError> {
    *total_bytes = total_bytes
        .checked_add(bytes)
        .ok_or_else(|| super::resources("source byte count overflow"))?;
    if *total_bytes > MAX_ORDER_SOURCE_BYTES {
        return Err(super::resources(format!(
            "dependency analysis exceeds {} of source",
            BinarySize(MAX_ORDER_SOURCE_BYTES)
        )));
    }
    Ok(())
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn join(base: &str, suffix: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in suffix.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            value => parts.push(value),
        }
    }
    Some(parts.join("/"))
}

fn first_matches(bases: &[String], suffixes: &[&str], paths: &BTreeSet<&str>) -> BTreeSet<String> {
    for base in bases {
        let matches: BTreeSet<_> = suffixes
            .iter()
            .map(|suffix| format!("{base}{suffix}"))
            .filter(|candidate| paths.contains(candidate.as_str()))
            .collect();
        if !matches.is_empty() {
            return matches;
        }
    }
    BTreeSet::new()
}

fn rust(
    path: &str,
    reference: &ModuleRef,
    paths: &BTreeSet<&str>,
    rust_roots: &BTreeMap<String, RustTargetRoot>,
    rust_manifests: &BTreeSet<String>,
) -> (BTreeSet<String>, bool) {
    if reference.module.starts_with("::") {
        return (BTreeSet::new(), false);
    }
    let module = reference.module.as_str();
    let declaration = reference.kind == ReferenceKind::Declaration;
    let local = declaration
        || module.starts_with("crate::")
        || module.starts_with("super::")
        || module.starts_with("self::");
    let directory = parent(path);
    let basename = path.rsplit('/').next().unwrap_or(path);
    let manifest_dir = rust_manifests
        .iter()
        .filter(|root| {
            root.is_empty()
                || path
                    .strip_prefix(root.as_str())
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
        .max_by_key(|root| root.len());
    let cargo_root = rust_roots
        .iter()
        .filter(|(root_path, target)| {
            Some(target.package_dir.as_str()) == manifest_dir.map(String::as_str)
                && (root_path.as_str() == path
                    || path
                        .strip_prefix(target.module_dir.as_str())
                        .is_some_and(|suffix| suffix.starts_with('/')))
        })
        .max_by_key(|(_, target)| target.module_dir.len());
    if cargo_root.is_none() && manifest_dir.is_some() {
        return (BTreeSet::new(), local);
    }
    let is_target_root = cargo_root.is_some_and(|(root, _)| root == path);
    let current = if is_target_root || matches!(basename, "lib.rs" | "main.rs" | "mod.rs") {
        directory.to_owned()
    } else {
        path.strip_suffix(".rs").unwrap_or(path).to_owned()
    };
    let root = cargo_root.map_or_else(
        || {
            if path.starts_with("src/bin/") || path.contains("/src/bin/") {
                directory.into()
            } else {
                path.rsplit_once("/src/").map_or_else(
                    || {
                        if path.starts_with("src/") {
                            "src".into()
                        } else {
                            directory.into()
                        }
                    },
                    |(prefix, _)| format!("{prefix}/src"),
                )
            }
        },
        |(_, target)| target.module_dir.clone(),
    );
    let (base, mut rest) = if let Some(rest) = module.strip_prefix("crate::") {
        (root.clone(), rest)
    } else if let Some(rest) = module.strip_prefix("self::") {
        (current.clone(), rest)
    } else {
        (current.clone(), module)
    };
    let mut base = base;
    while let Some(tail) = rest.strip_prefix("super::") {
        if base == root || base.is_empty() {
            return (BTreeSet::new(), true);
        }
        base = parent(&base).into();
        rest = tail;
    }
    loop {
        let suffix = rest.replace("::", "/");
        let mut bases = Vec::new();
        if let Some(candidate) = join(&base, &suffix) {
            bases.push(candidate);
        }
        let found = first_matches(&bases, &[".rs", "/mod.rs"], paths);
        if !found.is_empty() {
            return (found, local);
        }
        let Some((prefix, _)) = rest.rsplit_once("::") else {
            break;
        };
        rest = prefix;
    }
    (BTreeSet::new(), local)
}

fn python_is_stub(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pyi"))
}

#[cfg(test)]
fn python(path: &str, module: &str, paths: &BTreeSet<&str>) -> (BTreeSet<String>, bool) {
    python_for_importer(path, module, false, paths)
}

fn python_member_parts(module: &str) -> (&str, &str) {
    let dots = module.bytes().take_while(|byte| *byte == b'.').count();
    let remainder = &module[dots..];
    if let Some((parent, member)) = remainder.rsplit_once('.') {
        let parent_end = dots + parent.len();
        (&module[..parent_end], member)
    } else {
        (&module[..dots], remainder)
    }
}

fn python_for_importer(
    path: &str,
    module: &str,
    stub: bool,
    paths: &BTreeSet<&str>,
) -> (BTreeSet<String>, bool) {
    let dots = module.bytes().take_while(|byte| *byte == b'.').count();
    let mut bases = python_bases(path, module, paths);
    let module = module.trim_start_matches('.');
    if dots > 0 {
        bases.truncate(1);
    }
    let found = bases
        .iter()
        .flat_map(|base| {
            python_module_matches(
                base,
                stub,
                if module.is_empty() {
                    PythonMatchMode::PackageOnly
                } else {
                    PythonMatchMode::ModuleOrPackage
                },
                paths,
            )
        })
        .collect();
    (found, dots > 0 && !module.is_empty())
}

fn python_bases(path: &str, module: &str, paths: &BTreeSet<&str>) -> Vec<String> {
    let dots = module.bytes().take_while(|byte| *byte == b'.').count();
    // Relative imports cannot climb past the repository or a known `src/` root.
    let root = python_source_root(path, paths);
    let mut directory = parent(path).to_owned();
    if dots > 0 {
        if directory == root {
            return Vec::new();
        }
        for _ in 1..dots {
            let next = parent(&directory);
            if next == root {
                return Vec::new();
            }
            directory = next.into();
        }
    }
    let module = module.trim_start_matches('.');
    let module_path = module.replace('.', "/");
    let mut bases = Vec::new();
    if dots == 0 {
        bases.push(module_path.clone());
        if let Some(candidate) = join("src", &module_path) {
            bases.push(candidate);
        }
    } else if let Some(candidate) = join(&directory, &module_path) {
        bases.push(candidate);
    }
    bases
}

fn python_module_matches(
    base: &str,
    stub: bool,
    mode: PythonMatchMode,
    paths: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let runtime_modules = match mode {
        PythonMatchMode::ModuleOrPackage => &[".py"][..],
        PythonMatchMode::PackageOnly => &[][..],
    };
    let runtime_packages = &["/__init__.py"][..];
    if stub {
        let stub_modules = match mode {
            PythonMatchMode::ModuleOrPackage => &[".pyi"][..],
            PythonMatchMode::PackageOnly => &[][..],
        };
        let stub_packages = &["/__init__.pyi"][..];
        let stub_matches = matching_python_suffixes(base, stub_modules, stub_packages, paths);
        if !stub_matches.is_empty() {
            return stub_matches;
        }
    }
    matching_python_suffixes(base, runtime_modules, runtime_packages, paths)
}

fn matching_python_suffixes(
    base: &str,
    module_suffixes: &[&str],
    package_suffixes: &[&str],
    paths: &BTreeSet<&str>,
) -> BTreeSet<String> {
    module_suffixes
        .iter()
        .chain(package_suffixes)
        .map(|suffix| format!("{base}{suffix}"))
        .filter(|candidate| paths.contains(candidate.as_str()))
        .collect()
}

fn python_source_root(path: &str, paths: &BTreeSet<&str>) -> String {
    if path.starts_with("src/")
        && !paths.contains("src/__init__.py")
        && !paths.contains("src/__init__.pyi")
    {
        "src".into()
    } else {
        String::new()
    }
}

fn typescript(path: &str, module: &str, paths: &BTreeSet<&str>) -> (BTreeSet<String>, bool) {
    if !(module.starts_with("./") || module.starts_with("../")) {
        return (BTreeSet::new(), false);
    }
    let Some(base) = join(parent(path), module) else {
        return (BTreeSet::new(), true);
    };
    let mut bases = vec![base.clone()];
    if let Some(stem) = base
        .strip_suffix(".js")
        .or_else(|| base.strip_suffix(".jsx"))
    {
        bases.insert(0, stem.into());
    }
    if let Some(stem) = base.strip_suffix(".mjs") {
        bases.insert(0, format!("{stem}.mts"));
    }
    if let Some(stem) = base.strip_suffix(".cjs") {
        bases.insert(0, format!("{stem}.cts"));
    }
    (
        first_matches(
            &bases,
            &[
                "",
                ".ts",
                ".tsx",
                ".mts",
                ".cts",
                ".d.ts",
                "/index.ts",
                "/index.tsx",
            ],
            paths,
        ),
        true,
    )
}

fn go(
    path: &str,
    module: &str,
    modules: &BTreeMap<String, String>,
    go_by_directory: &BTreeMap<&str, Vec<&str>>,
) -> (BTreeSet<String>, bool) {
    let Some((root, prefix)) = go_owner(path, modules) else {
        return (BTreeSet::new(), false);
    };
    let suffix = if module == prefix {
        ""
    } else {
        let Some(suffix) = module
            .strip_prefix(prefix)
            .and_then(|tail| tail.strip_prefix('/'))
        else {
            return (BTreeSet::new(), false);
        };
        suffix
    };
    let Some(directory) = join(root, suffix) else {
        return (BTreeSet::new(), true);
    };
    let found = go_by_directory
        .get(directory.as_str())
        .into_iter()
        .flatten()
        .filter(|candidate| {
            !candidate.ends_with("_test.go")
                && go_owner(candidate, modules)
                    .is_some_and(|(candidate_root, _)| candidate_root == root)
        })
        .map(|path| (*path).to_owned())
        .collect();
    (found, true)
}

fn go_owner<'a>(path: &str, modules: &'a BTreeMap<String, String>) -> Option<(&'a str, &'a str)> {
    modules
        .iter()
        .filter(|(root, _)| {
            root.is_empty()
                || path
                    .strip_prefix(root.as_str())
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
        .max_by_key(|(root, _)| root.len())
        .map(|(root, prefix)| (root.as_str(), prefix.as_str()))
}

fn include(path: &str, module: &str, paths: &BTreeSet<&str>) -> (BTreeSet<String>, bool) {
    if module.starts_with('<') {
        return (BTreeSet::new(), false);
    }
    let module = module
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or(module);
    if module.starts_with('/') {
        return (BTreeSet::new(), false);
    }
    let mut bases = Vec::new();
    if let Some(candidate) = join(parent(path), module) {
        bases.push(candidate);
    }
    if let Some(candidate) = join("", module) {
        bases.push(candidate);
    }
    (first_matches(&bases, &[""], paths), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_ORDER_PATHS;

    fn reference(module: &str) -> ModuleRef {
        ModuleRef {
            module: module.into(),
            kind: ReferenceKind::Import,
            start_line: 0,
            end_line: 1,
        }
    }

    #[test]
    fn rust_resolves_module_prefixes_and_rejects_super_above_crate_root() {
        let paths = BTreeSet::from(["src/alpha.rs", "src/nested/child.rs", "alpha.rs"]);
        assert_eq!(
            rust(
                "src/beta.rs",
                &reference("super::alpha::value"),
                &paths,
                &BTreeMap::new(),
                &BTreeSet::new()
            )
            .0,
            BTreeSet::from(["src/alpha.rs".into()])
        );
        assert_eq!(
            rust(
                "src/nested/mod.rs",
                &reference("self::child::Value"),
                &paths,
                &BTreeMap::new(),
                &BTreeSet::new(),
            )
            .0,
            BTreeSet::from(["src/nested/child.rs".into()])
        );
        assert!(
            rust(
                "src/lib.rs",
                &reference("super::alpha::value"),
                &paths,
                &BTreeMap::new(),
                &BTreeSet::new()
            )
            .0
            .is_empty()
        );
    }

    #[test]
    fn rust_declared_binary_root_uses_sibling_module_directory() {
        let paths = BTreeSet::from(["src/bin/helper.rs", "src/helper.rs"]);
        let roots = BTreeMap::from([(
            "src/bin/tool.rs".into(),
            RustTargetRoot {
                package_dir: String::new(),
                module_dir: "src/bin".into(),
            },
        )]);
        let mut reference = reference("helper");
        reference.kind = ReferenceKind::Declaration;
        assert_eq!(
            rust(
                "src/bin/tool.rs",
                &reference,
                &paths,
                &roots,
                &BTreeSet::from([String::new()])
            )
            .0,
            BTreeSet::from(["src/bin/helper.rs".into()])
        );
    }

    #[test]
    fn python_resolves_exact_relative_modules_without_dropping_components() {
        let paths = BTreeSet::from(["pkg/model.py", "pkg/sub/__init__.py"]);
        assert_eq!(
            python("pkg/sub/service.py", "..model", &paths).0,
            BTreeSet::from(["pkg/model.py".into()])
        );
        assert_eq!(
            python("pkg/main.py", ".sub", &paths).0,
            BTreeSet::from(["pkg/sub/__init__.py".into()])
        );
        assert!(python("pkg/main.py", "...pkg.model", &paths).0.is_empty());
        assert!(python("pkg/main.py", "model.missing", &paths).0.is_empty());
    }

    #[test]
    fn typescript_maps_javascript_specifiers_and_refuses_path_escape() {
        let paths = BTreeSet::from(["src/model.ts", "src/view/index.tsx"]);
        assert_eq!(
            typescript("src/main.ts", "./model.js", &paths).0,
            BTreeSet::from(["src/model.ts".into()])
        );
        assert_eq!(
            typescript("src/main.ts", "./view", &paths).0,
            BTreeSet::from(["src/view/index.tsx".into()])
        );
        assert!(
            typescript("src/main.ts", "../../src/model", &paths)
                .0
                .is_empty()
        );
        assert_eq!(
            typescript("src/main.ts", "react", &paths),
            (BTreeSet::new(), false)
        );
    }

    #[test]
    fn go_uses_nearest_module_and_collects_package_files_excluding_tests() {
        let modules = BTreeMap::from([
            (String::new(), "example.test/root".into()),
            ("nested".into(), "example.test/nested".into()),
        ]);
        let by_directory = BTreeMap::from([
            (
                "nested/model",
                vec![
                    "nested/model/a.go",
                    "nested/model/b.go",
                    "nested/model/a_test.go",
                ],
            ),
            ("model", vec!["model/a.go"]),
        ]);
        assert_eq!(
            go(
                "nested/service/main.go",
                "example.test/nested/model",
                &modules,
                &by_directory,
            )
            .0,
            BTreeSet::from(["nested/model/a.go".into(), "nested/model/b.go".into()])
        );
        assert_eq!(
            go(
                "nested/service/main.go",
                "example.test/root/model",
                &modules,
                &by_directory,
            ),
            (BTreeSet::new(), false)
        );
    }

    #[test]
    fn go_package_directory_index_handles_path_cap() {
        let files = (0..MAX_ORDER_PATHS)
            .map(|index| format!("nested/model/file-{index}.go"))
            .collect::<Vec<_>>();
        let candidates = files.iter().map(String::as_str).collect::<Vec<_>>();
        let modules = BTreeMap::from([("nested".into(), "example.test/nested".into())]);
        let by_directory = BTreeMap::from([("nested/model", candidates)]);

        let (resolved, local) = go(
            "nested/service/main.go",
            "example.test/nested/model",
            &modules,
            &by_directory,
        );
        assert!(local);
        assert_eq!(resolved.len(), MAX_ORDER_PATHS);
        assert!(resolved.contains(&format!("nested/model/file-{}.go", MAX_ORDER_PATHS - 1)));
    }

    #[test]
    fn quoted_includes_use_endpoint_paths_and_angle_includes_remain_external() {
        let paths = BTreeSet::from(["src/model.h", "include/shared.h"]);
        assert_eq!(
            include("src/main.cpp", "\"model.h\"", &paths).0,
            BTreeSet::from(["src/model.h".into()])
        );
        assert_eq!(
            include("src/main.cpp", "\"../include/shared.h\"", &paths).0,
            BTreeSet::from(["include/shared.h".into()])
        );
        assert_eq!(
            include("src/main.cpp", "<model.h>", &paths),
            (BTreeSet::new(), false)
        );
    }
}
