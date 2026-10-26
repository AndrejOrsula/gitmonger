use std::fmt::{Display, Formatter};

use super::OrderError;

pub(crate) const MAX_CARGO_MANIFESTS: usize = 1000;
pub(crate) const MAX_CARGO_MANIFEST_BYTES: usize = 1024 * 1024;

pub(crate) fn resources(error: impl Display) -> OrderError {
    OrderError::new("order.resources", error.to_string())
}

/// A byte limit rendered for a resource message: whole binary units, as in
/// `16 KiB` or `64 MiB`, else grouped bytes.
///
/// Core messages format their limit constants with this and [`Grouped`]
/// rather than spelling the values, so the text follows the constant. The
/// rendering matches the one the documentation tests quote.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BinarySize(pub(crate) usize);

impl Display for BinarySize {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        const KIB: usize = 1024;
        const MIB: usize = 1024 * KIB;
        let bytes = self.0;
        if bytes != 0 && bytes.is_multiple_of(MIB) {
            write!(formatter, "{} MiB", bytes / MIB)
        } else if bytes != 0 && bytes.is_multiple_of(KIB) {
            write!(formatter, "{} KiB", bytes / KIB)
        } else {
            write!(formatter, "{} bytes", Grouped(bytes))
        }
    }
}

/// A count limit rendered for a resource message with comma thousands
/// separators, as in `1,024`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Grouped(pub(crate) usize);

impl Display for Grouped {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let count = self.0;
        if count < 1000 {
            write!(formatter, "{count}")
        } else {
            write!(formatter, "{},{:03}", Self(count / 1000), count % 1000)
        }
    }
}
