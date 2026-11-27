use std::collections::BTreeSet;

use super::{
    Candidate, CanonicalAudit, MAX_REPEATED_TEXT_CANDIDATES, MAX_REPEATED_TEXT_PROOF_BYTES, Piece,
};

#[test]
fn rejects_invented_bytes_and_reverted_hunks() {
    let mut invented = CanonicalAudit::new(b"a\nx\nb\n", b"A\nx\nB\n")
        .expect("text proof")
        .expect("text");
    assert!(!invented.advance(b"z\nx\nb\n").expect("bounded proof"));
    let mut reverted = CanonicalAudit::new(b"a\nx\nb\n", b"A\nx\nB\n")
        .expect("text proof")
        .expect("text");
    assert!(reverted.advance(b"A\nx\nb\n").expect("first hunk"));
    assert!(!reverted.complete());
    assert!(!reverted.advance(b"a\nx\nb\n").expect("reverted hunk"));
    assert!(!reverted.complete());
}

#[test]
fn requires_complete_hunks_and_exact_byte_reconstruction() {
    let mut proof = CanonicalAudit::new(b"a\r\nx\r\nb", b"A\r\nx\r\nB")
        .expect("text proof")
        .expect("text");
    assert!(proof.advance(b"A\r\nx\r\nb").expect("first hunk"));
    assert!(!proof.complete());
    assert!(proof.advance(b"A\r\nx\r\nB").expect("last hunk"));
    assert!(proof.complete());
    assert!(!proof.advance(b"A\r\nx\r\nB\n").expect("extra byte"));
    assert!(!proof.complete());
    assert!(
        CanonicalAudit::new(b"a\0", b"b\0")
            .expect("binary input")
            .is_none()
    );
}

fn ambiguous_proof(limit: usize) -> CanonicalAudit<'static> {
    // Two insertions have the same bytes. The next observation distinguishes
    // their positions relative to the middle insertion.
    CanonicalAudit {
        pieces: vec![
            Piece {
                unchanged: b"",
                before: b"",
                after: b"x",
            },
            Piece {
                unchanged: b"",
                before: b"",
                after: b"y",
            },
            Piece {
                unchanged: b"",
                before: b"",
                after: b"x",
            },
        ],
        tail: b"",
        states: vec![Candidate {
            selected: vec![0],
            offset: 0,
        }],
        scratch: Vec::new(),
        limit,
    }
}

#[test]
fn retains_ambiguous_subsets_until_later_content_resolves_them() {
    let mut proof = ambiguous_proof(8);
    assert!(proof.advance(b"x").expect("ambiguous first insertion"));
    assert_eq!(proof.states.len(), 2);
    assert!(proof.advance(b"xy").expect("middle insertion"));
    assert_eq!(proof.states.len(), 1);
    assert!(proof.advance(b"xyx").expect("last insertion"));
    assert!(proof.complete());
}

#[test]
fn bounds_ambiguous_frontiers_and_layout_accounting() {
    let error = ambiguous_proof(1)
        .advance(b"x")
        .expect_err("candidate bound");
    assert_eq!(error.code(), "repo.resources");
    assert!(super::candidate_limit(1, 1, 1).is_err());
    assert!(super::candidate_limit(usize::MAX, usize::MAX, MAX_REPEATED_TEXT_PROOF_BYTES).is_err());
    assert_eq!(
        super::candidate_limit(5, 1, MAX_REPEATED_TEXT_PROOF_BYTES).expect("ordinary proof"),
        MAX_REPEATED_TEXT_CANDIDATES
    );
}

#[test]
fn canonical_short_subsets_preserve_repeated_lines_and_missing_final_lf() {
    let mut blobs = vec![Vec::new()];
    for length in 1..=6 {
        for mask in 0..(1 << length) {
            let mut blob = Vec::new();
            for position in 0..length {
                blob.extend_from_slice(if mask & (1 << position) == 0 {
                    b"a\n"
                } else {
                    b"b\n"
                });
            }
            let mut unterminated = blob.clone();
            unterminated.pop();
            blobs.push(blob);
            blobs.push(unterminated);
        }
    }
    let mut sequences = 0;
    for before in &blobs {
        for after in &blobs {
            let catalog =
                gitmonger_vcs::hunks::text_hunks(before.clone(), after.clone()).expect("catalog");
            if catalog.records.len() < 2 {
                continue;
            }
            for reverse in [false, true] {
                let mut order: Vec<_> = (1..=catalog.records.len()).collect();
                if reverse {
                    order.reverse();
                }
                let mut proof = CanonicalAudit::new(before, after)
                    .expect("proof")
                    .expect("text");
                let mut selected = BTreeSet::new();
                for index in order {
                    selected.insert(index);
                    let bytes = catalog
                        .reconstruct(&selected)
                        .expect("canonical reconstruction");
                    assert!(proof.advance(&bytes).expect("bounded proof"));
                }
                assert!(proof.complete());
                sequences += 1;
            }
        }
    }
    assert_eq!(sequences, 96_228);
}

fn draw(seed: &mut u64, limit: usize) -> usize {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    usize::try_from(*seed >> 32).unwrap_or_default() % limit
}

#[test]
fn canonical_long_subsets_preserve_shuffled_hunk_order() {
    let mut seed = 773;
    let mut sequences = 0;
    for _ in 0..10_000 {
        let count = 10 + draw(&mut seed, 70);
        let before_lines: Vec<_> = (0..count)
            .map(|_| b'a' + u8::try_from(draw(&mut seed, 6)).expect("small alphabet"))
            .collect();
        let mut after_lines = before_lines.clone();
        for _ in 0..=draw(&mut seed, 12) {
            let position = draw(&mut seed, after_lines.len() + 1);
            let value = b'a' + u8::try_from(draw(&mut seed, 6)).expect("small alphabet");
            match draw(&mut seed, 3) {
                0 if position < after_lines.len() => {
                    after_lines.remove(position);
                }
                1 if position < after_lines.len() => {
                    after_lines[position] = value;
                }
                _ => after_lines.insert(position, value),
            }
        }
        let before: Vec<_> = before_lines
            .into_iter()
            .flat_map(|byte| [byte, b'\n'])
            .collect();
        let after: Vec<_> = after_lines
            .into_iter()
            .flat_map(|byte| [byte, b'\n'])
            .collect();
        let catalog =
            gitmonger_vcs::hunks::text_hunks(before.clone(), after.clone()).expect("catalog");
        if catalog.records.len() < 2 {
            continue;
        }
        for _ in 0..4 {
            let mut order: Vec<_> = (1..=catalog.records.len()).collect();
            for position in (1..order.len()).rev() {
                let other = draw(&mut seed, position + 1);
                order.swap(position, other);
            }
            let mut proof = CanonicalAudit::new(&before, &after)
                .expect("proof")
                .expect("text");
            let mut selected = BTreeSet::new();
            for index in order {
                selected.insert(index);
                let bytes = catalog
                    .reconstruct(&selected)
                    .expect("canonical reconstruction");
                assert!(proof.advance(&bytes).expect("bounded proof"));
            }
            assert!(proof.complete());
            sequences += 1;
        }
    }
    assert_eq!(sequences, 35_760);
}
