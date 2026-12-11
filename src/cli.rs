use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub struct Cli {
    pub mount_point: PathBuf,
    pub search: Option<String>,
    pub watch: bool,
    pub include_snapshots: bool,
}

pub fn parse_args<I>(args: I) -> io::Result<Cli>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let program = args
        .next()
        .unwrap_or_else(|| OsString::from("btrfs-everything"));
    let mount_point = args.next().map(PathBuf::from).ok_or_else(usage_error)?;

    let mut search = None;
    let mut watch = false;
    let mut include_snapshots = false;

    for argument in args {
        match argument.to_str() {
            Some("--watch") => watch = true,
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

    Ok(Cli {
        mount_point,
        search,
        watch,
        include_snapshots,
    })
}

pub fn usage(program: &OsString) -> String {
    format!(
        "Usage: {} <Btrfs-mount-point> [search-substring] [--watch] \
         [--include-snapshots]\n\
         Btrfs search and DFID_NAME watching may require elevated privileges.",
        program.to_string_lossy()
    )
}

fn usage_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Usage: btrfs-everything <Btrfs-mount-point> [search-substring] \
         [--watch] [--include-snapshots]",
    )
}
