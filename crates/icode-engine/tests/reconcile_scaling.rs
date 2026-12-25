//! `reconcile_by_stat` re-grades the graph ONCE, and path-scoped re-grades use an
//! index on `calls(path)`.
//!
//! Every drifted file used to run a path-scoped `resolve_call_edges`, each one two
//! full scans of `calls` (no index on `calls.path`), and then the pass ran the
//! whole-graph resolve anyway: quadratic. Measured on 5k synthetic files that all
//! changed: 60.7 s → 23.1 s with the index → 5.8 s without the per-file resolve.

use std::fs;

use icode_core::traits::CodeReadStore;
use icode_engine::{index_path, reconcile_by_stat, SqliteCodeStore};

#[test]
fn reconcile_grades_edges_like_a_full_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let a = "function helper() { return 1; }\nfunction user() { return helper() + other(); }\n";
    let b = "function other() { return helper(); }\n";
    fs::write(root.join("a.js"), a).unwrap();
    fs::write(root.join("b.js"), b).unwrap();
    // Reconcile into an EMPTY index: every file is new, nothing graded per file.
    let store = SqliteCodeStore::open(&root).unwrap();
    reconcile_by_stat(&root, &store, &root).unwrap();
    let got = |s: &SqliteCodeStore| {
        let mut v: Vec<(String, String, Option<String>, u32)> = ["user", "other"]
            .iter()
            .flat_map(|n| s.get_callees(n, 10).unwrap())
            .map(|c| (c.caller, c.callee, c.resolved_callee, (c.confidence * 100.0) as u32))
            .collect();
        v.sort();
        v
    };
    let reconciled = got(&store);
    drop(store);

    let dir2 = tempfile::tempdir().unwrap();
    let root2 = fs::canonicalize(dir2.path()).unwrap();
    fs::write(root2.join("a.js"), a).unwrap();
    fs::write(root2.join("b.js"), b).unwrap();
    let full = SqliteCodeStore::open(&root2).unwrap();
    index_path(&root2, &full).unwrap();
    assert_eq!(reconciled, got(&full));
    assert!(reconciled.iter().all(|e| e.3 > 30), "every edge graded, none left at the placeholder: {reconciled:?}");
}

#[test]
fn an_existing_index_gains_the_calls_path_index_on_open() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.js"), "function f() { g(); }\n").unwrap();
    let store = SqliteCodeStore::open(dir.path()).unwrap();
    index_path(dir.path(), &store).unwrap();
    drop(store);
    let db = dir.path().join(".icode/index.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("DROP INDEX idx_calls_path").unwrap();
    drop(conn);
    let store = SqliteCodeStore::open(dir.path()).unwrap();
    assert_eq!(store.get_callees("f", 10).unwrap().len(), 1, "data kept, nothing rebuilt");
    drop(store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let plan: String = conn
        .query_row("EXPLAIN QUERY PLAN SELECT id FROM calls WHERE path = 'x'", [], |r| r.get(3))
        .unwrap();
    assert!(plan.contains("idx_calls_path"), "{plan}");
}
