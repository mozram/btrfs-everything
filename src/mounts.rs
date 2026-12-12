use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

pub fn list_btrfs_mounts() -> io::Result<Vec<PathBuf>> {
    let mount_info = std::fs::read("/proc/self/mountinfo")?;
    Ok(parse_mount_info(&mount_info))
}

pub fn mounts_covering_or_below(search_root: &Path, mounts: &[PathBuf]) -> Vec<PathBuf> {
    let mut selected: BTreeSet<PathBuf> = mounts
        .iter()
        .filter(|mount| mount.starts_with(search_root))
        .cloned()
        .collect();
    if let Some(covering_mount) = mounts
        .iter()
        .filter(|mount| search_root.starts_with(mount))
        .max_by_key(|mount| mount.components().count())
    {
        selected.insert(covering_mount.clone());
    }
    selected.into_iter().collect()
}

fn parse_mount_info(mount_info: &[u8]) -> Vec<PathBuf> {
    let mut mount_points = BTreeSet::new();
    for line in mount_info.split(|byte| *byte == b'\n') {
        let Some(separator) = line.windows(3).position(|window| window == b" - ") else {
            continue;
        };
        let mount_fields: Vec<&[u8]> = line[..separator]
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty())
            .collect();
        let mut filesystem_fields = line[separator + 3..]
            .split(|byte| *byte == b' ')
            .filter(|field| !field.is_empty());
        let Some(filesystem_type) = filesystem_fields.next() else {
            continue;
        };
        if filesystem_type != b"btrfs" {
            continue;
        }
        if let Some(mount_point) = mount_fields.get(4) {
            mount_points.insert(PathBuf::from(OsString::from_vec(decode_mount_field(
                mount_point,
            ))));
        }
    }
    mount_points.into_iter().collect()
}

fn decode_mount_field(field: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(field.len());
    let mut position = 0;
    while position < field.len() {
        if field[position] == b'\\' && position + 3 < field.len() {
            let digits = &field[position + 1..position + 4];
            if digits.iter().all(|digit| (b'0'..=b'7').contains(digit)) {
                let value = digits
                    .iter()
                    .fold(0_u16, |value, digit| value * 8 + (digit - b'0') as u16);
                if let Ok(value) = u8::try_from(value) {
                    decoded.push(value);
                    position += 4;
                    continue;
                }
            }
        }
        decoded.push(field[position]);
        position += 1;
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_btrfs_and_decodes_mount_paths() {
        let input = b"24 1 0:20 / /mnt/btrfs\\040data rw - btrfs /dev/sda1 rw\n\
                     25 1 8:1 / /mnt/ext4 rw - ext4 /dev/sdb1 rw\n";
        assert_eq!(
            parse_mount_info(input),
            vec![PathBuf::from("/mnt/btrfs data")]
        );
    }

    #[test]
    fn decodes_backslashes_and_newlines_from_mountinfo() {
        assert_eq!(decode_mount_field(b"/mnt/a\\134b\\012c"), b"/mnt/a\\b\nc");
    }

    #[test]
    fn selects_nearest_covering_mount_and_mounts_below_the_search_root() {
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/home"),
            PathBuf::from("/home/user/Documents/archive"),
            PathBuf::from("/home-old"),
        ];
        assert_eq!(
            mounts_covering_or_below(Path::new("/home/user/Documents"), &mounts),
            vec![
                PathBuf::from("/home"),
                PathBuf::from("/home/user/Documents/archive")
            ]
        );
    }

    #[test]
    fn selects_exact_mount_and_nested_mounts_without_its_ancestors() {
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/home"),
            PathBuf::from("/home/data"),
        ];
        assert_eq!(
            mounts_covering_or_below(Path::new("/home"), &mounts),
            vec![PathBuf::from("/home"), PathBuf::from("/home/data")]
        );
    }
}
