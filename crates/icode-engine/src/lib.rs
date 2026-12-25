//! `icode-engine` — parse / index / store / memory / search.
//!
//! M0.5 walking skeleton: `store` (SqliteCodeStore), `parse` (Rust functions),
//! and `index` (walk + upsert) are implemented against the frozen `icode-core`
//! contracts. Embeddings (M2), full parsers/OOP/graph (M3), memory (M4), and
//! recall (M5) fill in later.

pub mod chunk;
pub mod cluster;
pub mod daemon;
pub mod doctor;
pub mod embed;
pub mod ident;
pub mod index;
pub mod memory;
pub mod minhash;
pub mod pagerank;
pub mod pretool;
pub mod module;
pub mod parse;
pub mod recall;
pub mod search;
pub mod store;
pub mod strict;
pub mod verdict;
pub mod vault;
pub mod verify;

pub use chunk::{chunks_for_file, rel_display_path, CHUNK_BUDGET_BYTES};
pub use daemon::{
    classify_watch_result, daemon_version, idle_timeout, is_content_event, parse_lock_file, process_batch, rotate_log_fds, run_daemon, should_exit_idle, DaemonLock, Retry, WatchMsg,
    DAEMON_LOG_MAX_BYTES, DAEMON_VERSION, HEARTBEAT_EVERY,
    SERVE_HEARTBEAT,
};
pub use doctor::{diagnose, DiagnosticReport};
pub use embed::{embed_pending, embed_pending_capped, EmbedStats};
pub use index::{
    delete_one_file_noting, error_fingerprint, index_one_file, index_one_file_noting, index_path, is_excluded_below,
    is_gitignored_below, is_in_excluded_dir, is_in_linked_worktree, is_linked_worktree_below,
    is_supported_source, reconcile_by_stat, should_vacuum, walk_source_files, walk_source_files_reporting,
    IndexStats,
};
pub use memory::{
    auto_summary_content, curate, Archived, CurateConfig, CurateReport, DuplicatePair, digest_transcript, effective_score, is_l0, parse_stop_input, rank,
    redact_secrets, remove_auto_summary, Redaction, sanitize_fts5, sanitize_nl, developer_profile, pick_profile, session_end, session_start,
    upsert_auto_summary, project_marker, validate_bucket_name, normalize_bucket_name, is_invisible, neutralize_for_model, foreign_bucket_name, validate_project_name, PROJECT_MARKER, SessionEnd, SessionStart, RenameReport, SqliteMemoryStore, StopHookInput,
    TranscriptDigest, WalStore, DEFAULT_PROFILE_NOTES, DEFAULT_PROJECT_MEMORIES,
};
pub use pretool::{
    hint_cap, parse_grep_command, parse_pre_tool_input, render_hint, search_calls_in_command, shell_segments, symbol_brief,
    symbol_from_pattern, symbols_from_pattern, HintLedger, PreToolInput, SearchCall, SearchScope, Segment, SymbolBrief,
};
pub use strict::{
    is_search_command, render_deny_reason, render_over_limit_warning, resolve_search_targets, search_query_from_pattern,
    shell_searches, strict_enabled, strict_window_secs, suggested_call, unix_now, CodeSearch, ShellSearch, StrictLedger,
    StrictVerdict, DEFAULT_STRICT_WINDOW_MIN, STRICT_DENY_LIMIT,
};
pub use recall::{code_to_memory, recall, why_this_exists};
pub use search::{find_similar, hybrid_search, rrf_fuse, semantic_search, RRF_K};
pub use store::{is_busy_error, DefinitionSite, SqliteCodeStore, Vec0Index, INDEX_COMPLETE_KEY};
pub use verdict::{check_exists, ExistScope};
pub use vault::{Vault, VaultEntry};
pub use verify::hook::{
    classify_command, outcome_from_output, output_tail, parse_post_tool_input, PostToolInput,
    Recognised,
};
pub use verify::{stale_report, NewRun, Run, RunKind, StaleFile, StaleReport, VerifyLog};
