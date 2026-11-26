use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn state(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(directory: &Path, entries: &mut BTreeMap<PathBuf, Vec<u8>>) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&path, entries)?;
            } else if kind.is_symlink() {
                let mut bytes = b"link\0".to_vec();
                bytes.extend_from_slice(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
                entries.insert(path, bytes);
            } else {
                let mut bytes = b"file\0".to_vec();
                bytes.extend_from_slice(&fs::read(&path)?);
                entries.insert(path, bytes);
            }
        }
        Ok(())
    }

    let mut entries = BTreeMap::new();
    visit(root, &mut entries)?;
    Ok(entries)
}
