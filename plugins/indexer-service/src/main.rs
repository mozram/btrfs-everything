use std::error::Error;
use std::ffi::CString;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;

type AppResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const INDEX_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(signal_number: i32, handler: usize) -> usize;
    fn chown(path: *const c_char, owner: u32, group: u32) -> c_int;
    fn getegid() -> u32;
}

unsafe extern "C" fn request_stop(_: i32) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

enum StreamMessage {
    Event(Value),
    InvalidJson(String),
    Closed,
}

struct WatcherProcess {
    child: Child,
    events: Receiver<StreamMessage>,
}

impl Drop for WatcherProcess {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn main() {
    if let Err(error) = install_signal_handlers() {
        eprintln!("cari: {error}");
        std::process::exit(1);
    }
    if let Err(error) = run() {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return;
        }
        eprintln!("cari: {error}");
        std::process::exit(1);
    }
}

fn install_signal_handlers() -> io::Result<()> {
    let handler = request_stop as *const () as usize;
    for signal_number in [2, 15] {
        // SAFETY: handler has the C signal-handler ABI.
        if unsafe { signal(signal_number, handler) } == usize::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn run() -> AppResult<()> {
    let arguments = parse_arguments()?;
    let database_path = PathBuf::from(&arguments.database);
    if let Some(parent) = database_path.parent() {
        set_directory_mode(parent, arguments.database_gid)?;
    }

    let mut connection = Connection::open(&database_path)?;
    initialize_database(&connection)?;
    set_database_modes(&database_path, arguments.database_gid)?;

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        let mut watcher = start_watcher(
            &arguments.binary,
            &arguments.config,
            arguments.include_snapshots,
        )?;
        let ready = wait_for_ready(&mut watcher)?;
        let root = required_string(&ready, "search_root")?.to_owned();
        let ignored_paths = read_ignored_paths(&ready);
        let settings = IndexSettings {
            binary: &arguments.binary,
            root: &root,
            ignored_paths: &ignored_paths,
            include_snapshots: arguments.include_snapshots,
            database_path: &database_path,
            database_gid: arguments.database_gid,
        };

        rebuild_index(&mut connection, &settings)?;
        drain_pending_events(&mut connection, &mut watcher, &settings)?;

        while !STOP_REQUESTED.load(Ordering::Relaxed) {
            match watcher.events.recv_timeout(EVENT_POLL_INTERVAL) {
                Ok(StreamMessage::Event(event)) => {
                    if apply_event(&mut connection, &event, &settings)? {
                        rebuild_index(&mut connection, &settings)?;
                        drain_pending_events(&mut connection, &mut watcher, &settings)?;
                    }
                }
                Ok(StreamMessage::InvalidJson(line)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid watcher JSON line: {line}"),
                    )
                    .into());
                }
                Ok(StreamMessage::Closed) => {
                    return Err(watcher_exit_error(&mut watcher.child).into());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if watcher.child.try_wait()?.is_some() {
                        return Err(watcher_exit_error(&mut watcher.child).into());
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "watcher output channel closed",
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

struct Arguments {
    binary: String,
    config: String,
    database: String,
    database_gid: u32,
    include_snapshots: bool,
}

struct IndexSettings<'a> {
    binary: &'a str,
    root: &'a str,
    ignored_paths: &'a [String],
    include_snapshots: bool,
    database_path: &'a Path,
    database_gid: u32,
}

fn parse_arguments() -> AppResult<Arguments> {
    let mut binary = None;
    let mut config = None;
    let mut database = None;
    let mut database_gid = std::env::var("SUDO_GID")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or_else(|| {
            // SAFETY: getegid has no preconditions.
            unsafe { getegid() }
        });
    let mut include_snapshots = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--binary" => binary = args.next(),
            "--config" => config = args.next(),
            "--database" => database = args.next(),
            "--db-gid" => {
                database_gid = args
                    .next()
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "--db-gid requires a number")
                    })?
                    .parse::<u32>()?;
            }
            "--include-snapshots" => include_snapshots = true,
            "--help" | "-h" => {
                println!(
                    "Usage: cari --binary PATH --config PATH \
                     --database PATH [--db-gid GID] [--include-snapshots]"
                );
                std::process::exit(0);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {argument}"),
                )
                .into());
            }
        }
    }
    Ok(Arguments {
        binary: required_argument(binary, "--binary")?,
        config: required_argument(config, "--config")?,
        database: required_argument(database, "--database")?,
        database_gid,
        include_snapshots,
    })
}

fn required_argument(value: Option<String>, name: &str) -> AppResult<String> {
    value.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("missing required argument {name}"),
        )
        .into()
    })
}

fn initialize_database(connection: &Connection) -> AppResult<()> {
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS entries (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING
            fts5(path, content='entries', content_rowid='id', tokenize='trigram');
        CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
            INSERT INTO entries_fts(rowid, path) VALUES (new.id, new.path);
        END;
        CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
            INSERT INTO entries_fts(entries_fts, rowid, path)
            VALUES ('delete', old.id, old.path);
        END;
        CREATE TRIGGER IF NOT EXISTS entries_au AFTER UPDATE OF path ON entries BEGIN
            INSERT INTO entries_fts(entries_fts, rowid, path)
            VALUES ('delete', old.id, old.path);
            INSERT INTO entries_fts(rowid, path) VALUES (new.id, new.path);
        END;
        ",
    )?;
    Ok(())
}

fn set_directory_mode(path: &Path, database_gid: u32) -> io::Result<()> {
    fs::create_dir_all(path)?;
    set_group(path, database_gid)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o750))
}

fn set_database_modes(path: &Path, database_gid: u32) -> io::Result<()> {
    for (suffix, mode) in [("", 0o640), ("-wal", 0o660), ("-shm", 0o660)] {
        let mut file_path = path.as_os_str().to_os_string();
        file_path.push(suffix);
        let file_path = PathBuf::from(file_path);
        match fs::metadata(&file_path) {
            Ok(_) => {
                set_group(&file_path, database_gid)?;
                fs::set_permissions(&file_path, fs::Permissions::from_mode(mode))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn set_group(path: &Path, database_gid: u32) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: path is a NUL-terminated C string; u32::MAX leaves the owner unchanged.
    let result = unsafe { chown(path.as_ptr(), u32::MAX, database_gid) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn start_watcher(binary: &str, config: &str, include_snapshots: bool) -> AppResult<WatcherProcess> {
    let mut command = Command::new(binary);
    command
        .arg("watch")
        .arg("--config")
        .arg(config)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if include_snapshots {
        command.arg("--include-snapshots");
    }
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("watcher stdout was not piped"))?;
    let (sender, events) = mpsc::channel();
    thread::spawn(move || read_watch_output(stdout, sender));
    Ok(WatcherProcess { child, events })
}

fn read_watch_output(stdout: impl io::Read, sender: Sender<StreamMessage>) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        match line {
            Ok(line) => match serde_json::from_str(&line) {
                Ok(event) => {
                    if sender.send(StreamMessage::Event(event)).is_err() {
                        return;
                    }
                }
                Err(_) => {
                    let _ = sender.send(StreamMessage::InvalidJson(line));
                    return;
                }
            },
            Err(_) => break,
        }
    }
    let _ = sender.send(StreamMessage::Closed);
}

fn wait_for_ready(watcher: &mut WatcherProcess) -> AppResult<Value> {
    loop {
        match watcher.events.recv_timeout(Duration::from_secs(120)) {
            Ok(StreamMessage::Event(event)) if event["type"] == "watch_ready" => {
                return Ok(event);
            }
            Ok(StreamMessage::Event(event)) if event["type"] == "error" => {
                return Err(event["message"]
                    .as_str()
                    .unwrap_or("watcher startup failed")
                    .to_owned()
                    .into());
            }
            Ok(StreamMessage::Event(_)) => {}
            Ok(StreamMessage::InvalidJson(line)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid watcher JSON line: {line}"),
                )
                .into());
            }
            Ok(StreamMessage::Closed) => {
                return Err(watcher_exit_error(&mut watcher.child).into());
            }
            Err(RecvTimeoutError::Timeout) => {
                if watcher.child.try_wait()?.is_some() {
                    return Err(watcher_exit_error(&mut watcher.child).into());
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "watcher output channel closed before watch_ready",
                )
                .into());
            }
        }
    }
}

fn watcher_exit_error(child: &mut Child) -> io::Error {
    let status = child.try_wait().ok().flatten();
    io::Error::other(format!(
        "watcher exited unexpectedly with status {}",
        status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "unknown".to_owned())
    ))
}

fn required_string<'a>(event: &'a Value, field: &str) -> AppResult<&'a str> {
    event[field]
        .as_str()
        .ok_or_else(|| format!("watch_ready is missing string field {field}").into())
}

fn read_ignored_paths(ready: &Value) -> Vec<String> {
    ready["ignored_paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["path"].as_str().map(str::to_owned))
        .collect()
}

fn rebuild_index(connection: &mut Connection, settings: &IndexSettings<'_>) -> AppResult<()> {
    logging_rebuild(settings.root);
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute("DELETE FROM entries", [])?;
    let mut statement =
        transaction.prepare_cached("INSERT OR IGNORE INTO entries(path) VALUES (?1)")?;

    let mut command = Command::new(settings.binary);
    command.arg(settings.root).arg("").arg("--verbose");
    if settings.include_snapshots {
        command.arg("--include-snapshots");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("search stdout was not piped"))?;
    let mut inserted = 0_usize;
    let mut processed = 0_usize;
    let mut last_progress = Instant::now();
    for line in BufReader::new(stdout).lines() {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::Interrupted, "indexing interrupted").into());
        }
        let path = line?;
        processed += 1;
        if !path.is_empty() && !is_ignored(&path, settings.ignored_paths) {
            statement.execute(params![path])?;
            inserted += 1;
        }
        if last_progress.elapsed() >= INDEX_PROGRESS_INTERVAL {
            eprintln!(
                "SQLite index import: read {processed} paths, indexed {inserted} non-ignored paths"
            );
            last_progress = Instant::now();
        }
    }
    drop(statement);
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!("initial search exited with status {status}")).into());
    }
    transaction.commit()?;
    set_database_modes(settings.database_path, settings.database_gid)?;
    eprintln!("indexed {inserted} non-ignored paths");
    Ok(())
}

fn logging_rebuild(root: &str) {
    eprintln!("building SQLite index for {root}");
}

fn is_ignored(path: &str, ignored_paths: &[String]) -> bool {
    let path = Path::new(path);
    ignored_paths
        .iter()
        .any(|ignored| path.starts_with(Path::new(ignored)))
}

fn apply_event(
    connection: &mut Connection,
    event: &Value,
    settings: &IndexSettings<'_>,
) -> AppResult<bool> {
    let path = event["path"].as_str();
    match event["type"].as_str().unwrap_or_default() {
        "watch_ready" => Ok(false),
        "created" => {
            if let Some(path) = path.filter(|path| !is_ignored(path, settings.ignored_paths)) {
                connection.execute(
                    "INSERT OR IGNORE INTO entries(path) VALUES (?1)",
                    params![path],
                )?;
                set_database_modes(settings.database_path, settings.database_gid)?;
            }
            Ok(false)
        }
        "deleted" => {
            if let Some(path) = path.filter(|path| !is_ignored(path, settings.ignored_paths)) {
                delete_subtree(connection, path)?;
                set_database_modes(settings.database_path, settings.database_gid)?;
            }
            Ok(false)
        }
        "renamed" => {
            let old_path = event["old_path"].as_str();
            let new_path = event["new_path"].as_str();
            let (Some(old_path), Some(new_path)) = (old_path, new_path) else {
                return Ok(false);
            };
            let old_ignored = is_ignored(old_path, settings.ignored_paths);
            let new_ignored = is_ignored(new_path, settings.ignored_paths);
            match (old_ignored, new_ignored) {
                (true, true) => {}
                (true, false) => {
                    connection.execute(
                        "INSERT OR IGNORE INTO entries(path) VALUES (?1)",
                        params![new_path],
                    )?;
                }
                (false, true) => delete_subtree(connection, old_path)?,
                (false, false) => rename_subtree(connection, old_path, new_path)?,
            }
            set_database_modes(settings.database_path, settings.database_gid)?;
            Ok(false)
        }
        "resync_required" => {
            let path_requires_resync =
                path.is_none_or(|path| !is_ignored(path, settings.ignored_paths));
            Ok(path_requires_resync)
        }
        "error" if event["resync_required"].as_bool() == Some(true) => Ok(true),
        "error" => Err(event["message"]
            .as_str()
            .unwrap_or("watcher reported an error")
            .to_owned()
            .into()),
        _ => Ok(false),
    }
}

fn drain_pending_events(
    connection: &mut Connection,
    watcher: &mut WatcherProcess,
    settings: &IndexSettings<'_>,
) -> AppResult<()> {
    loop {
        match watcher.events.try_recv() {
            Ok(StreamMessage::Event(event)) => {
                if apply_event(connection, &event, settings)? {
                    rebuild_index(connection, settings)?;
                }
            }
            Ok(StreamMessage::InvalidJson(line)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid watcher JSON line: {line}"),
                )
                .into());
            }
            Ok(StreamMessage::Closed) => {
                return Err(watcher_exit_error(&mut watcher.child).into());
            }
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "watcher output channel closed",
                )
                .into());
            }
        }
    }
}

fn delete_subtree(connection: &Connection, path: &str) -> rusqlite::Result<()> {
    let path = Path::new(path);
    let path = path.to_string_lossy();
    if path == "/" {
        connection.execute("DELETE FROM entries", [])?;
        return Ok(());
    }
    let prefix = format!("{}/", path.trim_end_matches('/'));
    connection.execute(
        "DELETE FROM entries WHERE path = ?1 OR substr(path, 1, ?2) = ?3",
        params![path.as_ref(), prefix.chars().count(), prefix],
    )?;
    Ok(())
}

fn rename_subtree(connection: &Connection, old_path: &str, new_path: &str) -> rusqlite::Result<()> {
    let old = Path::new(old_path).to_string_lossy();
    let new = Path::new(new_path).to_string_lossy();
    if old == new {
        return Ok(());
    }
    delete_subtree(connection, &new)?;
    if old == "/" {
        let rows: Vec<String> = connection
            .prepare("SELECT path FROM entries")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for path in rows {
            let renamed = format!(
                "{}/{}",
                new.trim_end_matches('/'),
                path.trim_start_matches('/')
            );
            connection.execute(
                "UPDATE entries SET path = ?1 WHERE path = ?2",
                params![renamed, path],
            )?;
        }
        return Ok(());
    }

    let old_prefix = format!("{}/", old.trim_end_matches('/'));
    let rows: Vec<String> = connection
        .prepare("SELECT path FROM entries WHERE path = ?1 OR substr(path, 1, ?2) = ?3")?
        .query_map(
            params![old.as_ref(), old_prefix.chars().count(), old_prefix],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    for path in rows {
        let renamed = format!("{}{}", new, &path[old.len()..]);
        connection.execute(
            "UPDATE entries SET path = ?1 WHERE path = ?2",
            params![renamed, path],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_database_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "btrfs-indexer-{}-{nonce}.sqlite",
            std::process::id()
        ))
    }

    fn remove_database(path: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = path.as_os_str().to_os_string();
            file.push(suffix);
            let _ = fs::remove_file(PathBuf::from(file));
        }
    }

    #[test]
    fn renames_and_deletes_subtrees_and_updates_fts() {
        let database_path = test_database_path();
        let connection = Connection::open(&database_path).unwrap();
        initialize_database(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO entries(path) VALUES (?1), (?2)",
                params![
                    "/home/alice/old/Report.txt",
                    "/home/alice/old/sub/notes.txt"
                ],
            )
            .unwrap();

        rename_subtree(&connection, "/home/alice/old", "/home/alice/new").unwrap();
        let renamed = connection
            .query_row(
                "SELECT entries.path FROM entries_fts \
                 JOIN entries ON entries.id = entries_fts.rowid \
                 WHERE entries_fts MATCH ?1",
                params!["\"notes\""],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        assert_eq!(renamed, "/home/alice/new/sub/notes.txt");

        delete_subtree(&connection, "/home/alice/new").unwrap();
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM entries", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(connection);
        remove_database(&database_path);
    }

    #[test]
    fn ignores_are_component_scoped() {
        let ignored = ["/home/alice/.cache".to_owned()];
        assert!(is_ignored("/home/alice/.cache/browser/profile", &ignored));
        assert!(!is_ignored("/home/alice/.cache-old/file", &ignored));
    }
}
