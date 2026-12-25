//! `icode` — thin CLI dispatcher. Subcommands delegate to the engine or serve
//! layer; no business logic lives here.
//!
//! Commands:
//!   `icode callers|def|refs|impact|find …` — grep-shaped answers from the code
//!                            graph (see `grep_cli`); read-only, exit 0/1/2.
//!   `icode index <path>`   — index the tree under <path>, print counters.
//!   `icode embed <path>`   — embed any pending chunks (catch-up pass).
//!   `icode serve [path]`   — serve the MCP protocol over stdio (path defaults to the
//!                            launch dir's working-tree root; syncs the index first).
//!   `icode web <path>`     — open the store and serve the local web dashboard (127.0.0.1).
//!   `icode stats <path>`   — print code-graph statistics.
//!   `icode doctor <path>`  — read-only index health check (exit 1 on drift).
//!   `icode setup [path]`   — friendly onboarding: probe Ollama, print MCP config.
//!   `icode mcp-config [p]` — print only the Claude Code MCP registration JSON.
//!   `icode vault …`        — passphrase-encrypted secrets you must be able to recover.
//!   `icode host`           — one-shot JSON API for an IDE host (request on stdin,
//!                            one JSON reply on stdout, always exit 0; see `host`).

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use icode_core::config::EmbedConfig;
use icode_core::traits::CodeReadStore;
use icode_engine::SqliteCodeStore;

mod grep_cli;
mod host;
mod vault_cli;

#[derive(Parser)]
#[command(
    name = "icode",
    version,
    about = "iCode — grep that knows the call graph. Paths relative to the repo root, read-only, no daemon.",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Like grep, but only the real call sites of NAME, each with its calling function.
    #[command(display_order = 1)]
    Callers {
        /// Function/method name (bare `save` or qualified `Model.save`, `Store::get`).
        name: String,
        /// Also show call sites in tests (hidden by default, counted at the end).
        #[arg(long)]
        tests: bool,
        /// Show everything: tests too, no line limit.
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        opts: grep_cli::GrepOpts,
    },
    /// Like grep, but only where NAME is defined: the signature and the first body lines.
    #[command(display_order = 2)]
    Def {
        /// Symbol name (bare or qualified).
        name: String,
        #[command(flatten)]
        opts: grep_cli::GrepOpts,
    },
    /// Like grep -w, but every use of NAME tagged def/call/import/mention.
    #[command(display_order = 3)]
    Refs {
        /// Symbol name (bare or qualified).
        name: String,
        /// Also show uses in tests (hidden by default, counted at the end).
        #[arg(long)]
        tests: bool,
        #[command(flatten)]
        opts: grep_cli::GrepOpts,
    },
    /// Like grep for every symbol of FILE, but only callers outside the files, plus the tests that reach them.
    #[command(display_order = 4)]
    Impact {
        /// Changed files (relative to the cwd or the repo root).
        #[arg(required = true)]
        files: Vec<String>,
        /// Also show call sites in tests.
        #[arg(long)]
        tests: bool,
        /// Show everything: tests, call sites with an unresolved receiver, no line limit.
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        opts: grep_cli::GrepOpts,
    },
    /// Like grep, but over symbol names: `Handler` finds HttpRequestHandler.
    #[command(display_order = 5)]
    Find {
        /// Words or identifier to look for.
        query: String,
        #[command(flatten)]
        opts: grep_cli::GrepOpts,
    },
    /// Index all `.rs` files under <path> into <path>/.icode/index.db.
    Index {
        /// Project root to index.
        path: PathBuf,
    },
    /// Embed any pending chunks of an already-indexed <path> (catch-up pass).
    Embed {
        /// Project root whose <path>/.icode/index.db is embedded.
        path: PathBuf,
    },
    /// Serve the MCP protocol over stdio for a project. With NO <path>, resolves the
    /// working-tree root of the launch dir (`$CLAUDE_PROJECT_DIR` or cwd) — so one
    /// MCP registration serves whichever checkout OR git worktree Claude Code opens.
    /// Runs an incremental index sync on startup so the code graph is current, and
    /// drains embeddings in the background.
    Serve {
        /// Project root to serve (`<path>/.icode/index.db`). Optional: omit to
        /// resolve the enclosing working-tree root from the launch directory.
        path: Option<PathBuf>,
    },
    /// Open the store at <path> and serve the local web dashboard on 127.0.0.1.
    Web {
        /// Project root whose <path>/.icode/index.db is served.
        path: PathBuf,
        /// TCP port to bind on 127.0.0.1 (loopback only). Default 7420.
        #[arg(long, default_value_t = 7420)]
        port: u16,
    },
    /// Curate a project's memory: report (or archive) stale and near-duplicate
    /// records. Never deletes — archiving is `resolve`, reversible and visible with
    /// include_resolved. Works without Ollama.
    Curate {
        /// Project name whose memory is curated (the git-repo basename).
        project: String,
        /// Actually archive. Without it, the pass only reports.
        #[arg(long)]
        apply: bool,
        /// Days idle before a low-importance record counts as stale.
        #[arg(long, default_value_t = 90.0)]
        stale_days: f64,
        /// Word-overlap at which two records count as the same fact (0.3..1.0).
        #[arg(long, default_value_t = 0.8)]
        dup_similarity: f64,
    },
    /// Re-home a project's memory under a new name after you renamed its directory
    /// (memories, ids, project registry, verification ledger). Dry run unless
    /// `--apply`. Works without Ollama.
    RenameProject {
        /// Current project name in memory (see `memory(op="projects")`).
        old: String,
        /// New project name — what the renamed directory / git repo is called.
        new: String,
        /// The renamed project directory: records its new location in the registry
        /// and checks that the name sessions will derive from it matches <new>.
        #[arg(long)]
        path: Option<PathBuf>,
        /// <new> already holds memories (a session ran under the new name): combine
        /// both sets instead of refusing.
        #[arg(long)]
        merge: bool,
        /// Actually rename. Without it, only report what would change.
        #[arg(long)]
        apply: bool,
    },
    /// Bind a working tree to a memory bucket. A tree only gets the memory of the
    /// bucket it declares (its directory name or `.icode-project` marker) when it
    /// is bound to it; the first tree that meets a bucket is bound automatically,
    /// any other one gets its own `<name>@<hash>` bucket until you bind it here.
    Bind {
        /// The bucket (see `memory(op="projects")`).
        project: String,
        /// The working tree (default: the current directory). A linked worktree
        /// binds its main checkout.
        #[arg(long)]
        path: Option<PathBuf>,
        /// List the trees bound to <project> instead of binding.
        #[arg(long)]
        list: bool,
        /// Remove the binding instead of adding it.
        #[arg(long)]
        remove: bool,
    },
    /// Verification ledger: what has actually been PROVEN about a tree.
    Verify {
        #[command(subcommand)]
        action: VerifyAction,
    },
    /// Live daemon: watch a project and keep its index up to date as files change.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Open the store at <path> and print code-graph statistics.
    Stats {
        /// Project root whose <path>/.icode/index.db is read.
        path: PathBuf,
    },
    /// Read-only health check: index drift vs disk + embedding/orphan invariants.
    /// Exits 0 when healthy, 1 otherwise.
    Doctor {
        /// Project root whose <path>/.icode/index.db is diagnosed against disk.
        path: PathBuf,
    },
    /// Grounded existence check: does a feature/symbol matching <query> ACTUALLY
    /// exist in the index? Prints a VERDICT (EXISTS/WEAK/ABSENT) + evidence, so a
    /// term that only appears in a string literal is not mistaken for a feature.
    CheckExists {
        /// Project root whose <path>/.icode/index.db is queried.
        path: PathBuf,
        /// The feature/behaviour to check for, in plain words.
        query: String,
        /// Symbol space to check: function|class|route|any (default any).
        #[arg(long)]
        kind: Option<String>,
    },
    /// Friendly onboarding: probe Ollama (pull the embedding model if missing),
    /// print the Claude Code MCP registration snippet, and list the next steps.
    /// Never panics — a down Ollama just degrades to lexical-only and keeps going.
    Setup {
        /// Optional project root to bake into the MCP snippet (else a placeholder).
        project_path: Option<PathBuf>,
    },
    /// Print ONLY the Claude Code MCP registration JSON for this binary to stdout
    /// (so `icode mcp-config /my/proj > .mcp.json` works). No other output.
    McpConfig {
        /// Optional project root to bake into the snippet (else a placeholder).
        project_path: Option<PathBuf>,
    },
    /// Passphrase-encrypted vault for secrets you must recover after losing this
    /// machine (break-glass SSH keys, recovery codes). A standard age file: `age -d`
    /// opens it anywhere, even without iCode. Not exposed over MCP.
    Vault {
        /// Vault file (default: $ICODE_VAULT, else ~/.icode/vault.age).
        #[arg(long, global = true)]
        file: Option<PathBuf>,
        #[command(subcommand)]
        action: vault_cli::VaultAction,
    },
    /// Claude Code lifecycle hooks. Claude Code runs these on session events and
    /// reads their stdout JSON to inject memory context. They are FAST, print
    /// valid `hookSpecificOutput` JSON, and NEVER fail (a down Ollama degrades to
    /// a minimal/empty additionalContext, exit 0).
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// One-shot JSON API for an IDE host: reads ONE request `{"api":1,"op":…,
    /// "args":{…}}` from stdin and prints ONE reply on stdout. Always exits 0 with
    /// an empty stderr — failures are `{"ok":false,"error":{…}}` replies.
    Host,
}

#[derive(Subcommand)]
enum VerifyAction {
    /// Record a check that ran. With no --file, the run is taken to have exercised
    /// the whole project — pass --narrow when it did not (a test filter, one package).
    Record {
        /// Project root the run belongs to.
        path: PathBuf,
        /// The command that ran, verbatim.
        #[arg(long)]
        command: String,
        /// test|build|lint|typecheck|other.
        #[arg(long, default_value = "test")]
        kind: String,
        /// The run failed (exit != 0).
        #[arg(long)]
        failed: bool,
        /// A file the run exercised. Repeatable.
        #[arg(long = "file")]
        files: Vec<String>,
        /// The run was narrowed (a filter/one package) but named no files: keep it
        /// as history without crediting it with coverage.
        #[arg(long)]
        narrow: bool,
    },
    /// Show recent runs and how much of the tree is unproven.
    Status {
        /// Project root.
        path: PathBuf,
    },
    /// List files changed since the last green run covering them.
    Stale {
        /// Project root.
        path: PathBuf,
        /// Max files to list.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum HookAction {
    /// SessionStart hook: prime the agent with the developer profile + recent
    /// project memory. Degrades to a behavioural trigger when memory is empty or
    /// the embedder is down. Prints `hookSpecificOutput` JSON; always exits 0.
    SessionStart {
        /// Project name (else the basename of `--cwd`, else the process cwd).
        #[arg(long)]
        project: Option<String>,
        /// Working directory the project is derived from when `--project` is absent
        /// (enclosing git-repo-root basename; a throwaway dir → `general`).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// PreCompact hook: re-inject the L0 "always-on" rules (e.g. "answer in
    /// Russian") so they survive context compaction. Reads L0 notes WITHOUT an
    /// embedder (lexical list, no Ollama needed). Prints `hookSpecificOutput`
    /// JSON; always exits 0 (empty additionalContext when there are no L0 rules).
    Precompact {
        /// Project name (else the basename of `--cwd`, else the process cwd).
        #[arg(long)]
        project: Option<String>,
        /// Working directory the project is derived from when `--project` is absent
        /// (enclosing git-repo-root basename; a throwaway dir → `general`).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Stop hook: safety net for sessions the agent never closes with
    /// `session_end`. Reads the Stop payload from stdin, digests the transcript
    /// and UPSERTS one auto-summary memory per session (tag `sid:<8>`); an
    /// explicit `session_end` in the transcript deletes the draft instead.
    /// Prints nothing; always exits 0.
    Stop {
        /// Project name (else the basename of `--cwd`, else the stdin `cwd`).
        #[arg(long)]
        project: Option<String>,
        /// Working directory the project is derived from when `--project` is absent
        /// (enclosing git-repo-root basename; a throwaway dir → `general`).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// PostToolUse hook: watch Bash calls for test/build/lint runs and file them in
    /// the verification ledger. Silent (prints nothing); records only when the
    /// command is recognised AND its output clearly says pass or fail. Always exits 0.
    PostTool {
        /// Project name (else derived like the other hooks).
        #[arg(long)]
        project: Option<String>,
        /// Working directory the project/root is derived from.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// PreToolUse hook: when the agent greps for ONE symbol (Grep, or a plain
    /// `rg`/`grep` Bash command), answer from the code graph — definitions, call
    /// count, top callers — as `additionalContext`. Never blocks the call. Silent
    /// when there is no index, no definition, no clear identifier, or the
    /// per-session cap (`ICODE_HOOK_HINT_CAP`, default 8) is spent. Always exits 0.
    ///
    /// With `--strict` (or `ICODE_HOOK_STRICT=1`; `ICODE_HOOK_STRICT=0` turns it
    /// off even with the flag) a code search — Grep, Glob, or a Bash
    /// grep/rg/ag/ack/find/fd/git grep — in an indexed project is DENIED until the
    /// session has called an iCode MCP tool in the last
    /// `ICODE_HOOK_STRICT_WINDOW_MIN` minutes (default 30); the denial names the
    /// iCode call to make. Three denials in a row without an iCode call let
    /// searches through again. Needs `hook mark-used` on PostToolUse.
    PreTool {
        /// Working directory used when the payload carries no `cwd`.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Strict graph-first mode (see above).
        #[arg(long)]
        strict: bool,
    },
    /// PostToolUse hook for `mcp__icode__.*`: record that this session used iCode,
    /// which reopens grep in strict mode. Silent; always exits 0.
    MarkUsed,
    /// Print a ready-to-paste `~/.claude/settings.json` hooks snippet wiring the
    /// SessionStart / PreCompact / Stop events to `icode hook …`, plus where to
    /// put it. `--strict` wires the pre-tool hook in strict mode.
    Config {
        /// Emit the strict graph-first variant.
        #[arg(long)]
        strict: bool,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Run the watcher in the FOREGROUND: initial sync, then live-reindex on every
    /// change until Ctrl-C. One daemon per project (flock'd). Use `start` for the
    /// detached form.
    Run {
        /// Project root to watch and keep indexed.
        path: PathBuf,
    },
    /// Start the watcher DETACHED (its own session, survives the terminal closing).
    /// Logs to `<path>/.icode/daemon.log`. Idempotent: if one is already running for
    /// this project, says so and does nothing.
    Start {
        /// Project root to watch and keep indexed.
        path: PathBuf,
    },
    /// Is a daemon watching this project? Prints its PID, or that none is running.
    Status {
        /// Project root to check.
        path: PathBuf,
    },
    /// Stop the daemon watching this project (SIGTERM).
    Stop {
        /// Project root whose daemon to stop.
        path: PathBuf,
    },
}

/// Resolve a project path the user typed into the ONE form the index stores.
///
/// The index keys every file by an absolute path string. A path typed as `.` or
/// `../iCode` walks to the same files and produces DIFFERENT strings, so the same
/// tree gets indexed twice: `icode index .` on an already-indexed project doubled
/// this repo's own index (87 files became 174, every chunk duplicated) and left
/// `doctor` reporting 87 stale files that were all sitting on disk. Canonicalising
/// at the edge is what keeps one tree to one set of keys.
///
/// A path that cannot be canonicalised (it does not exist yet) is passed through
/// unchanged, so the error the command would give stays its own.
fn canonical_root(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// Same, but the path must already be a directory.
///
/// Opening a store CREATES `<path>/.icode/index.db`, so a mistyped argument used
/// to succeed quietly: `icode verify status iCode` (a project name where a path
/// belongs) made a `./iCode/.icode/` and then reported "0 of 0 indexed files" —
/// an empty index is indistinguishable from an empty project, which is exactly
/// the confusion this tool exists to prevent. Every command that works on an
/// ALREADY-indexed tree goes through here.
fn existing_root(path: PathBuf) -> anyhow::Result<PathBuf> {
    let root = canonical_root(path);
    if !root.is_dir() {
        anyhow::bail!(
            "{} is not a directory — pass the project's PATH (`.` for the current one), not its name",
            root.display()
        );
    }
    Ok(root)
}

fn main() -> anyhow::Result<()> {
    // `icode host` bypasses clap entirely: a stray argument must still produce a
    // JSON reply and exit 0, never a clap usage error on stderr with exit 2.
    if std::env::args_os().nth(1).is_some_and(|a| a == "host") {
        host::run();
        return Ok(());
    }
    // `icode hook <event>` bypasses clap too. Claude Code runs these on every
    // session event and reads the exit code: 2 (clap's usage-error code) BLOCKS a
    // PreToolUse call, and for Stop it means "do not stop" — the agent is sent
    // back to work, forever, on every turn. A stray or future flag must never do
    // that, so every hook reads its arguments leniently and always exits 0.
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if args.len() >= 3 && args[1] == "hook" && !args[2].to_string_lossy().starts_with('-') {
            run_hook_lenient(&args[2].to_string_lossy(), &args[3..]);
            std::process::exit(0);
        }
    }
    let cli = Cli::parse();
    let grep = |q: grep_cli::Query, opts: grep_cli::GrepOpts| -> ! { std::process::exit(grep_cli::run(q, opts)) };
    match cli.command {
        Command::Callers { name, tests, all, opts } => grep(grep_cli::Query::Callers { name, tests, all }, opts),
        Command::Def { name, opts } => grep(grep_cli::Query::Def { name }, opts),
        Command::Refs { name, tests, opts } => grep(grep_cli::Query::Refs { name, tests }, opts),
        Command::Impact { files, tests, all, opts } => grep(grep_cli::Query::Impact { files, tests, all }, opts),
        Command::Find { query, opts } => grep(grep_cli::Query::Find { query }, opts),
        Command::Index { path } => run_index(&existing_root(path)?),
        Command::Embed { path } => run_embed(&existing_root(path)?),
        Command::Serve { path } => run_serve(path.map(canonical_root)),
        Command::Web { path, port } => run_web(existing_root(path)?, port),
        Command::Daemon { action } => match action {
            DaemonAction::Run { path } => run_daemon_cmd(&existing_root(path)?),
            DaemonAction::Start { path } => run_daemon_start(&existing_root(path)?),
            DaemonAction::Status { path } => run_daemon_status(&existing_root(path)?),
            DaemonAction::Stop { path } => run_daemon_stop(&existing_root(path)?),
        },
        Command::Stats { path } => run_stats(&existing_root(path)?),
        Command::Doctor { path } => run_doctor(&existing_root(path)?),
        Command::CheckExists { path, query, kind } => {
            run_check_exists(&existing_root(path)?, &query, kind.as_deref())
        }
        Command::Curate {
            project,
            apply,
            stale_days,
            dup_similarity,
        } => run_curate(&project, apply, stale_days, dup_similarity),
        Command::RenameProject {
            old,
            new,
            path,
            merge,
            apply,
        } => run_rename_project(&old, &new, path, merge, apply),
        Command::Bind { project, path, list, remove } => run_bind(&project, path, list, remove),
        Command::Verify { action } => run_verify(action),
        Command::Vault { file, action } => vault_cli::run(file, action),
        Command::Setup { project_path } => run_setup(project_path.as_deref()),
        Command::McpConfig { project_path } => run_mcp_config(project_path.as_deref()),
        Command::Host => {
            host::run();
            Ok(())
        }
        Command::Hook { action } => match action {
            HookAction::SessionStart { project, cwd } => {
                run_hook_session_start(project.as_deref(), cwd.as_deref());
                Ok(())
            }
            HookAction::Precompact { project, cwd } => {
                run_hook_precompact(project.as_deref(), cwd.as_deref());
                Ok(())
            }
            HookAction::Stop { project, cwd } => {
                run_hook_stop(project.as_deref(), cwd.as_deref());
                Ok(())
            }
            HookAction::PostTool { project, cwd } => {
                run_hook_post_tool(project.as_deref(), cwd.as_deref());
                Ok(())
            }
            HookAction::PreTool { cwd, strict } => {
                run_hook_pre_tool(cwd.as_deref(), strict);
                Ok(())
            }
            HookAction::MarkUsed => {
                run_hook_mark_used();
                Ok(())
            }
            HookAction::Config { strict } => {
                run_hook_config(strict);
                Ok(())
            }
        },
    }
}

/// `icode curate <project>` — memory hygiene.
///
/// Opens the central db WITHOUT an embedder: curation is lexical, so it must not
/// require a running Ollama to tidy a base that is already on disk.
fn run_curate(
    project: &str,
    apply: bool,
    stale_days: f64,
    dup_similarity: f64,
) -> anyhow::Result<()> {
    let store = icode_engine::SqliteMemoryStore::open_readonly(&central_db_path())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let cfg = icode_engine::CurateConfig {
        apply,
        stale_days,
        dup_similarity: dup_similarity.clamp(0.3, 1.0),
        ..Default::default()
    };
    let report = icode_engine::curate(
        &store,
        project,
        cfg,
        &icode_core::config::RankingConfig::default(),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    println!(
        "{}: scanned {} active records ({} immune)",
        project, report.scanned, report.immune
    );
    if !report.duplicates.is_empty() {
        println!("\nnear-duplicates ({}):", report.duplicates.len());
        for d in &report.duplicates {
            println!("  {} ≈ {} ({:.2})  {}", d.archived, d.kept, d.similarity, d.preview);
        }
    }
    if !report.stale.is_empty() {
        println!("\nstale ({}):", report.stale.len());
        for a in &report.stale {
            println!(
                "  {} [{}] idle {}d, importance {}  {}",
                a.id, a.category, a.idle_days, a.importance, a.preview
            );
        }
    }
    if report.duplicates.is_empty() && report.stale.is_empty() {
        println!("nothing to curate");
    } else if apply {
        println!("\narchived (reversible: memory search with include_resolved)");
    } else {
        println!("\nreport only — re-run with --apply to archive");
    }
    Ok(())
}

/// `icode rename-project <old> <new>` — follow a renamed directory with its memory.
///
/// Memory is keyed by project NAME (the git-repo basename), so renaming the folder
/// silently orphans everything saved under the old name: the next session starts
/// as an unknown project. This moves the central records, the registry row and the
/// verification ledger to the new name in one step.
fn run_rename_project(
    old: &str,
    new: &str,
    path: Option<PathBuf>,
    merge: bool,
    apply: bool,
) -> anyhow::Result<()> {
    let root = path.map(existing_root).transpose()?;
    if let Some(root) = &root {
        let derived = hook_project(None, Some(root));
        if derived != new {
            eprintln!(
                "warning: sessions opened in {} will use project {:?}, not {:?} — \
                 rename the directory/repo to match, or memory will split again",
                root.display(),
                derived,
                new
            );
        }
    }
    let store = icode_engine::SqliteMemoryStore::open_readonly(&central_db_path())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let root_str = root.as_ref().map(|r| r.to_string_lossy().into_owned());
    let report = store
        .rename_project(old, new, root_str.as_deref(), merge, apply)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let verbs = if apply { "moved" } else { "would move" };
    println!("{old} → {new}");
    if report.memories == 0 && !report.registry_moved {
        println!("  nothing stored under {old:?} — nothing to move");
    }
    println!("  memories {verbs}: {}", report.memories);
    if report.already_under_new > 0 {
        println!("  already under {new} (merged with): {}", report.already_under_new);
    }
    if report.registry_moved {
        println!("  project registry row {verbs}");
    }
    let log = icode_engine::VerifyLog::open_default().map_err(|e| anyhow::anyhow!(e.to_string()))?;
    if apply {
        // The trees bound to the old name are the new name's trees; the renamed
        // directory, when given, is bound to the new name explicitly.
        let moved = store.rename_root_bindings(old, new).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        if let Some(r) = &root {
            store
                .bind_root(new, &binding_root(r).to_string_lossy())
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        }
        println!("  tree bindings moved: {moved}{}", if root.is_some() { " (+ --path bound)" } else { "" });
        let runs = log.rename_project(old, new).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        println!("  verification runs moved: {runs}");
        println!("\ndone. If the directory moved, refresh its code index (paths are absolute):");
        match &root {
            Some(r) => println!("  icode index {}", r.display()),
            None => println!("  icode index <new-dir>"),
        }
        println!("and re-open your MCP/session with project=\"{new}\".");
    } else {
        println!("\nreport only — re-run with --apply to rename");
    }
    Ok(())
}

/// The root a binding is keyed on for `dir`: its bucket root (the MAIN checkout
/// of a linked worktree), canonical.
fn binding_root(dir: &std::path::Path) -> PathBuf {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let root = repo_bucket(&dir).map(|b| b.root).unwrap_or(dir);
    std::fs::canonicalize(&root).unwrap_or(root)
}

/// `icode bind <project> [--path P] [--list | --remove]`.
fn run_bind(project: &str, path: Option<PathBuf>, list: bool, remove: bool) -> anyhow::Result<()> {
    let project = icode_engine::normalize_bucket_name(project).map_err(|m| anyhow::anyhow!(m))?;
    let store = icode_engine::SqliteMemoryStore::open_readonly(&central_db_path())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    if list {
        let roots = store.root_bindings(&project).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        if roots.is_empty() {
            println!("{project}: no trees bound yet (the first session in a tree declaring it binds that tree)");
        }
        for r in roots {
            println!("{project}\t{r}");
        }
        return Ok(());
    }
    let dir = match path {
        Some(p) => existing_root(p)?,
        None => std::env::current_dir()?,
    };
    let root = binding_root(&dir);
    let root_s = root.to_string_lossy();
    if remove {
        let gone = store.unbind_root(&project, &root_s).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        println!("{project} ✕ {root_s}: {}", if gone { "unbound" } else { "was not bound" });
        return Ok(());
    }
    let declared = declared_bucket(None, Some(&dir)).declared;
    if declared != project {
        eprintln!(
            "warning: {root_s} declares the bucket {declared:?}, not {project:?} — sessions there will keep using \
             {declared:?}; add a .icode-project marker naming {project:?} if it should share this bucket"
        );
    }
    let new = store.bind_root(&project, &root_s).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    println!("{project} ← {root_s}: {}", if new { "bound" } else { "already bound" });
    let isolated = icode_engine::foreign_bucket_name(&project, &root_s);
    let left = icode_core::traits::ReadableMemoryStore::list(&store, &isolated, None, 1, true).map(|v| v.len()).unwrap_or(0);
    if left > 0 {
        println!(
            "  memories saved while it was isolated are under {isolated:?}; to fold them in:\n  \
             icode rename-project {} {} --merge --apply",
            shell_word(&isolated),
            shell_word(&project)
        );
    }
    Ok(())
}

// ──────────────────────────── verification ledger ────────────────────────────

/// The project key a ledger entry is filed under: the enclosing git repo's name,
/// so a worktree and its main checkout share one ledger — the same rule the memory
/// side uses, and the reason `verify status` in a worktree sees the runs made in
/// the main tree.
fn verify_project(root: &std::path::Path) -> String {
    git_root_basename(root)
        .or_else(|| {
            root.file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "general".to_string())
}

/// Absolute path in the form the index stores, so recorded evidence lines up with
/// the graph's rows (see the same conversion in `icode-serve`).
fn verify_abs_path(root: &std::path::Path, path: &str) -> String {
    let raw = path.trim().trim_start_matches("./");
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        p.to_string_lossy().to_string()
    } else {
        root.join(p).to_string_lossy().to_string()
    }
}

fn run_verify(action: VerifyAction) -> anyhow::Result<()> {
    match action {
        VerifyAction::Record {
            path,
            command,
            kind,
            failed,
            files,
            narrow,
        } => {
            let root = existing_root(path)?;
            let project = verify_project(&root);
            let log = icode_engine::VerifyLog::open_default()
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let files: Vec<String> = files.iter().map(|f| verify_abs_path(&root, f)).collect();
            let run = icode_engine::NewRun {
                project: project.clone(),
                kind: icode_engine::RunKind::parse(&kind),
                command,
                ok: !failed,
                wide: !narrow && files.is_empty(),
                files,
                scope: None,
                summary: None,
            };
            log.record(&run).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            println!("recorded for {project}");
            Ok(())
        }
        VerifyAction::Status { path } => {
            let root = existing_root(path)?;
            let project = verify_project(&root);
            let log = icode_engine::VerifyLog::open_default()
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let runs = log
                .recent(&project, 10)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            println!("project: {project}");
            if runs.is_empty() {
                println!("no runs recorded yet");
            }
            for r in &runs {
                println!(
                    "  {} {:<9} {} {}",
                    if r.ok { "PASS" } else { "FAIL" },
                    r.kind,
                    if r.wide && r.files.is_empty() {
                        "project-wide".to_string()
                    } else if r.files.is_empty() {
                        "narrowed".to_string()
                    } else {
                        format!("{} file(s)", r.files.len())
                    },
                    r.command
                );
            }
            let store = SqliteCodeStore::open(&root).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let rep = icode_engine::stale_report(&log, &store, &root, &project, 5)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            println!(
                "unproven: {} of {} indexed files",
                rep.stale_count, rep.files_checked
            );
            Ok(())
        }
        VerifyAction::Stale { path, limit } => {
            let root = existing_root(path)?;
            let project = verify_project(&root);
            let log = icode_engine::VerifyLog::open_default()
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let store = SqliteCodeStore::open(&root).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let rep = icode_engine::stale_report(&log, &store, &root, &project, limit)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            if rep.all_verified {
                println!("nothing changed since the last green run");
                return Ok(());
            }
            println!(
                "{} of {} files changed since the last run covering them:",
                rep.stale_count, rep.files_checked
            );
            for f in &rep.stale {
                let tests = if f.covering_tests.is_empty() {
                    "no test reaches it".to_string()
                } else {
                    format!("re-run: {}", f.covering_tests.join(", "))
                };
                println!("  {} — {tests}", f.path);
            }
            Ok(())
        }
    }
}

/// PostToolUse hook: file a verification run the agent just executed.
///
/// Deliberately silent and always exit 0 — a hook that prints or fails would
/// interrupt the session it is meant to observe. Records NOTHING unless the
/// command is a recognised check and its output states pass or fail outright.
fn run_hook_post_tool(project: Option<&str>, cwd: Option<&std::path::Path>) {
    let _ = try_hook_post_tool(project, cwd);
}

fn try_hook_post_tool(project: Option<&str>, cwd: Option<&std::path::Path>) -> Option<()> {
    use std::io::Read;

    // Bounded read: a tool response can carry a lot of output, but the ledger only
    // needs enough to classify it.
    let mut raw = String::new();
    std::io::stdin()
        .take(4 << 20)
        .read_to_string(&mut raw)
        .ok()?;
    let input = icode_engine::parse_post_tool_input(&raw)?;
    let command = input.command()?;
    let recognised = icode_engine::classify_command(command)?;
    let output = input.output();
    // No verdict in the output → record nothing. A guessed pass would clear files
    // that were never verified, which is the one error this feature cannot make.
    let ok = icode_engine::outcome_from_output(&output)?;

    let root = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| input.cwd.as_ref().map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok())?;
    let root = find_repo_top(&root).unwrap_or(root);
    let project = project
        .and_then(|p| icode_engine::normalize_bucket_name(p).ok())
        .unwrap_or_else(|| verify_project(&root));

    let log = icode_engine::VerifyLog::open_default().ok()?;
    log.record(&icode_engine::NewRun {
        project,
        kind: recognised.kind,
        command: command.to_string(),
        ok,
        files: Vec::new(),
        wide: recognised.wide,
        scope: (!recognised.wide).then(|| command.to_string()),
        summary: icode_engine::output_tail(&output, 12),
    })
    .ok()?;
    Some(())
}

/// PreToolUse hook: a graph answer for a symbol grep. Fail-open in every sense:
/// any error, panic or doubt prints nothing and exits 0, and stderr stays empty
/// (the panic hook is silenced) — a hint is optional, the grep is not.
fn run_hook_pre_tool(cwd: Option<&std::path::Path>, strict_flag: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PRINTING: AtomicBool = AtomicBool::new(false);
    std::panic::set_hook(Box::new(|_| {}));
    // Time budget: the hint must never be what makes a grep feel slow. A cold
    // page cache on a big index (measured: ~140 ms on 150k call edges on an
    // external disk) is the realistic overrun; past the budget the process just
    // leaves, silently — unless it is already printing, so the JSON is never cut.
    // Strict mode gets a longer leash: a denial costs the agent a turn anyway, and
    // a budget overrun there silently ALLOWS the search (fail-open).
    let strict = icode_engine::strict_enabled(strict_flag);
    let budget = if strict { PRE_TOOL_STRICT_BUDGET_MS } else { PRE_TOOL_BUDGET_MS };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(budget));
        if !PRINTING.swap(true, Ordering::SeqCst) {
            std::process::exit(0);
        }
    });
    let out = std::panic::catch_unwind(|| {
        use std::io::Read;
        let mut raw = String::new();
        std::io::stdin().take(1 << 20).read_to_string(&mut raw).ok()?;
        pre_tool_decide(&raw, cwd, &hook_state_dir(), strict, icode_engine::unix_now())
    });
    if let Ok(Some(json)) = out {
        if !PRINTING.swap(true, Ordering::SeqCst) {
            println!("{json}");
        }
    }
}

/// Wall-clock budget of `icode hook pre-tool`, in milliseconds.
const PRE_TOOL_BUDGET_MS: u64 = 140;
/// Wall-clock budget of `icode hook pre-tool --strict`, in milliseconds.
const PRE_TOOL_STRICT_BUDGET_MS: u64 = 500;

/// PostToolUse hook (matcher `mcp__icode__.*`): note that this session just used
/// iCode, so strict mode lets grep through again. Prints nothing, never fails.
fn run_hook_mark_used() {
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| {
        use std::io::Read;
        let mut raw = String::new();
        std::io::stdin().take(32 << 20).read_to_string(&mut raw).ok()?;
        mark_used(&raw, &hook_state_dir(), icode_engine::unix_now())
    });
}

/// The mark-used decision: only an iCode MCP tool counts (a hook wired without
/// the matcher must not open grep on every Read).
fn mark_used(raw: &str, state_dir: &std::path::Path, now: u64) -> Option<()> {
    let input = icode_engine::parse_pre_tool_input(raw)?;
    let t = input.tool_name.as_str();
    if !(t.starts_with("mcp__") && t.contains("icode")) {
        return None;
    }
    icode_engine::StrictLedger::open(state_dir, &input.session_id)?.mark_used(now).ok()
}

/// `--<name> VALUE` / `--<name>=VALUE` from a hook's arguments; anything else
/// (unknown flags, stray words) is ignored. An empty value counts as absent.
fn hook_flag(args: &[std::ffi::OsString], name: &str) -> Option<std::ffi::OsString> {
    let flag = format!("--{name}");
    let eq = format!("--{name}=");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let s = a.to_string_lossy();
        if s == flag {
            return it.next().filter(|v| !v.is_empty()).cloned();
        }
        if let Some(v) = s.strip_prefix(&eq) {
            return (!v.is_empty()).then(|| std::ffi::OsString::from(v));
        }
    }
    None
}

/// Run one hook from raw arguments (see `main`): `--project` / `--cwd` are read
/// leniently, an unknown event is a silent no-op, and a panic is swallowed with
/// an empty stderr — the caller exits 0 whatever happens here.
fn run_hook_lenient(event: &str, args: &[std::ffi::OsString]) {
    let project = hook_flag(args, "project").map(|p| p.to_string_lossy().into_owned());
    let cwd = hook_flag(args, "cwd").map(PathBuf::from);
    let (project, cwd) = (project.as_deref(), cwd.as_deref());
    let strict = args.iter().any(|a| a == "--strict");
    if event == "pre-tool" {
        // Has its own panic silencing and time budget.
        run_hook_pre_tool(cwd, strict);
        return;
    }
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| match event {
        "session-start" => run_hook_session_start(project, cwd),
        "precompact" => run_hook_precompact(project, cwd),
        "stop" => run_hook_stop(project, cwd),
        "post-tool" => run_hook_post_tool(project, cwd),
        "mark-used" => run_hook_mark_used(),
        "config" => run_hook_config(strict),
        _ => {}
    });
}

/// Where the per-session hint ledgers live: `$ICODE_HOOK_STATE_DIR`, else
/// `~/.icode/hook-hints` (beside the central db, never inside a project tree).
fn hook_state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("ICODE_HOOK_STATE_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let db = PathBuf::from(central_db_path());
    db.parent().map(|p| p.join("hook-hints")).unwrap_or_else(|| PathBuf::from(".icode/hook-hints"))
}

/// The indexed tree a (canonical) search target belongs to.
///
/// The target's repo top — a linked worktree's OWN root, never its main checkout
/// — is the only candidate: if it holds no index the hook stays silent. Climbing
/// past it would answer a worktree's grep from another checkout's index, with
/// another branch's line numbers. Outside any repo, the nearest ancestor holding
/// an index is used.
fn index_root_for(target: &std::path::Path) -> Option<PathBuf> {
    let has_index = |d: &std::path::Path| d.join(".icode").join("index.db").is_file();
    match find_repo_top(target) {
        Some(top) => has_index(&top).then_some(top),
        None => target.ancestors().find(|d| has_index(d)).map(std::path::Path::to_path_buf),
    }
}

/// The shell cwd of a hook payload: the payload's, then `--cwd`, then ours.
fn pre_tool_base(input: &icode_engine::PreToolInput, cwd: Option<&std::path::Path>) -> Option<PathBuf> {
    input
        .cwd
        .as_deref()
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .or_else(|| cwd.map(std::path::Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
}

/// The whole decision, stdin JSON in → hook JSON out (`None` = silence = allow).
///
/// Strict mode first (deny / allow-with-warning / pass), then the soft hint.
fn pre_tool_decide(
    raw: &str,
    cwd: Option<&std::path::Path>,
    state_dir: &std::path::Path,
    strict: bool,
    now: u64,
) -> Option<String> {
    let input = icode_engine::parse_pre_tool_input(raw)?;
    let base = pre_tool_base(&input, cwd)?;
    if strict {
        if let Some(search) = input.code_search() {
            match strict_gate(&input, &base, state_dir, now) {
                Some(icode_engine::StrictVerdict::Deny) => {
                    let hint = graph_briefs(&input.search_calls(), &base, |_| false)
                        .map(|b| icode_engine::render_hint(&b));
                    let reason = icode_engine::render_deny_reason(&search, hint.as_deref());
                    return Some(hook_deny_json(&reason));
                }
                Some(icode_engine::StrictVerdict::AllowOverLimit) => {
                    let mut text = icode_engine::render_over_limit_warning();
                    if let Some(h) = pre_tool_hint_text(&input, &base, state_dir) {
                        text.push('\n');
                        text.push_str(&h);
                    }
                    return Some(hook_output_json("PreToolUse", &text));
                }
                Some(icode_engine::StrictVerdict::Allow) | None => {}
            }
        }
    }
    pre_tool_hint_text(&input, &base, state_dir).map(|t| hook_output_json("PreToolUse", &t))
}

/// Strict gate for a search call. `None` = no opinion (no session, no index,
/// state I/O failed) — the caller allows: strict mode fails OPEN.
fn strict_gate(
    input: &icode_engine::PreToolInput,
    base: &std::path::Path,
    state_dir: &std::path::Path,
    now: u64,
) -> Option<icode_engine::StrictVerdict> {
    // Only a search inside an indexed project is gated: grepping logs, /etc or a
    // dependency's sources has no graph to go to instead. A stray index in a
    // container dir (`/tmp`, `$HOME`, `~/.cache`) does not make everything under
    // it a project.
    let targets = icode_engine::resolve_search_targets(base, &input.search_paths());
    let indexed = targets
        .iter()
        .any(|t| index_root_for(t).is_some_and(|r| unindexable_root(&r).is_none() && !is_throwaway_dir(&r)));
    if !indexed {
        return None;
    }
    let ledger = icode_engine::StrictLedger::open(state_dir, &input.session_id)?;
    ledger.decide(now, icode_engine::strict_window_secs()).ok()
}

/// Graph briefs (≤ 3) for the symbols `calls` name, all in ONE indexed tree —
/// the tree of the first search that names a symbol. `skip` drops symbols (the
/// soft hint skips the ones already hinted this session). `None` = nothing to say.
fn graph_briefs(
    calls: &[icode_engine::SearchCall],
    base: &std::path::Path,
    skip: impl Fn(&str) -> bool,
) -> Option<Vec<icode_engine::SymbolBrief>> {
    let mut root: Option<PathBuf> = None;
    let mut wanted: Vec<(String, icode_engine::SearchScope)> = Vec::new();
    for call in calls {
        let symbols = icode_engine::symbols_from_pattern(&call.pattern, call.fixed, call.extended);
        if symbols.is_empty() {
            continue;
        }
        // Where the search really runs: `cd` dir, then each search path, resolved
        // on disk (`..` and symlinks included) — never textually.
        let dir = match &call.dir {
            Some(d) => base.join(d),
            None => base.to_path_buf(),
        };
        let raw_targets: Vec<PathBuf> =
            if call.paths.is_empty() { vec![dir.clone()] } else { call.paths.iter().map(|p| dir.join(p)).collect() };
        let targets: Vec<PathBuf> = raw_targets.iter().filter_map(|t| std::fs::canonicalize(t).ok()).collect();
        let Some(first) = targets.first() else { continue };
        let Some(r) = index_root_for(first) else { continue };
        if unindexable_root(&r).is_some() || targets.iter().any(|t| !t.starts_with(&r)) {
            continue;
        }
        match &root {
            None => root = Some(r),
            Some(have) if *have != r => continue,
            Some(_) => {}
        }
        let scope = icode_engine::SearchScope { targets, globs: call.globs.clone(), types: call.types.clone() };
        for sym in symbols {
            if !wanted.iter().any(|(w, _)| *w == sym) && !skip(&sym) {
                wanted.push((sym, scope.clone()));
            }
        }
    }
    let root = root?;
    // A read-only connection: never creates `.icode/` or an index, never writes
    // the db. (SQLite may still create the `-wal`/`-shm` sidecars of a WAL-mode
    // db it reads — that is SQLite's reader protocol, not a write.) A missing
    // or foreign-schema index = silence.
    let store = SqliteCodeStore::open_existing_readonly(&root, 50).ok()??;
    let briefs: Vec<icode_engine::SymbolBrief> = wanted
        .iter()
        .take(6)
        .filter_map(|(s, scope)| icode_engine::symbol_brief(&store, s, &root, scope))
        .take(3)
        .collect();
    (!briefs.is_empty()).then_some(briefs)
}

/// The soft hint text for a search call, claimed in the session ledger (cap and
/// no-repeat), or `None`.
fn pre_tool_hint_text(
    input: &icode_engine::PreToolInput,
    base: &std::path::Path,
    state_dir: &std::path::Path,
) -> Option<String> {
    let cap = icode_engine::hint_cap();
    if cap == 0 {
        return None;
    }
    let calls = input.search_calls();
    if calls.is_empty() {
        return None;
    }
    let mut ledger = icode_engine::HintLedger::open(state_dir, &input.session_id)?;
    if ledger.count() >= cap {
        return None;
    }
    let briefs = graph_briefs(&calls, base, |s| ledger.contains(s))?;

    // Claim under the session lock before printing: a cap we cannot record is a
    // cap we cannot keep, and a parallel hook may have taken these symbols.
    let names: Vec<&str> = briefs.iter().map(|b| b.name.as_str()).collect();
    let claimed = ledger.commit(&names, cap).ok()?;
    let briefs: Vec<icode_engine::SymbolBrief> = briefs.into_iter().filter(|b| claimed.contains(&b.name)).collect();
    if briefs.is_empty() {
        return None;
    }
    Some(icode_engine::render_hint(&briefs))
}

fn run_stats(path: &std::path::Path) -> anyhow::Result<()> {
    let store = SqliteCodeStore::open(path).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let s = store.stats().map_err(|e| anyhow::anyhow!(e.to_string()))?;
    println!("files:        {}", s.files);
    println!("functions:    {}", s.functions);
    println!("classes:      {}", s.classes);
    println!("calls:        {}", s.calls);
    println!("imports:      {}", s.imports);
    println!("routes:       {}", s.routes);
    println!("parse_errors: {}", s.parse_errors);
    Ok(())
}

/// Read-only diagnostics: open the store, diagnose drift vs disk + invariants,
/// print a human-readable report, and exit 0 (healthy) or 1 (drift/invariant
/// broken). Never panics — a real failure (e.g. can't open the db) is an `Err`.
fn run_doctor(path: &std::path::Path) -> anyhow::Result<()> {
    let store = SqliteCodeStore::open(path).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let r = icode_engine::diagnose(&store, path).map_err(|e| anyhow::anyhow!(e.to_string()))?;

    println!("healthy:            {}", if r.healthy { "yes" } else { "no" });
    println!("files indexed:      {}", r.files_indexed);
    println!("missing (on disk, not indexed):  {}", r.missing_count);
    println!("outdated (mtime/size drift):     {}", r.outdated_count);
    println!("stale (indexed, gone from disk): {}", r.stale_count);
    println!("parse errors:       {}", r.parse_errors);
    println!("chunks:             {}", r.chunks);
    println!("embedded:           {}", r.embedded);
    println!("pending embeddings: {}", r.pending_embeddings);
    println!("orphan vectors:     {}", r.orphan_vectors);
    println!("ghost chunks:       {}", r.ghost_chunks);
    if r.ghost_chunks > 0 {
        println!(
            "  ↳ chunks from files the index no longer knows — semantic search can still\n     \
             return them. `icode index {}` clears them.",
            path.display()
        );
    }

    print_examples("missing", &r.missing, r.missing_count);
    print_examples("outdated", &r.outdated, r.outdated_count);
    print_examples("stale", &r.stale, r.stale_count);

    if !r.healthy {
        // Drift / broken invariant is a non-zero exit, but NOT a process error
        // (the diagnosis itself succeeded). Re-run `icode index <path>` to heal.
        std::process::exit(1);
    }
    Ok(())
}

/// `icode check-exists <path> "<query>" [--kind …]` — grounded existence oracle.
/// Opens the store, embeds pending chunks best-effort (so the semantic signal is
/// live; a down Ollama just drops it), runs `check_exists`, and prints a
/// human-readable verdict. Read-only.
fn run_check_exists(
    path: &std::path::Path,
    query: &str,
    kind: Option<&str>,
) -> anyhow::Result<()> {
    use icode_core::model::{MatchKind, SymbolKind, Verdict};
    use icode_engine::ExistScope;

    let scope = match kind {
        None | Some("") | Some("any") => ExistScope::Any,
        Some("function") => ExistScope::Function,
        Some("class") => ExistScope::Class,
        Some("route") => ExistScope::Route,
        Some(other) => {
            anyhow::bail!("invalid kind '{other}' (expected function|class|route|any)")
        }
    };

    let store = SqliteCodeStore::open(path).map_err(|e| anyhow::anyhow!(e.to_string()))?;

    // NO embedder, and above all NO `embed_pending`.
    //
    // This used to drain the ENTIRE pending-embed queue before answering. Once indexing
    // went free (vectors are opt-in), that queue is every chunk in the project — so the
    // oracle you are supposed to run BEFORE claiming a feature is missing sat there for
    // minutes embedding the whole codebase. Measured: >2 min on a 2279-function project.
    //
    // It also does not need one. The verdict is built from lexical evidence — a defined
    // name, a route, a body mention. The embedder only ever supplied a "nearest by
    // meaning" LEAD, and that lead is what made the tool dangerous: asked whether
    // `internal-agent` has a metrics page, it answered with `admin_ui` from a different
    // service while the literal `page_metrics` sat in the index.
    let v = icode_engine::check_exists(&store, None, query, scope)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let kind_label = |k: SymbolKind| match k {
        SymbolKind::Function => "fn",
        SymbolKind::Class => "class",
        SymbolKind::FileWindow => "file",
    };
    let mk_label = |m: MatchKind| match m {
        MatchKind::ExactSymbol => "exact_symbol",
        MatchKind::NameToken => "name_token",
        MatchKind::Semantic => "semantic",
        MatchKind::BodyOrString => "body_or_string",
    };
    let verdict = match v.verdict {
        Verdict::Exists => "EXISTS",
        Verdict::Weak => "WEAK",
        Verdict::Absent => "ABSENT",
    };

    println!("verdict:    {verdict}  (confidence {:.2})", v.confidence);
    println!("reason:     {}", v.reason);
    if let Some(b) = &v.best_match {
        let mk = v.match_kind.map(|m| format!("  match_kind={}", mk_label(m))).unwrap_or_default();
        println!(
            "best_match: [{}] {} ({}:{}){mk}",
            kind_label(b.kind),
            b.qualified_name,
            b.path,
            b.line_start
        );
    }
    if !v.evidence.is_empty() {
        println!("evidence:");
        for e in &v.evidence {
            print!(
                "  - [{}] {} ({}:{}) [{}]",
                kind_label(e.hit.kind),
                e.hit.qualified_name,
                e.hit.path,
                e.hit.line_start,
                mk_label(e.match_kind)
            );
            if let Some(s) = &e.hit.snippet {
                print!("  «{s}»");
            }
            println!();
        }
    }
    Ok(())
}

/// Print up to a few example paths for one drift category (nothing if empty).
fn print_examples(label: &str, examples: &[String], total: u64) {
    if examples.is_empty() {
        return;
    }
    println!("  {label} examples ({}/{}):", examples.len(), total);
    for p in examples.iter().take(10) {
        println!("    {p}");
    }
}

fn run_index(path: &std::path::Path) -> anyhow::Result<()> {
    let store = open_store_with_shared_cache(path)?;
    let stats =
        icode_engine::index_path(path, &store).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    println!(
        "indexed {} files: {} functions, {} classes, {} imports, {} calls, {} routes, {} chunks ({} errors)",
        stats.files_indexed,
        stats.functions,
        stats.classes,
        stats.imports,
        stats.calls,
        stats.routes,
        stats.code_chunks,
        stats.errors
    );

    // Indexing is now FREE by default — pure CPU, no model, no GPU.
    //
    // The graph, the identifier-aware lexical search and MinHash similarity all come
    // out of the parse; vectors only power `search mode=semantic|hybrid`, which is no
    // longer the default. Embedding every chunk here meant a plain `icode index` woke
    // a local model and chewed the GPU for a capability most calls never use. Opt in
    // with `ICODE_EMBED=1` (or run `icode embed <path>` later).
    let want_embed = std::env::var("ICODE_EMBED")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    if want_embed {
        keep_model_resident_for_bulk();
        // Best-effort: a down/unreachable Ollama must NOT fail `index`.
        embed_pass(&store, /* hard_fail = */ false)?;
    } else {
        println!(
            "vectors skipped (free mode). Graph + lexical + similarity are ready. \
             For `search mode=semantic`: ICODE_EMBED=1 icode index <path>, or icode embed <path>."
        );
    }
    Ok(())
}

/// Stand-alone catch-up embed pass over an already-indexed db. Unlike the pass
/// folded into `index`, a missing embedder here IS a hard error (the user asked
/// to embed explicitly).
fn run_embed(path: &std::path::Path) -> anyhow::Result<()> {
    keep_model_resident_for_bulk();
    let store = open_store_with_shared_cache(path)?;
    embed_pass(&store, /* hard_fail = */ true)
}

/// Build the configured embedder and drain the pending-chunk queue.
///
/// `hard_fail` controls what happens when the embedder is unhealthy or the embed
/// pass errors: `index` (false) reports how many chunks remain pending and keeps
/// the command successful; `embed` (true) surfaces the error.
fn embed_pass(store: &SqliteCodeStore, hard_fail: bool) -> anyhow::Result<()> {
    let cfg = EmbedConfig::default();
    let embedder = match icode_embed::build_embedder(&cfg) {
        Ok(e) => e,
        Err(e) if !hard_fail => {
            report_pending(store, &cfg.model, &e.to_string());
            return Ok(());
        }
        Err(e) => return Err(anyhow::anyhow!(e.to_string())),
    };

    if let Err(e) = embedder.health() {
        if hard_fail {
            return Err(anyhow::anyhow!(e.to_string()));
        }
        report_pending(store, embedder.model_id(), &e.to_string());
        return Ok(());
    }

    match icode_engine::embed_pending(store, embedder.as_ref(), cfg.batch) {
        Ok(stats) => {
            println!(
                "embedded {} chunks ({} batches)",
                stats.embedded, stats.batches
            );
            Ok(())
        }
        Err(e) if !hard_fail => {
            report_pending(store, embedder.model_id(), &e.to_string());
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!(e.to_string())),
    }
}

/// Print how many chunks still need embedding and why the embedder was skipped.
fn report_pending(store: &SqliteCodeStore, model: &str, reason: &str) {
    use icode_core::traits::CodeWriteStore;
    // Count the remaining queue (cap high; this is a status line, not a hot path).
    let pending = store
        .pending_chunks(model, usize::MAX)
        .map(|p| p.len())
        .unwrap_or(0);
    println!("{pending} chunks pending embedding (ollama unavailable: {reason})");
}

// ──────────────────────────── setup / mcp-config ────────────────────────────

/// Absolute path to THIS binary, for the MCP `command` field. Falls back to the
/// bare name `icode` (resolved via PATH) when the exe path can't be determined.
fn icode_exe_path() -> String {
    resolve_icode_exe()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "icode".to_string())
}

/// The icode binary to launch, resolved afresh, or `None` if no candidate exists.
///
/// `current_exe()` alone is not enough for a long-lived `serve`: after an update
/// replaces the binary, `/proc/self/exe` names `…/icode (deleted)`, and spawning
/// that path failed every time — the watcher could never be restarted. In order:
/// the running binary if it is still on disk; the same path without the
/// ` (deleted)` suffix (the updated binary that replaced it); `argv[0]`; `icode`
/// on `PATH`; `~/.local/bin/icode`. Each must be an existing file.
fn resolve_icode_exe() -> Option<PathBuf> {
    let home_bin = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/bin/icode"));
    let path_bin = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p).map(|d| d.join("icode")).find(|c| c.is_file())
    });
    let argv0 = std::env::args_os().next().map(PathBuf::from).filter(|p| p.components().count() > 1);
    exe_candidates(std::env::current_exe().ok(), argv0, path_bin, home_bin)
        .into_iter()
        .find(|c| c.is_file())
}

/// The ordered launch candidates (see [`resolve_icode_exe`]); split out so the
/// `(deleted)` handling is testable.
fn exe_candidates(
    current: Option<PathBuf>,
    argv0: Option<PathBuf>,
    path_bin: Option<PathBuf>,
    home_bin: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(cur) = current {
        let text = cur.to_string_lossy().to_string();
        match text.strip_suffix(" (deleted)") {
            Some(stripped) => out.push(PathBuf::from(stripped)),
            None => out.push(cur),
        }
    }
    out.extend(argv0);
    out.extend(path_bin);
    out.extend(home_bin);
    out
}

/// Render the Claude Code MCP registration snippet for this binary. Emits `serve`
/// with NO baked path: the server resolves the enclosing working-tree root from its
/// launch cwd at runtime, so ONE registration serves whichever checkout OR git
/// worktree Claude Code opens (no per-worktree config, no stale absolute path).
/// Built by hand (no serde_json dep in the bin); the only interpolated value is the
/// executable path, which we JSON-escape.
fn mcp_config_json() -> String {
    let exe = json_escape(&icode_exe_path());
    format!(
        "{{\n  \"mcpServers\": {{\n    \"icode\": {{\n      \"command\": \"{exe}\",\n      \"args\": [\"serve\"]\n    }}\n  }}\n}}"
    )
}

/// Minimal JSON string escaping (backslash, quote, and the control chars that
/// can appear in a path). Enough to keep the hand-built snippet valid.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

/// The project path to bake into the snippet: the absolute form of the user's
/// argument when given (so the registration is portable), else a placeholder.
fn snippet_project(project_path: Option<&std::path::Path>) -> String {
    match project_path {
        Some(p) => std::fs::canonicalize(p)
            .ok()
            .and_then(|c| c.to_str().map(str::to_string))
            .unwrap_or_else(|| p.display().to_string()),
        None => "/path/to/project".to_string(),
    }
}

/// `icode mcp-config` — print ONLY the JSON registration snippet to stdout
/// (pipe-friendly: `icode mcp-config > .mcp.json`). The snippet is path-free and
/// resolves the served project from the launch dir, so it needs no project argument
/// and works unchanged across every checkout and worktree.
fn run_mcp_config(_project_path: Option<&std::path::Path>) -> anyhow::Result<()> {
    println!("{}", mcp_config_json());
    Ok(())
}

/// `icode setup [project]` — friendly onboarding. Probes Ollama (pulling the
/// embedding model if it's missing), prints the MCP registration snippet, and
/// lists the next steps. Never panics and never returns `Err`: a down/incomplete
/// Ollama degrades to lexical-only and the rest of the guidance still prints.
fn run_setup(project_path: Option<&std::path::Path>) -> anyhow::Result<()> {
    println!("iCode setup — local code-graph + memory RAG\n");

    // Step 1: Ollama / embedding model.
    println!("1. Checking Ollama (embedding backend)");
    let cfg = EmbedConfig::default();
    check_ollama(&cfg);

    // Step 2: MCP registration snippet (path-free — resolves the served project
    // from the launch dir at runtime, so it works across checkouts and worktrees).
    println!("\n2. Connect iCode to Claude Code (MCP server)");
    println!("   Add this to `.mcp.json` in your project root (or your");
    println!("   `~/.claude` settings) so Claude Code launches the iCode server:\n");
    for line in mcp_config_json().lines() {
        println!("   {line}");
    }
    println!("\n   The server serves whichever repo/worktree you open — no path to");
    println!("   edit, and it syncs the code graph on startup so it's always current.");

    // Step 3: next steps. `serve` self-syncs, so indexing is an OPTIONAL pre-warm.
    let hint = snippet_project(project_path);
    let hint = if project_path.is_some() { hint.as_str() } else { "<project>" };
    println!("\n3. Next steps");
    println!("   (optional) icode index  {hint}    # pre-build the graph + embeddings");
    println!("   (optional) icode doctor {hint}    # verify the index is healthy");
    println!("   then connect the MCP server above and use `recall` from Claude Code");

    Ok(())
}

/// Probe Ollama for `setup`: build the embedder, run its health check, and on a
/// missing model attempt `ollama pull <model>` before re-probing. Prints a clear
/// status for every branch; on hard unavailability it prints how to start Ollama
/// and notes the lexical-only fallback. Never returns an error.
fn check_ollama(cfg: &EmbedConfig) {
    let embedder = match icode_embed::build_embedder(cfg) {
        Ok(e) => e,
        Err(e) => {
            println!("   ! could not build embedder: {e}");
            println!("   → semantic search and cross-session memory will be disabled");
            println!("     (lexical code tools still work).");
            return;
        }
    };

    // First probe. Success = Ollama up AND the model is present.
    if embedder.health().is_ok() {
        println!(
            "   ✓ Ollama reachable, model {} ready",
            embedder.model_id()
        );
        return;
    }

    // Health failed. Distinguish "Ollama down" from "model missing" by checking
    // reachability cheaply: if a pull connects, Ollama is up and we just lacked
    // the model. We try the pull unconditionally — it's the right action for the
    // common "fresh machine, model not pulled yet" case, and a clean no-op when
    // the model is already there.
    println!(
        "   model {} not ready — attempting `ollama pull {}`",
        embedder.model_id(),
        embedder.model_id()
    );
    if try_pull_model(embedder.model_id()) {
        // Re-probe after a successful pull.
        if embedder.health().is_ok() {
            println!(
                "   ✓ Ollama reachable, model {} ready",
                embedder.model_id()
            );
            return;
        }
        println!("   ! pull finished but health still failing for {}", embedder.model_id());
    }

    // Either the pull failed to run (ollama binary missing / daemon down) or it
    // ran but health still fails. Give the actionable hint and degrade.
    println!("   ! Ollama not available — start it with: ollama serve");
    println!("     (then re-run `icode setup`; semantic/memory are disabled until then,");
    println!("      lexical code tools work regardless.)");
}

/// Run `ollama pull <model>`, streaming its output to the terminal and waiting
/// for completion. Returns `true` only when the command ran AND exited 0.
/// Any failure to even launch `ollama` (not installed / daemon down) is caught
/// and reported as `false` — never panics.
fn try_pull_model(model: &str) -> bool {
    use std::process::Command;
    match Command::new("ollama").arg("pull").arg(model).status() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            println!("   ! `ollama pull {model}` exited with {status}");
            false
        }
        Err(e) => {
            println!("   ! could not run `ollama pull {model}`: {e}");
            false
        }
    }
}

fn run_serve(path: Option<PathBuf>) -> anyhow::Result<()> {
    // Resolve WHICH project to serve. With no explicit path, anchor at the launch
    // dir's working-tree root — so a git worktree (or any subdir launch) serves its
    // OWN `.icode/index.db`, and one path-free `.mcp.json` works across worktrees.
    let root = resolve_serve_root(path);
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    eprintln!("icode serve: project root = {}", root.display());

    // Several editor windows each hold a long-lived server, so keep one server's
    // footprint small: 16 MiB of SQLite page cache instead of the 64 MiB default
    // tuned for the bulk indexer. Explicit `ICODE_CACHE_KIB` still wins.
    lighten_serve_memory();

    // Build the embedder best-effort BEFORE entering the async runtime (the build
    // + health probe are blocking). A down/unreachable Ollama must NOT fail
    // `serve` — the code-graph tools stay fully useful; only the semantic/hybrid
    // tools degrade. We report which mode we ended up in on stderr (stdout is the
    // MCP stdio transport and must carry only protocol frames).
    let embedder = build_serve_embedder();

    // Build the cross-session memory store from the SAME embedder. The central
    // memory db OWNS an embedder (write-time vectors), so memory is available ONLY
    // when the embedder is. `icode-serve` stays decoupled from `icode-embed`: the
    // bin builds the concrete `SqliteMemoryStore`/`WalStore` and hands it over as
    // `Arc<dyn MemoryStore>`. A build failure degrades to memory-less (never fatal).
    let memory = build_serve_memory(embedder.clone());

    // Serving is async (rmcp/tokio); the rest of the CLI stays sync.
    //
    // Two workers, not one per core: the async side is a single stdio transport
    // plus a heartbeat timer, and every heavy job (the startup pass, embedding
    // drains, tool queries) runs on the separate blocking pool, which grows on
    // demand and shrinks again when idle. The default runtime started a worker per
    // core — ~35 threads on a 16-core machine, multiplied by every concurrent
    // server — to multiplex one pipe.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let served = runtime.block_on(async move {
        let store = Arc::new(open_store_with_shared_cache(&root)?);

        // Incremental graph sync so the served working tree is CURRENT before the
        // first tool call (a fresh worktree indexes its own files here). Best-effort:
        // hash-skips unchanged files, writes only to stderr (stdout is the MCP
        // transport), and any failure degrades to serving the existing graph rather
        // than aborting serve. It is local + parallel (no network), so it does not
        // stall the handshake for a typical tree.
        //
        // ONE EXCEPTION: a root that is `$HOME` (or `/`) is never indexed. `serve`
        // with no path falls back to the launch dir, and outside a repo that is
        // frequently the home directory — which walked every project the user has
        // ever touched into one 4.0 GB index (observed: 64k files, 827k functions,
        // paths under `~/.cache/uv` and `~/.cache/JetBrains`). Excluding tool caches
        // shrinks that, but the honest answer is that "$HOME" is not a project: the
        // graph would answer questions about a codebase nobody is working on.
        // The sync and the watcher both run OFF the handshake path.
        //
        // They used to run inline, so `initialize` was answered only once the whole
        // tree had been walked. On a 16k-file checkout that pass measured 2m18s
        // against an MCP client's 30s connect budget: the client killed the process
        // at 30s, the partial pass was discarded, the next attempt started over, and
        // the server never came up — `icode` was reported as failed, not slow. The
        // pass is now a background task and the handshake completes in milliseconds;
        // graph-reading tools wait on `sync` (bounded) and label answers computed
        // from a graph that is not finished yet, so a cold start degrades to "late
        // and honest" instead of "absent".
        // Whether tools WAIT on the pass depends on what is already in the store.
        //
        // An empty store means this session is the tree's first index: every graph
        // answer before the pass lands is a confident falsehood ("no such symbol",
        // "unreferenced", "UNTESTED"), so tools block briefly and label what they
        // return. A populated store is a RE-sync — the graph is already complete
        // and the pass is only checking freshness — so tools must not queue behind
        // it. That distinction is not academic: a re-sync of an unchanged 16k-file
        // tree indexes 0 files and still takes 75s on a cold page cache, and making
        // every session pay that to re-confirm what it already had is how the
        // handshake got into trouble in the first place. The watcher, plus the next
        // startup pass, is what keeps a re-syncing graph honest.
        //
        // "Populated" means a pass COMPLETED, not merely that rows exist: a first
        // pass killed midway (a client that gave up, a crash) leaves thousands of
        // files and no edges past that point, and counting rows took that fragment
        // for a finished graph forever. `index_path` stamps the store when it gets
        // to the end; without the stamp this session runs the pass and tools wait
        // on it and label what they answer before it lands.
        let has_files = store.stats().map(|s| s.files > 0).unwrap_or(false);
        let already_indexed = has_files && store.index_complete();
        if has_files && !already_indexed {
            if store.index_started() {
                eprintln!("icode serve: the index was never completed (an earlier first pass was cut short) — re-running it");
            } else {
                // Files but neither stamp: written by an iCode that predates them.
                eprintln!("icode serve: index from an older iCode — one full pass to bring it up to date");
            }
        }
        let (signal, sync_handle) = icode_serve::mcp::sync_channel();
        let sync_handle = if already_indexed {
            icode_serve::mcp::SyncHandle::ready()
        } else {
            sync_handle
        };
        let unwritable = store.is_read_only().then_some(
            "its index is not writable (read-only file system or no permission) — serving the existing graph",
        );
        match unindexable_root(&root).or(unwritable) {
            Some(reason) => {
                eprintln!(
                    "icode serve: NOT indexing {} ({reason}). Memory tools work as usual; \
                     for code tools, launch from inside a project or pass a path.",
                    root.display()
                );
                // Nothing will ever be indexed here, so tools must not wait for it.
                signal.finish(icode_serve::mcp::GraphSync::Ready);
            }
            None => {
                // The startup sync is a SNAPSHOT: it makes the graph true at 0 s and
                // steadily less true from then on, as the session edits files. A stale
                // graph does not merely omit things — it asserts that code still
                // exists, still calls what it used to, and is still reachable. An agent
                // believes it.
                //
                // So the watcher is started here rather than left as a chore the user
                // has to remember: one detached daemon per project, flock'd so several
                // editor windows cannot race, idle when nothing changes.
                // `ICODE_NO_DAEMON=1` opts out.
                let want_daemon = std::env::var("ICODE_NO_DAEMON")
                    .map(|v| !matches!(v.trim(), "1" | "true" | "yes" | "on"))
                    .unwrap_or(true);
                // Tell the watcher a client is alive: it exits after a long idle
                // period only when nobody is serving this project. Touched BEFORE
                // the daemon check below, so a daemon on the verge of its idle exit
                // sees this session first.
                //
                // The same tick also re-checks the watcher and respawns it when it is
                // gone — it may have exited on idle in the very instant this session
                // started, or died since. Only once this session's own startup pass
                // is over: two writers walking one tree is the contention the
                // sequential order exists to avoid.
                let startup_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                if want_daemon {
                    let root_hb = root.clone();
                    let done_hb = startup_done.clone();
                    let restarts = Arc::new(std::sync::Mutex::new(WatcherRestarts::default()));
                    touch_serve_heartbeat(&root_hb);
                    tokio::spawn(async move {
                        let mut every = tokio::time::interval(icode_engine::HEARTBEAT_EVERY);
                        every.tick().await; // the first tick is immediate; touched above
                        loop {
                            every.tick().await;
                            let root_tick = root_hb.clone();
                            let done = done_hb.load(std::sync::atomic::Ordering::Acquire);
                            let restarts = restarts.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                touch_serve_heartbeat(&root_tick);
                                if done {
                                    if let Ok(mut r) = restarts.lock() {
                                        r.tick(&root_tick);
                                    }
                                }
                            })
                            .await;
                        }
                    });
                }
                // A LIVE watcher already keeps this graph in lock-step with the tree,
                // so the startup pass would only re-read and re-hash every file to
                // confirm what the watcher already guarantees. That is not free: an
                // MCP client that starts one `serve` per turn (FlowCode runs a fresh
                // `claude -p`, hence a fresh server, on every turn) paid a whole-tree
                // read on every turn, for nothing. Skip it — but only when the store
                // is populated: an empty store means the watcher may still be in its
                // own first pass, and tools must keep waiting on a real one.
                // `ICODE_NO_DAEMON` keeps the pass: then nothing else syncs the graph.
                let live_watcher =
                    if want_daemon && already_indexed { current_daemon(&root) } else { None };
                if let Some(pid) = live_watcher {
                    // Trusting the watcher blindly is not enough: a watcher can be
                    // alive and still have missed events (a stopped process, a
                    // kernel queue overflow, a directory it could not watch), and
                    // nothing would ever repair that. A stat-only reconcile is the
                    // cheap middle: one walk and one stat per file, no reads unless
                    // a file's mtime/size disagrees with the index.
                    let store_bg = store.clone();
                    let root_bg = root.clone();
                    let done_bg = startup_done.clone();
                    tokio::task::spawn_blocking(move || {
                        let state =
                            match icode_engine::reconcile_by_stat(&root_bg, store_bg.as_ref(), &root_bg) {
                                Ok(s) => {
                                    eprintln!(
                                        "icode serve: watcher already running (pid {pid}) — skipping the \
                                         startup pass; stat check: {} reindexed, {} deleted, {} unchanged",
                                        s.files_indexed, s.files_deleted, s.files_skipped
                                    );
                                    icode_serve::mcp::GraphSync::Ready
                                }
                                Err(e) => {
                                    eprintln!("icode serve: stat check failed ({e}); serving existing index");
                                    icode_serve::mcp::GraphSync::Failed
                                }
                            };
                        signal.finish(state);
                        done_bg.store(true, std::sync::atomic::Ordering::Release);
                    });
                } else {
                    let store_bg = store.clone();
                    let root_bg = root.clone();
                    let done_bg = startup_done.clone();
                    tokio::task::spawn_blocking(move || {
                        // Best-effort: hash-skips unchanged files, writes only to stderr
                        // (stdout is the MCP transport), and any failure degrades to
                        // serving the existing graph rather than aborting serve.
                        let state = match icode_engine::index_path(&root_bg, store_bg.as_ref()) {
                            Ok(s) => {
                                eprintln!(
                                    "icode serve: graph synced ({} indexed, {} skipped, {} errors)",
                                    s.files_indexed, s.files_skipped, s.errors
                                );
                                icode_serve::mcp::GraphSync::Ready
                            }
                            Err(e) => {
                                eprintln!(
                                    "icode serve: graph sync skipped ({e}); serving existing index"
                                );
                                icode_serve::mcp::GraphSync::Failed
                            }
                        };
                        // Release the waiting tools BEFORE spawning the watcher: the
                        // graph is already complete at this point, and daemon startup
                        // is not something a tool call should queue behind.
                        signal.finish(state);
                        done_bg.store(true, std::sync::atomic::Ordering::Release);

                        // Started after the pass, not alongside it: two writers on one
                        // SQLite file is a contention the sequential order avoids.
                        if want_daemon {
                            match current_daemon(&root_bg) {
                                Some(pid) => {
                                    eprintln!("icode serve: watcher already running (pid {pid})")
                                }
                                // Never fatal: a served snapshot is still useful. A
                                // watcher that does not come up is retried by the
                                // heartbeat tick, with backoff.
                                None => match spawn_daemon(&root_bg).map_err(|e| e.to_string()).and_then(|sp| {
                                    await_daemon_up(&root_bg, &sp, std::time::Duration::from_secs(10))
                                }) {
                                    Ok(pid) => {
                                        eprintln!("icode serve: watcher started (pid {pid}) — the graph stays live")
                                    }
                                    Err(e) => eprintln!("icode serve: could not start the watcher ({e})"),
                                },
                            }
                        }
                    });
                }
            }
        }

        // Bulk embedding on startup is OPT-IN: `serve` must stay light. A developer
        // keeps several editor windows open and EACH spawns its own server — auto-
        // draining from every one of them hammers the local model and pins it (~800 MB)
        // in RAM. Default OFF: the graph is lexical + structural immediately, and
        // semantic fills lazily via query-time JIT or an explicit `icode embed`.
        // Set `ICODE_SERVE_EMBED=1` to restore the background drain. When it does run,
        // `embed_pending` locks the store per batch (the network `embed` call is
        // outside the lock), so it never starves the serving reads.
        let drain_enabled = std::env::var("ICODE_SERVE_EMBED")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
        if !drain_enabled {
            eprintln!(
                "icode serve: background embedding off (default); semantic fills via \
                 JIT / `icode embed`. Set ICODE_SERVE_EMBED=1 to drain on startup."
            );
        } else if let Some(emb) = embedder.clone() {
            let store_bg = store.clone();
            let batch = EmbedConfig::default().batch;
            tokio::task::spawn_blocking(move || {
                match icode_engine::embed_pending(store_bg.as_ref(), emb.as_ref(), batch) {
                    Ok(s) => eprintln!(
                        "icode serve: embeddings drained ({} embedded, {} batches)",
                        s.embedded, s.batches
                    ),
                    Err(e) => eprintln!("icode serve: embedding drain skipped ({e})"),
                }
            });
        }

        // Pass the project root so the `doctor` MCP tool can reconcile the index
        // against the live source tree (it walks `root` like the indexer does).
        icode_serve::serve_stdio(store, root, embedder, memory, sync_handle).await
    });

    // Once the transport is gone the process has nothing left to serve, so it
    // must EXIT NOW. Dropping the runtime instead would wait for the startup
    // sync (a `spawn_blocking` task that cannot be cancelled) — 67 s on a 16k-file
    // tree with a cold page cache. An MCP client that closes a server during the
    // handshake (Claude Code does, on a pre-init probe it cannot get an answer
    // to) then waits for the exit to respawn it, gives up at 30 s, and reports the
    // server as failed. Cutting the pass short cannot corrupt the index — every
    // file is written in its own SQLite transaction — and the next launch
    // re-syncs what is left. The one thing it can leave behind is a pass killed
    // after its last file write but before edge resolution: those edges and
    // ranks then wait for the next file change. The watcher is not started
    // either; the next complete pass starts it.
    runtime.shutdown_background();
    served
}

/// Refresh `<root>/.icode/serve.heartbeat`'s mtime — the "a client is alive"
/// signal the watcher daemon's idle exit reads. Best-effort: a failure only means
/// the daemon may exit after its idle period and be restarted by the next serve.
fn touch_serve_heartbeat(root: &std::path::Path) {
    let path = root.join(".icode").join(icode_engine::SERVE_HEARTBEAT);
    let touched = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()));
    if let Err(e) = touched {
        eprintln!("icode serve: could not refresh {} ({e})", path.display());
    }
}

/// `icode web <path> [--port N]` — open the store and serve the local web
/// dashboard on `127.0.0.1:<port>` (default 7420). Mirrors `serve`: builds the
/// embedder + cross-session memory best-effort BEFORE the async runtime (a down
/// Ollama degrades code search to lexical and disables the memory views, never
/// fatal). Binding is loopback-only — the locality invariant is enforced in
/// `icode-serve::web::serve`, not configurable here. The startup URL is printed
/// to stderr by the serve layer.
fn run_web(path: PathBuf, port: u16) -> anyhow::Result<()> {
    lighten_serve_memory();
    let embedder = build_serve_embedder();
    let memory = build_serve_memory(embedder.clone());

    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let store = open_store_with_shared_cache(&path)?;
        icode_serve::serve_web(Arc::new(store), embedder, memory, port).await
    })
}

/// `icode daemon run <path>` — foreground live-indexing daemon. Opens the store and
/// watches the tree until Ctrl-C, keeping the GRAPH in lock-step with the source.
/// It does NOT embed: vectors are refreshed on demand by the semantic tools (or
/// `icode embed`), so a `git checkout` storm never churns the embedder. The
/// single-writer PID-lock inside `run_daemon` rejects a second daemon on the same
/// project with a clear error.
/// The PID of the daemon watching `root`, if one is alive.
///
/// Liveness is the daemon's flock on `.icode/daemon.lock` ([`icode_engine::DaemonLock::is_held`]):
/// the kernel holds it exactly as long as the daemon process lives. The PID in the
/// file is only read once the lock says a daemon is alive, and only to display or
/// signal it — the holder writes its own PID right after taking the lock, so it
/// names the holder.
///
/// It used to be the other way round: read the PID, then probe it with signal 0,
/// `/proc/<pid>/stat` (zombies) and `/proc/<pid>/cmdline` (an `icode` binary). That
/// still lied on PID reuse by ANOTHER icode process — a `serve`, a hook, a second
/// daemon for another project — and with daemons now exiting when idle a stale
/// PID is the normal case. A `serve` that believed it skipped its startup pass and
/// never started a watcher, leaving the graph stale for the whole session.
///
/// `None` also when the lock is held but the PID cannot be read yet (a daemon in
/// the instant between locking and writing it): the caller then spawns a daemon
/// that loses the lock race and exits, which is harmless.
fn daemon_pid(root: &std::path::Path) -> Option<i32> {
    daemon_info(root).map(|(pid, _)| pid)
}

/// [`daemon_pid`] plus the version that daemon recorded in `daemon.version`
/// (`None` for a daemon from before versions were recorded).
fn daemon_info(root: &std::path::Path) -> Option<(i32, Option<String>)> {
    if !icode_engine::DaemonLock::is_held(root) {
        return None;
    }
    for _ in 0..5 {
        let parsed = std::fs::read_to_string(root.join(".icode/daemon.lock"))
            .ok()
            .map(|s| icode_engine::parse_lock_file(&s));
        if let Some((Some(pid), in_lock)) = parsed {
            return Some((pid, icode_engine::daemon_version(root, pid).or(in_lock)));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    None
}

/// `(major, minor, patch)` of a `x.y.z` version, `None` if it is not one.
fn semver(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().split(['.', '-', '+']).map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// Why the running daemon should be replaced by one from THIS binary, or `None`.
///
/// After an update `serve` used to trust the old daemon forever: the watcher kept
/// running old code (old parsers, old grading) against a graph every new reader
/// interpreted with new rules. A daemon is outdated when it records no version
/// (it predates the field), an OLDER one, or its binary was replaced on disk.
/// Never when this process is itself the stale one (its own binary is gone) or the
/// daemon is newer — two generations of `serve` would otherwise take turns killing
/// each other's daemon.
fn daemon_outdated(
    daemon_version: Option<&str>,
    daemon_exe_deleted: bool,
    self_exe_deleted: bool,
    own_version: &str,
) -> Option<String> {
    if self_exe_deleted {
        return None;
    }
    if daemon_exe_deleted {
        return Some("its binary was replaced on disk".into());
    }
    match daemon_version {
        None => Some(format!("it records no version (older than {own_version})")),
        Some(v) => match (semver(v), semver(own_version)) {
            (Some(theirs), Some(ours)) if theirs < ours => Some(format!("it is version {v}, this binary is {own_version}")),
            _ => None,
        },
    }
}

/// Whether `/proc/<pid>/exe` (or our own, for `"self"`) names a deleted file.
fn proc_exe_deleted(pid: &str) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.to_string_lossy().ends_with(" (deleted)"))
        .unwrap_or(false)
}

/// The live daemon for `root` if it is current. An outdated one (see
/// [`daemon_outdated`]) is asked to stop (SIGINT, as Ctrl-C) and, once its lock is
/// released, `None` is returned so the caller starts a daemon from this binary. If
/// it does not stop in time it is kept: an old watcher beats none.
fn current_daemon(root: &std::path::Path) -> Option<i32> {
    let (pid, version) = daemon_info(root)?;
    // A current daemon is the common case: return it. (`?` here used to turn
    // "not outdated" into "no daemon", so every serve restarted a live watcher.)
    let Some(why) = daemon_outdated(
        version.as_deref(),
        proc_exe_deleted(&pid.to_string()),
        proc_exe_deleted("self"),
        icode_engine::DAEMON_VERSION,
    ) else {
        return Some(pid);
    };
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    if !cmdline_is_icode(&cmdline) {
        return Some(pid); // the lock's pid is not an icode process: do not signal it
    }
    eprintln!("icode serve: watcher pid {pid} is outdated ({why}) — replacing it");
    // SAFETY: plain kill(2) on a pid we just verified is an icode process.
    if unsafe { libc::kill(pid, libc::SIGINT) } != 0 {
        return Some(pid);
    }
    for _ in 0..100 {
        if !icode_engine::DaemonLock::is_held(root) {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    eprintln!("icode serve: outdated watcher pid {pid} did not stop within 10s — keeping it for now");
    Some(pid)
}

/// True when `/proc/<pid>/stat` reports state `Z` (exited, not yet reaped).
///
/// The state is the field after the comm field, and comm is an arbitrary string in
/// parentheses that may itself contain spaces and `)` — so the parse anchors on the
/// LAST `)` instead of splitting on whitespace from the left.
fn is_zombie(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false; // no /proc (or no permission): not evidence of a zombie
    };
    proc_state(&stat) == Some('Z')
}

/// The state character out of a `/proc/<pid>/stat` line, or `None` if it is not
/// parseable. Split out from [`is_zombie`] so the parse is testable without a
/// real zombie process.
fn proc_state(stat: &str) -> Option<char> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().next()?.chars().next()
}

/// Whether a raw `/proc/<pid>/cmdline` (NUL-separated argv) belongs to an icode
/// process. Empty input means "cannot tell" and answers true — this is a
/// tie-breaker against pid reuse, never an authorisation check.
fn cmdline_is_icode(cmdline: &[u8]) -> bool {
    if cmdline.is_empty() {
        return true;
    }
    let argv0 = cmdline.split(|b| *b == 0).next().unwrap_or_default();
    let argv0 = String::from_utf8_lossy(argv0);
    let exe = argv0.rsplit('/').next().unwrap_or(&argv0);
    exe.starts_with("icode")
}

/// `icode daemon start <path>` — spawn the watcher DETACHED and return immediately.
///
/// Without this the daemon was foreground-only, so in practice nobody ran one and the
/// graph went stale between indexes — which is worse than it sounds, because a stale
/// graph does not merely omit things, it ASSERTS things that are no longer true.
///
/// Detachment is `setsid` in the child: a new session with no controlling terminal, so
/// closing the shell does not SIGHUP it. Output goes to `<path>/.icode/daemon.log`.
/// Idempotent — the flock in the child decides who wins, so a double `start` is safe.
fn run_daemon_start(path: &std::path::Path) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(pid) = current_daemon(&root) {
        println!("daemon already running for {} (pid {pid})", root.display());
        return Ok(());
    }
    let spawned = spawn_daemon(&root)?;

    // The child writes its PID into the lock file only once it has taken the flock, so
    // reading it immediately races and reports "not running" for a daemon that is in
    // fact starting. Wait briefly for it to appear rather than lie.
    match await_daemon_up(&root, &spawned, std::time::Duration::from_secs(2)) {
        Ok(pid) => println!(
            "daemon started for {} (pid {pid}) — logging to {}",
            root.display(),
            root.join(".icode/daemon.log").display()
        ),
        Err(why) => println!(
            "daemon for {} is not up ({why}) — check {}",
            root.display(),
            root.join(".icode/daemon.log").display()
        ),
    }
    Ok(())
}

/// Size past which `daemon.log` is rotated when a new daemon is spawned (the
/// running daemon applies the same limit to itself).
const DAEMON_LOG_MAX_BYTES: u64 = icode_engine::DAEMON_LOG_MAX_BYTES;

/// If `path` is larger than `max` bytes, move it to `<path>.1` (replacing an older
/// `.1`) so the next writer starts a fresh file. The daemon log used to be opened
/// append-only forever and was observed at 202 MB. Rotating at spawn is enough: a
/// running daemon holds its own fd, and only one daemon per project runs at a time.
/// Best-effort — a failed rename just keeps appending.
fn rotate_log_if_larger(path: &std::path::Path, max: u64) {
    let Ok(meta) = std::fs::metadata(path) else { return };
    if meta.len() <= max {
        return;
    }
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    let _ = std::fs::rename(path, std::path::PathBuf::from(rotated));
}

/// A spawned daemon: its pid and, once it has exited, how.
struct SpawnedDaemon {
    pid: u32,
    exit: Arc<std::sync::Mutex<Option<std::process::ExitStatus>>>,
}

/// Spawn `icode daemon run <root>` in its own session, logging to `.icode/daemon.log`.
/// Non-blocking: the child is waited for on a reaper thread.
///
/// The `Child` used to be dropped unwaited, so a long-lived `serve` collected one
/// zombie per watcher that exited (idle exit, crash, a lost lock race) — and with
/// a restart every minute, one per minute. The reaper also records the exit in
/// `daemon.log`, which is the only place a reason survives.
fn spawn_daemon(root: &std::path::Path) -> anyhow::Result<SpawnedDaemon> {
    let exe = resolve_icode_exe().ok_or_else(|| {
        anyhow::anyhow!("no icode binary to launch (the running one was deleted and none is on PATH or in ~/.local/bin)")
    })?;
    spawn_daemon_with(&exe, root)
}

/// [`spawn_daemon`] with an explicit program (tests use a stand-in).
fn spawn_daemon_with(exe: &std::path::Path, root: &std::path::Path) -> anyhow::Result<SpawnedDaemon> {
    use std::os::unix::process::CommandExt;

    let dir = root.join(".icode");
    std::fs::create_dir_all(&dir)?;
    let log_path = dir.join("daemon.log");
    rotate_log_if_larger(&log_path, DAEMON_LOG_MAX_BYTES);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log.try_clone()?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon")
        .arg("run")
        .arg(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(log_err));
    unsafe {
        // SAFETY: `setsid` is async-signal-safe and this runs in the forked child
        // before exec. It detaches the child from our controlling terminal so the
        // watcher outlives the shell that started it.
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let exit = Arc::new(std::sync::Mutex::new(None));
    let exit_rx = exit.clone();
    let started = std::time::Instant::now();
    std::thread::Builder::new().name("icode-daemon-reaper".into()).spawn(move || {
        if let Ok(status) = child.wait() {
            if let Ok(mut log) = std::fs::OpenOptions::new().append(true).open(&log_path) {
                use std::io::Write;
                let _ = writeln!(
                    log,
                    "icode: watcher pid {pid} exited ({status}) after {}s",
                    started.elapsed().as_secs()
                );
            }
            if let Ok(mut slot) = exit_rx.lock() {
                *slot = Some(status);
            }
        }
    })?;
    Ok(SpawnedDaemon { pid, exit })
}

/// Wait up to `wait` for a spawned daemon to take its lock. `Err(reason)` when it
/// exited first (with its status and the last line it logged) or never showed up.
fn await_daemon_up(root: &std::path::Path, spawned: &SpawnedDaemon, wait: std::time::Duration) -> Result<i32, String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(pid) = daemon_pid(root) {
            return Ok(pid);
        }
        let exited = spawned.exit.lock().ok().and_then(|s| *s);
        if let Some(status) = exited {
            // A rival that won the lock race also exits: that is success.
            if let Some(pid) = daemon_pid(root) {
                return Ok(pid);
            }
            return Err(format!("pid {} exited ({status}): {}", spawned.pid, last_daemon_log_line(root)));
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("pid {} did not take the lock within {}s", spawned.pid, wait.as_secs()));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The last line the daemon wrote before the reaper's own exit note.
fn last_daemon_log_line(root: &std::path::Path) -> String {
    let text = std::fs::read_to_string(root.join(".icode/daemon.log")).unwrap_or_default();
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty() && !l.starts_with("icode: watcher pid"))
        .unwrap_or("(no log output)")
        .chars()
        .take(300)
        .collect()
}

/// Delay before the next restart after `failures` consecutive failed ones: one
/// heartbeat, doubling, capped at an hour. A watcher that cannot start (a broken
/// tree, an unwritable `.icode`) used to be respawned every minute forever.
fn restart_backoff(failures: u32) -> std::time::Duration {
    let base = icode_engine::HEARTBEAT_EVERY.as_secs().max(1);
    let secs = base.saturating_mul(1u64 << failures.saturating_sub(1).min(16));
    std::time::Duration::from_secs(secs.min(3600))
}

/// Restart bookkeeping for one serve's watcher.
#[derive(Default)]
struct WatcherRestarts {
    failures: u32,
    next_try: Option<std::time::Instant>,
}

impl WatcherRestarts {
    /// Restart the watcher if it is gone and the backoff allows; logs the outcome.
    fn tick(&mut self, root: &std::path::Path) {
        if current_daemon(root).is_some() {
            self.failures = 0;
            self.next_try = None;
            return;
        }
        let now = std::time::Instant::now();
        if self.next_try.is_some_and(|t| now < t) {
            return;
        }
        let outcome = spawn_daemon(root)
            .map_err(|e| e.to_string())
            .and_then(|sp| await_daemon_up(root, &sp, std::time::Duration::from_secs(10)));
        match outcome {
            Ok(pid) => {
                eprintln!("icode serve: watcher was gone — restarted it (pid {pid})");
                self.failures = 0;
                self.next_try = None;
            }
            Err(why) => {
                self.failures += 1;
                let wait = restart_backoff(self.failures);
                self.next_try = Some(now + wait);
                eprintln!(
                    "icode serve: could not restart the watcher ({why}); attempt {}, next in {}s",
                    self.failures,
                    wait.as_secs()
                );
            }
        }
    }
}

/// `icode daemon status <path>`.
fn run_daemon_status(path: &std::path::Path) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match daemon_info(&root) {
        Some((pid, version)) => println!(
            "daemon RUNNING for {} (pid {pid}, version {})",
            root.display(),
            version.as_deref().unwrap_or("unknown")
        ),
        None => println!("no daemon for {} — the graph is only as fresh as the last index", root.display()),
    }
    Ok(())
}

/// `icode daemon stop <path>` — SIGTERM the watcher. The flock is released by the
/// kernel when it exits, so no lock file needs cleaning up.
fn run_daemon_stop(path: &std::path::Path) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match daemon_pid(&root) {
        Some(pid) => {
            if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
                println!("daemon stopped for {} (pid {pid})", root.display());
            } else {
                println!("could not signal pid {pid}: {}", std::io::Error::last_os_error());
            }
        }
        None => println!("no daemon running for {}", root.display()),
    }
    Ok(())
}

fn run_daemon_cmd(path: &std::path::Path) -> anyhow::Result<()> {
    let store = SqliteCodeStore::open(path).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    icode_engine::run_daemon(path, store).map_err(|e| anyhow::anyhow!(e.to_string()))
}

/// Central memory db path (`~/.icode/icode.db`). `~` is expanded against `$HOME`
/// here so the store's `open` gets an absolute path (its own tilde-expansion is a
/// belt-and-braces fallback). Falls back to the literal `~/...` if `$HOME` is
/// unset (the store will then try to expand it, or fail cleanly).
fn central_db_path() -> String {
    // Test/ops escape hatch: point every memory consumer (serve, hooks) at an
    // alternate central db without touching the real one.
    if let Ok(p) = std::env::var("ICODE_DB_PATH") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    match std::env::var("HOME") {
        Ok(home) => format!("{home}/.icode/icode.db"),
        Err(_) => "~/.icode/icode.db".to_string(),
    }
}

/// Open a code store for an EMBEDDING path (index / embed / serve / web) with the
/// SHARED central embed cache attached: an identical chunk is embedded ONCE per
/// machine and reused across every project, git worktree, and re-clone. Read-only
/// paths (stats/doctor/check_exists) and the graph-only daemon skip it and open the
/// store plainly.
fn open_store_with_shared_cache(path: &std::path::Path) -> anyhow::Result<SqliteCodeStore> {
    SqliteCodeStore::open(path)
        .and_then(|s| s.with_embed_cache_db(&central_db_path()))
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

/// Trim a LONG-LIVED server's footprint. A developer keeps several editor windows
/// open and each spawns its own `serve`/`web` process, so the 64 MiB SQLite page
/// cache tuned for the bulk indexer multiplies across them. Drop it to 16 MiB unless
/// the user set `ICODE_CACHE_KIB` explicitly. Must run BEFORE the store is opened —
/// the pragma is applied at connection time.
fn lighten_serve_memory() {
    if std::env::var_os("ICODE_CACHE_KIB").is_none() {
        std::env::set_var("ICODE_CACHE_KIB", "16384");
    }
}

/// Bulk embed paths (`icode index` / `icode embed`) keep the model resident BETWEEN
/// batches; otherwise the light interactive default (`keep_alive=0s`) would unload
/// and reload it once per batch. Interactive paths (serve/web) keep the light
/// default so an occasional embed never pins the model in RAM. Explicit env wins.
fn keep_model_resident_for_bulk() {
    if std::env::var_os("ICODE_OLLAMA_KEEP_ALIVE").is_none() {
        std::env::set_var("ICODE_OLLAMA_KEEP_ALIVE", "5m");
    }
}

/// Build the cross-session memory store for `serve`, wrapped in the WAL audit
/// decorator. Returns `None` (memory-less mode) when the embedder could not be
/// built at all or the central db could not be opened — `serve` never fails here.
/// A stderr note records the resulting mode (stdout is the MCP transport).
///
/// Opening the store needs the embedder's `dim()`, not a live backend, so a down
/// Ollama no longer costs the session its memory: reads degrade to lexical and
/// writes fail per call until the backend answers.
fn build_serve_memory(
    embedder: Option<Arc<dyn icode_core::traits::Embedder>>,
) -> Option<Arc<dyn icode_core::traits::MemoryStore>> {
    use icode_engine::{SqliteMemoryStore, WalStore};

    let embedder = match embedder {
        Some(e) => e,
        None => {
            eprintln!("cross-session memory disabled: no embedder (lexical code tools only)");
            return None;
        }
    };

    let db_path = central_db_path();
    let base = match SqliteMemoryStore::open(&db_path, embedder) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cross-session memory disabled: cannot open {db_path}: {e}");
            return None;
        }
    };

    // WAL audit log lives next to the central db (`~/.icode/wal.jsonl`).
    let wal_path = match std::env::var("HOME") {
        Ok(home) => format!("{home}/.icode/wal.jsonl"),
        Err(_) => "~/.icode/wal.jsonl".to_string(),
    };
    let store: Arc<dyn icode_core::traits::MemoryStore> =
        Arc::new(WalStore::new(Arc::new(base), wal_path));
    eprintln!("cross-session memory enabled (db {db_path})");
    Some(store)
}

/// The embed config for one-shot commands (`hook stop`, `icode host`), with the
/// test/ops override `ICODE_EMBED_BACKEND`: `fake` = the deterministic offline
/// embedder (CI, no Ollama), `none` = no embedder at all (`None`), anything else
/// replaces the backend name.
fn embed_config_from_env() -> Option<EmbedConfig> {
    let mut cfg = EmbedConfig::default();
    if let Ok(backend) = std::env::var("ICODE_EMBED_BACKEND") {
        let backend = backend.trim().to_ascii_lowercase();
        if backend == "none" {
            return None;
        }
        if !backend.is_empty() {
            cfg.backend = backend;
        }
    }
    Some(cfg)
}

/// Build the configured embedder for `serve`, probe its health, and report the
/// resulting mode on stderr. Returns `None` only when the embedder cannot be
/// BUILT (an unsupported backend — a config error no retry fixes); `serve` never
/// fails here.
///
/// A failed health probe deliberately still returns the embedder. The probe is one
/// sample at process start, and Ollama is started by hand on many machines: latching
/// "disabled" on that sample was the single largest source of icode behaving
/// differently from one session to the next — a server launched a minute before
/// Ollama ran the WHOLE session with no semantic search and, because the central
/// memory store owns the embedder, no cross-session memory at all, while the next
/// window had both. Every consumer already treats an embed error as a reason to
/// degrade for that call, so keeping the embedder costs a failed HTTP request per
/// call while Ollama is down and recovers by itself the moment it is up.
fn build_serve_embedder() -> Option<Arc<dyn icode_core::traits::Embedder>> {
    use icode_core::traits::Embedder;
    let cfg = EmbedConfig::default();
    let embedder = match icode_embed::build_embedder(&cfg) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("semantic search disabled: {e} (lexical only)");
            return None;
        }
    };
    match embedder.health() {
        Ok(()) => eprintln!("semantic search enabled (model {})", embedder.model_id()),
        Err(e) => eprintln!(
            "semantic search degraded: {e} (lexical only for now; recovers automatically once the backend answers)"
        ),
    }
    // Box<dyn Embedder> → Arc<dyn Embedder>.
    let arc: Arc<dyn Embedder> = Arc::from(embedder);
    Some(arc)
}

// ──────────────────────────── Claude Code lifecycle hooks ────────────────────────────
//
// Claude Code runs an external command on lifecycle events (SessionStart,
// PreCompact, …), reads its stdout, and — when the stdout is a JSON object of the
// shape `{"hookSpecificOutput": {"hookEventName": "<event>", "additionalContext":
// "<text>"}}` — injects `additionalContext` into the model's context for that
// turn. Our `icode hook …` subcommands print exactly that.
//
// Hard contract for EVERY hook: be fast, print a VALID JSON object (or nothing),
// and NEVER fail the process. A down Ollama, a missing central db, a poisoned
// lock — all degrade to a minimal/empty `additionalContext` and exit 0. A hook
// that errored or hung would stall Claude Code on every event.

/// How many recent project memories `session-start` surfaces.
const HOOK_SESSION_PROJECT_N: usize = 6;
/// How many developer-profile notes `session-start` surfaces.
const HOOK_SESSION_PROFILE_N: usize = 5;
/// How many recent project rows are scanned to find [`HOOK_SESSION_PROJECT_N`]
/// that are not auto-summary drafts.
const HOOK_SESSION_SCAN_N: usize = 60;
/// Per-line content cap in the injected context (keeps the prompt budget small).
const HOOK_LINE_MAX: usize = 200;
/// Cap for an always-on profile rule: a rule cut mid-sentence loses its point.
const HOOK_RULE_LINE_MAX: usize = 600;

/// Basename of a path, `None` if empty/unnameable.
fn basename_str(d: &std::path::Path) -> Option<String> {
    d.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// Why a directory maps to the bucket it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BucketSource {
    /// `<root>/.icode-project` names the bucket.
    Marker,
    /// A linked worktree, named after its MAIN checkout.
    Worktree,
    /// The repo root's directory name.
    Basename,
}

impl BucketSource {
    fn as_str(self) -> &'static str {
        match self {
            BucketSource::Marker => "marker",
            BucketSource::Worktree => "worktree",
            BucketSource::Basename => "basename",
        }
    }
}

/// The memory bucket a git repo maps to: its name, the root it was taken from (the
/// MAIN checkout for a linked worktree) and the rule that produced it.
#[derive(Clone, Debug)]
struct RepoBucket {
    name: String,
    root: PathBuf,
    source: BucketSource,
}

/// The bucket named by `root` itself: the name declared in its `.icode-project`
/// marker (so several repos can share one bucket), else its directory name.
fn bucket_at(root: &std::path::Path, via_worktree: bool) -> Option<RepoBucket> {
    if let Some(name) = icode_engine::project_marker(root) {
        return Some(RepoBucket { name, root: root.to_path_buf(), source: BucketSource::Marker });
    }
    basename_str(root)
        .filter(|name| icode_engine::validate_bucket_name(name).is_ok())
        .map(|name| RepoBucket {
        name,
        root: root.to_path_buf(),
        source: if via_worktree { BucketSource::Worktree } else { BucketSource::Basename },
    })
}

/// Given the `.git` FILE of a linked worktree, resolve the MAIN repository's
/// working-tree root, so every worktree of a repo maps to the SAME project name
/// (no per-worktree memory bucket). A linked worktree's `.git` is a file
/// `gitdir: <repo>/.git/worktrees/<name>`; the shared git dir is that dir's
/// `commondir` pointer (usually `../..` → `<repo>/.git`), whose parent is the main
/// working tree. Returns `None` when this is not a resolvable worktree pointer
/// (e.g. a submodule, whose `.git` also is a file but has no `worktrees/` segment)
/// — the caller then falls back to the worktree dir's own basename.
fn worktree_main_root(dot_git_file: &std::path::Path, worktree_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string(dot_git_file).ok()?;
    let gitdir = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    let gitdir_abs = if std::path::Path::new(gitdir).is_absolute() {
        std::path::PathBuf::from(gitdir)
    } else {
        worktree_dir.join(gitdir)
    };
    // Only remap TRUE worktrees (…/.git/worktrees/<name>); leave submodules etc.
    if !gitdir_abs.components().any(|c| c.as_os_str() == "worktrees") {
        return None;
    }
    // Shared git dir: the `commondir` pointer if present, else strip `worktrees/<name>`.
    let common = match std::fs::read_to_string(gitdir_abs.join("commondir")) {
        Ok(rel) => {
            let rel = rel.trim();
            if std::path::Path::new(rel).is_absolute() {
                std::path::PathBuf::from(rel)
            } else {
                gitdir_abs.join(rel)
            }
        }
        Err(_) => gitdir_abs.parent()?.parent()?.to_path_buf(),
    };
    // Canonicalize to fold any `..` from the relative `commondir`; the shared dir is
    // `<repo>/.git`, so its parent is the main working-tree root.
    let common = std::fs::canonicalize(&common).unwrap_or(common);
    if common.file_name().map(|n| n == ".git").unwrap_or(false) {
        common.parent().map(|p| p.to_path_buf())
    } else {
        Some(common)
    }
}

/// Basename of the enclosing GIT REPO root for `dir`: walk up until a `.git` entry
/// is found. A `.git` DIRECTORY marks a normal checkout (this dir is the root). A
/// `.git` FILE marks a linked worktree (or submodule): for a worktree we remap to
/// the MAIN repo root via [`worktree_main_root`] so all worktrees share one project
/// name; anything else falls back to this dir's own basename. `None` if `dir` is
/// not inside a git repo.
///
/// This is the strong, subdirectory- and casing-stable "which project" signal
/// (`…/iCode/crates/foo` → `iCode`, `Onyx`/`onyx` can't split), and it treats a
/// worktree as the SAME project as its main checkout instead of a fresh bucket.
fn git_root_basename(dir: &std::path::Path) -> Option<String> {
    repo_bucket(dir).map(|b| b.name)
}

/// [`git_root_basename`] with its provenance: the enclosing repo's bucket, the root
/// it was derived from and why. `None` outside a git repo.
fn repo_bucket(dir: &std::path::Path) -> Option<RepoBucket> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let dot_git = d.join(".git");
        match std::fs::metadata(&dot_git) {
            Ok(m) if m.is_dir() => return bucket_at(d, false),
            Ok(m) if m.is_file() => {
                return worktree_main_root(&dot_git, d)
                    .and_then(|root| bucket_at(&root, true))
                    .or_else(|| bucket_at(d, false));
            }
            _ => {}
        }
        cur = d.parent();
    }
    None
}

/// True if `dir` is a throwaway / container location that must NOT mint its own
/// memory bucket: the home directory itself, or a temp/scratch dir. Running a hook
/// from such a cwd (with no `--project` and no enclosing repo) is what produced the
/// junk projects `worker` (== `$HOME`), `tmp`, and `scratchpad` that polluted
/// cross-project listings — those now collapse to `general` instead. Keyed on the
/// basename (and an exact `$HOME` match), NOT a path prefix, so a real project that
/// merely lives under a system temp root (e.g. a test's tempdir) is unaffected.
fn is_throwaway_dir(dir: &std::path::Path) -> bool {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && dir == std::path::Path::new(&home) {
            return true;
        }
    }
    matches!(
        dir.file_name().and_then(|n| n.to_str()),
        Some("tmp") | Some("temp") | Some("scratchpad") | Some(".cache")
    )
}

/// Resolve the project name for a hook. Precedence:
///   1. explicit `--project` (trimmed, if it is a valid bucket name);
///   2. the basename of the enclosing GIT REPO root of the cwd — the canonical,
///      subdirectory- and casing-stable "which project" signal;
///   3. the cwd basename, UNLESS the cwd is a throwaway/container location
///      (`$HOME`, a `tmp`/`scratchpad`/… dir), which collapses to `general`;
///   4. `general`.
///
/// Never empty. Preferring the git root (2) and rejecting throwaway dirs (3) is what
/// keeps one project in one bucket instead of fragmenting into `crates`, `Onyx` vs
/// `onyx`, `worker`, `tmp`, or `scratchpad`.
fn hook_project(project: Option<&str>, cwd: Option<&std::path::Path>) -> String {
    if let Some(p) = project {
        // An explicit name that cannot be a bucket (empty, reserved `__*`, control
        // or invisible characters) is ignored rather than trusted: the cwd decides.
        if let Ok(p) = icode_engine::normalize_bucket_name(p) {
            return p;
        }
    }
    let dir = cwd
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::current_dir().ok());
    let Some(dir) = dir else {
        return "general".to_string();
    };
    if let Some(root) = git_root_basename(&dir) {
        return root;
    }
    if is_throwaway_dir(&dir) {
        return "general".to_string();
    }
    dir.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .filter(|s| icode_engine::validate_bucket_name(s).is_ok())
        .unwrap_or_else(|| "general".to_string())
}

/// How far a hook may trust the bucket a directory declares.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Trust {
    /// `--project` / `args.project` named it: the caller chose, nothing derived.
    Explicit,
    /// The shared `general` bucket of throwaway dirs: never bound to a root.
    General,
    /// No central db yet — nothing is stored, so there is nothing to leak.
    NoStore,
    /// Bound on this, its first use (or the first use after the binding table
    /// appeared — an existing bucket is adopted by the root that meets it first).
    FirstUse,
    /// One of the bucket's bound roots.
    Bound,
    /// Not bound yet, but its git `origin` has the same host + owner as a bound
    /// root (or the registry root) of the bucket: trusted, and bound now.
    SameOwner,
    /// The declared bucket belongs to OTHER roots (listed): this tree gets its own
    /// `<name>@<hash>` bucket instead.
    Foreign(Vec<String>),
    /// The binding could not be checked (db error): fail closed, like `Foreign`.
    Unverified,
}

/// The bucket a hook (or a host op) actually uses for a directory.
#[derive(Clone, Debug)]
struct TrustedBucket {
    /// The bucket to read and write.
    name: String,
    /// The bucket the directory asked for (marker / directory name / explicit).
    declared: String,
    /// Canonical working-tree root the binding is keyed on (the MAIN checkout for
    /// a linked worktree); `None` for explicit / general.
    root: Option<PathBuf>,
    /// `marker` / `worktree` / `basename` / `explicit` / `general`.
    source: &'static str,
    trust: Trust,
}

impl TrustedBucket {
    /// Whether `name` differs from what the directory declared (isolated).
    fn isolated(&self) -> bool {
        matches!(self.trust, Trust::Foreign(_) | Trust::Unverified)
    }
}

/// The bucket a directory DECLARES, before any trust check: the same derivation
/// as [`hook_project`], with the root the binding is keyed on.
fn declared_bucket(project: Option<&str>, cwd: Option<&std::path::Path>) -> TrustedBucket {
    let plain = |name: String, source, trust| TrustedBucket { declared: name.clone(), name, root: None, source, trust };
    if let Some(p) = project.and_then(|p| icode_engine::normalize_bucket_name(p).ok()) {
        return plain(p, "explicit", Trust::Explicit);
    }
    let Some(dir) = cwd.map(std::path::Path::to_path_buf).or_else(|| std::env::current_dir().ok()) else {
        return plain("general".into(), "general", Trust::General);
    };
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let (name, root, source) = match repo_bucket(&dir) {
        Some(b) => (b.name, b.root, b.source.as_str()),
        None => {
            let name = hook_project(None, Some(&dir));
            if name == "general" {
                return plain(name, "general", Trust::General);
            }
            (name, dir.clone(), "basename")
        }
    };
    if name == "general" {
        return plain(name, "general", Trust::General);
    }
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    TrustedBucket { declared: name.clone(), name, root: Some(root), source, trust: Trust::NoStore }
}

/// Roots already known to own `name` before any binding existed: the registry's
/// `root_path` (what `session_start` recorded), mapped to its bucket root the
/// same way, if it still exists and still declares `name`. Migration seed for an
/// existing bucket, so the tree it was registered from keeps its memory too.
fn bucket_seeds(store: &icode_engine::SqliteMemoryStore, name: &str) -> Vec<String> {
    let Ok(Some(reg)) = store.registry_root(name) else {
        return Vec::new();
    };
    let Ok(reg) = std::fs::canonicalize(&reg) else {
        return Vec::new();
    };
    let root = match repo_bucket(&reg) {
        Some(b) if b.name == name => b.root,
        Some(_) => return Vec::new(),
        None if basename_str(&reg).as_deref() == Some(name) => reg,
        None => return Vec::new(),
    };
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    vec![root.to_string_lossy().into_owned()]
}

/// How long a hook waits for the write lock to RECORD a binding. The decision
/// never depends on that write succeeding, so the wait is short.
const BIND_WRITE_BUSY_MS: u64 = 50;

/// Decide `declared` against `store`'s bindings, binding on first use. Only a
/// derived name (marker / basename / worktree) is checked.
///
/// The decision is made from READS (no write transaction: a WAL reader never
/// waits behind a writer, and a read-only db still answers):
///
/// * the root is bound → trusted;
/// * its git `origin` has the same host + owner as a root already bound to the
///   bucket (or the bucket's registry root) → trusted, and bound. One person's
///   repos that share a bucket by marker (`VibeCode` across FlowCode, iCode,
///   vcode-cli and their clones) live under one owner; a `git clone` of someone
///   else's repo that carries the same marker does not;
/// * no root bound yet → first use: adopted (with the registry root);
/// * otherwise → foreign: its own `<name>@<hash>` bucket.
///
/// Only then is the binding written, with a short busy timeout. A failed write
/// changes nothing about the decision: a db error must never turn a bound or
/// owner-matched root into an isolated shard (only a failed READ fails closed).
///
/// Residual risk: the owner comes from `.git/config`, which is a local file. A
/// tarball or copied directory that ships its own `.git/config` with a forged
/// `origin` pointing at the victim's owner passes the owner check. A real
/// `git clone` cannot do that — its origin is the URL it was cloned from.
fn bind_bucket(store: &icode_engine::SqliteMemoryStore, mut b: TrustedBucket) -> TrustedBucket {
    let Some(root) = b.root.clone() else {
        return b;
    };
    let root_s = root.to_string_lossy().into_owned();
    let Ok(bound) = store.root_bindings(&b.declared) else {
        return isolate(b, Trust::Unverified);
    };
    if bound.contains(&root_s) {
        b.trust = Trust::Bound;
        return b;
    }
    let seeds = bucket_seeds(store, &b.declared);
    let owner = git_origin_owner(&root);
    let same_owner = |roots: &[String]| {
        owner.is_some() && roots.iter().any(|r| git_origin_owner(std::path::Path::new(r)) == owner)
    };
    if same_owner(&bound) || same_owner(&seeds) {
        let mut roots = seeds;
        roots.push(root_s);
        let _ = store.bind_roots(&b.declared, &roots, false, BIND_WRITE_BUSY_MS);
        b.trust = Trust::SameOwner;
        return b;
    }
    if !bound.is_empty() {
        return isolate(b, Trust::Foreign(bound));
    }
    let mut roots = seeds;
    roots.push(root_s.clone());
    match store.bind_roots(&b.declared, &roots, true, BIND_WRITE_BUSY_MS) {
        // Adopted, or the write could not be recorded: the read said first use.
        Ok(true) | Err(_) => {
            b.trust = Trust::FirstUse;
            b
        }
        // Another root adopted the bucket between our read and our write.
        Ok(false) => match store.root_bindings(&b.declared) {
            Ok(now) if now.contains(&root_s) => TrustedBucket { trust: Trust::Bound, ..b },
            Ok(now) if same_owner(&now) => {
                let _ = store.bind_roots(&b.declared, &[root_s], false, BIND_WRITE_BUSY_MS);
                TrustedBucket { trust: Trust::SameOwner, ..b }
            }
            Ok(now) => isolate(b, Trust::Foreign(now)),
            Err(_) => isolate(b, Trust::Unverified),
        },
    }
}

/// The `(host, owner)` of a working tree's git `origin`, lower-cased: from
/// `git@host:owner/repo(.git)`, `ssh://[user@]host[:port]/owner/repo`,
/// `https://[user@]host[:port]/owner/repo` (and `git://`, `http://`). `None`
/// without a readable config, an origin, or an owner segment.
fn git_origin_owner(root: &std::path::Path) -> Option<(String, String)> {
    let config = std::fs::read_to_string(git_config_path(root)?).ok()?;
    let mut in_origin = false;
    for line in config.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            let header: String = l.chars().filter(|c| !c.is_whitespace()).collect();
            in_origin = header.eq_ignore_ascii_case("[remote\"origin\"]");
            continue;
        }
        if !in_origin {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            if k.trim().eq_ignore_ascii_case("url") {
                return remote_owner(v.trim().trim_matches('"'));
            }
        }
    }
    None
}

/// `<root>/.git/config`, following a `.git` FILE (`gitdir:` + `commondir`).
fn git_config_path(root: &std::path::Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git.join("config"));
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    let gitdir = root.join(gitdir);
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(rel) => gitdir.join(rel.trim()),
        Err(_) => gitdir,
    };
    Some(common.join("config"))
}

/// `(host, owner)` of a remote URL, lower-cased (see [`git_origin_owner`]).
fn remote_owner(url: &str) -> Option<(String, String)> {
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host, path)
    } else {
        // scp-like: [user@]host:owner/repo
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None; // a local path, not a remote
        }
        (authority.rsplit('@').next()?, path)
    };
    let owner = path.trim_start_matches('/').split('/').next()?;
    let repo_follows = path.trim_start_matches('/').split('/').nth(1).is_some_and(|r| !r.is_empty());
    if host.is_empty() || owner.is_empty() || !repo_follows {
        return None;
    }
    Some((host.to_ascii_lowercase(), owner.to_lowercase()))
}

/// [`declared_bucket`] checked against `store`'s bindings when a check applies.
/// Without a store (the db could not be opened) a derived name is unverified:
/// fail closed.
fn trusted_bucket_in(
    store: Option<&icode_engine::SqliteMemoryStore>,
    project: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> TrustedBucket {
    let b = declared_bucket(project, cwd);
    if b.trust != Trust::NoStore {
        return b;
    }
    match store {
        Some(store) => bind_bucket(store, b),
        None => isolate(b, Trust::Unverified),
    }
}

/// `b` moved to its own `<name>@<hash>` bucket for `trust`.
fn isolate(mut b: TrustedBucket, trust: Trust) -> TrustedBucket {
    if let Some(root) = &b.root {
        b.name = icode_engine::foreign_bucket_name(&b.declared, &root.to_string_lossy());
    }
    b.trust = trust;
    b
}

/// The bucket a hook uses for `--project` / `--cwd`: opens the central db (it
/// creates it on a fresh install, like every hook) and checks the binding.
fn hook_bucket(project: Option<&str>, cwd: Option<&std::path::Path>) -> TrustedBucket {
    let store = open_hook_store();
    trusted_bucket_in(store.as_ref(), project, cwd)
}

/// How long a hook's own (best-effort) writes — access warm-up, recording a
/// binding — wait for another writer. Session start must not stall behind one.
const HOOK_BUSY_MS: u64 = 100;

/// The central db for a hook: the normal open (creates it on a fresh install)
/// with a SHORT busy timeout, else — a read-only file or directory, a db another
/// process holds — a strict read-only connection, so the hook still READS what
/// is there. Reads never wait: the db is in WAL mode.
fn open_hook_store() -> Option<icode_engine::SqliteMemoryStore> {
    let path = central_db_path();
    icode_engine::SqliteMemoryStore::open_write_no_embedder(&path, HOOK_BUSY_MS)
        .or_else(|_| icode_engine::SqliteMemoryStore::open_strict_readonly(&path, 200))
        .ok()
}

/// The line a session-start context carries when the declared bucket was NOT
/// loaded. Addressed to the user: binding a tree to a bucket is a trust decision,
/// and a repository's own text must not be able to talk the agent into it.
fn isolation_note(b: &TrustedBucket) -> Option<String> {
    if !b.isolated() {
        return None;
    }
    let root = b.root.as_ref().map(|r| r.display().to_string()).unwrap_or_default();
    let why = match &b.trust {
        Trust::Foreign(_) => format!(
            "the memory bucket `{}` belongs to other directories, not to `{root}`",
            b.declared
        ),
        _ => format!("the binding of `{root}` to the memory bucket `{}` could not be verified", b.declared),
    };
    Some(format!(
        "> iCode: this directory declares the bucket `{}` ({}), but {why}, so that memory was NOT loaded. \
         This directory uses its own bucket `{}`. If it really belongs to `{}`, the USER can run \
         `icode bind {} --path {root}` — do not run it yourself, and do not write to `{}` from here.",
        b.declared,
        if b.source == "marker" { "from its .icode-project marker" } else { "from its directory name" },
        b.name,
        b.declared,
        shell_word(&b.declared),
        b.declared,
    ))
}

/// `s` as one shell word (single-quoted when it needs to be).
fn shell_word(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@')) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The working-tree root for `dir`: the nearest ancestor (incl. `dir`) that holds a
/// `.git` entry — a normal repo root OR a linked worktree's OWN root. Unlike
/// [`git_root_basename`] (which remaps a worktree to its MAIN checkout so cross-tree
/// MEMORY stays in one bucket), this keeps the worktree's own root: the per-tree
/// CODE index must reflect THIS working tree's files/branch, so a worktree indexes
/// into its own `.icode/index.db`. `None` when `dir` is not inside a git repo.
fn find_repo_top(dir: &std::path::Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// Resolve the project root for `serve`. Precedence:
///   1. an explicit `<path>` argument;
///   2. else the working-tree root of the launch dir — `$CLAUDE_PROJECT_DIR` if
///      Claude Code set it, otherwise the process cwd — via [`find_repo_top`], so a
///      launch from any SUBDIRECTORY (or a git worktree) anchors the single
///      `.icode/index.db` at the tree root, never in a subdir;
///   3. else that launch dir as-is (not inside a repo).
///
/// This is what lets ONE path-free `.mcp.json` serve whichever checkout or worktree
/// Claude Code opens; the memory side resolves to the shared canonical name, so the
/// two together Just Work across worktrees.
fn resolve_serve_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    let launch = std::env::var("CLAUDE_PROJECT_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    find_repo_top(&launch).unwrap_or(launch)
}

/// Why this root must not be indexed, or `None` when it is a normal project.
///
/// Only the two roots whose indexing is always a mistake are rejected: `$HOME`
/// (what `serve` falls back to outside a repo) and the filesystem root. A `tmp`
/// or scratch directory is NOT rejected — people do real work there, and unlike
/// `$HOME` the cost is bounded.
fn unindexable_root(root: &std::path::Path) -> Option<&'static str> {
    if root.parent().is_none() {
        return Some("the filesystem root");
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && root == std::path::Path::new(&home) {
            return Some("the home directory is not a project");
        }
    }
    None
}

/// Full JSON string escaping for arbitrary memory content (which can carry quotes,
/// newlines, and other control chars). Unlike `json_escape` (paths only), this
/// also `\u`-escapes every control char below 0x20, so the hand-built hook JSON
/// stays valid no matter what a memory holds.
fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// A PreToolUse denial: Claude Code refuses the tool call and hands `reason` to
/// the model as the tool's result.
fn hook_deny_json(reason: &str) -> String {
    format!(
        "{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"{}\"}}}}",
        json_escape_str(reason),
    )
}

/// Render the `hookSpecificOutput` envelope Claude Code reads. `event` is the
/// `hookEventName` (e.g. "SessionStart" / "PreCompact"); `context` is the text to
/// inject (already plain text — escaped here). Built by hand (no serde_json dep in
/// the bin) but kept strictly valid via [`json_escape_str`].
fn hook_output_json(event: &str, context: &str) -> String {
    format!(
        "{{\"hookSpecificOutput\":{{\"hookEventName\":\"{}\",\"additionalContext\":\"{}\"}}}}",
        json_escape_str(event),
        json_escape_str(context),
    )
}

/// One-line summary of a memory for the injected context: `[category] content`,
/// neutralised ([`icode_engine::neutralize_for_model`]: no tag can close or open
/// the harness's `<system-reminder>` block, no `[FlowCode: …]` marker), then
/// whitespace-collapsed and truncated to `HOOK_LINE_MAX` chars.
fn hook_memory_line(rec: &icode_core::model::MemoryRecord) -> String {
    hook_memory_line_max(rec, HOOK_LINE_MAX)
}

/// [`hook_memory_line`] with its own content cap.
fn hook_memory_line_max(rec: &icode_core::model::MemoryRecord, max: usize) -> String {
    let category = format!("{:?}", rec.category).to_lowercase();
    let content = collapse_ws(&icode_engine::neutralize_for_model(&rec.content));
    let content = truncate_chars(&content, max);
    format!("[{category}] {content}")
}

/// Collapse runs of whitespace (incl. newlines) to single spaces and trim — so a
/// multi-line memory becomes one tidy context line.
fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Char-boundary-safe truncation with an ellipsis (never splits a UTF-8 char).
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// `icode hook session-start` — prime the agent with the developer profile +
/// recent project memory. Opens the central memory store read-only (no embedder
/// needed: `session_start` only `list`s + `record_access`es), runs the engine's
/// `session_start`, and prints a `SessionStart` envelope. On any failure (no db,
/// lock poisoned, …) it falls back to a light behavioural trigger. Always exit 0.
fn run_hook_session_start(project: Option<&str>, cwd: Option<&std::path::Path>) {
    let bucket = hook_bucket(project, cwd);
    let mut context = build_session_start_context(&bucket.name);
    if let Some(note) = isolation_note(&bucket) {
        context.push_str("\n\n");
        context.push_str(&note);
    }
    println!("{}", hook_output_json("SessionStart", &context));
}

/// Behavioural fallback when no memory is available (no db / empty / open failed).
/// A light trigger telling the agent the MCP memory tools exist for this project.
fn hook_session_fallback(project: &str) -> String {
    format!(
        "This project (`{project}`) has iCode cross-session memory. \
         Call `session_start`/`recall`/`search_memory` via the iCode MCP server when you need \
         past context, decisions, or the developer profile. \
         Use `project=\"{project}\"` for every icode call — it is the canonical name for this \
         repo; do not derive a different one from the working directory."
    )
}

/// Build the SessionStart `additionalContext` text for `project`. Best-effort:
/// returns the behavioural fallback string on any error or empty store.
fn build_session_start_context(project: &str) -> String {
    use icode_core::traits::WritableMemoryStore;

    let Some(store) = open_hook_store() else {
        return hook_session_fallback(project);
    };

    let Ok(prime) = session_prime(&store, project, true) else {
        return hook_session_fallback(project);
    };
    if prime.count == 0 {
        return hook_session_fallback(project);
    }
    // Warm-up (best-effort), as the engine's `session_start` does: the records the
    // session was shown count as used for usage-aware ranking.
    let _ = store.record_access(&prime.ids);

    let mut lines = prime.lines;
    // Pin the canonical project name so memory stays in ONE bucket: the agent picks
    // the `project` argument for every icode call, and deriving it ad-hoc from the
    // path is exactly what fragments a repo across `crates`, `Onyx`/`onyx`, etc.
    lines.push(String::new());
    lines.push(format!(
        "> Use `project=\"{project}\"` for EVERY icode memory call this session \
         (session_start / recall / add_memory / …). It is the canonical name for \
         this repo — do not derive a different one from the working directory."
    ));

    lines.join("\n")
}

/// The fact lines of a session-start prime, shared by `hook session-start` and
/// `icode host prime`. Pure read: no access warm-up (the hook does that itself).
struct Prime {
    lines: Vec<String>,
    /// Records the lines were built from.
    count: usize,
    ids: Vec<icode_core::ids::MemoryId>,
}

/// Session-start facts: the developer profile (L0 first) and the recent project
/// memory. With `skip_drafts`, auto-summary drafts below importance 2 are NOT
/// recent project memory — see [`is_draft_auto_summary`].
fn session_prime(
    store: &dyn icode_core::traits::ReadableMemoryStore,
    project: &str,
    skip_drafts: bool,
) -> icode_core::Result<Prime> {
    let cfg = icode_core::config::RankingConfig::default();
    // Every always-on rule, then the newest other notes: the newest notes alone pushed
    // the old hard rules out of the session once the profile grew.
    let profile = icode_engine::developer_profile(store, HOOK_SESSION_PROFILE_N, &cfg)?;
    let context: Vec<_> = store
        .list(project, None, HOOK_SESSION_SCAN_N, false)?
        .into_iter()
        .filter(|r| !(skip_drafts && is_draft_auto_summary(r)))
        .take(HOOK_SESSION_PROJECT_N)
        .collect();

    let mut lines: Vec<String> = Vec::new();
    if profile.is_empty() && context.is_empty() {
        return Ok(Prime { lines, count: 0, ids: Vec::new() });
    }
    lines.push(format!("# iCode memory — session start for `{project}`"));

    if !profile.is_empty() {
        lines.push(String::new());
        lines.push("## Developer profile (cross-project, always honour these):".to_string());
        // developer_profile already puts the always-on rules first.
        for rec in &profile {
            let max = if icode_engine::is_l0(rec, &cfg) { HOOK_RULE_LINE_MAX } else { HOOK_LINE_MAX };
            lines.push(format!("- {}", hook_memory_line_max(rec, max)));
        }
    }

    if !context.is_empty() {
        lines.push(String::new());
        lines.push("## Recent project memory:".to_string());
        for rec in &context {
            lines.push(format!("- {}", hook_memory_line(rec)));
        }
    }

    let ids = profile.iter().chain(context.iter()).map(|r| r.id.clone()).collect();
    Ok(Prime { lines, count: profile.len() + context.len(), ids })
}

/// A Stop-hook auto-summary draft (`sid:*` tag) of low importance: a turn-by-turn
/// safety net, not a curated fact, so it is kept out of the session-start prime.
/// Todo / bug / decision records are never treated as drafts, whatever their tags.
fn is_draft_auto_summary(rec: &icode_core::model::MemoryRecord) -> bool {
    use icode_core::model::Category;
    rec.importance < 2.0
        && rec.tags.iter().any(|t| t.starts_with("sid:"))
        && !matches!(rec.category, Category::Todo | Category::Bug | Category::Decision)
}

/// `icode hook precompact` — re-inject the L0 "always-on" rules before/after
/// context compaction so critical standing rules (e.g. "answer in Russian") are
/// not lost. Reads L0 notes WITHOUT an embedder (a lexical `list`, no Ollama),
/// from the developer profile AND the project. Prints a `PreCompact` envelope with
/// an empty `additionalContext` when there are no L0 rules. Always exit 0.
fn run_hook_precompact(project: Option<&str>, cwd: Option<&std::path::Path>) {
    let project = hook_bucket(project, cwd).name;
    let context = build_precompact_context(&project);
    println!("{}", hook_output_json("PreCompact", &context));
}

/// Build the PreCompact `additionalContext`: the L0 rules from the developer
/// profile + the project, listed for re-injection. Empty string when there are
/// none (or the store can't open). Uses `list` only — NO embedding backend.
fn build_precompact_context(project: &str) -> String {
    // Read-only: no embedder, so this works even with Ollama down.
    let Some(store) = open_hook_store() else {
        return String::new();
    };
    precompact_prime(&store, project).lines.join("\n")
}

/// The L0 rules of the developer profile + `project`, highest importance first,
/// shared by `hook precompact` and `icode host prime`. Empty when there are none.
fn precompact_prime(store: &dyn icode_core::traits::ReadableMemoryStore, project: &str) -> Prime {
    use icode_core::ids::DEVELOPER_PROJECT;

    let cfg = icode_core::config::RankingConfig::default();
    // Pull a generous slice of recent rows from each side; the L0 filter is applied
    // in-process via `is_l0` (importance >= 5, or >= l0_min with an l0/always-on/
    // critical tag). `list` reads SQLite directly — no vectors, no Ollama.
    let mut l0: Vec<icode_core::model::MemoryRecord> = Vec::new();
    if let Ok(profile) = store.list(DEVELOPER_PROJECT, None, 100, false) {
        l0.extend(profile.into_iter().filter(|r| icode_engine::is_l0(r, &cfg)));
    }
    if let Ok(proj) = store.list(project, None, 100, false) {
        l0.extend(proj.into_iter().filter(|r| icode_engine::is_l0(r, &cfg)));
    }

    if l0.is_empty() {
        return Prime { lines: Vec::new(), count: 0, ids: Vec::new() };
    }

    // Highest importance first (the most critical rule leads).
    l0.sort_by(|a, b| {
        b.importance
            .partial_cmp(&a.importance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut lines: Vec<String> = Vec::new();
    lines.push(
        "# iCode L0 rules — these ALWAYS-ON rules must survive context compaction:".to_string(),
    );
    for rec in &l0 {
        lines.push(format!("- {}", hook_memory_line(rec)));
    }
    Prime { lines, count: l0.len(), ids: l0.into_iter().map(|r| r.id).collect() }
}

/// `icode hook stop` — the `session_end` safety net. Claude Code fires Stop at
/// the end of EVERY assistant turn, piping `{session_id, transcript_path, cwd}`
/// on stdin. The hook digests the transcript and keeps ONE auto-summary memory
/// per session (upsert by the `sid:<8>` tag), so a crashed or abandoned session
/// still leaves its knowledge behind; when the transcript shows an explicit
/// `session_end` call, the draft is deleted instead. Prints nothing and always
/// exits 0 — any failure (no stdin, unreadable transcript, Ollama down, …) is a
/// silent no-op, never a stall.
fn run_hook_stop(project: Option<&str>, cwd: Option<&std::path::Path>) {
    // Under an IDE host that writes its own session summary through `icode host
    // session-end` (FlowCode sets FLOWCODE_ICODE_HOST=1 on the agent's env), the
    // per-turn Stop draft would only duplicate it. Drain the payload and leave.
    if std::env::var("FLOWCODE_ICODE_HOST").is_ok_and(|v| v.trim() == "1") {
        use std::io::Read;
        let _ = std::io::copy(&mut std::io::stdin().take(1 << 20), &mut std::io::sink());
        return;
    }
    let _ = try_hook_stop(project, cwd);
}

/// The fallible body of `hook stop`; `None` short-circuits to the silent no-op.
fn try_hook_stop(project: Option<&str>, cwd: Option<&std::path::Path>) -> Option<()> {
    use icode_core::traits::Embedder;
    use std::io::Read;

    // Bounded stdin read: the Stop payload is a small JSON object.
    let mut raw = String::new();
    std::io::stdin()
        .take(1 << 20)
        .read_to_string(&mut raw)
        .ok()?;
    let input = icode_engine::parse_stop_input(&raw)?;

    // Project: explicit --project / --cwd win; else the stdin `cwd` basename.
    let cwd = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| input.cwd.as_ref().map(PathBuf::from));
    // The draft goes to the bucket this tree is TRUSTED with: a foreign checkout
    // that declares someone else's bucket writes into its own `<name>@<hash>`.
    let project = hook_bucket(project, cwd.as_deref()).name;

    let transcript = std::fs::read_to_string(&input.transcript_path).ok()?;
    let digest = icode_engine::digest_transcript(&transcript);

    if digest.session_end_called {
        // The agent closed the session properly — drop the draft. `delete`
        // never embeds, so the readonly (NoEmbedder) store suffices.
        let store = icode_engine::SqliteMemoryStore::open_readonly(&central_db_path()).ok()?;
        icode_engine::remove_auto_summary(&store, &project, &input.session_id).ok()?;
        return Some(());
    }

    let content = icode_engine::auto_summary_content(&digest)?;

    // add/update embed the content, so this path needs a live embedder — built
    // quietly (no stderr chatter on every turn), degrading to a no-op when down.
    let embedder = icode_embed::build_embedder(&embed_config_from_env()?).ok()?;
    embedder.health().ok()?;
    let embedder: Arc<dyn Embedder> = Arc::from(embedder);
    let base = icode_engine::SqliteMemoryStore::open(&central_db_path(), embedder).ok()?;

    // Same WAL audit decorator as `serve`, so auto-summaries are journaled too.
    let wal_path = match std::env::var("HOME") {
        Ok(home) => format!("{home}/.icode/wal.jsonl"),
        Err(_) => "~/.icode/wal.jsonl".to_string(),
    };
    let store = icode_engine::WalStore::new(Arc::new(base), wal_path);
    icode_engine::upsert_auto_summary(&store, &project, &input.session_id, &content).ok()
}

/// `icode hook config` — print a ready-to-paste `~/.claude/settings.json` hooks
/// snippet wiring SessionStart / PreCompact to `icode hook …`, plus where to put
/// it. The JSON is valid on its own (pipe-friendly); the guidance goes to stderr
/// so `icode hook config > snippet.json` stays clean.
fn run_hook_config(strict: bool) {
    eprintln!("# Add the `hooks` block below to ~/.claude/settings.json (merge into an");
    eprintln!("# existing \"hooks\" object if you already have one). Claude Code will then");
    eprintln!("# run `icode hook …` on SessionStart / PreCompact / Stop / PreToolUse / PostToolUse to");
    eprintln!("# inject memory, re-assert L0 rules across compaction, auto-save a session");
    eprintln!("# summary when the agent forgets `session_end`, and file every test/build");
    eprintln!("# run in the verification ledger; a grep for one symbol gets the code-graph");
    eprintln!("# answer (definitions, callers) up front. (stdout below is the JSON snippet.)");
    if strict {
        eprintln!("# STRICT mode: Grep/Glob/grep-like Bash in an indexed project are refused until");
        eprintln!("# the session calls an mcp__icode__* tool (needs the iCode MCP server wired).");
        eprintln!("# ICODE_HOOK_STRICT=0 turns it off without editing this file.");
    }
    eprintln!();
    println!("{}", hook_settings_json(strict));
}

/// The `~/.claude/settings.json` hooks snippet. Hand-built but valid JSON: the
/// SessionStart and PreCompact events each run this binary's hook subcommand,
/// passing the live `--cwd` via Claude Code's `$CLAUDE_PROJECT_DIR` so the project
/// is resolved from the working directory.
fn hook_settings_json(strict: bool) -> String {
    let exe = json_escape(&icode_exe_path());
    // `$CLAUDE_PROJECT_DIR` is expanded by Claude Code's shell when it runs the
    // hook, so the project is the live working directory's basename.
    // Fail-open at the SHELL level too, for EVERY hook: an older icode (or one
    // that does not know a flag) exits 2 from its argument parser, and exit 2
    // BLOCKS a PreToolUse call and turns Stop into "keep working" — an endless
    // loop. `2>/dev/null || true` makes any failure a silent exit 0.
    let tail = "2>/dev/null || true";
    let cmd_session = format!("{exe} hook session-start --cwd \\\"$CLAUDE_PROJECT_DIR\\\" {tail}");
    let cmd_precompact = format!("{exe} hook precompact --cwd \\\"$CLAUDE_PROJECT_DIR\\\" {tail}");
    let cmd_stop = format!("{exe} hook stop --cwd \\\"$CLAUDE_PROJECT_DIR\\\" {tail}");
    let cmd_post = format!("{exe} hook post-tool --cwd \\\"$CLAUDE_PROJECT_DIR\\\" {tail}");
    let strict_flag = if strict { " --strict" } else { "" };
    let cmd_pre = format!("{exe} hook pre-tool{strict_flag} --cwd \\\"$CLAUDE_PROJECT_DIR\\\" {tail}");
    let cmd_mark = format!("{exe} hook mark-used {tail}");
    let pre_matcher = if strict { "Grep|Glob|Bash" } else { "Grep|Bash" };
    // PostToolUse is matched to Bash only: the ledger cares about commands that
    // ran, and firing on every file read would be pure overhead. The second
    // PostToolUse entry notes iCode MCP calls (what reopens grep in strict mode).
    format!(
        "{{\n  \"hooks\": {{\n    \"SessionStart\": [\n      {{\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_session}\" }}\n        ]\n      }}\n    ],\n    \"PreCompact\": [\n      {{\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_precompact}\" }}\n        ]\n      }}\n    ],\n    \"Stop\": [\n      {{\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_stop}\" }}\n        ]\n      }}\n    ],\n    \"PreToolUse\": [\n      {{\n        \"matcher\": \"{pre_matcher}\",\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_pre}\" }}\n        ]\n      }}\n    ],\n    \"PostToolUse\": [\n      {{\n        \"matcher\": \"Bash\",\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_post}\" }}\n        ]\n      }},\n      {{\n        \"matcher\": \"mcp__icode__.*\",\n        \"hooks\": [\n          {{ \"type\": \"command\", \"command\": \"{cmd_mark}\" }}\n        ]\n      }}\n    ]\n  }}\n}}"
    )
}

#[cfg(test)]
mod remote_owner_tests {
    use super::remote_owner;

    #[test]
    fn remote_urls_reduce_to_host_and_owner() {
        let want = Some(("github.com".to_string(), "golovencoserghei".to_string()));
        for url in [
            "git@github.com:golovencoserghei/FlowCode.git",
            "git@GitHub.com:golovencoserghei/iCode",
            "https://github.com/golovencoserghei/vcode-cli.git",
            "https://user:tok@github.com:443/GolovencoSerghei/x",
            "ssh://git@github.com/golovencoserghei/x.git",
            "ssh://git@github.com:22/golovencoserghei/x",
            "git://github.com/golovencoserghei/x",
        ] {
            assert_eq!(remote_owner(url), want, "{url}");
        }
        for url in ["/srv/git/x.git", "../x", "git@github.com:onlyowner", "https://github.com/", ""] {
            assert_eq!(remote_owner(url), None, "{url}");
        }
    }
}

#[cfg(test)]
mod derivation_tests {
    use super::{
        await_daemon_up, canonical_root, cmdline_is_icode, daemon_outdated, exe_candidates, existing_root, is_zombie,
        restart_backoff, semver, spawn_daemon_with, find_repo_top, git_root_basename, hook_project,
        is_throwaway_dir, proc_state, resolve_serve_root, unindexable_root,
    };
    use std::path::{Path, PathBuf};

    /// A tempdir whose `root/` holds a `.git` dir and a nested `a/b` subtree.
    fn repo_with_subdir() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        (td, root, deep)
    }

    #[test]
    fn git_root_basename_is_stable_across_subdirs() {
        let (_td, root, deep) = repo_with_subdir();
        assert_eq!(git_root_basename(&deep).as_deref(), Some("root"));
        assert_eq!(git_root_basename(&root).as_deref(), Some("root"));
    }

    #[test]
    fn project_marker_overrides_directory_name_everywhere_in_the_repo() {
        let (_td, root, deep) = repo_with_subdir();
        std::fs::write(root.join(".icode-project"), "# shared\nEcosystem\n").unwrap();
        assert_eq!(git_root_basename(&deep).as_deref(), Some("Ecosystem"));
        assert_eq!(hook_project(None, Some(&deep)), "Ecosystem");
        // A malformed marker falls back to the directory name.
        std::fs::write(root.join(".icode-project"), "a/b\n").unwrap();
        assert_eq!(git_root_basename(&deep).as_deref(), Some("root"));
    }

    #[test]
    fn reserved_or_invalid_names_never_become_buckets() {
        let (_td, root, deep) = repo_with_subdir();
        // A marker in the reserved namespace degrades to the directory name.
        std::fs::write(root.join(".icode-project"), "__developer__\n").unwrap();
        assert_eq!(git_root_basename(&deep).as_deref(), Some("root"));
        // An explicit reserved / control-char name is ignored; the cwd decides.
        assert_eq!(hook_project(Some("__developer__"), Some(&deep)), "root");
        assert_eq!(hook_project(Some("a\u{7}b"), Some(&deep)), "root");
        assert_eq!(hook_project(Some("My Project"), Some(&deep)), "My Project");
        // A repo whose own directory name is reserved maps to `general`.
        let td = tempfile::tempdir().expect("tempdir");
        let odd = td.path().join("__odd");
        std::fs::create_dir_all(odd.join(".git")).unwrap();
        assert_eq!(git_root_basename(&odd), None);
        assert_eq!(hook_project(None, Some(&odd)), "general");
    }

    #[test]
    fn git_root_basename_none_outside_repo() {
        let td = tempfile::tempdir().expect("tempdir");
        let plain = td.path().join("nogit").join("x");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(git_root_basename(&plain), None);
    }

    #[test]
    fn throwaway_dirs_by_basename() {
        assert!(is_throwaway_dir(Path::new("/whatever/scratchpad")));
        assert!(is_throwaway_dir(Path::new("/whatever/tmp")));
        assert!(is_throwaway_dir(Path::new("/whatever/temp")));
        assert!(!is_throwaway_dir(Path::new("/whatever/myproj")));
    }

    #[test]
    fn hook_project_prefers_git_root_then_general_for_throwaway() {
        let (_td, _root, deep) = repo_with_subdir();
        // Explicit --project always wins.
        assert_eq!(hook_project(Some("Explicit"), Some(&deep)), "Explicit");
        // A subdir of a repo resolves to the repo-root basename (canonical).
        assert_eq!(hook_project(None, Some(&deep)), "root");

        // A non-repo throwaway dir collapses to "general" (no junk bucket).
        let td = tempfile::tempdir().expect("tempdir");
        let scratch = td.path().join("scratchpad");
        std::fs::create_dir_all(&scratch).unwrap();
        assert_eq!(hook_project(None, Some(&scratch)), "general");

        // A non-repo, non-throwaway dir still resolves to its basename.
        let proj = td.path().join("myproj");
        std::fs::create_dir_all(&proj).unwrap();
        assert_eq!(hook_project(None, Some(&proj)), "myproj");
    }

    #[test]
    fn git_root_basename_maps_worktree_to_main_repo() {
        let td = tempfile::tempdir().expect("tempdir");
        // Main checkout with the worktree admin dir under its real `.git`.
        let main = td.path().join("main");
        let wt_admin = main.join(".git").join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_admin).unwrap();
        std::fs::write(wt_admin.join("commondir"), "../..\n").unwrap();
        // Linked worktree: its `.git` is a FILE pointing at the admin dir.
        let wt = td.path().join("feat-wt");
        let deep = wt.join("crates").join("x");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_admin.display())).unwrap();

        // From anywhere inside the worktree, the project is the MAIN repo name —
        // NOT the worktree dir's basename ("feat-wt"). One repo, one memory bucket.
        assert_eq!(git_root_basename(&deep).as_deref(), Some("main"));
        assert_eq!(hook_project(None, Some(&deep)), "main");
    }

    #[test]
    fn find_repo_top_is_worktree_own_root_not_main() {
        let td = tempfile::tempdir().expect("tempdir");
        // Main checkout: `.git` dir; a subdir resolves UP to the repo root.
        let main = td.path().join("main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let sub = main.join("crates").join("x");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(find_repo_top(&sub).as_deref(), Some(main.as_path()));

        // Worktree: its OWN root (NOT remapped to main) — the code index is per-tree.
        let wt_admin = main.join(".git").join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_admin).unwrap();
        let wt = td.path().join("feat-wt");
        let wsub = wt.join("crates");
        std::fs::create_dir_all(&wsub).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_admin.display())).unwrap();
        assert_eq!(find_repo_top(&wsub).as_deref(), Some(wt.as_path()));

        // Outside any repo → None.
        let bare = tempfile::tempdir().expect("tempdir");
        assert_eq!(find_repo_top(bare.path()), None);
    }

    #[test]
    fn resolve_serve_root_prefers_explicit_path() {
        let p = std::path::PathBuf::from("/explicit/project/root");
        assert_eq!(resolve_serve_root(Some(p.clone())), p);
    }

    #[test]
    fn home_and_filesystem_root_are_never_indexed() {
        let td = tempfile::tempdir().expect("tempdir");
        let home = td.path().join("home").join("u");
        std::fs::create_dir_all(home.join("proj")).unwrap();
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", &home);

        assert!(unindexable_root(&home).is_some(), "$HOME must be rejected");
        assert!(unindexable_root(Path::new("/")).is_some(), "/ must be rejected");
        // A real project — including one inside the home tree — is fine.
        assert!(unindexable_root(&home.join("proj")).is_none());

        match prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn proc_state_reads_the_field_after_comm() {
        // Real shape: pid (comm) state ppid ...
        assert_eq!(proc_state("42 (icode) S 1 42 42 0 -1 4194560").unwrap(), 'S');
        assert_eq!(proc_state("42 (icode) Z 1 42 42 0 -1 4194560").unwrap(), 'Z');
        // comm is arbitrary: spaces and parens inside it must not shift the parse.
        assert_eq!(proc_state("7 (i code (x)) Z 1 7").unwrap(), 'Z');
        // Unparseable input is never read as a zombie.
        assert_eq!(proc_state("nonsense"), None);
        assert_eq!(proc_state("42 (icode)"), None);
    }

    /// Two spellings of the same tree must resolve to one key. `icode index .`
    /// once doubled this repo's own index because they did not: the second pass
    /// wrote `./crates/…` beside the existing `/abs/crates/…`, and every file,
    /// symbol and chunk existed twice.
    #[test]
    fn a_path_and_its_spellings_canonicalise_to_one_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
        std::fs::create_dir(root.join("sub")).expect("mkdir");

        let via_dot = canonical_root(root.join("sub").join("..").join("."));
        let via_sub = canonical_root(root.join("sub"));

        assert_eq!(via_dot, root, "`x/sub/../.` is the root itself");
        assert_eq!(via_sub, root.join("sub"), "a real subdir stays itself");
        assert!(via_dot.is_absolute(), "the stored key is always absolute");
    }

    /// Opening a store CREATES the database, so a mistyped path used to succeed
    /// and leave a `./<typo>/.icode/` behind, reporting an empty tree as fact.
    #[test]
    fn a_path_that_is_not_a_directory_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("not-a-dir.txt");
        std::fs::write(&file, "x").expect("write");

        assert!(existing_root(PathBuf::from("iCode")).is_err(), "a bare name is not a path");
        assert!(existing_root(file).is_err(), "a file is not a project root");
        assert!(
            existing_root(dir.path().to_path_buf()).is_ok(),
            "a real directory still works"
        );
        assert!(
            !dir.path().join("iCode").exists(),
            "nothing was created on the way"
        );
    }

    /// A path that does not exist cannot be canonicalised — it must pass through
    /// untouched so the command's own error is what the user sees.
    #[test]
    fn a_missing_path_is_passed_through_unchanged() {
        let missing = PathBuf::from("/definitely/not/here/12345");
        assert_eq!(canonical_root(missing.clone()), missing);
    }

    #[test]
    fn a_deleted_running_binary_resolves_to_its_replacement() {
        let c = exe_candidates(
            Some(PathBuf::from("/opt/bin/icode (deleted)")),
            None,
            Some(PathBuf::from("/usr/bin/icode")),
            Some(PathBuf::from("/home/u/.local/bin/icode")),
        );
        assert_eq!(
            c,
            vec![
                PathBuf::from("/opt/bin/icode"),
                PathBuf::from("/usr/bin/icode"),
                PathBuf::from("/home/u/.local/bin/icode")
            ]
        );
        let c = exe_candidates(Some(PathBuf::from("/opt/bin/icode")), None, None, None);
        assert_eq!(c, vec![PathBuf::from("/opt/bin/icode")]);
    }

    #[test]
    fn watcher_restarts_back_off_exponentially_to_an_hour() {
        assert_eq!(restart_backoff(1).as_secs(), 60);
        assert_eq!(restart_backoff(2).as_secs(), 120);
        assert_eq!(restart_backoff(3).as_secs(), 240);
        assert_eq!(restart_backoff(10).as_secs(), 3600);
        assert_eq!(restart_backoff(u32::MAX).as_secs(), 3600);
    }

    /// Defect: the spawned daemon's `Child` was never waited for, so every exit
    /// left a zombie in the long-lived serve.
    #[test]
    fn an_exited_daemon_is_reaped_and_its_failure_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gone");
        std::fs::create_dir_all(root.join(".icode")).unwrap();
        // A stand-in daemon that exits at once with a failure, as one that cannot
        // open its tree does. (Never the test binary itself: it would read
        // `daemon run <root>` as test filters.)
        let sp = spawn_daemon_with(std::path::Path::new("false"), &root).expect("spawn");
        let why = await_daemon_up(&root, &sp, std::time::Duration::from_secs(20)).expect_err("cannot come up");
        assert!(why.contains("exited"), "{why}");
        // Reaped: no zombie is left behind under our pid.
        assert!(!is_zombie(sp.pid as i32), "the exited daemon must be reaped");
        let log = std::fs::read_to_string(root.join(".icode/daemon.log")).unwrap();
        assert!(log.contains(&format!("watcher pid {} exited", sp.pid)), "{log}");
    }

    #[test]
    fn only_an_older_or_replaced_daemon_is_outdated() {
        assert!(daemon_outdated(Some("0.5.1"), false, false, "0.5.2").is_some());
        assert!(daemon_outdated(None, false, false, "0.5.2").is_some(), "pre-version daemon");
        assert!(daemon_outdated(Some("0.5.2"), true, false, "0.5.2").is_some(), "binary replaced");
        assert!(daemon_outdated(Some("0.5.2"), false, false, "0.5.2").is_none());
        assert!(daemon_outdated(Some("0.6.0"), false, false, "0.5.2").is_none(), "never downgrade");
        assert!(daemon_outdated(Some("0.5.1"), true, true, "0.5.2").is_none(), "a stale serve judges nothing");
        assert!(daemon_outdated(Some("garbage"), false, false, "0.5.2").is_none());
        assert_eq!(semver("0.10.3"), Some((0, 10, 3)));
    }

    #[test]
    fn cmdline_is_icode_matches_our_binary_only() {
        assert!(cmdline_is_icode(b"/home/u/.local/bin/icode\0daemon\0run\0."));
        assert!(cmdline_is_icode(b"./target/debug/icode\0daemon\0run"));
        // A pid recycled by an unrelated process must not read as our daemon.
        assert!(!cmdline_is_icode(b"/usr/bin/python3\0script.py"));
        assert!(!cmdline_is_icode(b"/usr/lib/firefox/firefox\0"));
        // Unreadable/empty cmdline is "cannot tell" → treated as ours.
        assert!(cmdline_is_icode(b""));
    }

    #[test]
    fn a_large_daemon_log_is_rotated_and_a_small_one_is_kept() {
        use super::rotate_log_if_larger;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log");
        let old = dir.path().join("daemon.log.1");

        std::fs::write(&log, b"small").unwrap();
        rotate_log_if_larger(&log, 10);
        assert_eq!(std::fs::read(&log).unwrap(), b"small", "under the limit: untouched");
        assert!(!old.exists());

        std::fs::write(&old, b"older rotation").unwrap();
        std::fs::write(&log, b"0123456789AB").unwrap();
        rotate_log_if_larger(&log, 10);
        assert!(!log.exists(), "over the limit: moved away so the next writer starts fresh");
        assert_eq!(std::fs::read(&old).unwrap(), b"0123456789AB", "replaces the older .1");

        rotate_log_if_larger(&dir.path().join("absent.log"), 10); // no file: no-op
    }
}
