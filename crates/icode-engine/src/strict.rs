//! Strict graph-first mode for the `PreToolUse` hook.
//!
//! The soft hint ([`crate::pretool`]) never blocks. Measured on Sonnet, that is
//! not enough: across 190 runs the agent never once called an iCode MCP tool on
//! its own, even with a "MUST" in the system prompt — it greps, reads the hint,
//! and greps again. Strict mode turns the hint into a gate, opt-in only:
//!
//! * a code search (`Grep`, `Glob`, or a Bash command whose segment starts with
//!   `grep`/`rg`/`ag`/`ack`/`find`/`fd`/`git grep`) in an INDEXED project is
//!   denied while the session has not called any `mcp__icode__*` tool in the last
//!   N minutes ([`strict_window_secs`]);
//! * the denial names the exact iCode call that answers the search, so the next
//!   turn has something concrete to do;
//! * one iCode call (recorded by `icode hook mark-used`, a PostToolUse hook)
//!   reopens grep for the window — grep stays the way to VERIFY a graph answer;
//! * after [`STRICT_DENY_LIMIT`] denials in a row without an iCode call the gate
//!   lets searches through with a warning, so an agent without the MCP server (or
//!   one that refuses) is slowed down, never stuck.
//!
//! Everything fails OPEN: no session id, no state dir, an I/O error, no index →
//! the search runs. A gate that cannot record its own denials cannot keep its
//! loop limit, so it does not deny.

use std::path::{Path, PathBuf};

use crate::pretool::{search_calls_in_command, shell_segments, symbols_from_pattern, PreToolInput, GLOB_MARK};

/// Consecutive denials (without an iCode call) after which searches pass again.
pub const STRICT_DENY_LIMIT: u32 = 3;
/// Default window, in minutes, during which one iCode call keeps grep open.
pub const DEFAULT_STRICT_WINDOW_MIN: u64 = 30;

/// Is strict mode on? `ICODE_HOOK_STRICT` wins over the `--strict` flag in both
/// directions (`0`/`false`/`off`/`no` turns it off even with the flag); any other
/// value — or none — leaves the flag in charge.
pub fn strict_enabled(flag: bool) -> bool {
    match std::env::var("ICODE_HOOK_STRICT").ok().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "0" | "false" | "off" | "no") => false,
        Some(v) if matches!(v.as_str(), "1" | "true" | "on" | "yes") => true,
        _ => flag,
    }
}

/// The window from `ICODE_HOOK_STRICT_WINDOW_MIN` (minutes), else
/// [`DEFAULT_STRICT_WINDOW_MIN`], in seconds.
pub fn strict_window_secs() -> u64 {
    std::env::var("ICODE_HOOK_STRICT_WINDOW_MIN")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STRICT_WINDOW_MIN)
        .saturating_mul(60)
}

// ───────────────────────────── what is a search ─────────────────────────────

/// One search command found in a Bash line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSearch {
    /// `grep`, `rg`, `find`, `git grep`, …
    pub program: String,
    /// The words after the program.
    pub args: Vec<String>,
    /// Directory a preceding `cd DIR &&` moved to (as written). `None` = cwd.
    pub dir: Option<String>,
}

/// Programs that search a tree. `git grep` is matched separately.
const SEARCH_PROGRAMS: &[&str] = &["grep", "egrep", "fgrep", "rg", "ag", "ack", "ack-grep", "find", "fd", "fdfind"];
/// Wrappers that run the next word as the command.
const WRAPPERS: &[&str] = &["command", "env", "nice", "time", "exec", "nohup", "stdbuf"];

/// Strip `VAR=value` prefixes and wrappers (`env`, `nice`, `timeout 5`, …) off a
/// pipeline stage, leaving the real command's words.
fn command_words(words: &[String]) -> &[String] {
    let mut w = words;
    loop {
        let Some(first) = w.first() else { return w };
        let is_assign = first
            .split_once('=')
            .is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if is_assign || WRAPPERS.contains(&first.as_str()) {
            w = &w[1..];
            // Options of the wrapper (`nice -n 10`, `env -i`): skip `-x` words and a
            // numeric value after them.
            while let Some(f) = w.first() {
                if f.starts_with('-') || f.chars().all(|c| c.is_ascii_digit()) && !f.is_empty() {
                    w = &w[1..];
                } else {
                    break;
                }
            }
            continue;
        }
        if first == "timeout" {
            w = &w[1..];
            while let Some(f) = w.first() {
                // options, then the duration (`5`, `10s`, `1.5m`)
                if f.starts_with('-') || f.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    w = &w[1..];
                } else {
                    break;
                }
            }
            continue;
        }
        return w;
    }
}

/// Every search command in a Bash line, in order. A segment counts when its FIRST
/// pipeline stage is a search program: `cat f | grep x` or `ps aux | grep x`
/// filters another command's output and is not a code search. Unlike the hint
/// parser this does not need to UNDERSTAND the search — `grep -rn "$X" .` is still
/// a grep — so poisoned segments count too.
pub fn shell_searches(cmd: &str) -> Vec<ShellSearch> {
    let mut out = Vec::new();
    let mut dir: Option<String> = None;
    for seg in shell_segments(cmd) {
        let first = command_words(&seg.stages[0]);
        let Some(prog) = first.first() else { continue };
        if prog == "cd" {
            match (seg.poisoned, first) {
                (false, [_, d]) if !d.starts_with('-') && !d.starts_with(GLOB_MARK) => {
                    dir = Some(match &dir {
                        Some(prev) if !d.starts_with('/') => format!("{prev}/{d}"),
                        _ => d.clone(),
                    });
                }
                // A `cd` we cannot follow: later relative paths are unknown, so
                // the searches after it are judged from the payload cwd.
                _ => dir = None,
            }
            continue;
        }
        let base = prog.rsplit('/').next().unwrap_or(prog);
        if base == "git" {
            // `git [-C dir] [-c k=v] grep …`
            let mut i = 1;
            while i < first.len() && first[i].starts_with('-') {
                i += if matches!(first[i].as_str(), "-C" | "-c") { 2 } else { 1 };
            }
            if first.get(i).map(String::as_str) == Some("grep") {
                out.push(ShellSearch { program: "git grep".into(), args: first[i + 1..].to_vec(), dir: dir.clone() });
            }
            continue;
        }
        if SEARCH_PROGRAMS.contains(&base) {
            out.push(ShellSearch { program: base.to_string(), args: first[1..].to_vec(), dir: dir.clone() });
        }
    }
    out
}

/// Is this Bash command a code search (see [`shell_searches`])?
pub fn is_search_command(cmd: &str) -> bool {
    !shell_searches(cmd).is_empty()
}

/// The kind of search a tool call is, for strict mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeSearch {
    /// Content search (`Grep`, `grep`, `rg`, …) with its pattern when known.
    Content { pattern: Option<String> },
    /// File-name search (`Glob`, `find`, `fd`) with its name pattern when known.
    Files { pattern: Option<String> },
}

impl PreToolInput {
    /// The search this call performs, if it is one strict mode gates: `Grep`,
    /// `Glob`, or a searching Bash command. Read/Edit/Write and every other Bash
    /// command → `None`, always.
    pub fn code_search(&self) -> Option<CodeSearch> {
        let field = |k: &str| {
            self.tool_input
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty())
                .map(str::to_string)
        };
        match self.tool_name.as_str() {
            "Grep" => Some(CodeSearch::Content { pattern: field("pattern") }),
            "Glob" => Some(CodeSearch::Files { pattern: field("pattern") }),
            "Bash" => {
                let cmd = field("command")?;
                let searches = shell_searches(&cmd);
                let first = searches.first()?;
                if matches!(first.program.as_str(), "find" | "fd" | "fdfind") {
                    let pattern = name_arg(first);
                    return Some(CodeSearch::Files { pattern });
                }
                let pattern = search_calls_in_command(&cmd).into_iter().next().map(|c| c.pattern).or_else(|| {
                    // A grep the hint parser does not understand: its first
                    // non-option word is the best guess at the pattern.
                    first
                        .args
                        .iter()
                        .find(|a| !a.starts_with('-'))
                        .map(|a| a.trim_start_matches(GLOB_MARK).to_string())
                });
                Some(CodeSearch::Content { pattern })
            }
            _ => None,
        }
    }

    /// Where the search runs, as written (relative to the payload cwd), for the
    /// "is this project indexed" check. Words that do not exist on disk are
    /// dropped later, so a pattern mistaken for a path does no harm.
    pub fn search_paths(&self) -> Vec<(Option<String>, String)> {
        match self.tool_name.as_str() {
            "Grep" | "Glob" => self
                .tool_input
                .get("path")
                .and_then(|p| p.as_str())
                .filter(|p| !p.trim().is_empty())
                .map(|p| vec![(None, p.to_string())])
                .unwrap_or_default(),
            "Bash" => {
                let cmd = self.tool_input.get("command").and_then(|c| c.as_str()).unwrap_or("");
                let mut out = Vec::new();
                for s in shell_searches(cmd) {
                    let words: Vec<&String> =
                        s.args.iter().filter(|a| !a.starts_with('-') && !a.starts_with(GLOB_MARK)).collect();
                    if words.is_empty() {
                        out.push((s.dir.clone(), ".".to_string()));
                    }
                    for w in words {
                        out.push((s.dir.clone(), w.clone()));
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }
}

/// `find … -name X` / `-iname X` / `-path X`, or `fd X`.
fn name_arg(s: &ShellSearch) -> Option<String> {
    if s.program == "find" {
        let i = s.args.iter().position(|a| matches!(a.as_str(), "-name" | "-iname" | "-path" | "-ipath"))?;
        return s.args.get(i + 1).map(|a| a.trim_start_matches(GLOB_MARK).to_string());
    }
    s.args.iter().find(|a| !a.starts_with('-')).map(|a| a.trim_start_matches(GLOB_MARK).to_string())
}

/// Resolve the written search paths against `base`; keep the ones that exist.
/// Nothing exists → the (cd-adjusted) base itself.
pub fn resolve_search_targets(base: &Path, paths: &[(Option<String>, String)]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut fallback: Option<PathBuf> = None;
    for (dir, p) in paths {
        let d = match dir {
            Some(d) => base.join(d),
            None => base.to_path_buf(),
        };
        if let Ok(c) = std::fs::canonicalize(d.join(p)) {
            if !out.contains(&c) {
                out.push(c);
            }
        } else if fallback.is_none() {
            fallback = std::fs::canonicalize(&d).ok();
        }
    }
    if out.is_empty() {
        out.extend(fallback.or_else(|| std::fs::canonicalize(base).ok()));
    }
    out
}

// ───────────────────────────── the suggestion ─────────────────────────────

/// Plain search words out of a regex: escapes (`\b`, `\s+`, `\(`), classes and
/// quantifiers dropped, identifier-ish words kept (≤ 6, deduplicated). `None`
/// when nothing word-like is left.
pub fn search_query_from_pattern(pattern: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // `\b`, `\w`, `\s`, `\d` … are regex syntax, not text; `\(` is a paren.
            chars.next();
            cleaned.push(' ');
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            cleaned.push(c);
        } else {
            cleaned.push(' ');
        }
    }
    let mut words: Vec<&str> = Vec::new();
    for w in cleaned.split_whitespace() {
        if w.chars().count() >= 2 && !words.contains(&w) {
            words.push(w);
        }
        if words.len() == 6 {
            break;
        }
    }
    (!words.is_empty()).then(|| words.join(" "))
}

/// A path substring for `mcp__icode__file op=list` out of a file glob
/// (`**/*.rs` → `.rs`, `src/**/billing*` → `billing`).
fn list_filter_from_glob(glob: &str) -> Option<String> {
    let last = glob.rsplit('/').find(|p| !p.is_empty() && *p != "**")?;
    last.split(['*', '?', '[', ']', '{', '}', ','])
        .filter(|p| !p.is_empty())
        .max_by_key(|p| p.len())
        .map(str::to_string)
}

/// Keep a value safe inside the reason text: no quotes/newlines, bounded.
fn tidy(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() || c == '"' || c == '`' { ' ' } else { c })
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 80 {
        s.chars().take(80).collect()
    } else {
        s
    }
}

/// The concrete iCode call that answers `search`.
pub fn suggested_call(search: &CodeSearch) -> String {
    match search {
        CodeSearch::Content { pattern: Some(p) } => {
            let syms = symbols_from_pattern(p, false, true);
            if let Some(sym) = syms.first() {
                let sym = tidy(sym);
                return format!(
                    "mcp__icode__symbol op=callers name={sym} (or op=def name={sym} for the definition)"
                );
            }
            match search_query_from_pattern(p) {
                Some(q) => format!("mcp__icode__search query=\"{}\"", tidy(&q)),
                None => "mcp__icode__search query=\"<what you are looking for>\"".to_string(),
            }
        }
        CodeSearch::Content { pattern: None } => "mcp__icode__search query=\"<what you are looking for>\"".to_string(),
        CodeSearch::Files { pattern } => match pattern.as_deref().and_then(list_filter_from_glob) {
            Some(f) => format!("mcp__icode__file op=list path=\"{}\"", tidy(&f)),
            None => "mcp__icode__file op=list (or mcp__icode__map for the layout)".to_string(),
        },
    }
}

/// The `permissionDecisionReason` of a denial.
pub fn render_deny_reason(search: &CodeSearch, hint: Option<&str>) -> String {
    let mut out = String::from(
        "Code search in this project goes through iCode (code graph, strict mode). Instead of this search call: ",
    );
    out.push_str(&suggested_call(search));
    out.push('.');
    if let Some(h) = hint.filter(|h| !h.trim().is_empty()) {
        out.push('\n');
        out.push_str(h.trim());
    }
    out.push_str(
        "\nAfter one mcp__icode__* call, grep/Glob work again for this session (use them to verify the graph's answer).",
    );
    out
}

/// The `additionalContext` warning when the deny limit is spent.
pub fn render_over_limit_warning() -> String {
    format!(
        "iCode strict mode: {STRICT_DENY_LIMIT} searches in a row were refused without any mcp__icode__* call, \
         so this one runs. Prefer mcp__icode__search / mcp__icode__symbol for code questions — they are faster \
         and cheaper than grep + read."
    )
}

// ───────────────────────────── session state ─────────────────────────────

/// Outcome of the strict gate for one search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictVerdict {
    /// iCode was used within the window: let the search run.
    Allow,
    /// Refuse the search (the denial is already counted).
    Deny,
    /// The loop limit is spent: let it run, with a warning.
    AllowOverLimit,
}

/// Per-session strict state: `<session>.strict` beside the hint ledgers, one line
/// `<last iCode call, unix secs> <denials since>`, read and written under `flock`
/// so parallel hooks of one session agree.
pub struct StrictLedger {
    file: PathBuf,
}

fn parse_state(text: &str) -> (u64, u32) {
    let mut it = text.split_whitespace();
    let used = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let denies = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (used, denies)
}

impl StrictLedger {
    /// `None` without a usable session id (→ the caller fails open).
    pub fn open(dir: &Path, session_id: &str) -> Option<Self> {
        let sid = crate::pretool::safe_session(session_id)?;
        Some(Self { file: dir.join(format!("{sid}.strict")) })
    }

    /// Run `f` on the state under an exclusive lock; write back what it returns.
    fn update<T>(&self, f: impl FnOnce(u64, u32) -> (T, Option<(u64, u32)>)) -> std::io::Result<T> {
        use std::io::{Read, Seek, Write};
        use std::os::fd::AsRawFd;
        let dir = self.file.parent().unwrap_or(Path::new("."));
        let fresh = !self.file.exists();
        std::fs::create_dir_all(dir)?;
        if fresh {
            crate::pretool::sweep_old(dir, std::time::Duration::from_secs(2 * 24 * 3600));
        }
        let mut fh = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&self.file)?;
        // SAFETY: flock on a file descriptor we own; released when `fh` is closed.
        if unsafe { libc::flock(fh.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut text = String::new();
        fh.read_to_string(&mut text)?;
        let (used, denies) = parse_state(&text);
        let (out, write) = f(used, denies);
        if let Some((u, d)) = write {
            fh.set_len(0)?;
            fh.seek(std::io::SeekFrom::Start(0))?;
            writeln!(fh, "{u} {d}")?;
            fh.flush()?;
        }
        Ok(out)
    }

    /// Record an iCode call at `now` and reset the denial count.
    pub fn mark_used(&self, now: u64) -> std::io::Result<()> {
        self.update(|_, _| ((), Some((now, 0))))
    }

    /// Decide a search at `now`. A denial is counted BEFORE it is returned: an
    /// error here means the caller must allow (fail-open).
    pub fn decide(&self, now: u64, window_secs: u64) -> std::io::Result<StrictVerdict> {
        self.update(|used, denies| {
            if used > 0 && now.saturating_sub(used) < window_secs {
                (StrictVerdict::Allow, None)
            } else if denies >= STRICT_DENY_LIMIT {
                (StrictVerdict::AllowOverLimit, None)
            } else {
                (StrictVerdict::Deny, Some((used, denies + 1)))
            }
        })
    }
}

/// Unix seconds now (0 if the clock is before 1970 — then nothing is "recent").
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(cmd: &str) -> PreToolInput {
        PreToolInput {
            session_id: "s".into(),
            cwd: None,
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": cmd }),
        }
    }

    #[test]
    fn search_commands_are_recognised() {
        for cmd in [
            "grep -rn foo src",
            "rg compute_total",
            "rg -n 'fn main' crates | head -20",
            "ag foo",
            "ack foo",
            "find . -name '*.rs'",
            "fd billing",
            "git grep -n foo",
            "git -C sub grep foo",
            "cd src && grep -rn foo .",
            "ls && rg foo",
            "LC_ALL=C grep -r foo .",
            "timeout 5 rg foo",
            "nice -n 10 rg foo",
            "/usr/bin/grep -r foo .",
            "grep -rn \"$X\" .",
            "egrep 'a|b' src",
        ] {
            assert!(is_search_command(cmd), "{cmd}");
        }
    }

    #[test]
    fn other_commands_are_not_searches() {
        for cmd in [
            "cargo test",
            "ls -la",
            "cat src/a.rs | grep foo",
            "ps aux | grep icode",
            "git log --oneline | grep fix",
            "git status",
            "echo grep foo",
            "npm run build",
            "cat <<EOF\ngrep foo\nEOF",
            "sed -n 1,20p src/a.rs",
            "",
        ] {
            assert!(!is_search_command(cmd), "{cmd}");
        }
    }

    #[test]
    fn tool_routing_never_gates_read_edit_write() {
        for tool in ["Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "WebFetch", "Task"] {
            let i = PreToolInput {
                tool_name: tool.into(),
                tool_input: serde_json::json!({"pattern": "foo", "command": "grep foo"}),
                ..Default::default()
            };
            assert_eq!(i.code_search(), None, "{tool}");
        }
        let grep = PreToolInput {
            tool_name: "Grep".into(),
            tool_input: serde_json::json!({"pattern": "fn foo"}),
            ..Default::default()
        };
        assert_eq!(grep.code_search(), Some(CodeSearch::Content { pattern: Some("fn foo".into()) }));
        let glob = PreToolInput {
            tool_name: "Glob".into(),
            tool_input: serde_json::json!({"pattern": "**/*.rs"}),
            ..Default::default()
        };
        assert_eq!(glob.code_search(), Some(CodeSearch::Files { pattern: Some("**/*.rs".into()) }));
        assert_eq!(bash("cargo build").code_search(), None);
        assert_eq!(
            bash("find . -name '*billing*'").code_search(),
            Some(CodeSearch::Files { pattern: Some("*billing*".into()) })
        );
        assert_eq!(bash("rg -n apply_tax src").code_search(), Some(CodeSearch::Content { pattern: Some("apply_tax".into()) }));
    }

    #[test]
    fn suggestions_name_the_symbol_or_clean_query() {
        let c = |p: &str| suggested_call(&CodeSearch::Content { pattern: Some(p.into()) });
        assert!(c("fn compute_total").contains("mcp__icode__symbol op=callers name=compute_total"), "{}", c("fn compute_total"));
        assert!(c("compute_total\\(").contains("name=compute_total"));
        let q = c("payment.*retry\\s+failed");
        assert!(q.contains("mcp__icode__search query=\"payment retry failed\""), "{q}");
        assert_eq!(search_query_from_pattern("\\b(\\w+)\\b"), None);
        assert_eq!(search_query_from_pattern("TODO: fix\\b"), Some("TODO fix".into()));
        let f = suggested_call(&CodeSearch::Files { pattern: Some("src/**/billing*.py".into()) });
        assert!(f.contains("op=list path=\"billing\""), "{f}");
        let r = render_deny_reason(&CodeSearch::Content { pattern: Some("apply_tax".into()) }, Some("hint line"));
        assert!(r.contains("strict mode") && r.contains("hint line") && r.contains("work again"), "{r}");
    }

    #[test]
    fn window_mark_used_and_deny_limit() {
        let td = tempfile::tempdir().unwrap();
        let l = StrictLedger::open(td.path(), "sess-1").unwrap();
        let win = 30 * 60;
        let t0 = 1_000_000;
        // Never used → denied three times, then let through with a warning.
        assert_eq!(l.decide(t0, win).unwrap(), StrictVerdict::Deny);
        assert_eq!(l.decide(t0 + 1, win).unwrap(), StrictVerdict::Deny);
        assert_eq!(l.decide(t0 + 2, win).unwrap(), StrictVerdict::Deny);
        assert_eq!(l.decide(t0 + 3, win).unwrap(), StrictVerdict::AllowOverLimit);
        assert_eq!(l.decide(t0 + 4, win).unwrap(), StrictVerdict::AllowOverLimit);
        // An iCode call opens grep and resets the count.
        l.mark_used(t0 + 10).unwrap();
        assert_eq!(l.decide(t0 + 11, win).unwrap(), StrictVerdict::Allow);
        assert_eq!(l.decide(t0 + 10 + win - 1, win).unwrap(), StrictVerdict::Allow);
        // The window closes → gated again, with a fresh deny budget.
        assert_eq!(l.decide(t0 + 10 + win, win).unwrap(), StrictVerdict::Deny);
        // Another session is independent.
        let other = StrictLedger::open(td.path(), "sess-2").unwrap();
        assert_eq!(other.decide(t0, win).unwrap(), StrictVerdict::Deny);
        // No session id → no ledger (the caller fails open).
        assert!(StrictLedger::open(td.path(), "").is_none());
    }

    #[test]
    fn unwritable_state_is_an_error_not_a_deny() {
        let td = tempfile::tempdir().unwrap();
        let file = td.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let l = StrictLedger::open(&file, "s").unwrap();
        assert!(l.decide(1, 60).is_err());
    }

    #[test]
    fn deny_limit_holds_under_parallel_hooks() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().to_path_buf();
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || StrictLedger::open(&dir, "p").unwrap().decide(5, 60).unwrap())
            })
            .collect();
        let denies = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|v| *v == StrictVerdict::Deny)
            .count();
        assert_eq!(denies, STRICT_DENY_LIMIT as usize);
    }

    #[test]
    fn env_switch_overrides_flag() {
        // Single test touching the env var, so no cross-test race.
        std::env::set_var("ICODE_HOOK_STRICT", "0");
        assert!(!strict_enabled(true));
        std::env::set_var("ICODE_HOOK_STRICT", "1");
        assert!(strict_enabled(false));
        std::env::remove_var("ICODE_HOOK_STRICT");
        assert!(strict_enabled(true));
        assert!(!strict_enabled(false));
    }
}
