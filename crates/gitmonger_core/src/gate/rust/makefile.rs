//! Parsing of Makefile-shaped Cargo dep-info files.

use crate::limits::MAX_RUST_SOURCE_PATHS;

pub(super) fn parse_makefile_dependencies(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut logical_line = String::new();
    let mut dependencies = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            match characters.peek().copied() {
                Some('\n') => {
                    let _ = characters.next();
                    logical_line.push(' ');
                    continue;
                }
                Some('\r') => {
                    let _ = characters.next();
                    if characters.peek() == Some(&'\n') {
                        let _ = characters.next();
                    }
                    logical_line.push(' ');
                    continue;
                }
                _ => {}
            }
            logical_line.push('\\');
        } else if character == '\n' {
            parse_makefile_line(&logical_line, &mut dependencies)?;
            logical_line.clear();
        } else {
            logical_line.push(character);
        }
    }
    if !logical_line.trim().is_empty() {
        parse_makefile_line(&logical_line, &mut dependencies)?;
    }
    if dependencies.len() > MAX_RUST_SOURCE_PATHS {
        return None;
    }
    Some(dependencies)
}

fn parse_makefile_line(line: &str, dependencies: &mut Vec<String>) -> Option<()> {
    let line = line.trim_end_matches('\r');
    if line.trim().is_empty() {
        return Some(());
    }
    let colon = makefile_colon(line)?;
    let mut current = String::new();
    let mut escaped = false;
    let dependency_text = line.get(colon..)?;
    for character in dependency_text.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character.is_ascii_whitespace() {
            if !current.is_empty() {
                dependencies.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
        if dependencies.len() > MAX_RUST_SOURCE_PATHS {
            return None;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        dependencies.push(current);
    }
    Some(())
}

fn makefile_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == ':' {
            let drive_prefix = index == 1
                && bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes
                    .get(2)
                    .is_some_and(|next| matches!(next, b'/' | b'\\'));
            if !drive_prefix {
                return Some(index.saturating_add(1));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::paths::normalize_source;
    use super::parse_makefile_dependencies;

    #[test]
    fn parses_makefile_escaping_and_continuations() {
        let bytes = br"target: src/one\ file.rs src/two\\name.rs \
 src/three.rs
second: ./src/four.rs
";
        let dependencies = parse_makefile_dependencies(bytes);
        assert!(dependencies.is_some());
        let dependencies = dependencies.unwrap_or_default();
        assert_eq!(
            dependencies,
            vec![
                "src/one file.rs".to_owned(),
                "src/two\\name.rs".to_owned(),
                "src/three.rs".to_owned(),
                "./src/four.rs".to_owned(),
            ]
        );
    }

    #[test]
    fn rejects_encoded_dep_info_and_normalizes_repo_paths() {
        assert!(parse_makefile_dependencies(b"target:\0encoded").is_none());
        let root = std::path::Path::new("/tmp/repository");
        assert_eq!(
            normalize_source(root, "/tmp/repository/src/./lib.rs"),
            Some("src/lib.rs".to_owned())
        );
        assert_eq!(normalize_source(root, "/tmp/other.rs"), None);
        assert_eq!(normalize_source(root, "../other.rs"), None);
    }
}
