use std::cell::UnsafeCell;
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::ops::{Deref, DerefMut};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::ptr;

use crate::config::IgnoreRules;

const ROOT_INODE: u64 = 256;
const INITIAL_TABLE_SIZE: usize = 16;
const MAX_CACHE_BYTES: usize = 1024 * 1024 * 1024;
const TOMBSTONE_COMPACT_NUMERATOR: usize = 1;
const TOMBSTONE_COMPACT_DENOMINATOR: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CacheEntry {
    inode: u64,
    parent_inode: u64,
    subvol_id: u64,
    name_off: u32,
    name_len: u32,
    deleted: bool,
    reserved: [u8; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ParentSlot {
    tree_id: u64,
    parent_inode: u64,
    head: u32,
    used: bool,
    reserved: [u8; 3],
}

struct SubvolumePrefix {
    tree_id: u64,
    path: PathBuf,
}

pub struct RamIndex {
    search_root: PathBuf,
    entries: Vec<CacheEntry>,
    name_pool: Vec<u8>,
    inode_slots: Vec<u32>,
    parent_slots: Vec<ParentSlot>,
    parent_slot_count: usize,
    next_sibling: Vec<u32>,
    previous_sibling: Vec<u32>,
    directory_flags: Option<Vec<u8>>,
    prefixes: Vec<SubvolumePrefix>,
    deleted_count: usize,
    auxiliary_bytes: usize,
}

impl RamIndex {
    pub fn new(search_root: PathBuf) -> Self {
        Self {
            search_root,
            entries: Vec::new(),
            name_pool: Vec::new(),
            inode_slots: Vec::new(),
            parent_slots: Vec::new(),
            parent_slot_count: 0,
            next_sibling: Vec::new(),
            previous_sibling: Vec::new(),
            directory_flags: Some(Vec::new()),
            prefixes: Vec::new(),
            deleted_count: 0,
            auxiliary_bytes: 0,
        }
    }

    pub fn add_subvolume(&mut self, tree_id: u64, path: &Path) -> io::Result<()> {
        if let Some(existing) = self
            .prefixes
            .iter_mut()
            .find(|item| item.tree_id == tree_id)
        {
            let existing_relevant = paths_overlap(&existing.path, &self.search_root);
            let candidate_relevant = paths_overlap(path, &self.search_root);
            let candidate_is_more_specific = self.search_root.starts_with(path)
                && (!self.search_root.starts_with(&existing.path)
                    || path.components().count() > existing.path.components().count());
            if candidate_relevant && (!existing_relevant || candidate_is_more_specific) {
                existing.path = path.to_path_buf();
                self.check_memory_limit()?;
            }
            return Ok(());
        }
        self.prefixes.try_reserve(1).map_err(allocation_error)?;
        self.prefixes.push(SubvolumePrefix {
            tree_id,
            path: path.to_path_buf(),
        });
        self.check_memory_limit()
    }

    pub fn set_auxiliary_bytes(&mut self, bytes: usize) -> io::Result<()> {
        self.auxiliary_bytes = bytes;
        self.check_memory_limit()
    }

    pub fn insert_record(
        &mut self,
        tree_id: u64,
        inode: u64,
        parent_inode: u64,
        name: &[u8],
        is_directory: bool,
    ) -> io::Result<usize> {
        if let Some(index) = self.find_inode(tree_id, inode) {
            if is_directory {
                if let Some(flags) = self.directory_flags.as_mut() {
                    if let Some(flag) = flags.get_mut(index) {
                        *flag = 1;
                    }
                }
            }
            return Ok(index);
        }
        if name.is_empty() || name.contains(&0) || name.contains(&b'/') {
            return Err(invalid_data("invalid filename in RAM index"));
        }
        if name.len() > u32::MAX as usize {
            return Err(invalid_data("filename exceeds RAM index offset range"));
        }
        let name_off = u32::try_from(self.name_pool.len())
            .map_err(|_| invalid_data("RAM index name pool exceeds 4 GiB"))?;
        let name_len = u32::try_from(name.len())
            .map_err(|_| invalid_data("filename exceeds RAM index offset range"))?;
        name_off
            .checked_add(name_len)
            .ok_or_else(|| invalid_data("RAM index name pool exceeds 4 GiB"))?;

        self.ensure_inode_table(self.entries.len().saturating_add(1))?;
        let inode_slot = self.inode_insertion_slot(tree_id, inode);
        let parent_slot = self.ensure_parent_slot(tree_id, parent_inode)?;
        self.reserve_entry_slot()?;
        self.name_pool
            .try_reserve_exact(name.len())
            .map_err(allocation_error)?;
        self.check_memory_limit()?;

        let index = self.entries.len();
        let slot_value = u32::try_from(index + 1)
            .map_err(|_| invalid_data("RAM index exceeds 32-bit entry count"))?;
        self.name_pool.extend_from_slice(name);
        self.entries.push(CacheEntry {
            inode,
            parent_inode,
            subvol_id: tree_id,
            name_off,
            name_len,
            deleted: false,
            reserved: [0; 7],
        });
        if let Some(flags) = self.directory_flags.as_mut() {
            flags.push(u8::from(is_directory));
        }
        self.next_sibling.push(0);
        self.previous_sibling.push(0);
        self.inode_slots[inode_slot] = slot_value;
        self.link_child(parent_slot, index);
        self.check_memory_limit()?;
        Ok(index)
    }

    pub fn retain_search_root(&mut self, ignored_paths: &IgnoreRules) -> io::Result<()> {
        let mut keep = Vec::new();
        keep.try_reserve_exact(self.entries.len())
            .map_err(allocation_error)?;
        keep.resize(self.entries.len(), false);
        let keep_bytes = keep.capacity().div_ceil(8);
        self.set_auxiliary_bytes(keep_bytes)?;

        let mut matched_subvolume = false;
        for prefix_index in 0..self.prefixes.len() {
            let tree_id = self.prefixes[prefix_index].tree_id;
            let prefix = self.prefixes[prefix_index].path.clone();
            let prefix_bytes = self
                .auxiliary_bytes
                .checked_add(size_of::<SubvolumePrefix>())
                .and_then(|bytes| bytes.checked_add(prefix.as_os_str().len()))
                .ok_or_else(|| invalid_data("RAM cache temporary size overflow"))?;
            self.set_auxiliary_bytes(prefix_bytes)?;
            let root_inode = if self.search_root.starts_with(&prefix) {
                let relative = self
                    .search_root
                    .strip_prefix(&prefix)
                    .map_err(|_| invalid_data("search root prefix mismatch"))?;
                self.resolve_relative_inode(tree_id, relative)
            } else {
                Some(ROOT_INODE)
            };
            let Some(root_inode) = root_inode else {
                continue;
            };
            matched_subvolume = true;
            self.mark_subtree(tree_id, root_inode, &mut keep)?;
            let mut inode = root_inode;
            let mut steps = 0_usize;
            while inode != ROOT_INODE {
                steps += 1;
                if steps > self.entries.len() {
                    return Err(invalid_data("cycle in RAM index parent chain"));
                }
                let Some(index) = self.find_inode(tree_id, inode) else {
                    return Err(invalid_data("missing parent while retaining search root"));
                };
                keep[index] = true;
                let parent_inode = self.entries[index].parent_inode;
                if inode == parent_inode {
                    return Err(invalid_data("cycle in RAM index parent chain"));
                }
                inode = parent_inode;
            }
        }

        if !matched_subvolume {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "search root {} was not found in the selected Btrfs mounts",
                    self.search_root.display()
                ),
            ));
        }

        for (index, should_keep) in keep.iter_mut().enumerate() {
            if !*should_keep {
                continue;
            }
            if let Some(path) = self.path_for_entry(index)? {
                if ignored_paths.is_ignored(&path) {
                    *should_keep = false;
                }
            }
        }

        self.compact_to_keep(&keep)?;
        drop(keep);
        self.set_auxiliary_bytes(0)?;
        Ok(())
    }

    pub fn directory_paths_for_trees(&self, tree_ids: &[u64]) -> io::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for index in 0..self.entries.len() {
            let is_directory = self
                .directory_flags
                .as_ref()
                .and_then(|flags| flags.get(index))
                .copied()
                .unwrap_or(0)
                != 0;
            if self.entries[index].deleted
                || !is_directory
                || (!tree_ids.is_empty() && !tree_ids.contains(&self.entries[index].subvol_id))
            {
                continue;
            }
            if let Some(path) = self.path_for_entry(index)? {
                if path.starts_with(&self.search_root) || self.search_root.starts_with(&path) {
                    paths.push(path);
                }
            }
        }
        Ok(paths)
    }

    pub fn discard_directory_flags(&mut self) {
        self.directory_flags = None;
        self.auxiliary_bytes = 0;
    }

    pub fn upsert_path(&mut self, path: &Path) -> io::Result<bool> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(name) = path.file_name().map(OsStrExt::as_bytes) else {
            return Ok(true);
        };
        let Some(parent_path) = path.parent() else {
            return Ok(true);
        };
        let Some((tree_id, parent_inode)) = self.ensure_path_inode(parent_path)? else {
            return Ok(true);
        };
        if self.tree_for_path(path) != Some(tree_id) {
            return Ok(true);
        }
        let inode = metadata.ino();
        if let Some(index) = self.find_inode(tree_id, inode) {
            let entry = self.entries[index];
            if entry.parent_inode == parent_inode && self.entry_name(index)? == name {
                return Ok(false);
            }
            self.relocate_entry(index, parent_inode, name)?;
            self.compact_if_needed()?;
            return Ok(false);
        }
        if let Some(existing) = self.find_child(tree_id, parent_inode, name) {
            self.delete_subtree(existing)?;
            self.compact_if_needed()?;
        }
        self.insert_record(tree_id, inode, parent_inode, name, metadata.is_dir())?;
        Ok(false)
    }

    pub fn delete_path(&mut self, path: &Path) -> io::Result<bool> {
        let Some(index) = self.find_path_entry(path) else {
            return Ok(false);
        };
        self.delete_subtree(index)?;
        self.compact_if_needed()?;
        Ok(false)
    }

    pub fn rename_path(&mut self, old_path: &Path, new_path: &Path) -> io::Result<bool> {
        let metadata = match std::fs::symlink_metadata(new_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(old_index) = self.find_path_entry(old_path) {
                    self.delete_subtree(old_index)?;
                    self.compact_if_needed()?;
                }
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(old_index) = self.find_path_entry(old_path) else {
            return Ok(metadata.is_dir() || self.upsert_path(new_path)?);
        };
        let Some(new_name) = new_path.file_name().map(OsStrExt::as_bytes) else {
            return Ok(true);
        };
        let Some(new_parent_path) = new_path.parent() else {
            return Ok(true);
        };
        let Some((new_tree, new_parent_inode)) = self.ensure_path_inode(new_parent_path)? else {
            return Ok(true);
        };
        let old_entry = self.entries[old_index];
        if new_tree != old_entry.subvol_id || metadata.ino() != old_entry.inode {
            self.delete_subtree(old_index)?;
            if metadata.is_dir() {
                self.compact_if_needed()?;
                return Ok(true);
            }
            let resync_required = self.upsert_path(new_path)?;
            self.compact_if_needed()?;
            return Ok(resync_required);
        }
        if let Some(replaced) = self.find_child(new_tree, new_parent_inode, new_name) {
            if replaced != old_index {
                self.delete_subtree(replaced)?;
            }
        }
        self.relocate_entry(old_index, new_parent_inode, new_name)?;
        self.compact_if_needed()?;
        Ok(false)
    }

    fn ensure_path_inode(&mut self, path: &Path) -> io::Result<Option<(u64, u64)>> {
        let Some((tree_id, prefix)) = self.prefix_for_path(path) else {
            return Ok(None);
        };
        let prefix = prefix.to_path_buf();
        let Ok(relative) = path.strip_prefix(&prefix) else {
            return Ok(None);
        };
        let mut parent_inode = ROOT_INODE;
        let mut current_path = prefix;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                if matches!(component, Component::ParentDir) {
                    return Ok(None);
                }
                continue;
            };
            if let Some(index) = self.find_child(tree_id, parent_inode, name.as_bytes()) {
                parent_inode = self.entries[index].inode;
                current_path.push(name);
                continue;
            }

            current_path.push(name);
            let metadata = match std::fs::symlink_metadata(&current_path) {
                Ok(metadata) if metadata.is_dir() => metadata,
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            let index =
                self.insert_record(tree_id, metadata.ino(), parent_inode, name.as_bytes(), true)?;
            parent_inode = self.entries[index].inode;
        }
        Ok(Some((tree_id, parent_inode)))
    }

    pub fn search_paths<F>(
        &self,
        query: &str,
        limit: usize,
        mut permitted: F,
    ) -> io::Result<Vec<String>>
    where
        F: FnMut(&Path) -> bool,
    {
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let query = query.to_lowercase();
        let query_has_separator = query.contains('/');
        let prefix_matches: Vec<u64> = self
            .prefixes
            .iter()
            .filter(|prefix| {
                prefix
                    .path
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&query)
            })
            .map(|prefix| prefix.tree_id)
            .collect();
        let mut matches = Vec::with_capacity(limit);
        let mut path_scratch = Vec::new();
        for index in 0..self.entries.len() {
            let entry = self.entries[index];
            if entry.deleted {
                continue;
            }
            if !query_has_separator
                && !prefix_matches.contains(&entry.subvol_id)
                && !self.path_components_contain(index, &query)?
            {
                continue;
            }
            let Some(path) = self.path_for_entry_with_scratch(index, &mut path_scratch)? else {
                continue;
            };
            if !path.starts_with(&self.search_root) || !permitted(&path) {
                continue;
            }
            let Some(path_text) = path.to_str() else {
                continue;
            };
            if path_text.contains('\n')
                || path_text.contains('\r')
                || !path_text.to_lowercase().contains(&query)
            {
                continue;
            }
            matches.push(path_text.to_owned());
            if matches.len() == limit {
                break;
            }
        }
        Ok(matches)
    }

    fn path_components_contain(&self, index: usize, query: &str) -> io::Result<bool> {
        let tree_id = self.entries[index].subvol_id;
        let mut current = index;
        loop {
            let entry = self.entries[current];
            if entry.deleted {
                return Ok(false);
            }
            if self.name_contains(current, query)? {
                return Ok(true);
            }
            if entry.parent_inode == ROOT_INODE {
                return Ok(false);
            }
            let Some(parent) = self.find_inode(tree_id, entry.parent_inode) else {
                return Ok(false);
            };
            current = parent;
        }
    }

    fn name_contains(&self, index: usize, query: &str) -> io::Result<bool> {
        let name = self.entry_name(index)?;
        if query.is_ascii() && name.is_ascii() {
            let query = query.as_bytes();
            return Ok(name
                .windows(query.len())
                .any(|window| window.eq_ignore_ascii_case(query)));
        }
        Ok(String::from_utf8_lossy(name).to_lowercase().contains(query))
    }

    fn path_parent<'a>(&self, path: &'a Path) -> Option<(u64, u64, &'a [u8])> {
        let name = path.file_name()?.as_bytes();
        let parent = path.parent()?;
        let (tree_id, parent_inode) = self.resolve_path_inode(parent)?;
        let target_tree = self.tree_for_path(path)?;
        (target_tree == tree_id).then_some((tree_id, parent_inode, name))
    }

    fn find_path_entry(&self, path: &Path) -> Option<usize> {
        let (tree_id, parent_inode, name) = self.path_parent(path)?;
        self.find_child(tree_id, parent_inode, name)
    }

    fn resolve_path_inode(&self, path: &Path) -> Option<(u64, u64)> {
        let (tree_id, prefix) = self.prefix_for_path(path)?;
        let relative = path.strip_prefix(prefix).ok()?;
        self.resolve_relative_inode(tree_id, relative)
            .map(|inode| (tree_id, inode))
    }

    fn resolve_relative_inode(&self, tree_id: u64, relative: &Path) -> Option<u64> {
        let mut inode = ROOT_INODE;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                if matches!(component, Component::ParentDir) {
                    return None;
                }
                continue;
            };
            let index = self.find_child(tree_id, inode, name.as_bytes())?;
            inode = self.entries[index].inode;
        }
        Some(inode)
    }

    fn tree_for_path(&self, path: &Path) -> Option<u64> {
        self.prefix_for_path(path).map(|(tree_id, _)| tree_id)
    }

    fn prefix_for_path<'a>(&'a self, path: &Path) -> Option<(u64, &'a Path)> {
        self.prefixes
            .iter()
            .filter(|prefix| path.starts_with(&prefix.path))
            .max_by_key(|prefix| prefix.path.components().count())
            .map(|prefix| (prefix.tree_id, prefix.path.as_path()))
    }

    fn prefix_for_tree(&self, tree_id: u64) -> Option<&Path> {
        self.prefixes
            .iter()
            .find(|prefix| prefix.tree_id == tree_id)
            .map(|prefix| prefix.path.as_path())
    }

    fn find_inode(&self, tree_id: u64, inode: u64) -> Option<usize> {
        if self.inode_slots.is_empty() {
            return None;
        }
        let mask = self.inode_slots.len() - 1;
        let mut slot = hash_inode(tree_id, inode) & mask;
        loop {
            let value = self.inode_slots[slot];
            if value == 0 {
                return None;
            }
            let index = (value - 1) as usize;
            let entry = self.entries.get(index)?;
            if entry.subvol_id == tree_id && entry.inode == inode && !entry.deleted {
                return Some(index);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn inode_insertion_slot(&self, tree_id: u64, inode: u64) -> usize {
        let mask = self.inode_slots.len() - 1;
        let mut slot = hash_inode(tree_id, inode) & mask;
        let mut first_deleted = None;
        loop {
            let value = self.inode_slots[slot];
            if value == 0 {
                return first_deleted.unwrap_or(slot);
            }
            let index = (value - 1) as usize;
            let entry = self.entries[index];
            if entry.subvol_id == tree_id && entry.inode == inode {
                if !entry.deleted {
                    return slot;
                }
                first_deleted.get_or_insert(slot);
            } else if entry.deleted {
                first_deleted.get_or_insert(slot);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn find_child(&self, tree_id: u64, parent_inode: u64, name: &[u8]) -> Option<usize> {
        let slot = self.find_parent_slot(tree_id, parent_inode)?;
        let mut current = self.parent_slots[slot].head;
        while current != 0 {
            let index = (current - 1) as usize;
            let entry = self.entries.get(index)?;
            if !entry.deleted
                && entry.parent_inode == parent_inode
                && entry.subvol_id == tree_id
                && self.entry_name(index).ok()? == name
            {
                return Some(index);
            }
            current = *self.next_sibling.get(index)?;
        }
        None
    }

    fn find_parent_slot(&self, tree_id: u64, parent_inode: u64) -> Option<usize> {
        if self.parent_slots.is_empty() {
            return None;
        }
        let mask = self.parent_slots.len() - 1;
        let mut slot = hash_inode(tree_id, parent_inode) & mask;
        loop {
            let item = self.parent_slots[slot];
            if !item.used {
                return None;
            }
            if item.tree_id == tree_id && item.parent_inode == parent_inode {
                return Some(slot);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn ensure_parent_slot(&mut self, tree_id: u64, parent_inode: u64) -> io::Result<usize> {
        if let Some(slot) = self.find_parent_slot(tree_id, parent_inode) {
            return Ok(slot);
        }
        if self.parent_slots.is_empty()
            || (self.parent_slot_count + 1).saturating_mul(10)
                >= self.parent_slots.len().saturating_mul(7)
        {
            self.grow_parent_table()?;
        }
        let mask = self.parent_slots.len() - 1;
        let mut slot = hash_inode(tree_id, parent_inode) & mask;
        while self.parent_slots[slot].used {
            slot = (slot + 1) & mask;
        }
        self.parent_slots[slot] = ParentSlot {
            tree_id,
            parent_inode,
            head: 0,
            used: true,
            reserved: [0; 3],
        };
        self.parent_slot_count += 1;
        self.check_memory_limit()?;
        Ok(slot)
    }

    fn link_child(&mut self, parent_slot: usize, index: usize) {
        let old_head = self.parent_slots[parent_slot].head;
        let new_head = index as u32 + 1;
        self.next_sibling[index] = old_head;
        self.previous_sibling[index] = 0;
        if old_head != 0 {
            self.previous_sibling[(old_head - 1) as usize] = new_head;
        }
        self.parent_slots[parent_slot].head = new_head;
    }

    fn unlink_child(&mut self, index: usize) -> io::Result<()> {
        let entry = self.entries[index];
        let slot = self
            .find_parent_slot(entry.subvol_id, entry.parent_inode)
            .ok_or_else(|| invalid_data("missing RAM index parent table entry"))?;
        let previous = self.previous_sibling[index];
        let next = self.next_sibling[index];
        if previous == 0 {
            self.parent_slots[slot].head = next;
        } else {
            self.next_sibling[(previous - 1) as usize] = next;
        }
        if next != 0 {
            self.previous_sibling[(next - 1) as usize] = previous;
        }
        self.next_sibling[index] = 0;
        self.previous_sibling[index] = 0;
        Ok(())
    }

    fn relocate_entry(
        &mut self,
        index: usize,
        new_parent_inode: u64,
        new_name: &[u8],
    ) -> io::Result<()> {
        let old = self.entries[index];
        if old.parent_inode == new_parent_inode && self.entry_name(index)? == new_name {
            return Ok(());
        }
        if new_name.len() > u32::MAX as usize {
            return Err(invalid_data("filename exceeds RAM index offset range"));
        }
        let name_off = u32::try_from(self.name_pool.len())
            .map_err(|_| invalid_data("RAM index name pool exceeds 4 GiB"))?;
        let name_len = u32::try_from(new_name.len())
            .map_err(|_| invalid_data("filename exceeds RAM index offset range"))?;
        name_off
            .checked_add(name_len)
            .ok_or_else(|| invalid_data("RAM index name pool exceeds 4 GiB"))?;
        let parent_slot = self.ensure_parent_slot(old.subvol_id, new_parent_inode)?;
        self.name_pool
            .try_reserve_exact(new_name.len())
            .map_err(allocation_error)?;
        self.check_memory_limit()?;
        self.unlink_child(index)?;
        self.name_pool.extend_from_slice(new_name);
        self.entries[index].parent_inode = new_parent_inode;
        self.entries[index].name_off = name_off;
        self.entries[index].name_len = name_len;
        self.link_child(parent_slot, index);
        self.check_memory_limit()
    }

    fn delete_subtree(&mut self, root_index: usize) -> io::Result<()> {
        let mut stack = Vec::new();
        stack.try_reserve(1).map_err(allocation_error)?;
        stack.push(root_index as u32 + 1);
        self.set_auxiliary_bytes(stack.capacity() * size_of::<u32>())?;
        while let Some(raw_index) = stack.pop() {
            let index = (raw_index - 1) as usize;
            if self.entries[index].deleted {
                continue;
            }
            let entry = self.entries[index];
            if let Some(parent_slot) = self.find_parent_slot(entry.subvol_id, entry.inode) {
                let mut child = self.parent_slots[parent_slot].head;
                while child != 0 {
                    let child_index = (child - 1) as usize;
                    let next = self.next_sibling[child_index];
                    if !self.entries[child_index].deleted {
                        stack.try_reserve(1).map_err(allocation_error)?;
                        stack.push(child);
                        self.set_auxiliary_bytes(stack.capacity() * size_of::<u32>())?;
                    }
                    child = next;
                }
            }
            self.unlink_child(index)?;
            self.entries[index].deleted = true;
            self.deleted_count += 1;
        }
        self.set_auxiliary_bytes(0)?;
        Ok(())
    }

    fn compact_if_needed(&mut self) -> io::Result<()> {
        let tombstones_exceed_limit = self
            .deleted_count
            .saturating_mul(TOMBSTONE_COMPACT_DENOMINATOR)
            > self
                .entries
                .len()
                .saturating_mul(TOMBSTONE_COMPACT_NUMERATOR);
        let live_name_bytes: usize = self
            .entries
            .iter()
            .filter(|entry| !entry.deleted)
            .map(|entry| entry.name_len as usize)
            .sum();
        let name_arena_waste =
            self.name_pool.len() > live_name_bytes.saturating_mul(2) && self.name_pool.len() > 1024;
        if tombstones_exceed_limit || name_arena_waste {
            self.compact_to_keep(&[])?;
        }
        Ok(())
    }

    fn compact_to_keep(&mut self, keep: &[bool]) -> io::Result<()> {
        let old_memory = self.memory_usage()?;
        let mut compacted = Self::new(self.search_root.clone());
        if self.directory_flags.is_none() {
            compacted.directory_flags = None;
        }
        compacted.auxiliary_bytes = old_memory;
        for prefix in &self.prefixes {
            compacted.add_subvolume(prefix.tree_id, &prefix.path)?;
        }
        for index in 0..self.entries.len() {
            let entry = self.entries[index];
            if entry.deleted || (!keep.is_empty() && !keep[index]) {
                continue;
            }
            let name = self.entry_name(index)?;
            compacted.insert_record(
                entry.subvol_id,
                entry.inode,
                entry.parent_inode,
                name,
                self.directory_flags
                    .as_ref()
                    .and_then(|flags| flags.get(index))
                    .copied()
                    .unwrap_or(0)
                    != 0,
            )?;
        }
        compacted.auxiliary_bytes = 0;
        compacted.check_memory_limit()?;
        *self = compacted;
        Ok(())
    }

    fn mark_subtree(&self, tree_id: u64, root_inode: u64, keep: &mut [bool]) -> io::Result<()> {
        let mut root_index = None;
        if root_inode != ROOT_INODE {
            root_index = self.find_inode(tree_id, root_inode);
            if root_index.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("search root inode {root_inode} is missing from the RAM cache"),
                ));
            }
        }
        let mut inode_stack = Vec::new();
        if root_inode == ROOT_INODE {
            inode_stack.try_reserve(1).map_err(allocation_error)?;
            inode_stack.push(ROOT_INODE);
        } else {
            inode_stack.try_reserve(1).map_err(allocation_error)?;
            inode_stack.push(root_inode);
            if let Some(index) = root_index {
                keep[index] = true;
            }
        }
        self.check_temporary_memory(inode_stack.capacity() * size_of::<u64>())?;
        while let Some(parent_inode) = inode_stack.pop() {
            let Some(parent_slot) = self.find_parent_slot(tree_id, parent_inode) else {
                continue;
            };
            let mut child = self.parent_slots[parent_slot].head;
            while child != 0 {
                let index = (child - 1) as usize;
                let entry = self.entries[index];
                let next = self.next_sibling[index];
                if !entry.deleted {
                    keep[index] = true;
                    inode_stack.try_reserve(1).map_err(allocation_error)?;
                    inode_stack.push(entry.inode);
                    self.check_temporary_memory(inode_stack.capacity() * size_of::<u64>())?;
                }
                child = next;
            }
        }
        Ok(())
    }

    fn check_temporary_memory(&self, additional: usize) -> io::Result<()> {
        if self.memory_usage()?.saturating_add(additional) >= MAX_CACHE_BYTES {
            return Err(memory_limit_error());
        }
        Ok(())
    }

    fn grow_inode_table(&mut self, requested: usize) -> io::Result<()> {
        let capacity = self
            .inode_slots
            .len()
            .max(INITIAL_TABLE_SIZE)
            .checked_mul(if self.inode_slots.is_empty() { 1 } else { 2 })
            .ok_or_else(|| invalid_data("RAM inode hash capacity overflow"))?
            .max(requested);
        let capacity = capacity.next_power_of_two();
        let mut table = Vec::new();
        table
            .try_reserve_exact(capacity)
            .map_err(allocation_error)?;
        table.resize(capacity, 0);
        for (index, entry) in self.entries.iter().enumerate() {
            if !entry.deleted {
                insert_inode_slot(&mut table, entry.subvol_id, entry.inode, index);
            }
        }
        self.inode_slots = table;
        self.check_memory_limit()
    }

    fn grow_parent_table(&mut self) -> io::Result<()> {
        let capacity = self
            .parent_slots
            .len()
            .max(INITIAL_TABLE_SIZE)
            .checked_mul(if self.parent_slots.is_empty() { 1 } else { 2 })
            .ok_or_else(|| invalid_data("RAM parent hash capacity overflow"))?
            .max(self.parent_slot_count.saturating_add(1).saturating_mul(2));
        let capacity = capacity.next_power_of_two();
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(allocation_error)?;
        slots.resize(capacity, ParentSlot::default());
        let mut used = 0;
        for old in self.parent_slots.iter().filter(|slot| slot.used) {
            let mask = slots.len() - 1;
            let mut position = hash_inode(old.tree_id, old.parent_inode) & mask;
            while slots[position].used {
                position = (position + 1) & mask;
            }
            slots[position] = *old;
            used += 1;
        }
        self.parent_slots = slots;
        self.parent_slot_count = used;
        self.check_memory_limit()
    }

    fn ensure_inode_table(&mut self, needed: usize) -> io::Result<()> {
        if self.inode_slots.is_empty()
            || needed.saturating_mul(10) >= self.inode_slots.len().saturating_mul(7)
        {
            self.grow_inode_table(needed.saturating_mul(2).max(INITIAL_TABLE_SIZE))?;
        }
        Ok(())
    }

    fn reserve_entry_slot(&mut self) -> io::Result<()> {
        for capacity in [
            self.entries.capacity(),
            self.next_sibling.capacity(),
            self.previous_sibling.capacity(),
        ] {
            if capacity <= self.entries.len() {
                let target = self.entries.len().saturating_add(1);
                if target > u32::MAX as usize {
                    return Err(invalid_data("RAM index exceeds 32-bit entry count"));
                }
                let extra = target.saturating_sub(capacity);
                if capacity == self.entries.capacity() {
                    self.entries
                        .try_reserve_exact(extra)
                        .map_err(allocation_error)?;
                }
                if capacity == self.next_sibling.capacity() {
                    self.next_sibling
                        .try_reserve_exact(extra)
                        .map_err(allocation_error)?;
                }
                if capacity == self.previous_sibling.capacity() {
                    self.previous_sibling
                        .try_reserve_exact(extra)
                        .map_err(allocation_error)?;
                }
            }
        }
        if let Some(flags) = self.directory_flags.as_mut() {
            if flags.capacity() <= self.entries.len() {
                flags.try_reserve_exact(1).map_err(allocation_error)?;
            }
        }
        self.check_memory_limit()
    }

    fn check_memory_limit(&self) -> io::Result<()> {
        if self.memory_usage()? >= MAX_CACHE_BYTES {
            Err(memory_limit_error())
        } else {
            Ok(())
        }
    }

    fn memory_usage(&self) -> io::Result<usize> {
        let mut bytes = self
            .entries
            .capacity()
            .checked_mul(size_of::<CacheEntry>())
            .ok_or_else(|| invalid_data("RAM cache size overflow"))?;
        for extra in [
            self.name_pool.capacity(),
            self.inode_slots.capacity().saturating_mul(size_of::<u32>()),
            self.parent_slots
                .capacity()
                .saturating_mul(size_of::<ParentSlot>()),
            self.next_sibling
                .capacity()
                .saturating_mul(size_of::<u32>()),
            self.previous_sibling
                .capacity()
                .saturating_mul(size_of::<u32>()),
            self.directory_flags.as_ref().map_or(0, Vec::capacity),
            self.auxiliary_bytes,
        ] {
            bytes = bytes
                .checked_add(extra)
                .ok_or_else(|| invalid_data("RAM cache size overflow"))?;
        }
        for prefix in &self.prefixes {
            bytes = bytes
                .checked_add(size_of::<SubvolumePrefix>())
                .and_then(|value| value.checked_add(prefix.path.as_os_str().len()))
                .ok_or_else(|| invalid_data("RAM cache size overflow"))?;
        }
        Ok(bytes)
    }

    fn entry_name(&self, index: usize) -> io::Result<&[u8]> {
        let entry = self
            .entries
            .get(index)
            .ok_or_else(|| invalid_data("RAM cache entry index out of bounds"))?;
        let start = entry.name_off as usize;
        let end = start
            .checked_add(entry.name_len as usize)
            .ok_or_else(|| invalid_data("RAM cache name offset overflow"))?;
        self.name_pool
            .get(start..end)
            .ok_or_else(|| invalid_data("RAM cache name range is invalid"))
    }

    fn path_for_entry(&self, index: usize) -> io::Result<Option<PathBuf>> {
        self.path_for_entry_with_scratch(index, &mut Vec::new())
    }

    fn path_for_entry_with_scratch(
        &self,
        index: usize,
        chain: &mut Vec<usize>,
    ) -> io::Result<Option<PathBuf>> {
        chain.clear();
        let first = *self
            .entries
            .get(index)
            .ok_or_else(|| invalid_data("RAM cache entry index out of bounds"))?;
        if first.deleted {
            return Ok(None);
        }
        let tree_id = first.subvol_id;
        let mut current = index;
        loop {
            if chain.len() >= self.entries.len() {
                return Err(invalid_data("cycle in RAM cache parent chain"));
            }
            let entry = self.entries[current];
            if entry.deleted {
                return Ok(None);
            }
            chain.push(current);
            if entry.parent_inode == ROOT_INODE {
                break;
            }
            let Some(parent) = self.find_inode(tree_id, entry.parent_inode) else {
                return Ok(None);
            };
            current = parent;
        }

        let Some(prefix) = self.prefix_for_tree(tree_id) else {
            return Err(invalid_data("missing Btrfs subvolume prefix in RAM cache"));
        };
        let mut path = prefix.to_path_buf();
        for child in chain.iter().rev() {
            path.push(std::ffi::OsStr::from_bytes(self.entry_name(*child)?));
        }
        Ok(Some(path))
    }
}

impl crate::btrfs::EntrySink for RamIndex {
    fn set_scan_auxiliary_bytes(&mut self, bytes: usize) -> io::Result<()> {
        self.set_auxiliary_bytes(bytes)
    }

    fn add_entry(
        &mut self,
        tree_id: u64,
        inode: u64,
        parent_inode: u64,
        name: &[u8],
        is_directory: bool,
    ) -> io::Result<()> {
        self.insert_record(tree_id, inode, parent_inode, name, is_directory)?;
        Ok(())
    }
}

pub struct SharedRamIndex {
    lock: UnsafeCell<libc::pthread_rwlock_t>,
    index: UnsafeCell<RamIndex>,
}

unsafe impl Send for SharedRamIndex {}
unsafe impl Sync for SharedRamIndex {}

impl SharedRamIndex {
    pub fn new(index: RamIndex) -> io::Result<Self> {
        let mut lock = MaybeUninit::<libc::pthread_rwlock_t>::uninit();
        // SAFETY: pthread initializes the provided rwlock storage on success.
        let result = unsafe { libc::pthread_rwlock_init(lock.as_mut_ptr(), ptr::null()) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        // SAFETY: pthread_rwlock_init succeeded above.
        let lock = unsafe { lock.assume_init() };
        Ok(Self {
            lock: UnsafeCell::new(lock),
            index: UnsafeCell::new(index),
        })
    }

    pub fn read(&self) -> io::Result<RamReadGuard<'_>> {
        // SAFETY: the lock lives as long as self; guard unlocks on drop.
        let result = unsafe { libc::pthread_rwlock_rdlock(self.lock.get()) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(RamReadGuard { shared: self })
    }

    pub fn write(&self) -> io::Result<RamWriteGuard<'_>> {
        // SAFETY: the lock lives as long as self; guard unlocks on drop.
        let result = unsafe { libc::pthread_rwlock_wrlock(self.lock.get()) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(RamWriteGuard { shared: self })
    }
}

impl Drop for SharedRamIndex {
    fn drop(&mut self) {
        // SAFETY: SharedRamIndex cannot be dropped while a guard borrows it.
        let result = unsafe { libc::pthread_rwlock_destroy(self.lock.get()) };
        if result != 0 {
            eprintln!(
                "cari: pthread_rwlock_destroy failed: {}",
                io::Error::from_raw_os_error(result)
            );
        }
    }
}

pub struct RamReadGuard<'a> {
    shared: &'a SharedRamIndex,
}

impl Deref for RamReadGuard<'_> {
    type Target = RamIndex;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this guard holds a shared pthread rwlock.
        unsafe { &*self.shared.index.get() }
    }
}

impl Drop for RamReadGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard acquired the rwlock in SharedRamIndex::read.
        let result = unsafe { libc::pthread_rwlock_unlock(self.shared.lock.get()) };
        if result != 0 {
            eprintln!(
                "cari: pthread_rwlock_unlock failed: {}",
                io::Error::from_raw_os_error(result)
            );
        }
    }
}

pub struct RamWriteGuard<'a> {
    shared: &'a SharedRamIndex,
}

impl Deref for RamWriteGuard<'_> {
    type Target = RamIndex;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this guard holds the exclusive pthread rwlock.
        unsafe { &*self.shared.index.get() }
    }
}

impl DerefMut for RamWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: this guard holds the exclusive pthread rwlock.
        unsafe { &mut *self.shared.index.get() }
    }
}

impl Drop for RamWriteGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard acquired the rwlock in SharedRamIndex::write.
        let result = unsafe { libc::pthread_rwlock_unlock(self.shared.lock.get()) };
        if result != 0 {
            eprintln!(
                "cari: pthread_rwlock_unlock failed: {}",
                io::Error::from_raw_os_error(result)
            );
        }
    }
}

fn insert_inode_slot(table: &mut [u32], tree_id: u64, inode: u64, index: usize) {
    let mask = table.len() - 1;
    let mut slot = hash_inode(tree_id, inode) & mask;
    while table[slot] != 0 {
        slot = (slot + 1) & mask;
    }
    table[slot] = index as u32 + 1;
}

fn hash_inode(tree_id: u64, inode: u64) -> usize {
    let mut value = tree_id ^ inode.rotate_left(29) ^ 0x9e37_79b9_7f4a_7c15;
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^= value >> 31;
    value as usize
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

fn allocation_error(error: std::collections::TryReserveError) -> io::Error {
    io::Error::other(format!("RAM path cache allocation failed: {error}"))
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn memory_limit_error() -> io::Error {
    io::Error::other("RAM path cache reached the 1 GiB safety limit")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IgnoreRules;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_index() -> RamIndex {
        let root = PathBuf::from("/home/alice/Documents");
        let mut index = RamIndex::new(root);
        index.add_subvolume(5, Path::new("/home")).unwrap();
        index
            .insert_record(5, 300, ROOT_INODE, b"alice", true)
            .unwrap();
        index
            .insert_record(5, 301, 300, b"Documents", true)
            .unwrap();
        index.insert_record(5, 302, 301, b"videos", true).unwrap();
        index
            .insert_record(5, 303, 302, b"Travel.MP4", false)
            .unwrap();
        index
            .insert_record(5, 304, 300, b"Downloads", true)
            .unwrap();
        index
            .insert_record(5, 305, 304, b"outside.mp4", false)
            .unwrap();
        index
    }

    fn temporary_directory() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("cari-ram-index-{}-{nonce}", std::process::id()))
    }

    fn index_for_existing_file(root: &Path, file: &Path) -> RamIndex {
        let mut index = RamIndex::new(root.to_path_buf());
        index.add_subvolume(7, Path::new("/")).unwrap();
        let mut parent_inode = ROOT_INODE;
        let mut current = PathBuf::from("/");
        for component in root.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            current.push(name);
            let metadata = fs::symlink_metadata(&current).unwrap();
            index
                .insert_record(
                    7,
                    metadata.ino(),
                    parent_inode,
                    name.as_bytes(),
                    metadata.is_dir(),
                )
                .unwrap();
            parent_inode = metadata.ino();
        }
        let metadata = fs::symlink_metadata(file).unwrap();
        index
            .insert_record(
                7,
                metadata.ino(),
                parent_inode,
                file.file_name().unwrap().as_bytes(),
                false,
            )
            .unwrap();
        index.retain_search_root(&IgnoreRules::default()).unwrap();
        index.discard_directory_flags();
        index
    }

    #[test]
    fn cache_reconstructs_only_paths_under_the_watch_root() {
        let mut index = sample_index();
        index.retain_search_root(&IgnoreRules::default()).unwrap();
        let results = index.search_paths("TRAVEL.mp4", 25, |_| true).unwrap();
        assert_eq!(
            results,
            vec![String::from("/home/alice/Documents/videos/Travel.MP4")]
        );
        assert!(index
            .search_paths("outside.mp4", 25, |_| true)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn ignored_paths_are_excluded_from_the_ram_cache() {
        let mut index = sample_index();
        let ignored = crate::config::resolve_ignore_paths(
            Path::new("/home/alice/Documents"),
            &[PathBuf::from("videos")],
        )
        .unwrap();
        index.retain_search_root(&ignored).unwrap();
        assert!(index
            .search_paths("travel", 25, |_| true)
            .unwrap()
            .is_empty());
        assert_eq!(index.entries.len() - index.deleted_count, 2);
    }

    #[test]
    fn deleting_a_directory_tombstones_its_descendants() {
        let mut index = sample_index();
        index.retain_search_root(&IgnoreRules::default()).unwrap();
        assert!(!index
            .delete_path(Path::new("/home/alice/Documents/videos"))
            .unwrap());
        assert!(index
            .search_paths("travel", 25, |_| true)
            .unwrap()
            .is_empty());
        assert_eq!(index.entries.len() - index.deleted_count, 2);
    }

    #[test]
    fn create_and_rename_events_update_cached_paths() {
        let root = temporary_directory();
        fs::create_dir(&root).unwrap();
        let existing = root.join("seed.txt");
        fs::write(&existing, b"seed").unwrap();
        let mut index = index_for_existing_file(&root, &existing);

        let created = root.join("new-file.mp4");
        fs::write(&created, b"new").unwrap();
        assert!(!index.upsert_path(&created).unwrap());
        assert_eq!(
            index.search_paths("new-file", 25, |_| true).unwrap(),
            vec![created.to_string_lossy().into_owned()]
        );

        let renamed = root.join("renamed-file.mp4");
        fs::rename(&created, &renamed).unwrap();
        assert!(!index.rename_path(&created, &renamed).unwrap());
        assert!(index
            .search_paths("new-file", 25, |_| true)
            .unwrap()
            .is_empty());
        assert_eq!(
            index.search_paths("renamed-file", 25, |_| true).unwrap(),
            vec![renamed.to_string_lossy().into_owned()]
        );

        drop(index);
        fs::remove_file(existing).unwrap();
        fs::remove_file(renamed).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn upsert_recovers_new_parent_directories_without_a_full_resync() {
        let root = temporary_directory();
        fs::create_dir(&root).unwrap();
        let seed = root.join("seed.txt");
        fs::write(&seed, b"seed").unwrap();
        let mut index = index_for_existing_file(&root, &seed);

        let nested = root.join("new").join("nested");
        fs::create_dir_all(&nested).unwrap();
        let created = nested.join("document.pdf");
        fs::write(&created, b"pdf").unwrap();

        assert!(!index.upsert_path(&created).unwrap());
        assert_eq!(
            index.search_paths("document.pdf", 25, |_| true).unwrap(),
            vec![created.to_string_lossy().into_owned()]
        );

        drop(index);
        fs::remove_file(created).unwrap();
        fs::remove_dir(nested).unwrap();
        fs::remove_dir(root.join("new")).unwrap();
        fs::remove_file(seed).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn rename_with_uncached_old_file_updates_without_a_full_resync() {
        let root = temporary_directory();
        fs::create_dir(&root).unwrap();
        let seed = root.join("seed.txt");
        fs::write(&seed, b"seed").unwrap();
        let mut index = index_for_existing_file(&root, &seed);

        let old_path = root.join("temporary.tmp");
        let new_path = root.join("final.txt");
        fs::write(&old_path, b"temporary").unwrap();
        fs::rename(&old_path, &new_path).unwrap();

        assert!(!index.rename_path(&old_path, &new_path).unwrap());
        assert_eq!(
            index.search_paths("final.txt", 25, |_| true).unwrap(),
            vec![new_path.to_string_lossy().into_owned()]
        );

        drop(index);
        fs::remove_file(new_path).unwrap();
        fs::remove_file(seed).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn cache_memory_limit_is_enforced() {
        let mut index = RamIndex::new(PathBuf::from("/tmp"));
        assert!(index.set_auxiliary_bytes(MAX_CACHE_BYTES).is_err());
    }

    #[test]
    fn pthread_rwlock_supports_shared_and_exclusive_access() {
        let shared = SharedRamIndex::new(sample_index()).unwrap();
        {
            let index = shared.read().unwrap();
            assert_eq!(index.entries.len() - index.deleted_count, 6);
        }
        shared.write().unwrap().discard_directory_flags();
        let index = shared.read().unwrap();
        assert_eq!(index.entries.len() - index.deleted_count, 6);
    }
}
