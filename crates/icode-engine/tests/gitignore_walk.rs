//! The walk honours `.gitignore` — inside a git repository only.
//!
//! FlowCode's index was >60% edges from `public/assets` (a vite bundle) and
//! `notes/reference`, both in its `.gitignore`: generated and vendored code drowned
//! the project's own graph. The walk, the daemon's per-event filter
//! (`is_gitignored_below`) and `reconcile_by_stat` must agree on the same rule.

use std::fs;
use std::path::{Path, PathBuf};

use icode_core::traits::CodeReadStore;
use icode_engine::{index_path, is_gitignored_below, reconcile_by_stat, walk_source_files, SqliteCodeStore};

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn tree(git: bool) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    if git {
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "scratch/\n").unwrap();
    }
    write(&root, ".gitignore", "public/assets/\nnotes/reference\n*.gen.js\n!keep.gen.js\n");
    write(&root, "src/a.js", "function a() {}\n");
    write(&root, "src/b.gen.js", "function b() {}\n");
    write(&root, "src/keep.gen.js", "function keep() {}\n");
    write(&root, "public/assets/index-abc.js", "function bundled() {}\n");
    write(&root, "notes/reference/lib.py", "def vendored():\n    pass\n");
    write(&root, "scratch/tmp.js", "function tmp() {}\n");
    write(&root, "sub/.gitignore", "local.js\n");
    write(&root, "sub/local.js", "function local() {}\n");
    write(&root, "sub/ok.js", "function ok() {}\n");
    (dir, root)
}

fn walked(root: &Path) -> Vec<String> {
    let mut v: Vec<String> = walk_source_files(root)
        .into_iter()
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    v.sort();
    v
}

const KEPT: &[&str] = &["src/a.js", "src/keep.gen.js", "sub/ok.js"];
const IGNORED: &[&str] =
    &["src/b.gen.js", "public/assets/index-abc.js", "notes/reference/lib.py", "scratch/tmp.js", "sub/local.js"];

#[test]
fn a_git_tree_skips_what_git_ignores() {
    let (_d, root) = tree(true);
    assert_eq!(walked(&root), KEPT);
}

#[test]
fn the_per_path_rule_agrees_with_the_walk() {
    let (_d, root) = tree(true);
    for p in KEPT {
        assert!(!is_gitignored_below(&root, &root.join(p)), "kept: {p}");
    }
    for p in IGNORED {
        assert!(is_gitignored_below(&root, &root.join(p)), "ignored: {p}");
    }
    // A deletion event: the path no longer exists, the rule still applies.
    assert!(is_gitignored_below(&root, &root.join("public/assets/gone.js")));
    assert!(!is_gitignored_below(&root, &root.join("src/gone.js")));
}

#[test]
fn a_tree_outside_git_is_walked_as_before() {
    let (_d, root) = tree(false);
    assert_eq!(walked(&root).len(), KEPT.len() + IGNORED.len());
    assert!(!is_gitignored_below(&root, &root.join("public/assets/index-abc.js")));
}

#[test]
fn a_subdirectory_root_inherits_the_repo_rules() {
    let (_d, top) = tree(true);
    write(&top, "src/deep/x.gen.js", "function x() {}\n");
    write(&top, "src/deep/y.js", "function y() {}\n");
    let root = top.join("src");
    assert_eq!(walked(&root), vec!["a.js", "deep/y.js", "keep.gen.js"]);
    assert!(is_gitignored_below(&root, &root.join("deep/x.gen.js")));
}

#[test]
fn index_and_reconcile_drop_files_that_became_ignored() {
    let (_d, root) = tree(true);
    let store = SqliteCodeStore::open(&root).unwrap();
    index_path(&root, &store).unwrap();
    let files = |s: &SqliteCodeStore| s.list_files(None, None, usize::MAX).unwrap().len();
    assert_eq!(files(&store), KEPT.len());
    write(&root, "sub/.gitignore", "local.js\nok.js\n");
    let s = reconcile_by_stat(&root, &store, &root.join("sub")).unwrap();
    assert_eq!(s.files_deleted, 1, "{s:?}");
    write(&root, ".gitignore", "public/assets/\n");
    index_path(&root, &store).unwrap();
    // b.gen.js, notes/reference/lib.py now in; sub/ok.js still out by sub/.gitignore.
    assert_eq!(files(&store), 4);
}
