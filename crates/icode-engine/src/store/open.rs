//! Opening a per-project index safely when several processes do it at once.
//!
//! Every `icode` process that touches a project (`serve` per editor window, the
//! watcher daemon, hooks, a manual `icode index`) opens the same
//! `<root>/.icode/index.db`, and the central memory db is shared by all of them.
//! The WAL switch used to run before `busy_timeout` was set, so a parallel first
//! open failed "database is locked" without waiting.

use std::time::{Duration, Instant};

use icode_core::error::{Error, Result};
use rusqlite::Connection;

use super::store_err;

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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn busy_errors_are_recognised() {
        assert!(is_busy_error(&Error::Store("database is locked".into())));
        assert!(is_busy_error(&Error::Store("upsert: database table is locked".into())));
        assert!(!is_busy_error(&Error::Store("no such table: files".into())));
        assert!(!is_busy_error(&Error::Parse("database is locked".into())));
    }
}
