//! Bin-level test for `icode hook pre-tool`: a real temp project, indexed by the
//! real binary, then PreToolUse payloads on stdin exactly as Claude Code sends
//! them. Checks the hint, the silences, the cap and that stderr stays empty.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn icode_bin() -> &'static str {
    env!("CARGO_BIN_EXE_icode")
}

/// A two-file Python project with a git marker, indexed with a private HOME and
/// central db so nothing outside the tempdir is touched.
fn indexed_project() -> tempfile::TempDir {
    let td = tempfile::tempdir().unwrap();
    let proj = td.path().join("proj");
    std::fs::create_dir_all(proj.join(".git")).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(
        proj.join("src/billing.py"),
        "def compute_invoice_total(items, tax):\n    return apply_tax(sum(items), tax)\n\n\
         def apply_tax(amount, tax):\n    return amount * (1 + tax)\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("src/api.py"),
        "from billing import compute_invoice_total\n\ndef checkout(cart):\n    \
         return compute_invoice_total(cart, 0.2)\n\ndef preview(cart):\n    \
         return compute_invoice_total(cart, 0.0)\n",
    )
    .unwrap();
    let out = Command::new(icode_bin())
        .args(["index"])
        .arg(&proj)
        .env("HOME", td.path())
        .env("ICODE_DB_PATH", td.path().join("central.db"))
        .output()
        .unwrap();
    assert!(out.status.success(), "index failed: {}", String::from_utf8_lossy(&out.stderr));
    td
}

/// Run the hook with `payload` on stdin → (stdout, stderr, exit code).
fn pre_tool(home: &Path, payload: &str, cap: Option<&str>) -> (String, String, i32) {
    let mut cmd = Command::new(icode_bin());
    cmd.args(["hook", "pre-tool"])
        .env("HOME", home)
        .env("ICODE_HOOK_STATE_DIR", home.join("state"))
        .env_remove("ICODE_HOOK_HINT_CAP")
        .env_remove("ICODE_HOOK_STRICT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(c) = cap {
        cmd.env("ICODE_HOOK_HINT_CAP", c);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn grep_payload(session: &str, cwd: &Path, pattern: &str) -> String {
    serde_json::json!({
        "session_id": session,
        "cwd": cwd,
        "hook_event_name": "PreToolUse",
        "tool_name": "Grep",
        "tool_input": {"pattern": pattern, "output_mode": "content"}
    })
    .to_string()
}

#[test]
fn grep_for_a_symbol_gets_the_graph_answer() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    let (out, err, code) = pre_tool(td.path(), &grep_payload("s1", &proj, "def compute_invoice_total"), None);
    assert_eq!(code, 0);
    assert!(err.is_empty(), "stderr must stay empty: {err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect("valid JSON");
    let h = &v["hookSpecificOutput"];
    assert_eq!(h["hookEventName"], "PreToolUse");
    // Never blocks: no permission decision at all.
    assert!(h.get("permissionDecision").is_none());
    let ctx = h["additionalContext"].as_str().unwrap();
    assert!(ctx.contains("defined: src/billing.py:1"), "{ctx}");
    assert!(ctx.contains("indexed call edges: 2"), "{ctx}");
    assert!(ctx.contains("src/api.py:4 in checkout"), "{ctx}");
    assert!(ctx.ends_with("run: icode callers compute_invoice_total"), "{ctx}");

    // Same symbol again in the session → silence.
    let (again, _, _) = pre_tool(td.path(), &grep_payload("s1", &proj, "compute_invoice_total("), None);
    assert!(again.is_empty(), "repeat must be silent: {again}");
}

#[test]
fn bash_greps_are_answered_filters_are_not() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    let bash = |cmd: &str| {
        serde_json::json!({"session_id": "s2", "cwd": td.path(), "tool_name": "Bash", "tool_input": {"command": cmd}})
            .to_string()
    };
    // A grep that filters another command's output is not a code search.
    let (filter, _, _) = pre_tool(td.path(), &bash("cat proj/src/billing.py | grep apply_tax"), None);
    assert!(filter.is_empty(), "{filter}");
    // `cd` into the project, a plain-name alternation, output piped to head.
    let cmd = format!("cd {} && grep -rn 'apply_tax\\|checkout' src 2>/dev/null | head -20", proj.display());
    let (out, err, code) = pre_tool(td.path(), &bash(&cmd), None);
    assert_eq!(code, 0);
    assert!(err.is_empty());
    assert!(out.contains("`apply_tax` defined: src/billing.py:4"), "{out}");
    assert!(out.contains("`checkout` defined: src/api.py:3"), "{out}");
}

#[test]
fn silent_without_index_symbol_or_identifier() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    for (cwd, pattern) in [
        (proj.as_path(), "no_such_symbol_here"),
        (proj.as_path(), "apply.*tax"),
        (proj.as_path(), "total amount"),
        (td.path(), "apply_tax"), // not an indexed tree
    ] {
        let (out, err, code) = pre_tool(td.path(), &grep_payload("s3", cwd, pattern), None);
        assert_eq!((out.as_str(), err.as_str(), code), ("", "", 0), "pattern {pattern:?}");
    }
    // Not a search tool / garbage stdin.
    for payload in [
        r#"{"session_id":"s3","tool_name":"Read","tool_input":{"file_path":"/x"}}"#,
        "not json",
        "",
    ] {
        let (out, err, code) = pre_tool(td.path(), payload, None);
        assert_eq!((out.as_str(), err.as_str(), code), ("", "", 0));
    }
    // The hook never created an index where there was none.
    assert!(!td.path().join(".icode").join("index.db").exists());
}

#[test]
fn cap_limits_hints_per_session() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    let (a, _, _) = pre_tool(td.path(), &grep_payload("s4", &proj, "apply_tax"), Some("1"));
    assert!(!a.is_empty());
    let (b, _, _) = pre_tool(td.path(), &grep_payload("s4", &proj, "checkout"), Some("1"));
    assert!(b.is_empty(), "cap of 1 spent");
    let (c, _, _) = pre_tool(td.path(), &grep_payload("s5", &proj, "checkout"), Some("0"));
    assert!(c.is_empty(), "cap 0 disables");
}

// ───────────────────────────── strict mode ─────────────────────────────

/// Run `icode hook <args…>` with `payload` on stdin and extra `env` → (stdout, stderr, code).
fn hook(home: &Path, args: &[&str], env: &[(&str, &str)], payload: &str) -> (String, String, i32) {
    let mut cmd = Command::new(icode_bin());
    cmd.arg("hook")
        .args(args)
        .env("HOME", home)
        .env("ICODE_HOOK_STATE_DIR", home.join("state"))
        .env_remove("ICODE_HOOK_HINT_CAP")
        .env_remove("ICODE_HOOK_STRICT")
        .env_remove("ICODE_HOOK_STRICT_WINDOW_MIN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

fn strict(home: &Path, payload: &str) -> (String, String, i32) {
    hook(home, &["pre-tool", "--strict"], &[], payload)
}

fn decision(out: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
    v["hookSpecificOutput"]["permissionDecision"].as_str().map(str::to_string)
}

fn mark_used(home: &Path, session: &str, tool: &str) {
    let payload = serde_json::json!({
        "session_id": session, "hook_event_name": "PostToolUse", "tool_name": tool,
        "tool_input": {"query": "x"}, "tool_response": [{"type": "text", "text": "[]"}]
    })
    .to_string();
    let (out, err, code) = hook(home, &["mark-used"], &[], &payload);
    assert_eq!((out.as_str(), err.as_str(), code), ("", "", 0));
}

fn bash_payload(session: &str, cwd: &Path, cmd: &str) -> String {
    serde_json::json!({"session_id": session, "cwd": cwd, "tool_name": "Bash", "tool_input": {"command": cmd}})
        .to_string()
}

#[test]
fn strict_denies_a_symbol_grep_with_the_icode_call_and_the_hint() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    let (out, err, code) = strict(td.path(), &grep_payload("k1", &proj, "def compute_invoice_total"));
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect("valid JSON");
    let h = &v["hookSpecificOutput"];
    assert_eq!(h["hookEventName"], "PreToolUse");
    assert_eq!(h["permissionDecision"], "deny");
    let reason = h["permissionDecisionReason"].as_str().unwrap();
    assert!(reason.contains("mcp__icode__symbol op=callers name=compute_invoice_total"), "{reason}");
    assert!(reason.contains("defined: src/billing.py:1"), "{reason}");
    assert!(reason.contains("src/api.py:4 in checkout"), "{reason}");
    assert!(reason.contains("work again"), "{reason}");

    // Bash greps and Glob are gated too; a phrase gets a cleaned search query.
    let (b, _, _) = strict(td.path(), &bash_payload("k1b", &proj, "grep -rn 'total.*amount' src | head"));
    assert_eq!(decision(&b).as_deref(), Some("deny"), "{b}");
    assert!(b.contains("mcp__icode__search query=\\\"total amount\\\""), "{b}");
    let glob = serde_json::json!({"session_id": "k1c", "cwd": proj, "tool_name": "Glob", "tool_input": {"pattern": "**/billing*.py"}})
        .to_string();
    let (g, _, _) = strict(td.path(), &glob);
    assert_eq!(decision(&g).as_deref(), Some("deny"), "{g}");
    assert!(g.contains("mcp__icode__file op=list"), "{g}");
}

#[test]
fn strict_never_gates_reads_edits_or_other_bash() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    for payload in [
        bash_payload("k2", &proj, "cargo test"),
        bash_payload("k2", &proj, "cat src/billing.py | grep apply_tax"),
        bash_payload("k2", &proj, "git log --oneline | grep fix"),
        serde_json::json!({"session_id": "k2", "cwd": proj, "tool_name": "Read", "tool_input": {"file_path": proj.join("src/api.py")}}).to_string(),
        serde_json::json!({"session_id": "k2", "cwd": proj, "tool_name": "Edit", "tool_input": {"file_path": "src/api.py", "old_string": "a", "new_string": "b"}}).to_string(),
        serde_json::json!({"session_id": "k2", "cwd": proj, "tool_name": "Write", "tool_input": {"file_path": "x.py", "content": "grep"}}).to_string(),
    ] {
        let (out, err, code) = strict(td.path(), &payload);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(decision(&out), None, "{payload} → {out}");
    }
}

#[test]
fn strict_icode_call_reopens_grep_and_only_icode_counts() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    let (a, _, _) = strict(td.path(), &grep_payload("k3", &proj, "apply_tax"));
    assert_eq!(decision(&a).as_deref(), Some("deny"));
    // A Read does not count as using iCode.
    mark_used(td.path(), "k3", "Read");
    let (b, _, _) = strict(td.path(), &grep_payload("k3", &proj, "apply_tax"));
    assert_eq!(decision(&b).as_deref(), Some("deny"));
    // One iCode MCP call → the grep runs (with the soft hint, if any).
    mark_used(td.path(), "k3", "mcp__icode__symbol");
    let (c, err, code) = strict(td.path(), &grep_payload("k3", &proj, "apply_tax"));
    assert_eq!((decision(&c), err.as_str(), code), (None, "", 0), "{c}");
    // Another session is still gated.
    let (d, _, _) = strict(td.path(), &grep_payload("k3-other", &proj, "apply_tax"));
    assert_eq!(decision(&d).as_deref(), Some("deny"));
    // A zero-minute window: the earlier call no longer counts.
    let (e, _, _) = hook(
        td.path(),
        &["pre-tool", "--strict"],
        &[("ICODE_HOOK_STRICT_WINDOW_MIN", "0")],
        &grep_payload("k3", &proj, "apply_tax"),
    );
    assert_eq!(decision(&e).as_deref(), Some("deny"));
}

#[test]
fn strict_lets_searches_through_after_three_refusals() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    for i in 0..3 {
        let (out, _, _) = strict(td.path(), &grep_payload("k4", &proj, "checkout"));
        assert_eq!(decision(&out).as_deref(), Some("deny"), "refusal {i}");
    }
    let (out, err, code) = strict(td.path(), &grep_payload("k4", &proj, "checkout"));
    assert_eq!((err.as_str(), code), ("", 0));
    assert_eq!(decision(&out), None, "{out}");
    assert!(out.contains("3 searches in a row were refused"), "{out}");
    // An iCode call resets the count: the next gap is gated again.
    mark_used(td.path(), "k4", "mcp__icode__search");
    let (ok, _, _) = strict(td.path(), &grep_payload("k4", &proj, "checkout"));
    assert_eq!(decision(&ok), None);
}

#[test]
fn strict_fails_open() {
    let td = indexed_project();
    let proj = td.path().join("proj");
    // No index for the searched tree (the temp root itself is not indexed).
    let (a, _, _) = strict(td.path(), &grep_payload("k5", td.path(), "apply_tax"));
    assert_eq!(decision(&a), None, "{a}");
    // A path outside the index, from inside the project.
    let (b, _, _) = strict(td.path(), &bash_payload("k5", &proj, &format!("grep -rn apply_tax {}", td.path().display())));
    assert_eq!(decision(&b), None, "{b}");
    // No session id → no ledger → no gate.
    let (c, _, _) = strict(td.path(), &grep_payload("", &proj, "apply_tax"));
    assert_eq!(decision(&c), None, "{c}");
    // Unwritable state → allow.
    let file = td.path().join("state-is-a-file");
    std::fs::write(&file, "x").unwrap();
    let mut cmd = Command::new(icode_bin());
    cmd.args(["hook", "pre-tool", "--strict"])
        .env("HOME", td.path())
        .env("ICODE_HOOK_STATE_DIR", &file)
        .env_remove("ICODE_HOOK_STRICT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(grep_payload("k5", &proj, "apply_tax").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(decision(&String::from_utf8_lossy(&out.stdout)), None);
    // Garbage stdin, empty stdin.
    for p in ["not json", ""] {
        let (o, e, code) = strict(td.path(), p);
        assert_eq!((o.as_str(), e.as_str(), code), ("", "", 0));
    }
    // ICODE_HOOK_STRICT=0 overrides the flag; =1 turns it on without the flag.
    let (d, _, _) =
        hook(td.path(), &["pre-tool", "--strict"], &[("ICODE_HOOK_STRICT", "0")], &grep_payload("k6", &proj, "apply_tax"));
    assert_eq!(decision(&d), None, "{d}");
    let (e, _, _) = hook(td.path(), &["pre-tool"], &[("ICODE_HOOK_STRICT", "1")], &grep_payload("k7", &proj, "apply_tax"));
    assert_eq!(decision(&e).as_deref(), Some("deny"), "{e}");
    // Soft mode (no flag, no env) never denies.
    let (f, _, _) = pre_tool(td.path(), &grep_payload("k8", &proj, "apply_tax"), None);
    assert_eq!(decision(&f), None);
}

#[test]
fn config_strict_wires_both_hooks() {
    let out = Command::new(icode_bin()).args(["hook", "config", "--strict"]).output().unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let pre = &v["hooks"]["PreToolUse"][0];
    assert_eq!(pre["matcher"], "Grep|Glob|Bash");
    assert!(pre["hooks"][0]["command"].as_str().unwrap().contains("hook pre-tool --strict"));
    let post = v["hooks"]["PostToolUse"].as_array().unwrap();
    assert!(post
        .iter()
        .any(|p| p["matcher"] == "mcp__icode__.*" && p["hooks"][0]["command"].as_str().unwrap().contains("hook mark-used")));
    let soft = Command::new(icode_bin()).args(["hook", "config"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&soft.stdout).unwrap();
    assert!(!v["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().contains("--strict"));
}
