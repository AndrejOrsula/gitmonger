//! Ref names and targets, prefix listings and reachability.

use super::{BackendError, RefValue, Writer, ref_limit_error};

impl Writer {
    pub(super) fn ref_name(name: &str) -> Result<gix::refs::FullName, BackendError> {
        name.to_owned()
            .try_into()
            .map_err(|source| BackendError::RefEdit {
                name: name.to_owned(),
                message: format!("invalid reference name `{name}`: {source}"),
            })
    }

    pub(super) fn ref_target(&self, name: &str) -> Result<Option<String>, BackendError> {
        let Some(mut reference) =
            self.repo
                .try_find_reference(name)
                .map_err(|source| BackendError::Repository {
                    code: "repo.refs".to_owned(),
                    message: format!("could not read reference `{name}`: {source}"),
                })?
        else {
            return Ok(None);
        };
        reference
            .peel_to_id()
            .map(|id| Some(id.to_string()))
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not peel reference `{name}`: {source}"),
            })
    }

    /// List direct references under `prefix`, failing once more than `limit`
    /// references, direct or symbolic, have been read.
    pub(super) fn refs_with_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<RefValue>, BackendError> {
        let references = self
            .repo
            .references()
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not initialize reference iteration: {source}"),
            })?;
        let iter = references
            .prefixed(prefix)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not select reference prefix `{prefix}`: {source}"),
            })?;
        let mut values = Vec::new();
        let mut seen = 0usize;
        for reference in iter {
            let reference = reference.map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read a reference under `{prefix}`: {source}"),
            })?;
            seen = seen.saturating_add(1);
            if seen > limit {
                return Err(ref_limit_error(prefix, limit));
            }
            let gix::refs::TargetRef::Object(oid) = reference.target() else {
                continue;
            };
            values.try_reserve(1).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not allocate references under `{prefix}`: {error}"),
                )
            })?;
            values.push(RefValue {
                name: reference.name().to_string(),
                oid: oid.to_string(),
            });
        }
        values.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(values)
    }

    pub(super) fn reachable(
        &self,
        start: gix::ObjectId,
        target: gix::ObjectId,
    ) -> Result<bool, BackendError> {
        let walk =
            self.repo
                .rev_walk([start])
                .all()
                .map_err(|source| BackendError::Repository {
                    code: "repo.rev_walk".to_owned(),
                    message: format!("could not walk history from `{start}`: {source}"),
                })?;
        for item in walk {
            let info = item.map_err(|source| BackendError::Repository {
                code: "repo.rev_walk".to_owned(),
                message: format!("could not walk history from `{start}`: {source}"),
            })?;
            if info.id == target {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
