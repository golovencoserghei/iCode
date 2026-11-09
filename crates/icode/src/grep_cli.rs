//! `icode callers|def|refs|impact|find` — the code graph as grep-shaped output.
//!
//! An agent reaches for `grep`/`rg` from its shell almost every time it searches
//! (99 % of searches in our benchmarks) and almost never for an MCP tool, and a
//! JSON answer with absolute paths and confidence floats costs more tokens than
//! the grep it replaces and still sends the agent to `Read` the file. These
//! commands answer in grep's own shape — `path:line: <the source line>` with
//! paths relative to the repo root — so the result can be used exactly like a
//! grep hit, only without the false matches.
//!
//! Read-only by construction: the project index is opened with
//! [`SqliteCodeStore::open_existing_readonly`], the central memory db is never
//! opened, no daemon is spawned and no embedding model is needed. Every query
//! goes through the store's existing read paths (`get_callers`,
//! `find_definitions`, `find_references`, `find_tests_covering_file`,
//! `search_code`), the same ones the MCP server and `icode host` use.
//!
//! Exit codes: 0 = answered, 1 = nothing by that name, 2 = no index here.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::Args;
use icode_core::model::{Call, CodeQuery, RefKind, SearchMode, SymbolKind};
use icode_core::traits::CodeReadStore;
use icode_engine::SqliteCodeStore;

/// Lines printed before `… +N more` unless `--limit` says otherwise.
const DEFAULT_LIMIT: usize = 200;
/// `find` lists candidates; a page of 30 is enough to pick from.
const FIND_LIMIT: usize = 30;
/// An edge at or below this confidence is a guess (bare-name collision or an
/// unresolved receiver): shown after the sure ones, marked ` ?`.
const UNSURE_AT: f32 = 0.4;
/// Source text longer than this is cut, so one minified line cannot flood the output.
const MAX_CODE_CHARS: usize = 160;
/// How many calls away a test may be and still count as reaching a symbol.
const TEST_DEPTH: usize = 3;
/// Hard caps on the rows asked of the store (the output is cut far earlier).
const ROW_CAP: usize = 5000;

/// Options every grep-like command takes.
#[derive(Args, Debug, Clone, Default)]
pub struct GrepOpts {
    /// Repo root holding `.icode/index.db` (default: the git top of the current
    /// directory, or the nearest parent with an index).
    #[arg(long, value_name = "PATH")]
    pub root: Option<PathBuf>,
    /// Print at most N lines (default 200; `find`: 30).
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
}

/// What one grep-like command was asked to do.
pub enum Query {
    Callers {
        name: String,
        tests: bool,
        all: bool,
    },
    Def {
        name: String,
    },
    Refs {
        name: String,
        tests: bool,
    },
    Impact {
        files: Vec<String>,
        tests: bool,
        all: bool,
    },
    Find {
        query: String,
    },
}

/// Run one command and return the process exit code. Output goes to stdout,
/// a failure is ONE line on stderr.
pub fn run(query: Query, opts: GrepOpts) -> i32 {
    let root = match index_root(opts.root.as_deref()) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let store = match SqliteCodeStore::open_existing_readonly(&root, 2000) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!(
                "icode: the index here was built by another iCode version; run: icode index ."
            );
            return 2;
        }
        Err(e) => {
            eprintln!("icode: cannot read the index: {e}");
            return 2;
        }
    };
    let mut ctx = Ctx {
        root: root.to_string_lossy().trim_end_matches('/').to_string(),
        files: HashMap::new(),
    };
    let limit = opts.limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let result = match query {
        Query::Callers { name, tests, all } => callers(
            &store,
            &mut ctx,
            &name,
            tests || all,
            if all { usize::MAX } else { limit },
        ),
        Query::Def { name } => def(&store, &mut ctx, &name, limit),
        Query::Refs { name, tests } => refs(&store, &mut ctx, &name, tests, limit),
        Query::Impact { files, tests, all } => impact(
            &store,
            &mut ctx,
            &files,
            tests || all,
            all,
            if all { usize::MAX } else { limit },
        ),
        // A name search is a list to pick from, not an answer: a short page.
        Query::Find { query } => find(
            &store,
            &mut ctx,
            &query,
            opts.limit.unwrap_or(FIND_LIMIT).max(1),
        ),
    };
    match result {
        Ok(out) => {
            let code = out.code;
            print!("{}", out.render());
            code
        }
        Err(e) => {
            eprintln!("icode: {e}");
            2
        }
    }
}

// ───────────────────────────── root + output ─────────────────────────────

fn has_index(dir: &Path) -> bool {
    dir.join(".icode").join("index.db").is_file()
}

/// `--root`, else the nearest directory holding an index from the cwd up to the
/// git top (outside a repo: any parent). Never above the repo top: another
/// checkout's index would answer with another tree's line numbers.
fn index_root(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let no_index = || "icode: no index here; run: icode index .".to_string();
    if let Some(p) = explicit {
        let p = std::fs::canonicalize(p)
            .map_err(|_| format!("icode: {} is not a directory", p.display()))?;
        return if has_index(&p) {
            Ok(p)
        } else {
            Err(no_index())
        };
    }
    let cwd = std::env::current_dir().map_err(|_| no_index())?;
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    for d in cwd.ancestors() {
        if has_index(d) {
            return Ok(d.to_path_buf());
        }
        if d.join(".git").exists() {
            break;
        }
    }
    Err(no_index())
}

/// Per-run state: the root (to relativise paths) and the source files read so far.
struct Ctx {
    root: String,
    files: HashMap<String, Option<Vec<String>>>,
}

impl Ctx {
    /// `path` relative to the repo root (the index keys files by absolute path).
    fn rel(&self, path: &str) -> String {
        path.strip_prefix(&self.root)
            .and_then(|p| p.strip_prefix('/'))
            .unwrap_or(path)
            .to_string()
    }

    fn abs(&self, path: &str) -> String {
        if Path::new(path).is_absolute() {
            path.to_string()
        } else {
            format!("{}/{}", self.root, path)
        }
    }

    /// Line `n` (1-based) of `path` as it is on disk now, or "" when unreadable.
    fn line(&mut self, path: &str, n: u32) -> String {
        self.lines(path)
            .and_then(|l| l.get(n.saturating_sub(1) as usize).cloned())
            .unwrap_or_default()
    }

    fn lines(&mut self, path: &str) -> Option<&Vec<String>> {
        let abs = self.abs(path);
        self.files
            .entry(abs.clone())
            .or_insert_with(|| {
                std::fs::read(&abs).ok().map(|b| {
                    String::from_utf8_lossy(&b)
                        .lines()
                        .map(str::to_string)
                        .collect()
                })
            })
            .as_ref()
    }

    /// `rel:line: <trimmed source line>`.
    fn hit(&mut self, path: &str, line: u32) -> String {
        let code = cut(self.line(path, line).trim());
        let rel = self.rel(path);
        if code.is_empty() {
            format!("{rel}:{line}:")
        } else {
            format!("{rel}:{line}: {code}")
        }
    }
}

fn cut(s: &str) -> String {
    if s.chars().count() <= MAX_CODE_CHARS {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(MAX_CODE_CHARS - 1).collect();
        t.push('…');
        t
    }
}

/// Tests, by file convention (`tests/`, `*.test.*`, `*.spec.*`, `*_test.*`, …) or
/// by an enclosing Rust `mod tests`.
fn is_test(rel: &str, owner: &str) -> bool {
    icode_engine::pretool::is_test_path(rel)
        || owner.starts_with("tests::")
        || owner.contains("::tests::")
}

/// Collected output: body lines (cut at the limit) and footer lines (always shown).
struct Out {
    lines: Vec<String>,
    limit: usize,
    footer: Vec<String>,
    code: i32,
}

impl Out {
    fn new(limit: usize) -> Self {
        Self {
            lines: Vec::new(),
            limit,
            footer: Vec::new(),
            code: 0,
        }
    }

    fn not_found(msg: String) -> Self {
        eprintln!("{msg}");
        Self {
            lines: Vec::new(),
            limit: 0,
            footer: Vec::new(),
            code: 1,
        }
    }

    fn hidden_tests(&mut self, n: usize) {
        if n > 0 {
            self.footer
                .push(format!("(+{n} in tests, --tests to show)"));
        }
    }

    fn render(&self) -> String {
        let mut s = String::new();
        for l in self.lines.iter().take(self.limit) {
            s.push_str(l);
            s.push('\n');
        }
        if self.lines.len() > self.limit {
            s.push_str(&format!(
                "… +{} more (--limit N)\n",
                self.lines.len() - self.limit
            ));
        }
        for l in &self.footer {
            s.push_str(l);
            s.push('\n');
        }
        s
    }
}

fn not_found(name: &str) -> Out {
    Out::not_found(format!(
        "icode: no definition named {name} in the index (try: icode find {name})"
    ))
}

// ───────────────────────────── callers ─────────────────────────────

fn unsure(c: &Call) -> bool {
    c.confidence <= UNSURE_AT
}

/// One call site: `rel:line: <code>  # in <caller>` (+ ` ?` for a guessed edge).
fn call_line(ctx: &mut Ctx, c: &Call) -> String {
    let mark = if unsure(c) { " ?" } else { "" };
    format!("{}  # in {}{mark}", ctx.hit(&c.path, c.line), c.caller)
}

/// Sure edges first, then guesses; tests after code within each; then path/line.
/// Drops repeats of one call site and (unless `tests`) test call sites, which are
/// counted into `hidden`.
fn order_calls(ctx: &Ctx, calls: Vec<Call>, tests: bool, hidden: &mut usize) -> Vec<Call> {
    let mut seen = HashSet::new();
    let mut kept: Vec<(bool, bool, Call)> = Vec::new();
    for c in calls {
        if !seen.insert((c.path.clone(), c.line, c.caller.clone())) {
            continue;
        }
        let t = is_test(&ctx.rel(&c.path), &c.caller);
        if t && !tests {
            *hidden += 1;
            continue;
        }
        kept.push((unsure(&c), t, c));
    }
    kept.sort_by(|a, b| (a.0, a.1, &a.2.path, a.2.line).cmp(&(b.0, b.1, &b.2.path, b.2.line)));
    kept.into_iter().map(|(_, _, c)| c).collect()
}

fn callers(
    store: &SqliteCodeStore,
    ctx: &mut Ctx,
    name: &str,
    tests: bool,
    limit: usize,
) -> anyhow::Result<Out> {
    let defs = store.find_definitions(name, 200)?;
    let calls = store.get_callers(name, ROW_CAP)?;
    if defs.is_empty() && calls.is_empty() {
        return Ok(not_found(name));
    }
    let mut out = Out::new(limit);
    let mut hidden = 0usize;

    // Several definitions under different qualified names (overrides, homonyms in
    // two classes): group the call sites by the definition their receiver resolved
    // to, and list the unresolved ones last — they could be any of them.
    let mut quals: Vec<(String, String, u32, bool)> = Vec::new();
    for d in &defs {
        let rel = ctx.rel(&d.hit.path);
        let t = is_test(&rel, &d.hit.qualified_name);
        if !quals.iter().any(|q| q.0 == d.hit.qualified_name) {
            quals.push((d.hit.qualified_name.clone(), rel, d.hit.line_start, t));
        }
    }
    let qualified = name.contains("::") || name.contains('.');
    if qualified || quals.len() <= 1 {
        for c in order_calls(ctx, calls, tests, &mut hidden) {
            out.lines.push(call_line(ctx, &c));
        }
    } else {
        quals.sort_by(|a, b| (a.3, &a.1, a.2).cmp(&(b.3, &b.1, b.2)));
        let mut by_def: HashMap<String, Vec<Call>> = HashMap::new();
        let mut loose: Vec<Call> = Vec::new();
        for c in calls {
            match c
                .resolved_callee
                .as_ref()
                .filter(|r| quals.iter().any(|q| &q.0 == *r))
            {
                Some(r) => by_def.entry(r.clone()).or_default().push(c),
                None => loose.push(c),
            }
        }
        for (qn, rel, line, t) in &quals {
            let group = by_def.remove(qn).unwrap_or_default();
            if *t && !tests {
                hidden += 1 + group.len();
                continue;
            }
            out.lines.push(format!("== {qn} ({rel}:{line})"));
            for c in order_calls(ctx, group, tests, &mut hidden) {
                out.lines.push(call_line(ctx, &c));
            }
        }
        let loose = order_calls(ctx, loose, tests, &mut hidden);
        if !loose.is_empty() {
            out.lines
                .push("== receiver not resolved (any of the above)".to_string());
            for c in loose {
                out.lines.push(call_line(ctx, &c));
            }
        }
    }
    if out.lines.is_empty() && hidden == 0 {
        out.lines.push(format!("(no indexed call sites of {name}; JSX/dynamic/callback uses are not tracked — try: icode refs {name})"));
    }
    out.hidden_tests(hidden);
    Ok(out)
}

// ───────────────────────────── def ─────────────────────────────

/// The line a definition's signature is on: the first line of the span naming
/// the symbol outside a comment/attribute/decorator (the span can start at one).
fn signature_line(lines: &[String], start: u32, end: u32, bare: &str) -> u32 {
    let last = end.max(start).min(start + 15);
    for n in start..=last {
        let Some(l) = lines.get(n.saturating_sub(1) as usize) else {
            break;
        };
        let t = l.trim_start();
        let decoration = ["@", "#[", "//", "/*", "* ", "*/", "#"]
            .iter()
            .any(|p| t.starts_with(p));
        if !decoration && icode_engine::ident::contains_identifier(t, bare) {
            return n;
        }
    }
    start
}

fn bare_name(name: &str) -> &str {
    let a = name.rsplit("::").next().unwrap_or(name);
    a.rsplit('.').next().unwrap_or(a)
}

fn def(store: &SqliteCodeStore, ctx: &mut Ctx, name: &str, limit: usize) -> anyhow::Result<Out> {
    let mut defs = store.find_definitions(name, 500)?;
    if defs.is_empty() {
        return Ok(not_found(name));
    }
    defs.sort_by_cached_key(|d| {
        let rel = ctx.rel(&d.hit.path);
        (is_test(&rel, &d.hit.qualified_name), rel, d.hit.line_start)
    });
    let mut out = Out::new(limit);
    for d in &defs {
        let h = &d.hit;
        let bare = bare_name(&h.name).to_string();
        let lines = ctx.lines(&h.path).cloned().unwrap_or_default();
        let sig = signature_line(&lines, h.line_start, h.line_end, &bare);
        let sig_text = lines
            .get(sig.saturating_sub(1) as usize)
            .cloned()
            .unwrap_or_default();
        out.lines.push(format!(
            "{}:{}: {}",
            ctx.rel(&h.path),
            sig,
            cut(sig_text.trim())
        ));
        let body: Vec<&String> = ((sig + 1)..=h.line_end.max(sig))
            .filter_map(|n| lines.get(n.saturating_sub(1) as usize))
            .filter(|l| !l.trim().is_empty())
            .take(3)
            .collect();
        // Keep the body's own nesting, dedented to the first body line.
        let indent = body.first().map_or(0, |l| l.len() - l.trim_start().len());
        for l in body {
            let strip = l.len() - l.trim_start().len();
            out.lines
                .push(format!("    {}", cut(l[strip.min(indent)..].trim_end())));
        }
    }
    Ok(out)
}

// ───────────────────────────── refs ─────────────────────────────

fn kind_word(k: RefKind) -> &'static str {
    match k {
        RefKind::Definition => "def",
        RefKind::Call => "call",
        RefKind::Import => "import",
        RefKind::Mention => "mention",
    }
}

fn refs(
    store: &SqliteCodeStore,
    ctx: &mut Ctx,
    name: &str,
    tests: bool,
    limit: usize,
) -> anyhow::Result<Out> {
    let refs = store.find_references(name, ROW_CAP)?;
    if refs.is_empty() {
        return Ok(not_found(name));
    }
    let mut out = Out::new(limit);
    let mut hidden = 0usize;
    let mut seen = HashSet::new();
    for r in refs {
        if !seen.insert((r.path.clone(), r.line, kind_word(r.kind))) {
            continue;
        }
        if !tests && is_test(&ctx.rel(&r.path), &r.context) {
            hidden += 1;
            continue;
        }
        out.lines.push(format!(
            "{}  {}",
            ctx.hit(&r.path, r.line),
            kind_word(r.kind)
        ));
    }
    out.hidden_tests(hidden);
    Ok(out)
}

// ───────────────────────────── impact ─────────────────────────────

fn impact(
    store: &SqliteCodeStore,
    ctx: &mut Ctx,
    files: &[String],
    tests: bool,
    all: bool,
    limit: usize,
) -> anyhow::Result<Out> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(&ctx.root));
    let mut changed: Vec<String> = Vec::new();
    for f in files {
        let p = Path::new(f);
        let candidates = [cwd.join(p), PathBuf::from(&ctx.root).join(p)];
        let found = candidates
            .iter()
            .map(|c| {
                std::fs::canonicalize(c)
                    .unwrap_or_else(|_| c.clone())
                    .to_string_lossy()
                    .to_string()
            })
            .find(|abs| store.stat_file(abs).ok().flatten().is_some());
        match found {
            Some(abs) => {
                if !changed.contains(&abs) {
                    changed.push(abs);
                }
            }
            None => eprintln!("icode: {f} is not in the index"),
        }
    }
    if changed.is_empty() {
        eprintln!("icode: none of these files are in the index");
        return Ok(Out {
            lines: Vec::new(),
            limit: 0,
            footer: Vec::new(),
            code: 1,
        });
    }
    let inside: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let mut out = Out::new(limit);
    let mut hidden = 0usize;
    let mut guessed = 0usize;
    let mut test_lines: BTreeSet<String> = BTreeSet::new();
    for abs in &changed {
        for sym in store.file_outline(abs)? {
            if sym.kind == SymbolKind::FileWindow {
                continue;
            }
            let mut calls: Vec<Call> = store
                .get_callers(&sym.qualified_name, ROW_CAP)?
                .into_iter()
                .filter(|c| !inside.contains(c.path.as_str()))
                .collect();
            if all && sym.qualified_name != sym.name {
                // Unresolved receivers could be this method too: show them, marked.
                calls.extend(
                    store
                        .get_callers(&sym.name, ROW_CAP)?
                        .into_iter()
                        .filter(|c| {
                            c.resolved_callee.is_none() && !inside.contains(c.path.as_str())
                        }),
                );
            }
            // A guessed edge (a bare name several files define) is noise in a blast
            // radius: a `uuid()` helper would list every `uuid()` in the repo.
            if !all {
                let before = calls.len();
                calls.retain(|c| !unsure(c));
                guessed += before - calls.len();
            }
            let calls = order_calls(ctx, calls, tests, &mut hidden);
            if calls.is_empty() {
                continue;
            }
            out.lines.push(format!(
                "== {} ({}:{})",
                sym.qualified_name,
                ctx.rel(abs),
                sym.line_start
            ));
            for c in calls {
                out.lines.push(call_line(ctx, &c));
            }
        }
        for t in store.find_tests_covering_file(abs, TEST_DEPTH)? {
            test_lines.insert(format!(
                "tests: {}::{}",
                ctx.rel(&t.path),
                t.qualified_name.replace('.', "::")
            ));
        }
    }
    if out.lines.is_empty() {
        out.lines
            .push("(no indexed callers outside these files)".to_string());
    }
    out.lines.extend(test_lines);
    if guessed > 0 {
        out.footer.push(format!(
            "(+{guessed} uncertain call sites by name only, --all to show)"
        ));
    }
    if !tests && hidden > 0 {
        out.footer
            .push(format!("(+{hidden} call sites in tests, --tests to show)"));
    }
    Ok(out)
}

// ───────────────────────────── find ─────────────────────────────

/// Byte offset of `ident` in `line` as a whole identifier (`f` is not the `f` of `def`).
fn find_ident(line: &str, ident: &str) -> Option<usize> {
    let is_id = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    line.match_indices(ident).map(|(i, _)| i).find(|&i| {
        !line[..i].chars().next_back().is_some_and(is_id)
            && !line[i + ident.len()..].chars().next().is_some_and(is_id)
    })
}

/// `(args)` of a definition line: from the first `(` after the name to its match
/// (cut with `…` when the list runs past the line).
fn params_of(line: &str, bare: &str) -> String {
    let from = find_ident(line, bare).map(|i| i + bare.len()).unwrap_or(0);
    let Some(open) = line[from..].find('(').map(|i| i + from) else {
        return String::new();
    };
    // Only a parameter list that FOLLOWS the name (`f(`, `f = async (`, `f<T>(`),
    // not the first call further along an arrow function's body.
    let between = line[from..open]
        .replace("async", "")
        .replace("function", "");
    let between = between.trim_matches(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | '*'));
    if !(between.is_empty() || (between.starts_with('<') && between.ends_with('>'))) {
        return String::new();
    }
    let mut depth = 0i32;
    for (i, ch) in line[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return cut(&line[open..=open + i]);
                }
            }
            _ => {}
        }
    }
    format!("{}…)", cut(line[open..].trim_end()))
}

fn find(store: &SqliteCodeStore, ctx: &mut Ctx, query: &str, limit: usize) -> anyhow::Result<Out> {
    let hits = store.search_code(&CodeQuery {
        text: query.to_string(),
        kind: None,
        lang: None,
        limit: 1000.max(limit.min(ROW_CAP)),
        mode: SearchMode::Lexical,
        with_body: false,
    })?;
    if hits.is_empty() {
        return Ok(Out::not_found(format!(
            "icode: nothing in the index matches {query}"
        )));
    }
    let mut out = Out::new(limit);
    for h in hits {
        let kind = match h.kind {
            SymbolKind::Function => "function",
            SymbolKind::Class => "class",
            SymbolKind::FileWindow => "file",
        };
        let bare = bare_name(&h.name).to_string();
        let lines = ctx.lines(&h.path).cloned().unwrap_or_default();
        let sig = signature_line(&lines, h.line_start, h.line_end, &bare);
        let text = lines
            .get(sig.saturating_sub(1) as usize)
            .cloned()
            .unwrap_or_default();
        let params = if h.kind == SymbolKind::Function {
            params_of(&text, &bare)
        } else {
            String::new()
        };
        out.lines.push(format!(
            "{}:{}: {kind} {}{params}",
            ctx.rel(&h.path),
            sig,
            h.qualified_name
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_are_cut_at_the_matching_paren() {
        assert_eq!(
            params_of("def f(a, b=(1, 2)) -> int:", "f"),
            "(a, b=(1, 2))"
        );
        assert_eq!(
            params_of("pub fn go(x: Vec<(u8, u8)>,", "go"),
            "(x: Vec<(u8, u8)>,…)"
        );
        assert_eq!(params_of("class A:", "A"), "");
        assert_eq!(params_of("const f = async (a) => g(a)", "f"), "(a)");
        assert_eq!(params_of("const w=chat=>path.join(a,b);", "w"), "");
    }

    #[test]
    fn signature_skips_decorators_and_docs() {
        let lines: Vec<String> = ["@property", "# note", "def size(self):", "    return 1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(signature_line(&lines, 1, 4, "size"), 3);
    }

    #[test]
    fn test_owners_and_paths_count_as_tests() {
        assert!(is_test("tests/a.py", "x"));
        assert!(is_test("src/a.test.ts", "x"));
        assert!(is_test("src/lib.rs", "tests::helper"));
        assert!(!is_test("src/lib.rs", "Store::get"));
    }
}
