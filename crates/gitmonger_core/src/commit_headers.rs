//! Small helpers shared by several core modules.

/// Whether `name` is a commit signature header, `gpgsig` or `gpgsig-sha256`,
/// compared ASCII case-insensitively.
pub(crate) fn is_signature_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("gpgsig") || name.eq_ignore_ascii_case("gpgsig-sha256")
}

/// Whether two commit header lists match once signature headers are dropped.
///
/// The remaining headers must agree in order, name and value; only the
/// signature header names are compared case-insensitively.
pub(crate) fn same_non_signature_headers(
    left: &[(String, Vec<u8>)],
    right: &[(String, Vec<u8>)],
) -> bool {
    let left = left.iter().filter(|(name, _)| !is_signature_header(name));
    let right = right.iter().filter(|(name, _)| !is_signature_header(name));
    left.eq(right)
}

#[cfg(test)]
mod tests {
    use super::{is_signature_header, same_non_signature_headers};

    fn header(name: &str, value: &[u8]) -> (String, Vec<u8>) {
        (name.to_owned(), value.to_vec())
    }

    #[test]
    fn signature_headers_match_case_insensitively() {
        for name in ["gpgsig", "GPGSIG", "gpgsig-sha256", "GpgSig-SHA256"] {
            assert!(is_signature_header(name), "{name}");
        }
        for name in ["", "gpgsi", "gpgsig-sha1", "mergetag", "encoding"] {
            assert!(!is_signature_header(name), "{name}");
        }
    }

    #[test]
    fn header_comparison_ignores_only_signature_headers() {
        let source = [
            header("encoding", b"UTF-8"),
            header("gpgsig", b"old"),
            header("mergetag", b"tag"),
        ];
        let resigned = [
            header("encoding", b"UTF-8"),
            header("mergetag", b"tag"),
            header("GPGSIG-SHA256", b"new"),
        ];
        let unsigned = [header("encoding", b"UTF-8"), header("mergetag", b"tag")];
        assert!(same_non_signature_headers(&source, &resigned));
        assert!(same_non_signature_headers(&source, &unsigned));
        assert!(same_non_signature_headers(&[], &[header("gpgsig", b"x")]));

        let reordered = [header("mergetag", b"tag"), header("encoding", b"UTF-8")];
        let changed = [header("encoding", b"latin1"), header("mergetag", b"tag")];
        let renamed = [header("Encoding", b"UTF-8"), header("mergetag", b"tag")];
        let dropped = [header("encoding", b"UTF-8")];
        for other in [&reordered[..], &changed, &renamed, &dropped] {
            assert!(!same_non_signature_headers(&source, other), "{other:?}");
        }
    }
}
