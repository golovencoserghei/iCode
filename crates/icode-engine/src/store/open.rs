//! Opening a per-project index safely when several processes do it at once.
//!
//! Every `icode` process that touches a project (`serve` per editor window, the
//! watcher daemon, hooks, a manual `icode index`) opens the same
//! `<root>/.icode/index.db`. Opening used to be a sequence of unguarded steps —
//! "is the schema current? if not, delete the files; open; switch to WAL; apply
//! the DDL; stamp the version" — and two of those steps raced:
//!
//!   * the schema rebuild deleted `index.db` while another process was in the
//!     middle of creating the new one: that process went on writing into an
//!     unlinked inode, reported success, and the db left on disk had no tables;
//!   * the WAL switch ran before `busy_timeout` was set, so a parallel first open
//!     failed "database is locked" without waiting.
//!
//! Now the whole check-and-build runs under an exclusive `flock` on
//! `.icode/index.lock`, a replacement db is built under a temporary name and
//! moved into place with an atomic `rename` (so the path always names either the
//! old db or a complete new one), and the busy timeout is set first.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icode_core::error::{Error, Result};
use rusqlite::Connection;

use super::{store_err, SqliteCodeStore};

/// `meta` key stamped by a COMPLETE [`crate::index_path`] pass. Its absence on a
/// store that already has files means the first pass was cut short (killed,
/// crashed): the graph is a fragment, not a re-syncable snapshot.
pub const INDEX_COMPLETE_KEY: &str = "index_complete";

/// `meta` key stamped when a full pass STARTS on a store that has no
/// [`INDEX_COMPLETE_KEY`] yet. With it, a missing completion stamp means a pass
/// of this iCode was cut short; without it, the files came from an older iCode
/// that never wrote either stamp — not an interruption.
pub const INDEX_STARTED_KEY: &str = "index_started";

/// How long an open waits for another process's open (or rebuild) to finish
/// before going ahead without the lock. A holder only keeps it for the schema
/// check + build, so this is a stuck process, not a slow one.
const OPEN_LOCK_WAIT: Duration = Duration::from_secs(60);

/// Whether `e` is SQLite's "someone else holds the lock" (`SQLITE_BUSY` /
/// `SQLITE_LOCKED`) rather than a real failure. Such an error says nothing about
/// the data: the operation is retried, never recorded as a parse error.
pub fn is_busy_error(e: &Error) -> bool {
    let msg = match e {
        Error::Store(m) | Error::Io(m) => m,
        _ => return false,
    };
    is_busy_message(msg)
}

fn is_busy_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("database is locked")
        || m.contains("database table is locked")
        || m.contains("database schema is locked")
        || m.contains("database is busy")
        || m.contains("sqlite_busy")
}

fn is_busy_sqlite(e: &rusqlite::Error) -> bool {
    match e {
        rusqlite::Error::SqliteFailure(f, _) => matches!(
            f.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        ),
        other => is_busy_message(&other.to_string()),
    }
}

/// Switch `conn` to WAL, retrying while another connection holds the lock.
///
/// Changing the journal mode needs an exclusive lock and SQLite does not route
/// that attempt through the busy handler, so `busy_timeout` alone does not make
/// it wait. A db already in WAL mode answers immediately.
pub(crate) fn enable_wal(conn: &Connection, wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    let mut pause = Duration::from_millis(5);
    loop {
        match conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(e) if is_busy_sqlite(&e) && Instant::now() < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(200));
            }
            Err(e) => return Err(store_err(e)),
        }
    }
}

/// `(dev, ino)` of a file, with the path it was taken from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let m = std::fs::metadata(path).ok()?;
        Some(Self { path: path.to_path_buf(), dev: m.dev(), ino: m.ino() })
    }

    /// The path now names a different file, or nothing.
    fn replaced(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(m) => m.dev() != self.dev || m.ino() != self.ino,
            Err(_) => true,
        }
    }
}

/// Exclusive advisory lock on `.icode/index.lock`, held while one process checks
/// the schema and (re)builds the db. Released on drop, and by the kernel if the
/// process dies.
struct OpenLock {
    fd: libc::c_int,
}

impl OpenLock {
    /// `None` when the lock file cannot be opened (a read-only file system or a
    /// directory we may not write) — the caller then cannot rebuild anything
    /// either, and proceeds unlocked toward the read-only fallback.
    fn acquire(path: &Path, wait: Duration) -> Option<Self> {
        let c_path = std::ffi::CString::new(path.as_os_str().to_string_lossy().as_bytes()).ok()?;
        // SAFETY: valid NUL-terminated path; the fd is owned by the returned guard.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o644) };
        if fd < 0 {
            return None;
        }
        let deadline = Instant::now() + wait;
        loop {
            // SAFETY: `fd` is the descriptor opened above.
            if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Some(Self { fd });
            }
            if Instant::now() >= deadline {
                tracing::warn!("index open: {} still locked after {:?}; going on without it", path.display(), wait);
                // SAFETY: closing our own descriptor.
                unsafe { libc::close(fd) };
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for OpenLock {
    fn drop(&mut self) {
        // Never unlink the lock file: a waiter may already have it open, and a
        // fresh inode would no longer conflict with it.
        // SAFETY: `self.fd` is ours.
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            libc::close(self.fd);
        }
    }
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn remove_db_files(db: &Path) {
    let _ = std::fs::remove_file(db);
    let _ = std::fs::remove_file(sidecar(db, "-wal"));
    let _ = std::fs::remove_file(sidecar(db, "-shm"));
}

/// Build a fresh, complete db (schema applied, version stamped, WAL folded back)
/// under a temporary name and move it over `db_path` in one `rename`.
///
/// The path never names a half-built db, and no process ever deletes a file
/// another process is still building — the race that left `no such table:
/// files` behind. A process still holding the OLD db keeps its inode (now
/// unlinked) until it reopens; the daemon notices that and exits.
fn rebuild_fresh(dir: &Path, db_path: &Path) -> Result<()> {
    let tmp = dir.join(format!("index.db.rebuild-{}", std::process::id()));
    remove_db_files(&tmp);
    let built = (|| -> Result<()> {
        let conn = Connection::open(&tmp).map_err(store_err)?;
        drop(SqliteCodeStore::from_conn(conn)?);
        // The last connection closed: SQLite checkpointed and removed the WAL. A
        // leftover `-wal` would be replayed onto whatever file next owns the name.
        let wal = sidecar(&tmp, "-wal");
        if wal.exists() {
            let conn = Connection::open(&tmp).map_err(store_err)?;
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).map_err(store_err)?;
            drop(conn);
        }
        Ok(())
    })();
    if let Err(e) = built {
        remove_db_files(&tmp);
        return Err(e);
    }
    // The sidecars at the target name belong to the generation being replaced.
    // Left in place, SQLite would read the old WAL as if it described the new
    // file. Their owners (if any are still alive) hold their own descriptors.
    let _ = std::fs::remove_file(sidecar(db_path, "-wal"));
    let _ = std::fs::remove_file(sidecar(db_path, "-shm"));
    std::fs::rename(&tmp, db_path).map_err(|e| Error::Io(format!("install rebuilt index: {e}")))?;
    let _ = std::fs::remove_file(sidecar(&tmp, "-shm"));
    Ok(())
}

/// Leftover temporaries of rebuilds that died midway. Only called under the open
/// lock, when no rebuild can be in progress.
fn sweep_stale_rebuilds(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().starts_with("index.db.rebuild-") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// [`SqliteCodeStore::open`]: lock, rebuild if the schema is absent or stale,
/// open; fall back to a read-only handle when the index cannot be written.
pub(crate) fn open_project_store(root: &Path) -> Result<SqliteCodeStore> {
    let dir = root.join(".icode");
    let db_path = dir.join("index.db");
    let writable = match std::fs::create_dir_all(&dir) {
        Ok(()) => {
            let lock = OpenLock::acquire(&dir.join("index.lock"), OPEN_LOCK_WAIT);
            let res = open_locked(&dir, &db_path, lock.is_some());
            drop(lock);
            res
        }
        Err(e) => Err(Error::Io(e.to_string())),
    };
    match writable {
        Ok(store) => Ok(store),
        // Contention is not a reason to degrade a long-lived handle to read-only.
        Err(e) if is_busy_error(&e) => Err(e),
        Err(e) => match open_read_only(root, &db_path) {
            Some(store) => {
                tracing::warn!("index {} is not writable ({e}); opened read-only", db_path.display());
                eprintln!("icode: index {} is not writable ({e}) — serving the existing graph read-only", db_path.display());
                Ok(store)
            }
            None => Err(e),
        },
    }
}

/// A read-only handle on an existing, current index, or `None`.
///
/// A plain read-only open is tried first. It cannot read a WAL-mode db whose
/// `-shm` is absent in a directory it may not create one in (a read-only file
/// system after a clean shutdown) — then the file is opened `immutable`: nobody
/// can be writing to it there, which is exactly the promise that flag asks for.
fn open_read_only(root: &Path, db_path: &Path) -> Option<SqliteCodeStore> {
    if let Ok(Some(store)) = SqliteCodeStore::open_existing_readonly(root, 5_000) {
        if store.conn.lock().ok()?.query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0)).is_ok() {
            return Some(store);
        }
    }
    let mut uri = String::from("file:");
    for ch in db_path.to_string_lossy().chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            c => uri.push(c),
        }
    }
    uri.push_str("?immutable=1");
    let conn = Connection::open_with_flags(
        &uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).ok()?;
    if version != super::SCHEMA_VERSION {
        return None;
    }
    Some(SqliteCodeStore {
        conn: std::sync::Arc::new(std::sync::Mutex::new(conn)),
        cache_conn: None,
        graph_epoch: std::sync::atomic::AtomicU64::new(0),
        adjacency_cache: std::sync::Mutex::new(None),
        db_identity: FileIdentity::of(db_path),
        read_only: true,
        #[cfg(test)]
        rebuild_count: std::sync::atomic::AtomicU64::new(0),
    })
}

fn open_locked(dir: &Path, db_path: &Path, locked: bool) -> Result<SqliteCodeStore> {
    if locked {
        sweep_stale_rebuilds(dir);
    }
    let current = db_path.exists() && SqliteCodeStore::db_is_current(db_path)?;
    if !current {
        rebuild_fresh(dir, db_path)?;
    }
    let conn = Connection::open(db_path).map_err(store_err)?;
    let mut store = SqliteCodeStore::from_conn(conn)?;
    store.db_identity = FileIdentity::of(db_path);
    Ok(store)
}

impl SqliteCodeStore {
    /// The db file this handle writes no longer is the one at its path: it was
    /// replaced (a schema rebuild by another process) or deleted (`rm -rf
    /// .icode`). Every write from here on lands in an unlinked inode nobody reads.
    /// `false` for an in-memory store.
    pub fn db_file_replaced(&self) -> bool {
        self.db_identity.as_ref().is_some_and(FileIdentity::replaced)
    }

    /// Opened read-only because the index could not be written.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether a full [`crate::index_path`] pass ever completed on this db.
    pub fn index_complete(&self) -> bool {
        let Ok(conn) = self.conn.lock() else { return false };
        conn.query_row("SELECT 1 FROM meta WHERE key = ?1", [INDEX_COMPLETE_KEY], |_| Ok(()))
            .is_ok()
    }

    /// Whether a full pass of an iCode that writes [`INDEX_STARTED_KEY`] ever
    /// started on this db.
    pub fn index_started(&self) -> bool {
        let Ok(conn) = self.conn.lock() else { return false };
        conn.query_row("SELECT 1 FROM meta WHERE key = ?1", [INDEX_STARTED_KEY], |_| Ok(()))
            .is_ok()
    }

    /// Stamp [`INDEX_STARTED_KEY`] (start of a full pass), once.
    pub fn mark_index_started(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(store_err)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, '1')",
            rusqlite::params![INDEX_STARTED_KEY],
        )
        .map_err(store_err)?;
        Ok(())
    }

    /// Stamp [`INDEX_COMPLETE_KEY`] (end of a successful full pass).
    pub fn mark_index_complete(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(store_err)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                INDEX_COMPLETE_KEY,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
                    .to_string()
            ],
        )
        .map_err(store_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_old_schema(db: &Path) {
        let c = Connection::open(db).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE junk(x); PRAGMA user_version=3;").unwrap();
    }

    fn files_table_ok(root: &Path) -> bool {
        let c = Connection::open(root.join(".icode/index.db")).unwrap();
        let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        v == super::super::SCHEMA_VERSION && c.query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0)).is_ok()
    }

    /// Defect: N processes opening an index of an old schema at once all
    /// "succeeded" while the db left on disk had no tables (one deleted the file
    /// another was building). Threads open separate connections, which is the
    /// same contention as separate processes for SQLite and flock.
    #[test]
    fn parallel_opens_of_an_old_schema_always_leave_a_valid_db() {
        for round in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            std::fs::create_dir_all(root.join(".icode")).unwrap();
            write_old_schema(&root.join(".icode/index.db"));
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let r = root.clone();
                    std::thread::spawn(move || {
                        let s = SqliteCodeStore::open(&r)?;
                        // Each opener must be able to WRITE through its handle into
                        // the file on disk, not into an unlinked one.
                        let c = s.conn.lock().unwrap();
                        c.execute("INSERT INTO meta (key, value) VALUES (?1, 'x')", [format!("opener{i}")])
                            .map(|_| ())
                            .map_err(store_err)
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap().unwrap_or_else(|e| panic!("round {round}: open failed: {e}"));
            }
            assert!(files_table_ok(&root), "round {round}: db on disk is not a valid index");
            let c = Connection::open(root.join(".icode/index.db")).unwrap();
            let n: i64 = c
                .query_row("SELECT COUNT(*) FROM meta WHERE key LIKE 'opener%'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 8, "round {round}: a write went to an unlinked inode");
        }
    }

    /// Defect: the first open of a fresh project by several processes failed
    /// "database is locked" because WAL was switched before the busy timeout.
    #[test]
    fn parallel_first_opens_never_fail_busy() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let r = dir.path().to_path_buf();
                    std::thread::spawn(move || SqliteCodeStore::open(&r).map(|_| ()))
                })
                .collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
            assert!(files_table_ok(dir.path()));
        }
    }

    #[test]
    fn enable_wal_waits_out_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        let holder = Connection::open(&db).unwrap();
        holder.execute_batch("CREATE TABLE t(x); BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);").unwrap();
        let db2 = db.clone();
        let t = std::thread::spawn(move || {
            let c = Connection::open(&db2).unwrap();
            c.busy_timeout(Duration::from_secs(5)).unwrap();
            enable_wal(&c, Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(300));
        holder.execute_batch("COMMIT").unwrap();
        t.join().unwrap().unwrap();
    }

    #[test]
    fn a_replaced_or_deleted_db_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteCodeStore::open(dir.path()).unwrap();
        assert!(!s.db_file_replaced());
        std::fs::remove_dir_all(dir.path().join(".icode")).unwrap();
        assert!(s.db_file_replaced());
        assert!(!SqliteCodeStore::open_in_memory().unwrap().db_file_replaced());
    }

    #[test]
    fn an_open_of_a_current_schema_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        drop(SqliteCodeStore::open(dir.path()).unwrap());
        let db = dir.path().join(".icode/index.db");
        // Fold everything into the main file so a write would show as a WAL frame.
        let c = Connection::open(&db).unwrap();
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
        let before: i64 = c.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap();
        let s = SqliteCodeStore::open(dir.path()).unwrap();
        let after: i64 = c.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap();
        assert_eq!(before, after, "opening a current index committed a write");
        drop(s);
    }

    /// Defect: an index on a read-only location could not be opened at all.
    #[test]
    fn an_unwritable_index_opens_read_only() {
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores permissions
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        {
            let s = SqliteCodeStore::open(dir.path()).unwrap();
            s.conn.lock().unwrap().execute("INSERT INTO meta (key, value) VALUES ('k', 'v')", []).unwrap();
        }
        let icode = dir.path().join(".icode");
        // Close-time checkpoint leaves only index.db (+ maybe lock); make it all read-only.
        for e in std::fs::read_dir(&icode).unwrap().flatten() {
            std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        std::fs::set_permissions(&icode, std::fs::Permissions::from_mode(0o555)).unwrap();
        let res = SqliteCodeStore::open(dir.path());
        std::fs::set_permissions(&icode, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = res.expect("read-only fallback");
        assert!(s.is_read_only());
        let c = s.conn.lock().unwrap();
        let v: String = c.query_row("SELECT value FROM meta WHERE key = 'k'", [], |r| r.get(0)).unwrap();
        assert_eq!(v, "v", "the existing graph is readable");
        assert!(c.execute("INSERT INTO meta (key, value) VALUES ('k2', 'v')", []).is_err());
    }

    #[test]
    fn the_completion_stamp_is_absent_until_marked() {
        let s = SqliteCodeStore::open_in_memory().unwrap();
        assert!(!s.index_complete());
        s.mark_index_complete().unwrap();
        assert!(s.index_complete());
    }

    #[test]
    fn busy_errors_are_recognised() {
        assert!(is_busy_error(&Error::Store("database is locked".into())));
        assert!(is_busy_error(&Error::Store("upsert: database table is locked".into())));
        assert!(!is_busy_error(&Error::Store("no such table: files".into())));
        assert!(!is_busy_error(&Error::Parse("database is locked".into())));
    }
}
