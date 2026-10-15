//! Coupling for endpoint changes that replace a leaf with a directory or vice versa.

use gitmonger_vcs::Snapshot;

/// Return changed-path groups whose separate commits would create a tree path conflict.
///
/// Git tree entries are leaves, so a path can be replaced by descendants only
/// when it disappears from one endpoint and those descendants appear at the
/// other. Component boundaries keep names such as `assets-old` independent of
/// `assets`.
#[must_use]
pub fn replacement_groups(snapshot: &Snapshot) -> Vec<Vec<&str>> {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    for change in &snapshot.changes {
        match (&change.before, &change.after) {
            (Some(_), None) => removed.push(change.path.as_str()),
            (None, Some(_)) => added.push(change.path.as_str()),
            _ => {}
        }
    }
    removed.sort_unstable();
    added.sort_unstable();

    let mut groups = Vec::new();
    append_replacements(&removed, &added, &mut groups);
    append_replacements(&added, &removed, &mut groups);
    groups.sort_unstable_by(|left, right| left.first().cmp(&right.first()));
    groups.dedup();
    groups
}

fn append_replacements<'a>(
    anchors: &[&'a str],
    descendants: &[&'a str],
    groups: &mut Vec<Vec<&'a str>>,
) {
    for anchor in anchors {
        let mut prefix = String::with_capacity(anchor.len().saturating_add(1));
        prefix.push_str(anchor);
        prefix.push('/');
        let start = descendants.partition_point(|path| *path < prefix.as_str());
        let mut group = Vec::new();
        group.push(*anchor);
        for path in descendants.iter().skip(start) {
            if !path.starts_with(&prefix) {
                break;
            }
            group.push(*path);
        }
        if group.len() > 1 {
            group.sort_unstable();
            groups.push(group);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::replacement_groups;
    use gitmonger_vcs::{ChangedEntry, Snapshot, TreeEntry};

    fn snapshot(changes: &[(&str, bool)]) -> Snapshot {
        Snapshot {
            head: Some("target".into()),
            branch: Some("main".into()),
            target: "target".into(),
            base: "base".into(),
            range: None,
            descendants: None,
            target_tree: "target-tree".into(),
            base_tree: "base-tree".into(),
            parent_count: 1,
            target_parent: Some("base".into()),
            dirty: false,
            changes: changes
                .iter()
                .map(|(path, added)| ChangedEntry {
                    path: (*path).into(),
                    before: (!added).then(|| TreeEntry {
                        oid: "before".into(),
                        mode: 0o100_644,
                    }),
                    after: (*added).then(|| TreeEntry {
                        oid: "after".into(),
                        mode: 0o100_644,
                    }),
                })
                .collect(),
            renames: Vec::new(),
            subjects: Vec::new(),
        }
    }

    #[test]
    fn finds_replacements_in_both_directions_and_respects_components() {
        let leaf_to_directory = snapshot(&[
            ("images", false),
            ("images/a.png", true),
            ("images-old/b.png", true),
        ]);
        assert_eq!(
            replacement_groups(&leaf_to_directory),
            [vec!["images", "images/a.png"]]
        );

        let directory_to_leaf = snapshot(&[
            ("assets", true),
            ("assets/a.png", false),
            ("assets-old/a.png", false),
        ]);
        assert_eq!(
            replacement_groups(&directory_to_leaf),
            [vec!["assets", "assets/a.png"]]
        );
    }
}
