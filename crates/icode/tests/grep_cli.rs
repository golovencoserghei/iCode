//! Bin-level tests for the grep-shaped commands (`callers`, `def`, `refs`,
//! `impact`, `find`): a real temp Python project indexed by the real binary, then
//! the exact stdout line by line, the test-hiding footer and the exit codes.

use std::path::{Path, PathBuf};
use std::process::Command;

fn icode_bin() -> &'static str {
    env!("CARGO_BIN_EXE_icode")
}

const BILLING: &str = "def compute_total(items, tax):\n    subtotal = sum(items)\n    \
    taxed = apply_tax(subtotal, tax)\n    return round(taxed, 2)\n\n\n\
    def apply_tax(amount, tax):\n    return amount * (1 + tax)\n";
const API: &str = "from billing import compute_total\n\n\ndef checkout(cart):\n    \
    return compute_total(cart, 0.2)\n\n\ndef preview(cart):\n    return compute_total(cart, 0.0)\n";
const MODELS: &str = "class Invoice:\n    def save(self):\n        return 1\n\n\n\
    class Receipt:\n    def save(self):\n        return 2\n\n\ndef persist(doc):\n    return doc.save()\n";
const TEST: &str = "from billing import compute_total\n\n\ndef test_total():\n    \
    assert compute_total([1], 0) == 1\n";

/// (tempdir = fake HOME, project root). Indexed with a private HOME and central db.
fn indexed_project() -> (tempfile::TempDir, PathBuf) {
    let td = tempfile::tempdir().unwrap();
    let proj = td.path().join("proj");
    for d in [".git", "src", "tests"] {
        std::fs::create_dir_all(proj.join(d)).unwrap();
    }
    std::fs::write(proj.join("src/billing.py"), BILLING).unwrap();
    std::fs::write(proj.join("src/api.py"), API).unwrap();
    std::fs::write(proj.join("src/models.py"), MODELS).unwrap();
    std::fs::write(proj.join("tests/test_billing.py"), TEST).unwrap();
    let out = Command::new(icode_bin())
        .arg("index")
        .arg(&proj)
        .env("HOME", td.path())
        .env("ICODE_DB_PATH", td.path().join("central.db"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (td, proj)
}

/// Run `icode <args>` in `cwd` with a private HOME → (stdout, stderr, exit code).
fn icode(home: &Path, cwd: &Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(icode_bin())
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("ICODE_DB_PATH")
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn lines(s: &str) -> Vec<&str> {
    s.lines().collect()
}

#[test]
fn grep_commands_answer_in_grep_shape() {
    let (home, proj) = indexed_project();
    let h = home.path();
    // SQLite may add the `-shm`/`-wal` side files a WAL reader needs; the db
    // itself and every other file must stay as they were.
    let index_files = |p: &Path| {
        let mut v: Vec<(String, u64, Option<std::time::SystemTime>)> =
            std::fs::read_dir(p.join(".icode"))
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| {
                    !e.file_name().to_string_lossy().ends_with("-shm")
                        && !e.file_name().to_string_lossy().ends_with("-wal")
                })
                .map(|e| {
                    let m = e.metadata().unwrap();
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        m.len(),
                        m.modified().ok(),
                    )
                })
                .collect();
        v.sort();
        v
    };
    let before = index_files(&proj);

    // callers: relative paths, the source line, the calling function; tests hidden.
    let (out, err, code) = icode(h, &proj, &["callers", "compute_total"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(
        lines(&out),
        [
            "src/api.py:5: return compute_total(cart, 0.2)  # in checkout",
            "src/api.py:9: return compute_total(cart, 0.0)  # in preview",
            "(+1 in tests, --tests to show)",
        ]
    );
    // From a subdirectory the root is still found (git top with an index).
    let (sub, _, code) = icode(h, &proj.join("src"), &["callers", "compute_total"]);
    assert_eq!((code, sub.as_str()), (0, out.as_str()));

    let (out, _, code) = icode(h, &proj, &["callers", "compute_total", "--tests"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out),
        [
            "src/api.py:5: return compute_total(cart, 0.2)  # in checkout",
            "src/api.py:9: return compute_total(cart, 0.0)  # in preview",
            "tests/test_billing.py:5: assert compute_total([1], 0) == 1  # in test_total",
        ]
    );

    // Ambiguous name: one header per definition, unresolved receivers last, marked ` ?`.
    let (out, _, code) = icode(h, &proj, &["callers", "save"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out),
        [
            "== Invoice.save (src/models.py:2)",
            "== Receipt.save (src/models.py:7)",
            "== receiver not resolved (any of the above)",
            "src/models.py:12: return doc.save()  # in persist ?",
        ]
    );

    // def: signature line + three body lines.
    let (out, _, code) = icode(h, &proj, &["def", "compute_total"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out),
        [
            "src/billing.py:1: def compute_total(items, tax):",
            "    subtotal = sum(items)",
            "    taxed = apply_tax(subtotal, tax)",
            "    return round(taxed, 2)",
        ]
    );

    // refs: every use, tagged; tests hidden then shown.
    let (out, _, code) = icode(h, &proj, &["refs", "compute_total"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out),
        [
            "src/billing.py:1: def compute_total(items, tax):  def",
            "src/api.py:5: return compute_total(cart, 0.2)  call",
            "src/api.py:9: return compute_total(cart, 0.0)  call",
            "src/api.py:1: from billing import compute_total  import",
            "(+2 in tests, --tests to show)",
        ]
    );
    let (out, _, _) = icode(h, &proj, &["refs", "compute_total", "--tests"]);
    assert!(
        out.contains("tests/test_billing.py:5: assert compute_total([1], 0) == 1  call\n"),
        "{out}"
    );
    assert!(
        out.contains("tests/test_billing.py:1: from billing import compute_total  import\n"),
        "{out}"
    );

    // impact: outside callers per symbol, then the tests that reach the file.
    let (out, _, code) = icode(h, &proj, &["impact", "src/billing.py"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out),
        [
            "== compute_total (src/billing.py:1)",
            "src/api.py:5: return compute_total(cart, 0.2)  # in checkout",
            "src/api.py:9: return compute_total(cart, 0.0)  # in preview",
            "tests: tests/test_billing.py::test_total",
            "(+1 call sites in tests, --tests to show)",
        ]
    );
    // A caller inside the changed set is not impact.
    let (out, _, _) = icode(h, &proj, &["impact", "src/billing.py", "src/api.py"]);
    assert!(!out.contains("src/api.py:5"), "{out}");

    // find: lexical over names, `path:line: kind name(params)`.
    let (out, _, code) = icode(h, &proj, &["find", "compute"]);
    assert_eq!(code, 0);
    assert_eq!(
        lines(&out)[0],
        "src/billing.py:1: function compute_total(items, tax)"
    );

    // Line limit.
    let (out, _, _) = icode(
        h,
        &proj,
        &["callers", "compute_total", "--tests", "--limit", "1"],
    );
    assert_eq!(
        lines(&out),
        [
            "src/api.py:5: return compute_total(cart, 0.2)  # in checkout",
            "… +2 more (--limit N)"
        ]
    );

    // No JSON, no absolute paths, anywhere.
    for args in [
        &["callers", "save"][..],
        &["refs", "compute_total"],
        &["impact", "src/billing.py"],
        &["def", "save"],
    ] {
        let (out, _, _) = icode(h, &proj, args);
        assert!(!out.contains(&*proj.to_string_lossy()), "{args:?}: {out}");
        assert!(!out.trim_start().starts_with('{'), "{args:?}: {out}");
    }

    // Read-only: the index dir is untouched and no central db appears under HOME.
    assert_eq!(index_files(&proj), before);
    assert!(
        !h.join(".icode").exists(),
        "a grep command created ~/.icode"
    );
}

#[test]
fn unknown_names_and_missing_index_exit_with_one_line() {
    let (home, proj) = indexed_project();
    let h = home.path();

    let (out, err, code) = icode(h, &proj, &["callers", "nope"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(
        err,
        "icode: no definition named nope in the index (try: icode find nope)\n"
    );
    for cmd in ["def", "refs"] {
        let (_, err, code) = icode(h, &proj, &[cmd, "nope"]);
        assert_eq!(code, 1, "{cmd}");
        assert!(
            err.starts_with("icode: no definition named nope"),
            "{cmd}: {err}"
        );
    }
    let (_, _, code) = icode(h, &proj, &["find", "zzzqqq"]);
    assert_eq!(code, 1);
    let (_, err, code) = icode(h, &proj, &["impact", "src/missing.py"]);
    assert_eq!(code, 1);
    assert!(err.contains("src/missing.py is not in the index"), "{err}");

    // A repo with no index: exit 2, one line, whatever the command.
    let bare = h.join("bare");
    std::fs::create_dir_all(bare.join(".git")).unwrap();
    for args in [
        &["callers", "x"][..],
        &["def", "x"],
        &["refs", "x"],
        &["impact", "a.py"],
        &["find", "x"],
    ] {
        let (out, err, code) = icode(h, &bare, args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
        assert_eq!(
            err, "icode: no index here; run: icode index .\n",
            "{args:?}"
        );
    }
    // `--root` points elsewhere explicitly.
    let (out, _, code) = icode(
        h,
        &bare,
        &[
            "callers",
            "compute_total",
            "--root",
            &proj.to_string_lossy(),
        ],
    );
    assert_eq!(code, 0);
    assert!(out.starts_with("src/api.py:5: "), "{out}");
}

#[test]
fn help_lists_the_grep_commands_first() {
    let out = Command::new(icode_bin()).arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    let cmds: Vec<&str> = help
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take(5)
        .map(|l| l.split_whitespace().next().unwrap_or(""))
        .collect();
    assert_eq!(cmds, ["callers", "def", "refs", "impact", "find"]);
    assert!(
        help.lines()
            .take(12)
            .filter(|l| l.contains("Like grep"))
            .count()
            >= 5,
        "{help}"
    );
}
