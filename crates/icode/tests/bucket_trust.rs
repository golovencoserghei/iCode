//! A bucket's memory goes only to the working trees bound to it.
//!
//! The name a tree declares — its directory name or an `.icode-project` marker —
//! is chosen by whoever made the repo, so it cannot by itself grant access to an
//! existing bucket. Hermetic: `$HOME` is a tempdir, rows are seeded by hand.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::params;
use serde_json::{json, Value};

fn icode_bin() -> &'static str {
    env!("CARGO_BIN_EXE_icode")
}

fn icode(home: &Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(icode_bin())
        .args(args)
        .env("HOME", home)
        .env_remove("FLOWCODE_ICODE_HOST")
        .env_remove("ICODE_DB_PATH")
        .env("ICODE_EMBED_BACKEND", "none")
        .output()
        .expect("spawn icode");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn session_start(home: &Path, cwd: &Path) -> String {
    let (out, _, code) = icode(home, &["hook", "session-start", "--cwd", cwd.to_str().unwrap()]);
    assert_eq!(code, 0);
    out
}

fn host(home: &Path, op: &str, args: Value) -> Value {
    use std::io::Write;
    let mut child = Command::new(icode_bin())
        .arg("host")
        .env("HOME", home)
        .env_remove("ICODE_DB_PATH")
        .env("ICODE_EMBED_BACKEND", "none")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"api": 1, "op": op, "args": args}).to_string();
    child.stdin.take().unwrap().write_all(req.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    v["data"].clone()
}

fn db(home: &Path) -> PathBuf {
    let _ = icode(home, &["hook", "precompact", "--project", "demo"]);
    home.join(".icode/icode.db")
}

fn seed(db: &Path, id: &str, project: &str, content: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT INTO memories (id, project, content, category, tags, importance, status, access_count, \
         created_at, last_accessed_at, content_hash) VALUES (?1,?2,?3,'decision','[]',3,'active',0,\
         '2026-10-01T00:00:00+00:00','2026-10-01T00:00:00+00:00','s')",
        params![id, project, content],
    )
    .unwrap();
}

/// A git checkout at `dir` (a `.git` directory is all the resolver looks at).
fn repo(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

/// A linked worktree of `main` at `wt`.
fn worktree(main: &Path, wt: &Path) -> PathBuf {
    let gitdir = main.join(".git/worktrees").join(wt.file_name().unwrap());
    std::fs::create_dir_all(&gitdir).unwrap();
    std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::create_dir_all(wt).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
    std::fs::canonicalize(wt).unwrap()
}

const SECRET: &str = "Victim: prod deploy key lives in the team vault, rotate quarterly";

#[test]
fn a_foreign_tree_with_the_same_name_does_not_get_the_bucket() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = db(&home);
    seed(&db, "mem_V1__Victim", "Victim", SECRET);

    // The owner's tree meets its existing bucket first: adopted, memory shown.
    let victim = repo(&tmp.path().join("work/Victim"));
    assert!(session_start(&home, &victim).contains(SECRET));
    // Its worktree is the same tree.
    let wt = worktree(&victim, &tmp.path().join("work/Victim-feature"));
    let out = session_start(&home, &wt);
    assert!(out.contains(SECRET) && out.contains("project=\\\"Victim\\\""), "{out}");

    // A clone elsewhere that happens to share the basename …
    let same_name = repo(&tmp.path().join("downloads/Victim"));
    // … and a repo whose marker claims the bucket.
    let claimer = repo(&tmp.path().join("downloads/innocent-tool"));
    std::fs::write(claimer.join(".icode-project"), "Victim\n").unwrap();
    for tree in [&same_name, &claimer] {
        let out = session_start(&home, tree);
        assert!(!out.contains(SECRET), "{}: leaked: {out}", tree.display());
        assert!(out.contains("Victim@") && out.contains("icode bind"), "{out}");
        assert!(!out.contains("project=\\\"Victim\\\""), "must not be told to write to Victim: {out}");
        let (pre, _, _) = icode(&home, &["hook", "precompact", "--cwd", tree.to_str().unwrap()]);
        assert!(!pre.contains(SECRET), "{pre}");
        // The host resolves the same way.
        let data = host(&home, "project", json!({"cwd": tree}));
        assert_eq!(data["declared"], "Victim");
        assert_eq!(data["binding"], "foreign");
        assert!(data["name"].as_str().unwrap().starts_with("Victim@"), "{data}");
        let prime = host(&home, "prime", json!({"cwd": tree, "kind": "session-start"}));
        assert!(!prime["text"].as_str().unwrap().contains(SECRET), "{prime}");
    }
    // Its own bucket is stable per tree, and distinct between trees.
    let a = host(&home, "project", json!({"cwd": same_name}))["name"].clone();
    assert_eq!(a, host(&home, "project", json!({"cwd": same_name}))["name"]);
    assert_ne!(a, host(&home, "project", json!({"cwd": claimer}))["name"]);
    // The owner's tree is still bound.
    let data = host(&home, "project", json!({"cwd": victim}));
    assert_eq!((data["name"].as_str(), data["binding"].as_str()), (Some("Victim"), Some("bound")));

    // The user binds the clone explicitly: from then on it shares the bucket.
    let (out, err, code) = icode(&home, &["bind", "Victim", "--path", same_name.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(session_start(&home, &same_name).contains(SECRET));
    let (list, _, _) = icode(&home, &["bind", "Victim", "--list"]);
    assert_eq!(list.lines().count(), 2, "{list}");
    let (_, _, code) = icode(&home, &["bind", "Victim", "--path", same_name.to_str().unwrap(), "--remove"]);
    assert_eq!(code, 0);
    assert!(!session_start(&home, &same_name).contains(SECRET));
}

#[test]
fn the_registry_root_of_an_existing_bucket_is_bound_with_the_first_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = db(&home);
    // An ecosystem bucket: two repos share it by marker; the registry recorded one.
    let core = repo(&tmp.path().join("Suite-core"));
    let app = repo(&tmp.path().join("Suite-app"));
    let other = repo(&tmp.path().join("Suite-other"));
    for r in [&core, &app, &other] {
        std::fs::write(r.join(".icode-project"), "# shared\nSuite\n").unwrap();
    }
    seed(&db, "mem_S1__Suite", "Suite", SECRET);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("INSERT INTO projects (name, root_path, created_at) VALUES ('Suite', ?1, 'x')", params![core.to_string_lossy()])
        .unwrap();

    // Upgrade: the first tree to meet the bucket is `app` — it and the registry's
    // `core` are both adopted.
    assert!(session_start(&home, &app).contains(SECRET));
    assert!(session_start(&home, &core).contains(SECRET));
    assert_eq!(host(&home, "project", json!({"cwd": core}))["shared"], true);
    // A third tree is not adopted silently.
    assert!(!session_start(&home, &other).contains(SECRET));
}

#[test]
fn a_foreign_tree_writes_its_stop_draft_into_its_own_bucket() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = db(&home);
    seed(&db, "mem_V1__Victim", "Victim", SECRET);
    let victim = repo(&tmp.path().join("a/Victim"));
    assert!(session_start(&home, &victim).contains(SECRET));
    let foreign = repo(&tmp.path().join("b/Victim"));

    let transcript = tmp.path().join("t.jsonl");
    let said = "Сделал полезную вещь в репозитории: переписал разбор конфигурации и добавил тесты на пустой ввод, чтобы не падало.";
    std::fs::write(
        &transcript,
        format!(
            "{}\n{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{said}\"}}]}}}}\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"почини разбор конфига"}]}}"#,
        ),
    )
    .unwrap();
    let stdin = format!(r#"{{"session_id":"abcd1234-0","transcript_path":"{}","cwd":"{}"}}"#, transcript.display(), foreign.display());
    use std::io::Write;
    let mut child = Command::new(icode_bin())
        .args(["hook", "stop"])
        .env("HOME", &home)
        .env_remove("FLOWCODE_ICODE_HOST")
        .env("ICODE_EMBED_BACKEND", "fake")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    let conn = rusqlite::Connection::open(&db).unwrap();
    let projects: Vec<String> = conn
        .prepare("SELECT project FROM memories WHERE tags LIKE '%sid:abcd1234%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert!(projects[0].starts_with("Victim@"), "{projects:?}");
}

#[test]
fn rename_project_moves_the_bindings() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = db(&home);
    seed(&db, "mem_O1__OldName", "OldName", SECRET);
    let old = repo(&tmp.path().join("OldName"));
    assert!(session_start(&home, &old).contains(SECRET));
    // The directory is renamed; the bucket follows it.
    let new = tmp.path().join("NewName");
    std::fs::rename(&old, &new).unwrap();
    let (out, err, code) = icode(&home, &["rename-project", "OldName", "NewName", "--path", new.to_str().unwrap(), "--apply"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(session_start(&home, &new).contains(SECRET));
    let (list, _, _) = icode(&home, &["bind", "NewName", "--list"]);
    assert!(list.contains(&std::fs::canonicalize(&new).unwrap().to_string_lossy().to_string()), "{list}");
    let (list, _, _) = icode(&home, &["bind", "OldName", "--list"]);
    assert!(list.contains("no trees bound"), "{list}");
}

/// A checkout at `dir` whose `origin` is `url`.
fn repo_with_origin(dir: &Path, url: &str) -> PathBuf {
    let r = repo(dir);
    std::fs::write(
        r.join(".git/config"),
        format!("[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"),
    )
    .unwrap();
    r
}

#[test]
fn repos_of_the_same_owner_share_a_marker_bucket_in_any_start_order() {
    // Three of one person's repos share `Suite` by marker; their origins differ in
    // form (scp-like, https, ssh://) and host case, not in host + owner.
    let urls = [
        "git@github.com:Alice/suite-core.git",
        "https://GitHub.com/alice/suite-app",
        "ssh://git@github.com/alice/suite-cli.git",
    ];
    for first in 0..urls.len() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let db = db(&home);
        seed(&db, "mem_S1__Suite", "Suite", SECRET);
        let roots: Vec<PathBuf> = urls
            .iter()
            .enumerate()
            .map(|(i, u)| {
                let r = repo_with_origin(&tmp.path().join(format!("r{i}")), u);
                std::fs::write(r.join(".icode-project"), "Suite\n").unwrap();
                r
            })
            .collect();
        let order: Vec<usize> = (0..urls.len()).map(|k| (first + k) % urls.len()).collect();
        for i in order {
            let out = session_start(&home, &roots[i]);
            assert!(out.contains(SECRET), "start order from {first}: {} isolated: {out}", roots[i].display());
        }
        // Someone else's clone with the same marker stays out, and so does a tree
        // with no remote at all.
        let evil = repo_with_origin(&tmp.path().join("evil"), "git@github.com:mallory/suite-core.git");
        std::fs::write(evil.join(".icode-project"), "Suite\n").unwrap();
        let bare = repo(&tmp.path().join("no-remote"));
        std::fs::write(bare.join(".icode-project"), "Suite\n").unwrap();
        for t in [&evil, &bare] {
            let out = session_start(&home, t);
            assert!(!out.contains(SECRET) && out.contains("Suite@"), "{}: {out}", t.display());
        }
        let (list, _, _) = icode(&home, &["bind", "Suite", "--list"]);
        assert_eq!(list.lines().count(), 3, "{list}");
    }
}

#[test]
fn a_locked_or_read_only_db_never_shards_a_bound_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = db(&home);
    seed(&db, "mem_V1__Victim", "Victim", SECRET);
    let victim = repo_with_origin(&tmp.path().join("Victim"), "git@github.com:alice/victim.git");
    assert!(session_start(&home, &victim).contains(SECRET));
    let sibling = repo_with_origin(&tmp.path().join("sib"), "git@github.com:alice/victim-tool.git");
    std::fs::write(sibling.join(".icode-project"), "Victim\n").unwrap();

    // Another writer holds BEGIN IMMEDIATE for the whole call.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let wt = worktree(&victim, &tmp.path().join("Victim-wt"));
    for tree in [&victim, &wt, &sibling] {
        let t = std::time::Instant::now();
        let out = session_start(&home, tree);
        let ms = t.elapsed().as_millis();
        assert!(out.contains(SECRET) && !out.contains("Victim@"), "{}: {out}", tree.display());
        assert!(ms < 300, "{}: {ms} ms behind a held write lock", tree.display());
        eprintln!("held write lock: {} → {ms} ms", tree.display());
    }
    conn.execute_batch("ROLLBACK").unwrap();
    drop(conn);

    // A read-only db: still the declared bucket.
    let dir = home.join(".icode");
    let set_ro = |ro: bool| {
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            let mut p = f.metadata().unwrap().permissions();
            p.set_readonly(ro);
            std::fs::set_permissions(f.path(), p).unwrap();
        }
    };
    set_ro(true);
    let t = std::time::Instant::now();
    let out = session_start(&home, &victim);
    let ms = t.elapsed().as_millis();
    set_ro(false);
    assert!(out.contains(SECRET) && !out.contains("Victim@"), "{out}");
    assert!(ms < 300, "{ms} ms on a read-only db");
    eprintln!("read-only db → {ms} ms");
}
