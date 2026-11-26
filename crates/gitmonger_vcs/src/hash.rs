//! Content hashing shared by hunk identities and cached check keys.

use crate::BackendError;
use gix::hash::Kind;

/// Hash the exact concatenation of byte slices with SHA-256.
///
/// This is a raw content digest, without a Git object header. Callers that
/// encode structured values must supply their own unambiguous encoding.
///
/// # Errors
///
/// Returns a backend error if the configured hash implementation cannot finish.
pub fn sha256<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Result<String, BackendError> {
    let mut hasher = gix::hash::hasher(Kind::Sha256);
    for part in parts {
        hasher.update(part);
    }
    hasher
        .try_finalize()
        .map(|digest| digest.to_string())
        .map_err(|error| BackendError::new("repo.hash", error.to_string()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn raw_sha256_matches_standard_vector_across_parts() {
        assert_eq!(
            super::sha256([b"a".as_slice(), b"bc".as_slice()]).expect("SHA-256"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
