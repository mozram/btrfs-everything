use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Command {
    ListBtrfsMounts,
    Search(SearchOptions),
}

#[derive(Debug)]
pub struct SearchOptions {
    pub search_root: PathBuf,
    pub search: Option<String>,
    pub include_snapshots: bool,
}

pub fn parse_args<I>(args: I) -> io::Result<Command>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let program = args
        .next()
        .unwrap_or_else(|| OsString::from("btrfs-everything"));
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

    let search_root = PathBuf::from(first_argument);

    let mut search = None;
    let mut include_snapshots = false;

    for argument in args {
        match argument.to_str() {
            Some("--include-snapshots") => include_snapshots = true,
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
    }))
}

pub fn usage(program: &OsString) -> String {
    format!(
        "Usage:\n  {} --list-mounts\n  {} <search-root> \
         [search-substring] [--include-snapshots]\n\
         Searches Btrfs mounts at or below the search root. Btrfs tree searches \
         may require elevated privileges.",
        program.to_string_lossy(),
        program.to_string_lossy()
    )
}

fn usage_error(program: &OsString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, usage(program))
}
