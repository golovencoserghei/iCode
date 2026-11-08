//! A file that grows past the size cap leaves the index — and that is a CHANGE.
//!
//! `index_file` dropped its rows but reported "skipped", so the daemon and
//! `reconcile_by_stat` returned early and never re-graded the callers that just lost
//! a definition (nor refreshed ranks): `user -> helper` stayed "ambiguous" against a
//! second `helper` that no longer existed in the index.

use std::fs;

use icode_core::traits::CodeReadStore;
use icode_engine::{index_one_file, index_path, reconcile_by_stat, SqliteCodeStore};

/// `index::DEFAULT_MAX_FILE_BYTES` (not exported).
const DEFAULT_MAX_FILE_BYTES: u64 = 1_500_000;

fn setup() -> (tempfile::TempDir, std::path::PathBuf, SqliteCodeStore) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("a.js"), "function helper() { return 1; }\n").unwrap();
    fs::write(root.join("c.js"), "function helper() { return 2; }\n").unwrap();
    fs::write(root.join("b.js"), "function user() { return helper(); }\n").unwrap();
    let store = SqliteCodeStore::open(&root).unwrap();
    index_path(&root, &store).unwrap();
    (dir, root, store)
}

fn grow_past_cap(path: &std::path::Path) {
    let mut big = String::from("function helper() { return 1; }\n");
    while (big.len() as u64) <= DEFAULT_MAX_FILE_BYTES {
        big.push_str("// padding padding padding padding padding padding padding padding\n");
    }
    fs::write(path, big).unwrap();
}

fn user_helper_confidence(store: &SqliteCodeStore) -> f32 {
    let out = store.get_callees("user", 10).unwrap();
    out.iter().find(|c| c.callee == "helper").expect("user -> helper").confidence
}

#[test]
fn per_file_index_reports_an_oversize_drop_as_a_deletion() {
    let (_d, root, store) = setup();
    let collided = user_helper_confidence(&store);
    grow_past_cap(&root.join("a.js"));
    let s = index_one_file(&root.join("a.js"), &store, &root).unwrap();
    assert_eq!(s.files_deleted, 1, "dropped from the index = deleted, not skipped");
    assert!(store.stat_file(&root.join("a.js").to_string_lossy()).unwrap().is_none());
    assert!(user_helper_confidence(&store) > collided, "callers re-graded to the one helper left");
}

#[test]
fn reconcile_by_stat_treats_an_oversize_drop_as_a_change() {
    let (_d, root, store) = setup();
    let collided = user_helper_confidence(&store);
    grow_past_cap(&root.join("a.js"));
    let s = reconcile_by_stat(&root, &store, &root).unwrap();
    assert_eq!(s.files_deleted, 1, "{s:?}");
    assert!(user_helper_confidence(&store) > collided, "whole-graph re-grade ran");
}
