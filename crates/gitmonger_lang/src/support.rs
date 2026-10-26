use std::fmt::{Display, Formatter};

use tree_sitter::Node;

use crate::limits::{MAX_ITEM_TEXT_BYTES, MAX_NODES, MAX_OUTPUT_ITEMS, MAX_OUTPUT_TEXT_BYTES};
use crate::model::{Diagnostic, ExtractError, Extraction, ModuleRef, ReferenceKind, Symbol};

/// Visit every node below `root` with an iterative depth-first traversal.
pub(crate) fn walk_nodes(
    root: Node<'_>,
    mut visit: impl FnMut(Node<'_>) -> Result<(), ExtractError>,
) -> Result<(), ExtractError> {
    let mut cursor = root.walk();
    let mut count = 0_usize;
    loop {
        count = count
            .checked_add(1)
            .ok_or_else(|| resource("node count overflowed"))?;
        if count > MAX_NODES {
            const _: () = assert!(
                MAX_NODES == 1_000_000,
                "the message below spells the node limit as one million"
            );
            return Err(resource("syntax tree exceeds one million nodes"));
        }
        visit(cursor.node())?;
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(());
            }
        }
    }
}

/// Return a node's checked UTF-8 source text.
pub(crate) fn node_text<'a>(node: Node<'_>, bytes: &'a [u8]) -> Result<&'a str, ExtractError> {
    let start = node.start_byte();
    let end = node.end_byte();
    if start > end || end > bytes.len() {
        return Err(ExtractError::InvalidNodeRange {
            start,
            end,
            source_len: bytes.len(),
        });
    }
    std::str::from_utf8(&bytes[start..end]).map_err(|error| ExtractError::NodeUtf8 {
        offset: start + error.valid_up_to(),
    })
}

/// Return a node's zero-based half-open line span.
pub(crate) fn line_span(node: Node<'_>) -> (usize, usize) {
    let start = node.start_position().row;
    let end = node.end_position().row.saturating_add(1);
    (start, end.max(start.saturating_add(1)))
}

/// Add one bounded module reference to an extraction.
pub(crate) fn add_reference(
    output: &mut Extraction,
    module: &str,
    kind: ReferenceKind,
    start_line: usize,
    end_line: usize,
) -> Result<(), ExtractError> {
    if module.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "module reference text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, module.len(), "module reference")?;
    reserve_one(&mut output.references, "module references")?;
    output.references.push(ModuleRef {
        module: copy_text(module)?,
        kind,
        start_line,
        end_line: end_line.max(start_line.saturating_add(1)),
    });
    Ok(())
}

/// Add one bounded module reference that already owns its text.
pub(crate) fn add_owned_reference(
    output: &mut Extraction,
    module: String,
    kind: ReferenceKind,
    start_line: usize,
    end_line: usize,
) -> Result<(), ExtractError> {
    if module.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "module reference text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, module.len(), "module reference")?;
    reserve_one(&mut output.references, "module references")?;
    output.references.push(ModuleRef {
        module,
        kind,
        start_line,
        end_line: end_line.max(start_line.saturating_add(1)),
    });
    Ok(())
}

/// Add one bounded declaration symbol to an extraction.
pub(crate) fn add_symbol(
    output: &mut Extraction,
    name: &str,
    start_line: usize,
    end_line: usize,
) -> Result<(), ExtractError> {
    if name.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "symbol text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, name.len(), "symbol")?;
    reserve_one(&mut output.symbols, "symbols")?;
    output.symbols.push(Symbol {
        name: copy_text(name)?,
        start_line,
        end_line: end_line.max(start_line.saturating_add(1)),
    });
    Ok(())
}

/// Add one bounded diagnostic to an extraction.
pub(crate) fn add_diagnostic(
    output: &mut Extraction,
    message: &str,
    start_line: usize,
) -> Result<(), ExtractError> {
    if message.len() > MAX_ITEM_TEXT_BYTES {
        return Err(resource(format!(
            "diagnostic text exceeds {}",
            BinarySize(MAX_ITEM_TEXT_BYTES)
        )));
    }
    add_text_budget(output, message.len(), "diagnostic")?;
    reserve_one(&mut output.diagnostics, "diagnostics")?;
    output.diagnostics.push(Diagnostic {
        message: copy_text(message)?,
        start_line,
    });
    Ok(())
}

fn reserve_one<T>(values: &mut Vec<T>, label: &'static str) -> Result<(), ExtractError> {
    if values.len() >= MAX_OUTPUT_ITEMS {
        return Err(resource(format!("{label} exceed {MAX_OUTPUT_ITEMS} items")));
    }
    values
        .try_reserve(1)
        .map_err(|error| resource(format!("allocation for {label} failed: {error}")))
}

fn copy_text(text: &str) -> Result<String, ExtractError> {
    let mut copy = String::new();
    copy.try_reserve(text.len())
        .map_err(|error| resource(format!("text allocation failed: {error}")))?;
    copy.push_str(text);
    Ok(copy)
}

fn add_text_budget(
    output: &mut Extraction,
    item_bytes: usize,
    label: &str,
) -> Result<(), ExtractError> {
    let total = output
        .output_text_bytes
        .checked_add(item_bytes)
        .ok_or_else(|| resource(format!("{label} text aggregate overflowed")))?;
    if total > MAX_OUTPUT_TEXT_BYTES {
        return Err(resource(format!(
            "{label} text aggregate exceeds {}",
            BinarySize(MAX_OUTPUT_TEXT_BYTES)
        )));
    }
    output.output_text_bytes = total;
    Ok(())
}

pub(crate) fn resource(message: impl Into<String>) -> ExtractError {
    ExtractError::Resource {
        message: message.into(),
    }
}

/// A byte limit rendered for a resource message: whole binary units, as in
/// `16 KiB` or `64 MiB`, else grouped bytes.
///
/// Extractor messages format their limit constants with this rather than
/// spelling the values, so the text follows the constant.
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
            write_grouped(formatter, bytes)?;
            formatter.write_str(" bytes")
        }
    }
}

fn write_grouped(formatter: &mut Formatter<'_>, count: usize) -> std::fmt::Result {
    if count < 1000 {
        write!(formatter, "{count}")
    } else {
        write_grouped(formatter, count / 1000)?;
        write!(formatter, ",{:03}", count % 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::{BinarySize, add_diagnostic, add_owned_reference, add_reference};
    use crate::limits::{MAX_ITEM_TEXT_BYTES, MAX_OUTPUT_ITEMS};
    use crate::model::{ExtractError, Extraction, ReferenceKind};

    #[test]
    fn bounds_varying_retained_text_across_all_output_kinds() -> Result<(), ExtractError> {
        let full_reference = "r".repeat(MAX_ITEM_TEXT_BYTES);
        let mut output = Extraction::default();
        for index in 0..4_096 {
            let reference = if index == 4_095 {
                "r"
            } else {
                full_reference.as_str()
            };
            if index == 4_095 {
                add_owned_reference(
                    &mut output,
                    reference.to_owned(),
                    ReferenceKind::Import,
                    0,
                    1,
                )?;
            } else {
                add_reference(&mut output, reference, ReferenceKind::Import, 0, 1)?;
            }
        }

        match add_owned_reference(
            &mut output,
            full_reference.clone(),
            ReferenceKind::Import,
            0,
            1,
        ) {
            Err(ExtractError::Resource { message })
                if message == "module reference text aggregate exceeds 64 MiB" => {}
            Err(error) => return Err(error),
            Ok(()) => return Err(ExtractError::ParseFailed),
        }

        let full_diagnostic = "d".repeat(MAX_ITEM_TEXT_BYTES);
        match add_diagnostic(&mut output, &full_diagnostic, 0) {
            Err(ExtractError::Resource { message })
                if message.contains("diagnostic text aggregate exceeds 64 MiB") => {}
            Err(error) => return Err(error),
            Ok(()) => return Err(ExtractError::ParseFailed),
        }
        Ok(())
    }

    #[test]
    fn item_limit_messages_format_their_constants() {
        for (bytes, rendered) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1_000, "1,000 bytes"),
            (1_234_567, "1,234,567 bytes"),
            (16 * 1024, "16 KiB"),
            (1024 * 1024, "1 MiB"),
            (64 * 1024 * 1024, "64 MiB"),
        ] {
            assert_eq!(BinarySize(bytes).to_string(), rendered);
        }

        let oversized = "r".repeat(MAX_ITEM_TEXT_BYTES + 1);
        let error = add_reference(
            &mut Extraction::default(),
            &oversized,
            ReferenceKind::Import,
            0,
            1,
        )
        .expect_err("an oversized module reference is rejected");
        assert_eq!(
            error.to_string(),
            format!(
                "extraction resource limit exceeded: module reference text exceeds {}",
                BinarySize(MAX_ITEM_TEXT_BYTES)
            )
        );

        let mut items = vec![(); MAX_OUTPUT_ITEMS];
        let error =
            super::reserve_one(&mut items, "symbols").expect_err("a full item list is rejected");
        assert_eq!(
            error.to_string(),
            format!("extraction resource limit exceeded: symbols exceed {MAX_OUTPUT_ITEMS} items")
        );
    }

    #[test]
    fn owned_reference_accepts_exact_item_limit_and_rejects_over_limit() {
        let exact = "r".repeat(MAX_ITEM_TEXT_BYTES);
        let mut output = Extraction::default();
        add_owned_reference(&mut output, exact.clone(), ReferenceKind::Import, 3, 4)
            .expect("an item at the byte limit is accepted");
        assert_eq!(output.references[0].module, exact);
        assert_eq!(output.references[0].start_line, 3);
        assert_eq!(output.references[0].end_line, 4);
        assert_eq!(output.output_text_bytes, MAX_ITEM_TEXT_BYTES);

        let oversized = "r".repeat(MAX_ITEM_TEXT_BYTES + 1);
        let error = add_owned_reference(&mut output, oversized, ReferenceKind::Import, 5, 6)
            .expect_err("an item over the byte limit is rejected");
        assert_eq!(
            error.to_string(),
            format!(
                "extraction resource limit exceeded: module reference text exceeds {}",
                BinarySize(MAX_ITEM_TEXT_BYTES)
            )
        );
        assert_eq!(output.references.len(), 1);
        assert_eq!(output.output_text_bytes, MAX_ITEM_TEXT_BYTES);
    }
}
