use std::collections::HashMap;
use std::io;
use std::path::Path;

use crate::btrfs::{Entry, Subvolume};

pub struct FileIndex {
    pub entries: Vec<Entry>,
}

impl FileIndex {
    pub fn build(mut entries: Vec<Entry>, subvolumes: &[Subvolume]) -> io::Result<Self> {
        let mut inode_to_entry = HashMap::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            inode_to_entry
                .entry((entry.tree_id, entry.inode))
                .or_insert(index);
        }
        let prefixes: HashMap<u64, &Path> = subvolumes
            .iter()
            .map(|subvolume| (subvolume.tree_id, subvolume.prefix.as_path()))
            .collect();

        for index in 0..entries.len() {
            let entry = &entries[index];
            let prefix = prefixes.get(&entry.tree_id).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("missing prefix for Btrfs tree {}", entry.tree_id),
                )
            })?;
            let mut chain = Vec::new();
            let mut current = index;
            loop {
                if chain.len() >= entries.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "cycle in Btrfs inode-reference parents",
                    ));
                }
                chain.push(current);
                let parent_inode = entries[current].parent_inode;
                if parent_inode == 256 {
                    break;
                }
                current = *inode_to_entry
                    .get(&(entry.tree_id, parent_inode))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!(
                                "missing parent inode {parent_inode} in Btrfs tree {}",
                                entry.tree_id
                            ),
                        )
                    })?;
            }

            let mut path = (*prefix).to_path_buf();
            for component in chain.iter().rev() {
                path.push(&entries[*component].name);
            }
            entries[index].path = Some(path);
        }

        Ok(Self { entries })
    }
}

pub fn matches_query(path: &Path, search: Option<&str>) -> bool {
    let Some(search) = search else {
        return true;
    };
    path.to_string_lossy()
        .to_lowercase()
        .contains(&search.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_is_case_insensitive() {
        assert!(matches_query(
            Path::new("/tmp/Report.TXT"),
            Some("report.txt")
        ));
        assert!(!matches_query(Path::new("/tmp/Report.TXT"), Some("image")));
    }
}
