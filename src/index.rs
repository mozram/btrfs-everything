use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::btrfs::{Entry, Subvolume};

pub struct FileIndex {
    pub entries: Vec<Entry>,
    pub paths: PathSet,
}

#[derive(Default)]
pub struct PathSet {
    paths: HashSet<PathBuf>,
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

        let paths = PathSet {
            paths: entries
                .iter()
                .filter_map(|entry| entry.path.clone())
                .collect(),
        };
        Ok(Self { entries, paths })
    }

    pub fn print_results(&self, search: Option<&str>) -> usize {
        let needle = search.map(str::to_lowercase);
        let mut matches = 0;
        for entry in &self.entries {
            let Some(path) = entry.path.as_deref() else {
                continue;
            };
            if needle
                .as_ref()
                .is_some_and(|needle| !path.to_string_lossy().to_lowercase().contains(needle))
            {
                continue;
            }
            matches += 1;
            if needle.is_some() || matches <= 25 {
                println!("{}", path.display());
            }
        }
        matches
    }
}

impl PathSet {
    pub fn add(&mut self, path: PathBuf) {
        self.paths.insert(path);
    }

    pub fn remove(&mut self, path: &Path) {
        self.paths.retain(|candidate| !candidate.starts_with(path));
    }

    pub fn rename(&mut self, old_path: &Path, new_path: &Path) {
        let moved: Vec<PathBuf> = self
            .paths
            .iter()
            .filter_map(|path| {
                path.strip_prefix(old_path)
                    .ok()
                    .map(|suffix| new_path.join(suffix))
            })
            .collect();
        self.remove(old_path);
        if moved.is_empty() {
            self.add(new_path.to_path_buf());
        } else {
            self.paths.extend(moved);
        }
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

    #[test]
    fn rename_rebases_descendant_paths() {
        let mut paths = PathSet::default();
        paths.add(PathBuf::from("/mnt/old"));
        paths.add(PathBuf::from("/mnt/old/sub/file"));
        paths.add(PathBuf::from("/mnt/older/not-a-child"));

        paths.rename(Path::new("/mnt/old"), Path::new("/mnt/new"));

        assert!(paths.paths.contains(Path::new("/mnt/new")));
        assert!(paths.paths.contains(Path::new("/mnt/new/sub/file")));
        assert!(paths.paths.contains(Path::new("/mnt/older/not-a-child")));
        assert!(!paths.paths.contains(Path::new("/mnt/old")));
    }
}
