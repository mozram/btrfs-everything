use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Default)]
pub struct WatchConfig {
    pub watch_root: Option<PathBuf>,
    pub ignore_paths: Vec<PathBuf>,
}

pub fn load(path: &std::path::Path) -> io::Result<WatchConfig> {
    let contents = std::fs::read_to_string(path)?;
    parse(&contents)
}

pub fn resolve_ignore_paths(root: &Path, patterns: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut resolved = Vec::new();
    for pattern in patterns {
        let candidate = if pattern.is_absolute() {
            pattern.clone()
        } else {
            root.join(pattern)
        };
        let candidate = normalize_lexically(&candidate);
        let ignored_path = canonicalize_allow_missing(&candidate)?;
        if !ignored_path.starts_with(root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "ignored folder {} is outside watch root {}",
                    ignored_path.display(),
                    root.display()
                ),
            ));
        }
        match std::fs::symlink_metadata(&ignored_path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "ignored path is not a directory: {}",
                        ignored_path.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        resolved.push(ignored_path);
    }
    resolved.sort();
    resolved.dedup();
    Ok(resolved)
}

pub fn path_is_ignored(path: &Path, ignored_paths: &[PathBuf]) -> bool {
    ignored_paths
        .iter()
        .any(|ignored_path| path.starts_with(ignored_path))
}

fn canonicalize_allow_missing(path: &Path) -> io::Result<PathBuf> {
    let mut ancestor = path.to_path_buf();
    let mut missing_components = Vec::new();
    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut resolved) => {
                for component in missing_components.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or(error)?;
                missing_components.push(name.to_os_string());
                if !ancestor.pop() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no existing parent for ignored folder {}", path.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
        }
    }
    normalized
}

fn parse(contents: &str) -> io::Result<WatchConfig> {
    let mut config = WatchConfig::default();
    for (line_number, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid_line(line_number, "expected `key = path`"))?;
        let key = key.trim();
        let value = unquote(value.trim()).trim();
        if value.is_empty() {
            return Err(invalid_line(line_number, "path value must not be empty"));
        }
        match key {
            "watch_root" => {
                if config.watch_root.replace(PathBuf::from(value)).is_some() {
                    return Err(invalid_line(
                        line_number,
                        "`watch_root` may only be set once",
                    ));
                }
            }
            "ignore" => config.ignore_paths.push(PathBuf::from(value)),
            _ => {
                return Err(invalid_line(
                    line_number,
                    "supported keys are `watch_root` and repeatable `ignore`",
                ));
            }
        }
    }
    Ok(config)
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn invalid_line(line_number: usize, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("watch config line {}: {message}", line_number + 1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_root_and_repeatable_ignores() {
        let config =
            parse("watch_root = /home\nignore = .cache/browser\nignore = \"/home/user/Trash\"\n")
                .unwrap();
        assert_eq!(config.watch_root, Some(PathBuf::from("/home")));
        assert_eq!(
            config.ignore_paths,
            vec![
                PathBuf::from(".cache/browser"),
                PathBuf::from("/home/user/Trash")
            ]
        );
    }

    #[test]
    fn rejects_unknown_config_keys() {
        assert!(parse("root=/home\n").is_err());
    }

    #[test]
    fn example_watch_config_is_valid() {
        let config = parse(include_str!("../examples/watch.conf")).unwrap();
        assert_eq!(
            config.watch_root,
            Some(PathBuf::from("/home/mzramli/Documents"))
        );
        assert_eq!(config.ignore_paths.len(), 7);
    }

    #[test]
    fn resolves_relative_ignore_paths_under_the_root() {
        let ignored = resolve_ignore_paths(
            Path::new("/"),
            &[PathBuf::from("tmp/btrfs-everything-future-ignore")],
        )
        .unwrap();
        assert_eq!(
            ignored,
            vec![PathBuf::from("/tmp/btrfs-everything-future-ignore")]
        );
    }

    #[test]
    fn ignored_paths_match_components_not_prefixes() {
        let ignored = vec![PathBuf::from("/home/user/.cache")];
        assert!(path_is_ignored(
            Path::new("/home/user/.cache/browser"),
            &ignored
        ));
        assert!(!path_is_ignored(
            Path::new("/home/user/.cache-old"),
            &ignored
        ));
    }
}
