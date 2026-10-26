//! compare native gix-object signing with Git's commit-tree -S.

#![forbid(unsafe_code)]

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use gitmonger_fixtures::GitRepository;
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type ObjectId = gix::ObjectId;

const AUTHOR_NAME: &str = "gitmonger fixture";
const AUTHOR_EMAIL: &str = "fixture@gitmonger.invalid";
const TARGET_TIMESTAMP: i64 = 1_700_000_001;
const TARGET_DATE: &str = "@1700000001 +0000";
const MESSAGE: &str = "fixture: signed target";

enum Signer {
    OpenPgp {
        home: TempDir,
        fingerprint: String,
    },
    Ssh {
        private_key: PathBuf,
        allowed_signers: PathBuf,
        _home: TempDir,
    },
}

impl Drop for Signer {
    fn drop(&mut self) {
        if let Self::OpenPgp { home, .. } = self {
            let _ = Command::new("gpgconf")
                .arg("--homedir")
                .arg(home.path())
                .args(["--kill", "gpg-agent"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Signer {
    fn git_format(&self) -> &'static str {
        match self {
            Self::OpenPgp { .. } => "openpgp",
            Self::Ssh { .. } => "ssh",
        }
    }

    fn git_signing_key(&self) -> String {
        match self {
            Self::OpenPgp { fingerprint, .. } => fingerprint.clone(),
            Self::Ssh { private_key, .. } => private_key.to_string_lossy().into_owned(),
        }
    }

    fn is_openpgp(&self) -> bool {
        matches!(self, Self::OpenPgp { .. })
    }
}

struct Native(gix::Repository);

impl Native {
    fn open(repository: &GitRepository) -> Result<Self> {
        Ok(Self(gix::open_opts(
            repository.path(),
            gix::open::Options::default().permissions(gix::open::Permissions::isolated()),
        )?))
    }

    fn commit(&self, tree: ObjectId, source: ObjectId, signer: &Signer) -> Result<ObjectId> {
        let source = self.0.find_commit(source)?;
        let mut commit = source.decode()?.into_owned()?;
        commit.tree = tree;
        let mut options = self.0.commit_signing_options()?;
        if let Signer::OpenPgp { home, .. } = signer {
            options.environment.push((
                OsString::from("GNUPGHOME"),
                home.path().as_os_str().to_owned(),
            ));
        }
        let signed_commit = commit.sign(options)?;
        Ok(self.0.write_object(signed_commit)?.detach())
    }
}

struct GitOracle<'a>(&'a GitRepository);

impl GitOracle<'_> {
    fn commit(&self, tree: ObjectId, source: ObjectId, signer: &Signer) -> Result<ObjectId> {
        let parent_revision = format!("{source}^");
        let parent = text(
            self.0
                .command()
                .args(["rev-parse", "--verify", &parent_revision]),
        )?;
        let signing_key = signer.git_signing_key();
        let signing_config = format!("user.signingKey={signing_key}");
        let format_config = format!("gpg.format={}", signer.git_format());
        let mut command = self.0.command();
        command
            .args(["-c", &format_config])
            .args(["-c", &signing_config])
            .args([
                "commit-tree",
                "-S",
                &tree.to_string(),
                "-p",
                parent.trim(),
                "-m",
                MESSAGE,
            ])
            .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
            .env("GIT_AUTHOR_DATE", TARGET_DATE)
            .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
            .env("GIT_COMMITTER_DATE", TARGET_DATE);
        if let Signer::OpenPgp { home, .. } = signer {
            command.env("GNUPGHOME", home.path());
        }
        let commit = text(&mut command)?;
        Ok(ObjectId::from_hex(commit.trim().as_bytes())?)
    }
}

fn checked_output(display: &str, output: Output) -> Result<Output> {
    if !output.status.success() {
        return Err(format!(
            "{display}: {}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
        .into());
    }
    Ok(output)
}

fn run(command: &mut Command) -> Result<Output> {
    let display = format!("{command:?}");
    checked_output(&display, command.output()?)
}

fn run_with_input(command: &mut Command, input: &[u8]) -> Result<Output> {
    use std::io::Write as _;

    let display = format!("{command:?}");
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().ok_or("command stdin was not piped")?;
    stdin.write_all(input)?;
    drop(stdin);
    checked_output(&display, child.wait_with_output()?)
}

fn text(command: &mut Command) -> Result<String> {
    Ok(String::from_utf8(run(command)?.stdout)?.trim().to_owned())
}

fn gpg_signer() -> Result<Signer> {
    let mut signer = Signer::OpenPgp {
        home: tempfile::tempdir()?,
        fingerprint: String::new(),
    };
    let home_path = if let Signer::OpenPgp { home, .. } = &signer {
        path_string(home.path())?
    } else {
        return Err("invalid OpenPGP signer guard".into());
    };
    let identity = "gitmonger signer <signer@gitmonger.invalid>";
    run(Command::new("gpg").args([
        "--batch",
        "--no-tty",
        "--homedir",
        &home_path,
        "--pinentry-mode",
        "loopback",
        "--passphrase",
        "",
        "--quick-gen-key",
        identity,
        "rsa2048",
        "sign",
        "0",
    ]))?;
    let listing = text(Command::new("gpg").args([
        "--batch",
        "--no-tty",
        "--homedir",
        &home_path,
        "--with-colons",
        "--list-secret-keys",
    ]))?;
    let mut secret_key = false;
    for line in listing.lines() {
        let fields = line.split(':').collect::<Vec<_>>();
        if fields.first() == Some(&"sec") {
            secret_key = true;
        } else if secret_key && fields.first() == Some(&"fpr") {
            let fingerprint = fields
                .get(9)
                .copied()
                .filter(|value| !value.is_empty())
                .ok_or("gpg did not report a secret-key fingerprint")?;
            if let Signer::OpenPgp {
                fingerprint: signing_key,
                ..
            } = &mut signer
            {
                fingerprint.clone_into(signing_key);
                return Ok(signer);
            }
            return Err("invalid OpenPGP signer guard".into());
        }
    }
    Err("gpg did not generate a secret key".into())
}

fn ssh_signer() -> Result<Signer> {
    let home = tempfile::tempdir()?;
    let private_key = home.path().join("signing-key");
    let private_key_string = path_string(&private_key)?;
    run(Command::new("ssh-keygen").args([
        "-q",
        "-t",
        "ed25519",
        "-N",
        "",
        "-C",
        "gitmonger signer",
        "-f",
        &private_key_string,
    ]))?;
    let public_key = fs::read_to_string(private_key.with_extension("pub"))?;
    let allowed_signers = home.path().join("allowed-signers");
    let allowed_signer_line = format!("{AUTHOR_EMAIL} namespaces=\"git\" {public_key}");
    fs::write(&allowed_signers, allowed_signer_line)?;
    Ok(Signer::Ssh {
        private_key,
        allowed_signers,
        _home: home,
    })
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("path is not UTF-8: {}", path.display()).into())
}

fn configure_signer(repository: &GitRepository, signer: &Signer, allow_ssh: bool) -> Result {
    let format = signer.git_format();
    let key = signer.git_signing_key();
    repository.git(&["config", "gpg.format", format])?;
    repository.git(&["config", "user.signingKey", &key])?;
    if let Signer::Ssh {
        allowed_signers, ..
    } = signer
    {
        if !allow_ssh {
            fs::remove_file(allowed_signers)?;
        }
        let allowed_signers = path_string(allowed_signers)?;
        repository.git(&["config", "gpg.ssh.allowedSignersFile", &allowed_signers])?;
    }
    Ok(())
}

fn fixture() -> Result<(GitRepository, ObjectId, ObjectId)> {
    let repository = GitRepository::new()?;
    repository.write_file("payload.txt", b"parent\n")?;
    repository.add_all()?;
    let parent = repository.commit_at("fixture: parent", TARGET_TIMESTAMP - 1)?;
    repository.write_file("payload.txt", b"target\n")?;
    repository.add_all()?;
    let source = repository.commit_at(MESSAGE, TARGET_TIMESTAMP)?;
    Ok((
        repository,
        ObjectId::from_hex(parent.as_bytes())?,
        ObjectId::from_hex(source.as_bytes())?,
    ))
}

fn commit_body(repository: &GitRepository, commit: ObjectId) -> Result<Vec<u8>> {
    let mut command = repository.command();
    command.args(["cat-file", "commit", &commit.to_string()]);
    Ok(run(&mut command)?.stdout)
}

fn write_commit(repository: &GitRepository, body: &[u8]) -> Result<ObjectId> {
    let mut command = repository.command();
    command
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let object = text_bytes(run_with_input(&mut command, body)?.stdout)?;
    Ok(ObjectId::from_hex(object.trim().as_bytes())?)
}

fn text_bytes(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

fn payload(repository: &GitRepository, commit: ObjectId) -> Result<Vec<u8>> {
    let body = commit_body(repository, commit)?;
    let Some((_, signed_data)) = gix::objs::CommitRefIter::signature(&body, gix::hash::Kind::Sha1)?
    else {
        return Ok(body);
    };
    Ok(signed_data.to_bstring().to_vec())
}

fn signature_status(
    repository: &GitRepository,
    commit: ObjectId,
    signer: &Signer,
) -> Result<String> {
    let mut command = repository.command();
    let format_config = format!("gpg.format={}", signer.git_format());
    command.args([
        "-c",
        &format_config,
        "show",
        "-s",
        "--format=%G?",
        &commit.to_string(),
    ]);
    if let Signer::OpenPgp { home, .. } = signer {
        command.env("GNUPGHOME", home.path());
    }
    text(&mut command)
}

fn assert_log_reports_good(
    repository: &GitRepository,
    commit: ObjectId,
    signer: &Signer,
) -> Result {
    let mut command = repository.command();
    let format_config = format!("gpg.format={}", signer.git_format());
    command.args([
        "-c",
        &format_config,
        "log",
        "--show-signature",
        "-1",
        "--format=%H",
        &commit.to_string(),
    ]);
    if let Signer::OpenPgp { home, .. } = signer {
        command.env("GNUPGHOME", home.path());
    }
    let output = run(&mut command)?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    if !combined.contains("Good") {
        return Err(format!("git log did not report a good signature: {combined}").into());
    }
    Ok(())
}

fn assert_runtime_status(
    repository: &GitRepository,
    commit: ObjectId,
    signer: &Signer,
    expected: &str,
) -> Result {
    // A child keeps GNUPGHOME local to this fixture while testing the production
    // reader with the same trust configuration as the independent Git oracle.
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", "runtime_signature_reader_child", "--nocapture"])
        .env("GITMONGER_SIGNATURE_REPO", repository.path())
        .env("GITMONGER_SIGNATURE_OID", commit.to_string())
        .env("GITMONGER_SIGNATURE_EXPECTED", expected);
    if let Signer::OpenPgp { home, .. } = signer {
        command.env("GNUPGHOME", home.path());
    }
    run(&mut command)?;
    Ok(())
}

#[test]
fn runtime_signature_reader_child() -> Result {
    use gitmonger_vcs::VcsBackend as _;

    let Some(path) = std::env::var_os("GITMONGER_SIGNATURE_REPO") else {
        return Ok(());
    };
    let commit = std::env::var("GITMONGER_SIGNATURE_OID")?;
    let expected = std::env::var("GITMONGER_SIGNATURE_EXPECTED")?;
    let writer = gitmonger_vcs::Writer::open(Path::new(&path), gitmonger_vcs::Storage::Memory)?;
    let actual = writer.signature_state(&commit)?;
    if actual.to_string() != expected {
        return Err(format!("production signature status {actual}, expected {expected}").into());
    }
    Ok(())
}

fn compare_paths(
    signer: &Signer,
    allow_ssh: bool,
    expected_status: Option<&str>,
    require_good_log: bool,
) -> Result {
    let (repository, _parent, source) = fixture()?;
    configure_signer(&repository, signer, allow_ssh)?;
    let native = Native::open(&repository)?;
    let tree = native.0.find_commit(source)?.tree_id()?.detach();
    let native_commit = native.commit(tree, source, signer)?;
    let git_commit = GitOracle(&repository).commit(tree, source, signer)?;

    let native_status = signature_status(&repository, native_commit, signer)?;
    let git_status = signature_status(&repository, git_commit, signer)?;
    if native_status != git_status {
        return Err(format!(
            "native and git signature statuses differ: {native_status} vs {git_status}"
        )
        .into());
    }
    if let Some(expected_status) = expected_status {
        if native_status != expected_status {
            return Err(
                format!("signature status was not {expected_status}: {native_status}").into(),
            );
        }
    } else if !matches!(native_status.as_str(), "E" | "U")
        || status_action(&native_status, false) != StatusAction::Warn
    {
        return Err(format!("untrusted SSH status was not E or U: {native_status}").into());
    }
    if require_good_log {
        assert_log_reports_good(&repository, native_commit, signer)?;
        assert_log_reports_good(&repository, git_commit, signer)?;
    }

    repository.git(&["config", "log.showSignature", "true"])?;
    for commit in [native_commit, git_commit] {
        assert_runtime_status(&repository, commit, signer, &native_status)?;
    }

    let source_payload = payload(&repository, source)?;
    let native_payload = payload(&repository, native_commit)?;
    let git_payload = payload(&repository, git_commit)?;
    if native_payload != source_payload || git_payload != source_payload {
        return Err("signed payload differs from the unsigned source commit".into());
    }
    if native_payload != git_payload {
        return Err("native and git signed payloads differ".into());
    }
    if native.0.find_commit(native_commit)?.tree_id()?.detach() != tree
        || native.0.find_commit(git_commit)?.tree_id()?.detach() != tree
    {
        return Err("signed commit tree differs from the requested tree".into());
    }
    println!(
        "{} native={} git={} status={}",
        if signer.is_openpgp() {
            "openpgp"
        } else {
            "ssh"
        },
        native_commit,
        git_commit,
        native_status,
    );
    Ok(())
}

fn assert_both_backends_error(signer: &Signer) -> Result {
    let (repository, _parent, source) = fixture()?;
    configure_signer(&repository, signer, true)?;
    let native = Native::open(&repository)?;
    let tree = native.0.find_commit(source)?.tree_id()?.detach();
    if native.commit(tree, source, signer).is_ok() {
        return Err("native signing succeeded without the key".into());
    }
    if GitOracle(&repository).commit(tree, source, signer).is_ok() {
        return Err("git signing succeeded without the key".into());
    }
    Ok(())
}

#[test]
fn native_and_git_openpgp_signatures_match() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "native_and_git_openpgp_signatures_match",
        &["gpg"],
    ) {
        return Ok(());
    }
    let signer = gpg_signer()?;
    compare_paths(
        &signer,
        true, // allow SSH signatures
        Some("G"),
        true, // require Git to report a good signature
    )
}

#[test]
fn native_and_git_ssh_signatures_match() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "native_and_git_ssh_signatures_match",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let signer = ssh_signer()?;
    compare_paths(
        &signer,
        true, // allow SSH signatures
        Some("G"),
        true, // require Git to report a good signature
    )
}

#[test]
fn untrusted_ssh_signature_is_the_d2_warning_state() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "untrusted_ssh_signature_is_the_d2_warning_state",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let signer = ssh_signer()?;
    compare_paths(
        &signer, false, // reject SSH trust configuration
        None, false, // do not require Git's good-signature log message
    )
}

#[test]
fn runtime_signature_status_aborts_on_unsigned_and_tampered_commits() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "runtime_signature_status_aborts_on_unsigned_and_tampered_commits",
        &["gpg"],
    ) {
        return Ok(());
    }
    let signer = gpg_signer()?;
    let (repository, _parent, source) = fixture()?;
    configure_signer(&repository, &signer, true)?;
    let native = Native::open(&repository)?;
    let tree = native.0.find_commit(source)?.tree_id()?.detach();
    let signed_commit = native.commit(tree, source, &signer)?;

    let unsigned_status = signature_status(&repository, source, &signer)?;
    if unsigned_status != "N" || status_action(&unsigned_status, false) != StatusAction::Abort {
        return Err(format!("unsigned status was not an aborting N: {unsigned_status}").into());
    }

    let mut tampered_body = commit_body(&repository, signed_commit)?;
    let original = b"fixture: signed target\n";
    let replacement = b"fixture: broken target\n";
    let offset = tampered_body
        .windows(original.len())
        .position(|window| window == original)
        .ok_or("signed commit message not found")?;
    tampered_body[offset..offset + original.len()].copy_from_slice(replacement);
    let tampered = write_commit(&repository, &tampered_body)?;
    let tampered_status = signature_status(&repository, tampered, &signer)?;
    if tampered_status != "B" || status_action(&tampered_status, false) != StatusAction::Abort {
        return Err(format!("tampered status was not an aborting B: {tampered_status}").into());
    }
    Ok(())
}

#[test]
fn unavailable_openpgp_key_is_an_error_for_both_backends() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "unavailable_openpgp_key_is_an_error_for_both_backends",
        &["gpg"],
    ) {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let signer = Signer::OpenPgp {
        home,
        fingerprint: "0000000000000000000000000000000000000000".to_owned(),
    };
    assert_both_backends_error(&signer)
}

#[test]
fn unavailable_ssh_key_is_an_error_for_both_backends() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "unavailable_ssh_key_is_an_error_for_both_backends",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let signer = Signer::Ssh {
        private_key: home.path().join("missing-signing-key"),
        allowed_signers: home.path().join("allowed-signers"),
        _home: home,
    };
    assert_both_backends_error(&signer)
}

#[derive(Debug, Eq, PartialEq)]
enum StatusAction {
    Accept,
    Warn,
    Abort,
}

fn status_action(status: &str, require_good: bool) -> StatusAction {
    if require_good {
        return if status == "G" {
            StatusAction::Accept
        } else {
            StatusAction::Abort
        };
    }
    match status {
        "G" => StatusAction::Accept,
        "E" | "U" | "X" | "Y" | "R" => StatusAction::Warn,
        _ => StatusAction::Abort,
    }
}

#[test]
fn d2_signature_status_policy_is_explicit() {
    for status in ["N", "B", "?", ""] {
        assert_eq!(
            status_action(status, false),
            StatusAction::Abort,
            "status {status:?} without required signature trust",
        );
    }
    for status in ["E", "U", "X", "Y", "R"] {
        assert_eq!(
            status_action(status, false),
            StatusAction::Warn,
            "status {status:?} without required signature trust",
        );
    }
    assert_eq!(status_action("G", false), StatusAction::Accept);
    for status in ["N", "B", "E", "U", "X", "Y", "R"] {
        assert_eq!(
            status_action(status, true),
            StatusAction::Abort,
            "status {status:?} when good signature is required",
        );
    }
    assert_eq!(status_action("G", true), StatusAction::Accept);
}
