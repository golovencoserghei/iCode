//! Methods qualified with `.` (JS/TS/Python/Go) must keep their callers.
//!
//! 0.5.0 decided "free function" by `qualified_name` having no `:` — true for every
//! dotted method (`Runs.isRunning`). Since `mark_receiver_calls` also flags
//! `reg.isRunning()` as method syntax in those languages, the soundness rule
//! "a method call cannot reach a free function" then dropped EVERY call to such a
//! method: `Runs.isRunning` with 4 real calls in FlowCode reported 0 callers.

use std::fs;

use icode_core::model::RefKind;
use icode_core::traits::CodeReadStore;
use icode_engine::{index_path, SqliteCodeStore};

fn indexed(files: &[(&str, &str)]) -> (SqliteCodeStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, body) in files {
        let p = dir.path().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).expect("write");
    }
    let store = SqliteCodeStore::open(dir.path()).expect("open");
    index_path(dir.path(), &store).expect("index");
    (store, dir)
}

fn caller_names(store: &SqliteCodeStore, name: &str) -> Vec<String> {
    let mut v: Vec<String> = store.get_callers(name, 50).unwrap().into_iter().map(|c| c.caller).collect();
    v.sort();
    v
}

fn call_refs(store: &SqliteCodeStore, name: &str) -> usize {
    store.find_references(name, 50).unwrap().iter().filter(|r| r.kind == RefKind::Call).count()
}

#[test]
fn js_method_keeps_its_callers_and_free_fn_stays_protected() {
    let (store, _d) = indexed(&[
        (
            "runs.js",
            "class Runs {\n  isRunning() { return true; }\n}\n\
             function busy(reg) { return reg.isRunning(); }\n\
             function collect(xs) { return xs; }\n\
             function gather(arr) { return arr.collect(); }\n\
             function real(xs) { return collect(xs); }\n",
        ),
        ("runs.test.js", "function testBusy() { const r = {}; return busy(r); }\n"),
    ]);
    assert_eq!(caller_names(&store, "isRunning"), vec!["busy"], "method call must count");
    assert_eq!(call_refs(&store, "isRunning"), 1, "references must list the call");
    // Protection kept: `arr.collect()` is not a caller of the free `function collect`.
    assert_eq!(caller_names(&store, "collect"), vec!["real"]);
    assert_eq!(call_refs(&store, "collect"), 1);
    let tests = store.find_tests_covering("isRunning", 3).unwrap();
    assert!(tests.iter().any(|t| t.test == "testBusy"), "test reaching the method via busy: {tests:?}");
}

#[test]
fn python_method_keeps_its_callers() {
    let (store, _d) = indexed(&[
        (
            "runs.py",
            "class Runs:\n    def is_running(self):\n        return True\n\n\
             def busy(reg):\n    return reg.is_running()\n",
        ),
        ("test_runs.py", "from runs import busy\n\ndef test_busy():\n    assert busy(object())\n\ndef test_direct():\n    x = busy(1)\n"),
    ]);
    assert_eq!(caller_names(&store, "is_running"), vec!["busy"]);
    assert_eq!(call_refs(&store, "is_running"), 1);
    let tests = store.find_tests_covering("is_running", 3).unwrap();
    assert!(tests.iter().any(|t| t.test == "test_direct"), "{tests:?}");
}

#[test]
fn go_method_keeps_its_callers() {
    let (store, _d) = indexed(&[(
        "runs.go",
        "package runs\n\ntype Runs struct{}\n\nfunc (r *Runs) IsRunning() bool { return true }\n\n\
         func Busy(reg *Runs) bool { return reg.IsRunning() }\n",
    )]);
    assert_eq!(caller_names(&store, "IsRunning"), vec!["Busy"]);
    assert_eq!(call_refs(&store, "IsRunning"), 1);
}
