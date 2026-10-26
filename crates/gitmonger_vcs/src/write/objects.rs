//! Commit and blob objects: prefix and bounded reads, identities, and
//! unsigned or Git-signed commit writes.

use crate::limits::{MAX_COMMIT_BYTES, MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES};

use super::{BackendError, CommitRecord, CommitSpec, Signature, VcsBackend, Writer};

impl Writer {
    /// Read a commit by a hexadecimal object-id prefix that has exactly one
    /// match in this repository's object store.
    ///
    /// This deliberately ignores references and revision-disambiguation
    /// configuration. It does not peel annotated tags.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when `prefix` is malformed, does not
    /// identify exactly one commit object, or that commit cannot be read.
    pub fn read_commit_prefix(&self, prefix: &str) -> Result<CommitRecord, BackendError> {
        let oid_hex_len = self.repo.object_hash().len_in_hex();
        if !(gix::hash::Prefix::MIN_HEX_LEN..=oid_hex_len).contains(&prefix.len())
            || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(BackendError::InvalidInput {
                message: format!(
                    "invalid hexadecimal object-id prefix (expected {}..={oid_hex_len} hexadecimal digits)",
                    gix::hash::Prefix::MIN_HEX_LEN
                ),
            });
        }
        let mut full_hex = [b'0'; gix::hash::Kind::longest().len_in_hex()];
        let prefix_end =
            full_hex
                .get_mut(..prefix.len())
                .ok_or_else(|| BackendError::InvalidInput {
                    message: format!("object-id prefix `{prefix}` is too long"),
                })?;
        prefix_end.copy_from_slice(prefix.as_bytes());
        let oid_hex = full_hex
            .get(..oid_hex_len)
            .ok_or_else(|| BackendError::InvalidInput {
                message: format!("repository object-id length {oid_hex_len} is unsupported"),
            })?;
        let oid =
            gix::ObjectId::from_hex(oid_hex).map_err(|source| BackendError::InvalidInput {
                message: format!("invalid hexadecimal object-id prefix `{prefix}`: {source}"),
            })?;
        let parsed = gix::hash::Prefix::new(&oid, prefix.len()).map_err(|source| {
            BackendError::InvalidInput {
                message: format!("invalid hexadecimal object-id prefix `{prefix}`: {source}"),
            }
        })?;
        let id = self
            .repo
            .objects
            .lookup_prefix(parsed, None)
            .map_err(|source| BackendError::Repository {
                code: "repo.object_prefix".to_owned(),
                message: format!("could not look up object-id prefix `{prefix}`: {source}"),
            })?
            .ok_or_else(|| BackendError::InvalidObject {
                oid: prefix.to_owned(),
                message: format!("object-id prefix `{prefix}` did not match an object"),
            })?
            .map_err(|()| {
                BackendError::new(
                    "repo.ambiguous_object",
                    format!("object-id prefix `{prefix}` matches multiple objects"),
                )
            })?;
        let header = self
            .repo
            .find_header(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: id.to_string(),
                message: format!("could not read object header for `{id}`: {source}"),
            })?;
        if header.kind() != gix::objs::Kind::Commit {
            return Err(BackendError::InvalidObject {
                oid: id.to_string(),
                message: format!("object `{id}` is {}, expected commit", header.kind()),
            });
        }
        if header.size() > MAX_COMMIT_BYTES {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "commit `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                    header.size()
                ),
            ));
        }
        self.read_commit(&id.to_string())
    }
}

impl Writer {
    /// Read a blob only when its decoded size is within `limit` bytes.
    ///
    /// The object header is inspected before the blob is materialized, so a
    /// caller can reject oversized source without allocating its contents.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the object id is invalid, the object
    /// is not a blob, its size exceeds `limit`, or the blob cannot be read.
    pub fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        let oid_value = Self::object_id(oid)?;
        let header =
            self.repo
                .find_header(oid_value)
                .map_err(|source| BackendError::InvalidObject {
                    oid: oid.to_owned(),
                    message: format!("could not read blob header `{oid}`: {source}"),
                })?;
        if header.kind() != gix::objs::Kind::Blob {
            return Err(BackendError::InvalidObject {
                oid: oid.to_owned(),
                message: format!("object `{oid}` is {}, expected blob", header.kind()),
            });
        }
        let size = usize::try_from(header.size()).map_err(|_| {
            BackendError::new(
                "repo.resources",
                format!("blob `{oid}` exceeds addressable memory"),
            )
        })?;
        if size > limit {
            return Err(BackendError::new(
                "repo.resources",
                format!("blob `{oid}` has {size} bytes; limit is {limit} bytes"),
            ));
        }
        let mut blob =
            self.repo
                .find_blob(oid_value)
                .map_err(|source| BackendError::InvalidObject {
                    oid: oid.to_owned(),
                    message: format!("could not read blob `{oid}`: {source}"),
                })?;
        Ok(blob.take_data())
    }
}

impl Writer {
    pub(super) fn actor(signature: &Signature) -> Result<gix::actor::Signature, BackendError> {
        if signature.name.contains(['<', '>', '\n', '\r'])
            || signature.email.contains(['<', '>', '\n', '\r'])
        {
            return Err(BackendError::InvalidInput {
                message: "signature name and email may not contain angle brackets or newlines"
                    .to_owned(),
            });
        }
        Ok(gix::actor::Signature {
            name: signature.name.clone().into(),
            email: signature.email.clone().into(),
            time: gix::date::Time {
                seconds: signature.seconds,
                offset: signature.offset,
            },
        })
    }

    pub(super) fn signature_from_actor(
        signature: gix::actor::SignatureRef<'_>,
    ) -> Result<Signature, BackendError> {
        let time = signature
            .time()
            .map_err(|source| BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("could not parse configured identity: {source}"),
            })?;
        let name = std::str::from_utf8(signature.name.as_ref()).map_err(|source| {
            BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("configured identity name is not UTF-8: {source}"),
            }
        })?;
        let email = std::str::from_utf8(signature.email.as_ref()).map_err(|source| {
            BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: format!("configured identity email is not UTF-8: {source}"),
            }
        })?;
        Ok(Signature {
            name: name.to_owned(),
            email: email.to_owned(),
            seconds: time.seconds,
            offset: time.offset,
        })
    }

    pub(super) fn commit_object(
        &self,
        spec: &CommitSpec,
    ) -> Result<gix::objs::Commit, BackendError> {
        super::support::ensure_commit_input(spec)?;
        let tree = self.tree_id(&spec.tree)?;
        Self::commit_object_with_tree(spec, tree)
    }

    /// Refuse `spec` before any object it names is written when its unsigned
    /// commit would exceed the size its later reads accept. `spec.tree` is not
    /// looked up: a null id of the repository's hash has the same length.
    pub(super) fn ensure_unsigned_commit_fits(
        &self,
        spec: &CommitSpec,
        what: &str,
    ) -> Result<(), BackendError> {
        super::support::ensure_commit_input(spec)?;
        let commit =
            Self::commit_object_with_tree(spec, gix::ObjectId::null(self.repo.object_hash()))?;
        super::support::ensure_commit_bytes(&commit, what)
    }

    /// Build the commit object `spec` describes around `tree`, which is
    /// neither looked up nor required to exist.
    fn commit_object_with_tree(
        spec: &CommitSpec,
        tree: gix::ObjectId,
    ) -> Result<gix::objs::Commit, BackendError> {
        let parents = spec
            .parents
            .iter()
            .map(|parent| Self::object_id(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let author = Self::actor(&spec.author)?;
        let committer = Self::actor(&spec.committer)?;
        let extra_headers = spec
            .extra_headers
            .iter()
            .filter(|(name, _)| !super::support::is_signature_header(name))
            .map(|(name, value)| (name.clone().into(), value.clone().into()))
            .collect();
        Ok(gix::objs::Commit {
            tree,
            parents: parents.into(),
            author,
            committer,
            encoding: None,
            message: spec.message.as_bytes().into(),
            extra_headers,
        })
    }

    /// Write a completed commit object, signature header included, only when
    /// it stays within the size its later reads accept.
    pub(super) fn write_unsigned_commit(
        &self,
        commit: gix::objs::Commit,
    ) -> Result<String, BackendError> {
        super::support::ensure_commit_bytes(&commit, "commit object")?;
        self.repo
            .write_object(commit)
            .map(|id| id.detach().to_string())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write commit object: {source}"),
            })
    }

    pub(super) fn commit_git_binary(&self, spec: &CommitSpec) -> Result<String, BackendError> {
        self.reject_memory("GitBinary signing")?;
        if spec
            .extra_headers
            .iter()
            .any(|(name, _)| !super::support::is_signature_header(name))
        {
            return Err(BackendError::Unsupported {
                operation: "GitBinary signing".to_owned(),
                message: "Git commit-tree cannot preserve arbitrary extra headers".to_owned(),
            });
        }
        let tree = Self::object_id(&spec.tree)?;
        let mut command = self.git_command();
        command
            .arg("commit-tree")
            .arg(tree.to_string())
            .arg("-S")
            .arg("-F")
            .arg("-")
            .env("GIT_AUTHOR_NAME", &spec.author.name)
            .env("GIT_AUTHOR_EMAIL", &spec.author.email)
            .env("GIT_AUTHOR_DATE", raw_date(&spec.author))
            .env("GIT_COMMITTER_NAME", &spec.committer.name)
            .env("GIT_COMMITTER_EMAIL", &spec.committer.email)
            .env("GIT_COMMITTER_DATE", raw_date(&spec.committer));
        for parent in &spec.parents {
            command.arg("-p").arg(Self::object_id(parent)?.to_string());
        }
        let display = format!("{command:?}");
        let output = crate::git_command::output_with_input(command, spec.message.as_bytes())
            .map_err(|source| BackendError::Process {
                message: format!("could not run {display}: {source}"),
            })?;
        if output.exceeded {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "Git output exceeds the {MAX_GIT_STDOUT_BYTES} byte stdout or {MAX_GIT_STDERR_BYTES} byte stderr limit"
                ),
            ));
        }
        if !output.status.success() {
            return Err(BackendError::Process {
                message: format!(
                    "{display} failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }
        let oid = String::from_utf8(output.stdout)
            .map_err(|source| BackendError::Process {
                message: format!("{display} returned non-UTF-8 object id: {source}"),
            })?
            .lines()
            .find(|line| !line.is_empty())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .ok_or_else(|| BackendError::Process {
                message: format!("{display} returned no object id"),
            })?
            .to_owned();
        let _ = Self::object_id(&oid)?;
        // Git has already written the object. The bounded read rejects one
        // whose signature pushed it past `MAX_COMMIT_BYTES` before its OID is
        // returned, so no ref can name it; the unreachable object remains
        // until garbage collection.
        let actual = self.read_commit(&oid)?;
        ensure_commit_identity(spec, &actual)?;
        Ok(oid)
    }
}

fn raw_date(signature: &Signature) -> String {
    let offset = signature.offset;
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs() / 60;
    format!(
        "@{} {sign}{:02}{:02}",
        signature.seconds,
        minutes / 60,
        minutes % 60
    )
}

fn ensure_commit_identity(spec: &CommitSpec, actual: &CommitRecord) -> Result<(), BackendError> {
    let expected_parents = spec.parents.iter().map(String::as_str).collect::<Vec<_>>();
    let actual_parents = actual
        .parents
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let expected_headers = spec
        .extra_headers
        .iter()
        .filter(|(name, _)| !super::support::is_signature_header(name))
        .collect::<Vec<_>>();
    let actual_headers = actual
        .extra_headers
        .iter()
        .filter(|(name, _)| !super::support::is_signature_header(name))
        .collect::<Vec<_>>();
    if actual.tree != spec.tree
        || actual_parents != expected_parents
        || actual.author != spec.author
        || actual.committer != spec.committer
        || actual.message != spec.message
        || actual_headers != expected_headers
    {
        return Err(BackendError::Process {
            message:
                "git commit-tree returned a commit whose payload differs from the requested spec"
                    .to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signature_ref(input: &[u8]) -> gix::actor::SignatureRef<'_> {
        gix::actor::SignatureRef::from_bytes(input).expect("signature syntax should parse")
    }

    #[test]
    fn signature_from_actor_preserves_values_and_offset() {
        let signature = signature_ref("José <jose@example.com> 1700000000 -0230".as_bytes());

        assert_eq!(
            Writer::signature_from_actor(signature).expect("valid identity"),
            Signature {
                name: "José".to_owned(),
                email: "jose@example.com".to_owned(),
                seconds: 1_700_000_000,
                offset: -9_000,
            }
        );
    }

    #[test]
    fn signature_from_actor_reports_malformed_time_before_invalid_utf8() {
        let signature = signature_ref(b"\xff <\xfe> 9223372036854775808 +0230");
        let time_error = signature.time().expect_err("seconds exceed i64");
        let Err(BackendError::Repository { code, message }) =
            Writer::signature_from_actor(signature)
        else {
            panic!("malformed time must be a repository identity error");
        };

        assert_eq!(code, "repo.identity");
        assert_eq!(
            message,
            format!("could not parse configured identity: {time_error}")
        );
    }

    #[test]
    fn signature_from_actor_keeps_utf8_field_diagnostics() {
        let invalid_name = signature_ref(b"\xff <valid@example.com> 1234 +0230");
        let name_error = std::str::from_utf8(invalid_name.name.as_ref())
            .expect_err("name bytes are invalid UTF-8");
        let Err(BackendError::Repository { code, message }) =
            Writer::signature_from_actor(invalid_name)
        else {
            panic!("invalid name bytes must be a repository identity error");
        };
        assert_eq!(code, "repo.identity");
        assert_eq!(
            message,
            format!("configured identity name is not UTF-8: {name_error}")
        );

        let invalid_email = signature_ref(b"Valid <\xff> 1234 +0230");
        let email_error = std::str::from_utf8(invalid_email.email.as_ref())
            .expect_err("email bytes are invalid UTF-8");
        let Err(BackendError::Repository { code, message }) =
            Writer::signature_from_actor(invalid_email)
        else {
            panic!("invalid email bytes must be a repository identity error");
        };
        assert_eq!(code, "repo.identity");
        assert_eq!(
            message,
            format!("configured identity email is not UTF-8: {email_error}")
        );
    }
}
