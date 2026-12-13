use std::cell::RefCell;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug)]
enum GlobComponent {
    Recursive,
    Pattern(Vec<u8>),
}

#[derive(Clone, Debug)]
struct IgnorePattern {
    path: PathBuf,
    components: Vec<GlobComponent>,
    has_wildcards: bool,
}

#[derive(Default)]
pub struct IgnoreRules {
    patterns: Vec<IgnorePattern>,
    scratch: RefCell<(Vec<bool>, Vec<bool>)>,
}

impl IgnoreRules {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.patterns.iter().map(|pattern| pattern.path.as_path())
    }

    pub fn is_ignored(&self, path: &Path) -> bool {
        for pattern in &self.patterns {
            if !pattern.has_wildcards && path.starts_with(&pattern.path) {
                return true;
            }
        }
        let required_states = self
            .patterns
            .iter()
            .filter(|pattern| pattern.has_wildcards)
            .map(|pattern| pattern.components.len() + 1)
            .max()
            .unwrap_or(0);
        if required_states == 0 {
            return false;
        }

        let mut scratch = self.scratch.borrow_mut();
        let (states, next_states) = &mut *scratch;
        if states.len() < required_states {
            states.resize(required_states, false);
            next_states.resize(required_states, false);
        }

        for pattern in self.patterns.iter().filter(|pattern| pattern.has_wildcards) {
            if pattern.matches_path_prefix(path, states, next_states) {
                return true;
            }
        }
        false
    }
}

#[derive(Default)]
pub struct WatchConfig {
    pub watch_root: Option<PathBuf>,
    pub ignore_paths: Vec<PathBuf>,
}

pub fn load(path: &std::path::Path) -> io::Result<WatchConfig> {
    let contents = std::fs::read_to_string(path)?;
    parse(&contents)
}

pub fn resolve_ignore_paths(root: &Path, configured: &[PathBuf]) -> io::Result<IgnoreRules> {
    let mut resolved = Vec::new();
    for configured_path in configured {
        let candidate = if configured_path.is_absolute() {
            configured_path.clone()
        } else {
            root.join(configured_path)
        };
        let candidate = normalize_lexically(&candidate);
        let has_wildcards = candidate
            .components()
            .any(|component| component_has_wildcards(component.as_os_str().as_bytes()));
        let ignored_path = if has_wildcards {
            canonicalize_glob_path(root, &candidate)?
        } else {
            canonicalize_allow_missing(&candidate)?
        };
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
        if !has_wildcards {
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
        }
        resolved.push(IgnorePattern::new(ignored_path));
    }
    resolved.sort_by(|first, second| first.path.cmp(&second.path));
    resolved.dedup_by(|first, second| first.path == second.path);
    Ok(IgnoreRules {
        patterns: resolved,
        scratch: RefCell::new((Vec::new(), Vec::new())),
    })
}

impl IgnorePattern {
    fn new(path: PathBuf) -> Self {
        let components: Vec<GlobComponent> = path
            .components()
            .filter_map(|component| match component {
                Component::RootDir => Some(GlobComponent::Pattern(b"/".to_vec())),
                Component::Prefix(prefix) => Some(GlobComponent::Pattern(
                    prefix.as_os_str().as_bytes().to_vec(),
                )),
                Component::Normal(name) => {
                    let name = name.as_bytes();
                    if name == b"**" {
                        Some(GlobComponent::Recursive)
                    } else {
                        Some(GlobComponent::Pattern(name.to_vec()))
                    }
                }
                Component::CurDir | Component::ParentDir => None,
            })
            .collect();
        let has_wildcards = components.iter().any(|component| match component {
            GlobComponent::Recursive => true,
            GlobComponent::Pattern(pattern) => component_has_wildcards(pattern),
        });
        Self {
            path,
            components,
            has_wildcards,
        }
    }

    fn matches_path_prefix(
        &self,
        path: &Path,
        states: &mut [bool],
        next_states: &mut [bool],
    ) -> bool {
        let count = self.components.len();
        states[..=count].fill(false);
        states[0] = true;
        epsilon_closure(&self.components, states);
        if states[count] {
            return true;
        }

        for component in path.components() {
            let name = match component {
                Component::RootDir => b"/".as_slice(),
                Component::Prefix(prefix) => prefix.as_os_str().as_bytes(),
                Component::Normal(name) => name.as_bytes(),
                Component::CurDir => continue,
                Component::ParentDir => b"..".as_slice(),
            };
            next_states[..=count].fill(false);
            for index in 0..count {
                if !states[index] {
                    continue;
                }
                match &self.components[index] {
                    GlobComponent::Recursive => next_states[index] = true,
                    GlobComponent::Pattern(pattern) if component_matches(pattern, name) => {
                        next_states[index + 1] = true;
                    }
                    GlobComponent::Pattern(_) => {}
                }
            }
            epsilon_closure(&self.components, next_states);
            states[..=count].copy_from_slice(&next_states[..=count]);
            if states[count] {
                return true;
            }
        }
        false
    }
}

fn epsilon_closure(pattern: &[GlobComponent], states: &mut [bool]) {
    for (index, component) in pattern.iter().enumerate() {
        if matches!(component, GlobComponent::Recursive) && states[index] {
            states[index + 1] = true;
        }
    }
}

fn component_has_wildcards(component: &[u8]) -> bool {
    component.iter().any(|byte| matches!(byte, b'*' | b'?'))
}

fn component_matches(pattern: &[u8], name: &[u8]) -> bool {
    let mut pattern_index = 0;
    let mut name_index = 0;
    let mut star_pattern_index = None;
    let mut star_name_index = 0;

    while name_index < name.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == name[name_index])
        {
            pattern_index += 1;
            name_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_pattern_index = Some(pattern_index + 1);
            star_name_index = name_index;
            pattern_index += 1;
        } else if let Some(star_index) = star_pattern_index {
            star_name_index += 1;
            if star_name_index > name.len() {
                return false;
            }
            pattern_index = star_index;
            name_index = star_name_index;
        } else {
            return false;
        }
    }

    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn canonicalize_glob_path(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let components: Vec<_> = path.components().collect();
    let wildcard_index = components
        .iter()
        .position(|component| component_has_wildcards(component.as_os_str().as_bytes()))
        .ok_or_else(|| io::Error::other("glob path has no wildcard component"))?;
    let literal_prefix =
        components[..wildcard_index]
            .iter()
            .fold(PathBuf::new(), |mut path, component| {
                path.push(component.as_os_str());
                path
            });
    let mut resolved = canonicalize_allow_missing(&literal_prefix)?;
    if !resolved.starts_with(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "ignored folder pattern {} is outside watch root {}",
                path.display(),
                root.display()
            ),
        ));
    }

    for component in &components[wildcard_index..] {
        resolved.push(component.as_os_str());
    }
    Ok(resolved)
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
        assert_eq!(config.watch_root, Some(PathBuf::from("/")));
        assert!(config.ignore_paths.contains(&PathBuf::from("**/.git")));
        assert!(config.ignore_paths.contains(&PathBuf::from("**/.cache")));
    }

    #[test]
    fn resolves_relative_ignore_paths_under_the_root() {
        let ignored = resolve_ignore_paths(
            Path::new("/"),
            &[PathBuf::from("tmp/btrfs-everything-future-ignore")],
        )
        .unwrap();
        assert_eq!(
            ignored.paths().collect::<Vec<_>>(),
            vec![Path::new("/tmp/btrfs-everything-future-ignore")]
        );
    }

    #[test]
    fn ignored_paths_match_components_not_prefixes() {
        let ignored =
            resolve_ignore_paths(Path::new("/home/user"), &[PathBuf::from(".cache")]).unwrap();
        assert!(ignored.is_ignored(Path::new("/home/user/.cache/browser"),));
        assert!(!ignored.is_ignored(Path::new("/home/user/.cache-old")));
    }

    #[test]
    fn globstar_ignores_matching_directories_at_any_depth() {
        let ignored =
            resolve_ignore_paths(Path::new("/home/user"), &[PathBuf::from("**/.git")]).unwrap();
        assert!(ignored.is_ignored(Path::new("/home/user/.git/config")));
        assert!(ignored.is_ignored(Path::new("/home/user/Projects/app/.git/objects/pack/index")));
        assert!(!ignored.is_ignored(Path::new("/home/user/Projects/app/.github/config")));
        assert!(!ignored.is_ignored(Path::new("/home/user/Projects/app/git/config")));
    }

    #[test]
    fn single_star_does_not_cross_directory_boundaries() {
        let ignored =
            resolve_ignore_paths(Path::new("/home/user"), &[PathBuf::from("Projects/*/.git")])
                .unwrap();
        assert!(ignored.is_ignored(Path::new("/home/user/Projects/app/.git/config")));
        assert!(!ignored.is_ignored(Path::new("/home/user/Projects/group/app/.git/config")));
    }

    #[test]
    fn glob_patterns_cannot_escape_the_watch_root() {
        assert!(
            resolve_ignore_paths(Path::new("/home/user"), &[PathBuf::from("../**/.git")]).is_err()
        );
    }
}
