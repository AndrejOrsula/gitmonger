//! Mixed Rust and Python import-DAG fixture.

use std::path::{Path, PathBuf};

use super::git_repository::{INITIAL_TIMESTAMP, TARGET_TIMESTAMP};
use super::{FixtureRepository, GitRepository, Result};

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
/// Returns [`crate::Error`] if the temporary repository or its Git commits cannot be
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
