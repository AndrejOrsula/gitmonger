//! Review regressions for bounded endpoint source reads.

use gitmonger_core::hunks::Catalog;
use gitmonger_core::order::Analysis;
use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{Storage, VcsBackend, Writer};

const OVERSIZED_SOURCE: u64 = 16 * 1024 * 1024 + 1;
const OVERSIZED_MANIFEST: u64 = 1024 * 1024 + 1;

#[test]
fn explanation_bounds_non_spine_endpoint_reads() {
    let repository = GitRepository::new().expect("repository");
    repository.write_file("README", b"base\n").expect("base");
    repository.add_all().expect("stage base");
    let base = repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_repeated("large.txt", b'G', OVERSIZED_SOURCE)
        .expect("large source");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");
    let plan = gitmonger_core::model::parse(
        &format!("[meta]\ntarget = {target:?}\nbase = {base:?}\n[[unit]]\nmessage = \"Add file\"\npaths = [\"large.txt\"]\n"),
        gitmonger_core::PlanFormat::Toml,
    ).expect("plan");
    let error = gitmonger_core::explain(repository.path(), &plan)
        .expect_err("oversized explanation must fail");
    assert_eq!(
        error.code(),
        "repo.resources",
        "oversized endpoint reads must report a resource error"
    );
    assert_eq!(error.exit_code(), 5, "resource errors use exit code 5");
    assert!(
        error.to_string().contains("limit is 16777216 bytes"),
        "the explanation should report the endpoint source limit"
    );
}

#[test]
fn dependency_analysis_rejects_oversized_source_at_the_read_boundary() {
    let repository = GitRepository::new().expect("repository");
    repository.write_file("README", b"base\n").expect("base");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_repeated("large.py", b'G', OVERSIZED_SOURCE)
        .expect("large source");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let error =
        Analysis::read(repository.path(), &target, "auto").expect_err("oversized source must fail");
    assert_eq!(
        error.code(),
        "repo.resources",
        "oversized dependency sources must report a resource error"
    );
    assert!(
        error.message().contains("limit is 16777216 bytes"),
        "dependency analysis should report the source limit"
    );
}

#[test]
fn dependency_analysis_bounds_go_manifest_reads_too() {
    let repository = GitRepository::new().expect("repository");
    repository.write_file("README", b"base\n").expect("base");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_repeated("go.mod", b'G', OVERSIZED_MANIFEST)
        .expect("large manifest");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let error = Analysis::read(repository.path(), &target, "auto")
        .expect_err("oversized manifest must fail");
    assert_eq!(
        error.code(),
        "repo.resources",
        "oversized manifests must report a resource error"
    );
    assert!(
        error.message().contains("limit is 1048576 bytes"),
        "dependency analysis should report the manifest limit"
    );
}

#[test]
fn hunk_catalog_rejects_oversized_endpoint_at_the_read_boundary() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("lib.rs", b"fn before() {}\n")
        .expect("base source");
    repository.add_all().expect("stage base");
    repository
        .commit_at("Base", 1_700_000_000)
        .expect("base commit");
    repository
        .write_repeated("lib.rs", b'G', OVERSIZED_SOURCE)
        .expect("large source");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("Target", 1_700_000_001)
        .expect("target commit");

    let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    let snapshot = backend.inspect(&target, "auto").expect("snapshot");
    let error = Catalog::read(&backend, &snapshot).expect_err("oversized hunk endpoint must fail");
    assert_eq!(
        error.code(),
        "repo.resources",
        "oversized hunk endpoints must report a resource error"
    );
    assert!(
        error.message().contains("limit is 16777216 bytes"),
        "hunk catalog reads should report the endpoint source limit"
    );
}
