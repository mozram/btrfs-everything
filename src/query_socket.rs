use std::fs;
use std::io::{self, Read, Write};
use std::mem::{size_of, MaybeUninit};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::ram_index::SharedRamIndex;

const DEFAULT_SOCKET_PATH: &str = "/run/cari/search.sock";
const DEFAULT_RESULT_LIMIT: usize = 25;
const MAX_RESULT_LIMIT: usize = 100;
const MAX_QUERY_BYTES: usize = 4096;
const MAX_RESPONSE_PATH_BYTES: usize = 64 * 1024;
const MAX_CLIENTS: usize = 8;

#[derive(Clone)]
struct PeerCredentials {
    uid: u32,
    gid: u32,
    supplementary_gids: Vec<u32>,
}

pub struct QueryServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    socket_path: Option<SocketPathGuard>,
    path: PathBuf,
}

impl QueryServer {
    pub fn start(index: Arc<SharedRamIndex>) -> io::Result<Self> {
        let path = std::env::var_os("CARI_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
        Self::start_at(index, path)
    }

    fn start_at(index: Arc<SharedRamIndex>, path: PathBuf) -> io::Result<Self> {
        let (listener, socket_path) = bind_listener(&path)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let thread_stop = Arc::clone(&stop);
        let thread_index = Arc::clone(&index);
        let thread_active_clients = Arc::clone(&active_clients);
        let thread = thread::Builder::new()
            .name("cari-query-listener".to_owned())
            .spawn(move || {
                accept_loop(listener, thread_index, thread_stop, thread_active_clients)
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
            socket_path: Some(socket_path),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for QueryServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("cari: query socket listener thread panicked");
            }
        }
        self.socket_path.take();
    }
}

struct SocketPathGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
            {
                if let Err(error) = fs::remove_file(&self.path) {
                    eprintln!(
                        "cari: could not remove query socket {}: {error}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

fn bind_listener(path: &Path) -> io::Result<(UnixListener, SocketPathGuard)> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "query socket path must have a parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query socket parent must be a real directory",
        ));
    }
    if path == Path::new(DEFAULT_SOCKET_PATH)
        && (parent_metadata.uid() != 0 || parent_metadata.mode() & 0o022 != 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "default query socket directory must be root-owned and not group/world writable",
        ));
    }

    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path)?;
    let metadata = fs::symlink_metadata(path)?;
    let guard = SocketPathGuard {
        path: path.to_path_buf(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    Ok((listener, guard))
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("query socket path is not a socket: {}", path.display()),
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("query socket is already active: {}", path.display()),
        )),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

fn accept_loop(
    listener: UnixListener,
    index: Arc<SharedRamIndex>,
    stop: Arc<AtomicBool>,
    active_clients: Arc<AtomicUsize>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if !reserve_client_slot(&active_clients) {
                    continue;
                }
                let client_index = Arc::clone(&index);
                let client_active = Arc::clone(&active_clients);
                if let Err(error) = thread::Builder::new()
                    .name("cari-query-client".to_owned())
                    .spawn(move || {
                        let _active_client = ActiveClient(client_active);
                        if let Err(error) = serve_client(stream, &client_index) {
                            if !matches!(
                                error.kind(),
                                io::ErrorKind::InvalidData
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::BrokenPipe
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::TimedOut
                            ) {
                                eprintln!("cari: query request failed: {error}");
                            }
                        }
                    })
                {
                    active_clients.fetch_sub(1, Ordering::AcqRel);
                    eprintln!("cari: could not start query client worker: {error}");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                eprintln!("cari: query socket accept failed: {error}");
                break;
            }
        }
    }
}

fn reserve_client_slot(active_clients: &AtomicUsize) -> bool {
    let mut active = active_clients.load(Ordering::Acquire);
    loop {
        if active >= MAX_CLIENTS {
            return false;
        }
        match active_clients.compare_exchange_weak(
            active,
            active + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(current) => active = current,
        }
    }
}

struct ActiveClient(Arc<AtomicUsize>);

impl Drop for ActiveClient {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn serve_client(mut stream: UnixStream, index: &SharedRamIndex) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let peer = peer_credentials(&stream)?;
    let (limit, query) = read_query(&mut stream)?;
    if query.is_empty() {
        return Ok(());
    }
    let results = index
        .read()?
        .search_paths(&query, limit, |path| path_is_accessible(path, &peer))?;
    let mut response_bytes = 0_usize;
    for path in results {
        let line_length = path.len().saturating_add(1);
        response_bytes = response_bytes
            .checked_add(line_length)
            .ok_or_else(|| invalid_data("query response size overflow"))?;
        if path.len() > MAX_RESPONSE_PATH_BYTES
            || response_bytes > MAX_RESULT_LIMIT * MAX_RESPONSE_PATH_BYTES
        {
            return Err(invalid_data(
                "query response exceeds the configured size limit",
            ));
        }
        stream.write_all(path.as_bytes())?;
        stream.write_all(b"\n")?;
    }
    stream.flush()
}

fn read_query(stream: &mut UnixStream) -> io::Result<(usize, String)> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(256)
        .map_err(|error| io::Error::other(format!("query buffer allocation failed: {error}")))?;
    let mut buffer = [0_u8; 256];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "query ended before newline",
            ));
        }
        let newline = buffer[..read].iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(read);
        if bytes.len().saturating_add(count) > MAX_QUERY_BYTES {
            return Err(invalid_data("query exceeds the 4096-byte limit"));
        }
        bytes.try_reserve(count).map_err(|error| {
            io::Error::other(format!("query buffer allocation failed: {error}"))
        })?;
        bytes.extend_from_slice(&buffer[..count]);
        if newline.is_some() {
            break;
        }
    }
    let line = String::from_utf8(bytes).map_err(|_| invalid_data("query must be valid UTF-8"))?;
    let line = line.strip_suffix('\r').unwrap_or(&line);
    if line.contains('\r') || line.contains('\n') {
        return Err(invalid_data("query contains an invalid line break"));
    }
    if let Some((limit, query)) = line.split_once('\t') {
        let limit = limit
            .parse::<usize>()
            .map_err(|_| invalid_data("query limit must be a number"))?;
        if limit > MAX_RESULT_LIMIT {
            return Err(invalid_data("query limit exceeds 100 results"));
        }
        Ok((limit, query.to_owned()))
    } else {
        Ok((DEFAULT_RESULT_LIMIT, line.to_owned()))
    }
}

fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let mut credentials = MaybeUninit::<libc::ucred>::zeroed();
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes a ucred structure into the correctly sized output buffer.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != size_of::<libc::ucred>() {
        return Err(invalid_data(
            "SO_PEERCRED returned an invalid credential size",
        ));
    }
    // SAFETY: getsockopt succeeded and reported the exact ucred size.
    let credentials = unsafe { credentials.assume_init() };
    let supplementary_gids = if credentials.uid == 0 {
        Vec::new()
    } else {
        peer_supplementary_groups(credentials.pid)?
    };
    Ok(PeerCredentials {
        uid: credentials.uid,
        gid: credentials.gid,
        supplementary_gids,
    })
}

fn peer_supplementary_groups(pid: libc::pid_t) -> io::Result<Vec<u32>> {
    let status_path = PathBuf::from(format!("/proc/{pid}/status"));
    let status = fs::read_to_string(status_path)?;
    let groups = status
        .lines()
        .find_map(|line| line.strip_prefix("Groups:"))
        .ok_or_else(|| invalid_data("peer process status has no Groups field"))?;
    groups
        .split_whitespace()
        .map(|group| {
            group
                .parse::<u32>()
                .map_err(|_| invalid_data("peer process has an invalid group id"))
        })
        .collect()
}

fn path_is_accessible(path: &Path, peer: &PeerCredentials) -> bool {
    if peer.uid == 0 {
        return true;
    }
    let ancestors: Vec<&Path> = path.ancestors().collect();
    let parent = path.parent();
    for ancestor in ancestors.iter().rev() {
        let metadata = match fs::metadata(ancestor) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        let target = *ancestor == path;
        let required = if target {
            if metadata.is_dir() {
                0b101
            } else {
                0b100
            }
        } else if Some(*ancestor) == parent {
            0b101
        } else {
            0b001
        };
        let mode = metadata.mode() & 0o777;
        let permissions = if metadata.uid() == peer.uid {
            (mode >> 6) & 0b111
        } else if metadata.gid() == peer.gid || peer.supplementary_gids.contains(&metadata.gid()) {
            (mode >> 3) & 0b111
        } else {
            mode & 0b111
        };
        if permissions & required != required {
            return false;
        }
    }
    true
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ram_index::RamIndex;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_directory() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("cari-socket-{}-{nonce}", std::process::id()))
    }

    fn index_for_directory(root: &Path, file: &Path) -> RamIndex {
        let mut index = RamIndex::new(root.to_path_buf());
        index.add_subvolume(7, Path::new("/")).unwrap();
        let mut parent_inode = 256;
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
        index
            .retain_search_root(&crate::config::IgnoreRules::default())
            .unwrap();
        index.discard_directory_flags();
        index
    }

    #[test]
    fn socket_returns_paths_for_bounded_queries() {
        let root = test_directory();
        fs::create_dir(&root).unwrap();
        let file = root.join("Meeting.MP4");
        fs::write(&file, b"test").unwrap();
        let socket_path = root.join("search.sock");
        let index = Arc::new(SharedRamIndex::new(index_for_directory(&root, &file)).unwrap());
        let server = QueryServer::start_at(Arc::clone(&index), socket_path.clone()).unwrap();

        let mut client = UnixStream::connect(&socket_path).unwrap();
        client.write_all(b"25\tmeeting.mp4\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert_eq!(response, format!("{}\n", file.display()));
        drop(client);
        drop(server);
        drop(index);
        fs::remove_file(file).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn socket_query_parser_supports_default_and_explicit_limits() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.write_all(b"movie\n").unwrap();
        assert_eq!(
            read_query(&mut server).unwrap(),
            (DEFAULT_RESULT_LIMIT, String::from("movie"))
        );

        client.write_all(b"7\tmovie\n").unwrap();
        assert_eq!(read_query(&mut server).unwrap(), (7, String::from("movie")));
    }

    #[test]
    fn permission_filter_rejects_unreadable_files() {
        let root =
            std::env::temp_dir().join(format!("cari-permission-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("private.txt");
        fs::write(&file, b"private").unwrap();
        let group = fs::metadata(&file).unwrap().gid();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(path_is_accessible(
            &file,
            &PeerCredentials {
                uid: u32::MAX,
                gid: u32::MAX,
                supplementary_gids: vec![group]
            }
        ));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!path_is_accessible(
            &file,
            &PeerCredentials {
                uid: u32::MAX,
                gid: u32::MAX,
                supplementary_gids: Vec::new(),
            }
        ));
        fs::remove_file(file).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
