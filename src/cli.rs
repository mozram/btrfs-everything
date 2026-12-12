use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Command {
    Help(OsString),
    Version,
    ListBtrfsMounts,
    Search(SearchOptions),
    Watch(WatchOptions),
}

#[derive(Debug)]
pub struct SearchOptions {
    pub search_root: PathBuf,
    pub search: Option<String>,
    pub include_snapshots: bool,
    pub verbose: bool,
}

#[derive(Debug)]
pub struct WatchOptions {
    pub search_root: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub include_snapshots: bool,
    pub verbose: bool,
}

pub fn parse_args<I>(args: I) -> io::Result<Command>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let program = args
        .first()
        .cloned()
        .unwrap_or_else(|| OsString::from("cari"));
    if args
        .iter()
        .skip(1)
        .any(|argument| argument == "--help" || argument == "-h")
    {
        return Ok(Command::Help(program));
    }
    if args
        .iter()
        .skip(1)
        .any(|argument| argument == "--version" || argument == "-V")
    {
        return Ok(Command::Version);
    }

    let mut args = args.into_iter().skip(1);
    let first_argument = args.next().ok_or_else(|| usage_error(&program))?;
    if first_argument == "--list-mounts" {
        if args.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--list-mounts takes no arguments\n{}", usage(&program)),
            ));
        }
        return Ok(Command::ListBtrfsMounts);
    }
    if first_argument == "watch" {
        let mut search_root = None;
        let mut config_file = None;
        let mut include_snapshots = false;
        let mut verbose = false;
        let mut args = args.peekable();
        while let Some(argument) = args.next() {
            match argument.to_str() {
                Some("--include-snapshots") => include_snapshots = true,
                Some("--verbose") => verbose = true,
                Some("--config") => {
                    if config_file.is_some() {
                        return Err(invalid_argument_error(
                            &program,
                            "watch accepts only one --config file",
                        ));
                    }
                    config_file = Some(args.next().map(PathBuf::from).ok_or_else(|| {
                        invalid_argument_error(&program, "--config requires a file path")
                    })?);
                }
                Some(value) if value.starts_with('-') => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unknown watch option: {value}\n{}", usage(&program)),
                    ));
                }
                _ if search_root.is_none() => search_root = Some(PathBuf::from(argument)),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "unexpected watch argument: {}\n{}",
                            argument.to_string_lossy(),
                            usage(&program)
                        ),
                    ));
                }
            }
        }
        if search_root.is_none() && config_file.is_none() {
            return Err(usage_error(&program));
        }
        return Ok(Command::Watch(WatchOptions {
            search_root,
            config_file,
            include_snapshots,
            verbose,
        }));
    }

    if let Some(option) = first_argument
        .to_str()
        .filter(|value| value.starts_with('-'))
    {
        return Err(invalid_argument_error(
            &program,
            &format!("unknown option: {option}"),
        ));
    }

    let search_root = PathBuf::from(first_argument);

    let mut search = None;
    let mut include_snapshots = false;
    let mut verbose = false;

    for argument in args {
        match argument.to_str() {
            Some("--include-snapshots") => include_snapshots = true,
            Some("--verbose") => verbose = true,
            Some(value) if value.starts_with('-') => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {value}\n{}", usage(&program)),
                ));
            }
            _ if search.is_none() => {
                search = Some(argument.to_string_lossy().into_owned());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "only one search substring may be provided\n{}",
                        usage(&program)
                    ),
                ));
            }
        }
    }

    Ok(Command::Search(SearchOptions {
        search_root,
        search,
        include_snapshots,
        verbose,
    }))
}

pub fn usage(program: &OsString) -> String {
    format!(
        "Usage:\n  {} --help, -h\n  {} --version, -V\n  {} --list-mounts\n  {} <search-root> \
         [search-substring] [--include-snapshots] [--verbose]\n  {} watch \
         [<search-root>] [--config <file>] [--include-snapshots] [--verbose]\n\
         Searches or watches Btrfs mounts at or below the search root. Btrfs \
         operations may require elevated privileges. --verbose prints scan \
         and watcher diagnostics.",
        program.to_string_lossy(),
        program.to_string_lossy(),
        program.to_string_lossy(),
        program.to_string_lossy(),
        program.to_string_lossy()
    )
}

fn usage_error(program: &OsString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, usage(program))
}

fn invalid_argument_error(program: &OsString, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{message}\n{}", usage(program)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_config_may_supply_the_search_root() {
        let args = ["app", "watch", "--config", "watch.conf"]
            .into_iter()
            .map(OsString::from);
        match parse_args(args).unwrap() {
            Command::Watch(options) => {
                assert_eq!(options.search_root, None);
                assert_eq!(options.config_file, Some(PathBuf::from("watch.conf")));
            }
            _ => panic!("expected watch command"),
        }
    }

    #[test]
    fn watch_accepts_a_root_and_config_file() {
        let args = [
            "app",
            "watch",
            "/home",
            "--config",
            "watch.conf",
            "--verbose",
        ]
        .into_iter()
        .map(OsString::from);
        match parse_args(args).unwrap() {
            Command::Watch(options) => {
                assert_eq!(options.search_root, Some(PathBuf::from("/home")));
                assert!(options.verbose);
            }
            _ => panic!("expected watch command"),
        }
    }

    #[test]
    fn search_is_quiet_by_default_and_accepts_verbose() {
        let args = ["app", "/home", "documents"]
            .into_iter()
            .map(OsString::from);
        match parse_args(args).unwrap() {
            Command::Search(options) => assert!(!options.verbose),
            _ => panic!("expected search command"),
        }

        let args = ["app", "/home", "documents", "--verbose"]
            .into_iter()
            .map(OsString::from);
        match parse_args(args).unwrap() {
            Command::Search(options) => assert!(options.verbose),
            _ => panic!("expected search command"),
        }
    }

    #[test]
    fn help_and_version_are_global_flags() {
        let args = ["app", "watch", "--help"].into_iter().map(OsString::from);
        assert!(matches!(parse_args(args).unwrap(), Command::Help(_)));

        let args = ["app", "--version"].into_iter().map(OsString::from);
        assert!(matches!(parse_args(args).unwrap(), Command::Version));
    }

    #[test]
    fn malformed_watch_options_include_help() {
        let args = ["app", "watch", "--config"].into_iter().map(OsString::from);
        let error = parse_args(args).unwrap_err();
        assert!(error.to_string().contains("--config requires a file path"));
        assert!(error.to_string().contains("Usage:"));
    }

    #[test]
    fn unknown_leading_option_includes_help() {
        let args = ["app", "--unknown"].into_iter().map(OsString::from);
        let error = parse_args(args).unwrap_err();
        assert!(error.to_string().contains("unknown option: --unknown"));
        assert!(error.to_string().contains("Usage:"));
    }
}
