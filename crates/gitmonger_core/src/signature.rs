//! Signature-state policy shared by replay and foreign-history verification.

/// The result of applying the repository's locked signature policy to a
/// single `%G?` status character.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureDisposition {
    /// The commit has a good, verified signature.
    Good,
    /// A signature is present, but Git cannot establish good validity.
    Warning,
    /// The commit is unsigned, has a bad signature, or has an unknown status.
    Error,
}

/// Classify one Git signature status according to the repository policy.
///
/// `N` is an error unless unsigned commits are explicitly allowed; then it is
/// a warning outside strict mode. `B` and unknown statuses are errors. `E`,
/// `U`, `X`, `Y`, and `R` are warnings by default and become errors in strict
/// mode. `G` is the only good status.  Git can add status characters over time; an unknown value is
/// therefore an error rather than an implicit pass.
#[must_use]
pub const fn classify_signature(status: char, strict: bool) -> SignatureDisposition {
    classify_verify_signature(status, strict, false)
}

/// Classify a verify status with its explicit unsigned-history policy, which
/// relaxes only `N`.
#[must_use]
pub const fn classify_verify_signature(
    status: char,
    strict: bool,
    allow_unsigned: bool,
) -> SignatureDisposition {
    match status {
        'G' => SignatureDisposition::Good,
        'N' if allow_unsigned && !strict => SignatureDisposition::Warning,
        'E' | 'U' | 'X' | 'Y' | 'R' if !strict => SignatureDisposition::Warning,
        _ => SignatureDisposition::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::{SignatureDisposition, classify_signature, classify_verify_signature};

    #[test]
    fn locked_default_policy_accepts_only_known_nonfatal_statuses() {
        assert_eq!(classify_signature('G', false), SignatureDisposition::Good);
        for status in ['E', 'U', 'X', 'Y', 'R'] {
            assert_eq!(
                classify_signature(status, false),
                SignatureDisposition::Warning,
                "status {status}"
            );
        }
        for status in ['N', 'B', '?', 'g'] {
            assert_eq!(
                classify_signature(status, false),
                SignatureDisposition::Error,
                "status {status}"
            );
        }
    }

    #[test]
    fn strict_policy_requires_good() {
        assert_eq!(classify_signature('G', true), SignatureDisposition::Good);
        for status in ['N', 'B', 'E', 'U', 'X', 'Y', 'R', '?'] {
            assert_eq!(
                classify_signature(status, true),
                SignatureDisposition::Error,
                "status {status}"
            );
        }
    }

    #[test]
    fn allow_unsigned_only_warns_for_unsigned_status() {
        assert_eq!(
            classify_verify_signature('N', false, true),
            SignatureDisposition::Warning
        );
        for status in ['B', '?'] {
            assert_eq!(
                classify_verify_signature(status, false, true),
                SignatureDisposition::Error,
                "status {status}"
            );
        }
        for status in ['G', 'E', 'U', 'X', 'Y', 'R', 'B', '?'] {
            for strict in [false, true] {
                assert_eq!(
                    classify_verify_signature(status, strict, true),
                    classify_signature(status, strict),
                    "allow-unsigned changes only N: status {status}, strict {strict}"
                );
            }
        }
    }
}
