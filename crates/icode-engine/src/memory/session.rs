//! Session orchestration over the central memory store (the MCP `session_start` /
//! `session_end` lifecycle). These are FREE functions over `&dyn MemoryStore`,
//! deliberately decoupled from any concrete embedder crate: they only compose the
//! frozen trait methods (`list` / `search` / `add` / `resolve` / `record_access` /
//! `touch_session`) the store already exposes.
//!
//! Behaviour mirrors the legacy meMCP `server.py`:
//!   * `session_start` loads the cross-project developer profile AND the recent
//!     project context in one call, warming up the returned ids (so usage-aware
//!     ranking sees the read).
//!   * `session_end` persists the wrap-up (summary / decisions / completed / todos)
//!     and AUTO-RESOLVES the open bug/todo memories each completed item closes.

use icode_core::config::RankingConfig;
use icode_core::error::Result;
use icode_core::ids::DEVELOPER_PROJECT;
use icode_core::model::{Category, MemoryRecord, NewMemory};
use icode_core::traits::{MemoryStore, ReadableMemoryStore};

use super::ranking::is_l0;

/// Default number of recent project memories `session_start` returns.
pub const DEFAULT_PROJECT_MEMORIES: usize = 8;
/// Default number of developer-profile notes `session_start` returns.
pub const DEFAULT_PROFILE_NOTES: usize = 5;

/// Auto-resolve relevance gate (vec0 cosine *distance*, lower = closer). A
/// completed item only resolves an open bug/todo whose nearest search hit sits
/// AT OR BELOW this distance — i.e. the wrap-up text is genuinely about that
/// memory. The memory search fuses dense + lexical via RRF and reports a fused
/// *score* (higher = better), so the gate is applied to that score via
/// [`AUTO_RESOLVE_MIN_SCORE`] rather than a raw distance; this constant documents
/// the intent and is the empirical floor the score threshold was chosen to match.
pub const AUTO_RESOLVE_MAX_DISTANCE: f32 = 0.6;

/// Minimum fused memory-search score for a completed item to auto-resolve a
/// bug/todo. `search` returns RRF-fused scores (`Σ 1/(60+rank)` plus a small
/// ranking nudge): a single-arm head sits at ~1/60 ≈ 0.0167, while an item that
/// tops BOTH the dense and lexical arms reaches ~2/60 ≈ 0.0333. The old 0.016
/// floor was right at the single-arm head, so a completed item could close an
/// UNRELATED bug/todo that merely shared ONE common word (a lexical-only hit
/// clears 1/60). We now require the hit to be near the top of BOTH arms — a
/// genuine match, not incidental vocabulary overlap — so the floor sits just
/// under 2/60. Only the FIRST (best) bug/todo hit of each completed item is
/// considered, and only if its score clears this threshold.
pub const AUTO_RESOLVE_MIN_SCORE: f32 = 0.03;

/// How many profile rows are scanned for the always-on rules (the whole profile in practice).
pub const PROFILE_SCAN_N: usize = 500;

/// How many candidates each completed item pulls when hunting bug/todo to resolve.
const AUTO_RESOLVE_SEARCH_N: usize = 5;

/// Result of [`session_start`]: the cross-project developer profile plus the
/// recent project context, ready to prime the agent before any work. The fields
/// are `MemoryRecord`s (already `Serialize` in `icode-core`); the MCP layer
/// projects them to JSON — so this struct stays serde-free to keep the engine
/// off a direct `serde` dependency.
#[derive(Clone, Debug)]
pub struct SessionStart {
    /// Developer profile notes (from the reserved `__developer__` project),
    /// newest first, capped at the requested count.
    pub developer_profile: Vec<MemoryRecord>,
    /// Recent project memories (newest first), capped at the requested count.
    pub project_context: Vec<MemoryRecord>,
}

/// Result of [`session_end`]: how many memories were written and how many open
/// bug/todo records the completed items auto-resolved.
#[derive(Clone, Copy, Debug)]
pub struct SessionEnd {
    /// Memories actually inserted (a deduped `add` is NOT counted).
    pub saved: usize,
    /// Open bug/todo memories closed by the completed items.
    pub auto_resolved: usize,
}

/// Load the developer profile + recent project context for a fresh session.
///
/// * `developer_profile` = every always-on rule of the reserved `__developer__`
///   project plus its `n_profile` newest other notes ([`developer_profile`]).
/// * `project_context` = newest `n_project` active memories of `project`.
///
/// Both lists are warmed up via `record_access` (best-effort) so the returned ids
/// count as "used this session" for usage-aware ranking. `n == 0` skips that side.
pub fn session_start(
    store: &dyn MemoryStore,
    project: &str,
    n_project: usize,
    n_profile: usize,
) -> Result<SessionStart> {
    let developer_profile = if n_profile == 0 {
        Vec::new()
    } else {
        developer_profile(store, n_profile, &RankingConfig::default())?
    };

    // Project context: newest active memories. `list` already orders by
    // created_at DESC, which is the "what happened recently" view a session needs.
    let project_context = if n_project == 0 {
        Vec::new()
    } else {
        store.list(project, None, n_project, /* include_resolved = */ false)?
    };

    // Warm-up (best-effort): bump access_count/last_accessed_at for every id we
    // surfaced, so the ranking signal reflects that the session read them.
    let ids: Vec<_> = developer_profile
        .iter()
        .chain(project_context.iter())
        .map(|r| r.id.clone())
        .collect();
    if !ids.is_empty() {
        let _ = store.record_access(&ids);
    }

    Ok(SessionStart {
        developer_profile,
        project_context,
    })
}

/// The developer profile a session is primed with: EVERY always-on rule ([`is_l0`]:
/// importance 5, or an L0 tag at high importance), most important first, then the
/// `n_recent` newest other notes. Only the newest notes used to be taken, so once
/// the profile grew past a handful of notes the old hard rules ("commit messages
/// in English", "never push to main") silently stopped reaching the agent.
pub fn developer_profile<S: ReadableMemoryStore + ?Sized>(
    store: &S,
    n_recent: usize,
    cfg: &RankingConfig,
) -> Result<Vec<MemoryRecord>> {
    let all = store.list(DEVELOPER_PROJECT, None, PROFILE_SCAN_N, /* include_resolved = */ false)?;
    Ok(pick_profile(all, n_recent, cfg))
}

/// [`developer_profile`] over rows already listed newest first.
pub fn pick_profile(all: Vec<MemoryRecord>, n_recent: usize, cfg: &RankingConfig) -> Vec<MemoryRecord> {
    let (mut rules, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|r| is_l0(r, cfg));
    // Stable: equal importance keeps the newest first.
    rules.sort_by(|a, b| b.importance.partial_cmp(&a.importance).unwrap_or(std::cmp::Ordering::Equal));
    rules.extend(rest.into_iter().take(n_recent));
    rules
}

/// Persist a session wrap-up and auto-resolve the bug/todo it closes.
///
/// Saves (skipping near-duplicates, which the store reports as `Duplicate`):
///   * `summary`   → one `Progress` memory (the session narrative).
///   * `decisions` → one `Decision` memory each.
///   * `completed` → one `Progress` memory each.
///   * `todos`     → one `Todo` memory each.
///
/// Then AUTO-RESOLVES: for every completed item, searches the project's
/// PRE-EXISTING open bug/todo memories; if the best hit is a `Bug` or `Todo` that
/// clears [`AUTO_RESOLVE_MIN_SCORE`], it is `resolve`d (the completed work closed
/// it). The wrap-up's OWN new `todos` are persisted AFTER this pass — they are
/// still-open work and must never be self-resolved by a completed item of the same
/// session. `session_id`, when given, records a session touch (`touch_session`).
///
/// Returns `{ saved, auto_resolved }`. Individual `add`/`resolve`/`search`
/// failures are NOT swallowed — a wrap-up that silently lost data would be worse
/// than a surfaced error — except the dedup outcome, which is the normal "already
/// known" path and simply isn't counted.
pub fn session_end(
    store: &dyn MemoryStore,
    project: &str,
    summary: &str,
    completed: &[String],
    decisions: &[String],
    todos: &[String],
    session_id: Option<&str>,
) -> Result<SessionEnd> {
    let mut saved = 0usize;

    // Summary → Progress (the session narrative). Empty summary is skipped so a
    // caller can pass "" when there is nothing to narrate.
    if !summary.trim().is_empty() {
        saved += add_one(store, project, summary, Category::Progress)?;
    }
    for d in decisions {
        if !d.trim().is_empty() {
            saved += add_one(store, project, d, Category::Decision)?;
        }
    }
    for c in completed {
        if !c.trim().is_empty() {
            saved += add_one(store, project, c, Category::Progress)?;
        }
    }
    // NB: `todos` are persisted AFTER the auto-resolve pass below, NOT here. They
    // are the session's still-OPEN work; saving them first would make them
    // resolve candidates, and a fresh todo (importance-seeded by category) could
    // even outscore the real bug and get closed by a completed item of this very
    // wrap-up.

    // Auto-resolve: each completed item closes the open bug/todo it is about.
    //
    // We search the Bug and Todo categories SEPARATELY (the trait's `search` takes
    // one category filter) rather than an unfiltered search — an unfiltered search
    // would surface the Progress memory we JUST saved for this same completed item
    // (verbatim text → nearest hit) and mask the real bug/todo. Category-scoped
    // search sidesteps that self-match entirely. We then resolve the single best
    // open task across the two arms that clears the relevance floor, and never
    // resolve the same id twice across completed items.
    let mut auto_resolved = 0usize;
    let mut already: std::collections::HashSet<String> = std::collections::HashSet::new();
    for c in completed {
        if c.trim().is_empty() {
            continue;
        }
        // include_resolved = false: never re-resolve an already-closed memory.
        let mut bugs = store.search(project, c, AUTO_RESOLVE_SEARCH_N, Some(Category::Bug), false)?;
        let todos_hits =
            store.search(project, c, AUTO_RESOLVE_SEARCH_N, Some(Category::Todo), false)?;
        bugs.extend(todos_hits);
        // Best (highest-scoring) open task this completed item is about.
        bugs.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(best) = bugs.into_iter().find(|h| !already.contains(&h.record.id.0)) {
            if best.score >= AUTO_RESOLVE_MIN_SCORE {
                let reason = format!("auto-resolved by completed work: {}", truncate(c, 160));
                store.resolve(&best.record.id, &reason)?;
                already.insert(best.record.id.0.clone());
                auto_resolved += 1;
            }
        }
    }

    // Persist the still-open todos now that auto-resolve has run against the
    // PRE-EXISTING task set (see the note above the auto-resolve pass).
    for t in todos {
        if !t.trim().is_empty() {
            saved += add_one(store, project, t, Category::Todo)?;
        }
    }

    if let Some(sid) = session_id {
        // Best-effort bookkeeping: a session touch must not sink the wrap-up.
        let _ = store.touch_session(project, sid);
    }

    Ok(SessionEnd {
        saved,
        auto_resolved,
    })
}

/// Importance seed for a wrap-up memory, keyed by category. `session_end` items
/// arrive with no explicit importance; seeding by category (rather than saving
/// everything at 0.0, which left every wrap-up record decay-equal and ranked
/// purely by recency) mirrors the CLAUDE.md guidance: decisions & bugs are weighty
/// (3), context/progress/code mid (2), todos and loose general notes low (1). The
/// `summary` is stored as `Progress`, so it inherits the Progress seed (2).
fn category_importance(category: Category) -> f32 {
    match category {
        Category::Decision => 3.0,
        Category::Bug => 3.0,
        Category::Context => 2.0,
        Category::Progress => 2.0,
        Category::Code => 2.0,
        Category::Todo => 1.0,
        Category::General => 1.0,
    }
}

/// Add one memory, returning 1 if a NEW row was written, 0 if the store deduped
/// it (a `Duplicate` is the normal "already known" outcome, not an error).
/// Importance is seeded from the category (see [`category_importance`]).
fn add_one(store: &dyn MemoryStore, project: &str, content: &str, category: Category) -> Result<usize> {
    use icode_core::model::AddOutcome;
    let outcome = store.add(NewMemory {
        project: project.to_string(),
        content: content.to_string(),
        category,
        tags: Vec::new(),
        importance: category_importance(category),
        session_id: None,
    })?;
    Ok(match outcome {
        AddOutcome::Added { .. } => 1,
        AddOutcome::Duplicate { .. } => 0,
    })
}

/// Char-boundary-safe truncation for the resolve reason (avoids copying a huge
/// completed item into every resolved row).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use icode_core::ids::MemoryId;
    use icode_core::model::MemoryStatus;

    fn rec(n: u32, importance: f32, tags: &[&str]) -> MemoryRecord {
        MemoryRecord {
            id: MemoryId::from(format!("mem_{n}")),
            project: DEVELOPER_PROJECT.into(),
            content: format!("note {n}"),
            category: Category::General,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            importance,
            status: MemoryStatus::Active,
            resolved_at: None,
            resolve_reason: None,
            session_id: None,
            access_count: 0,
            created_at: format!("2026-12-{:02}T00:00:00Z", 30 - n),
            last_accessed_at: String::new(),
            updated_at: None,
        }
    }

    fn contents(v: &[MemoryRecord]) -> Vec<String> {
        v.iter().map(|r| r.content.clone()).collect()
    }

    #[test]
    fn old_hard_rules_survive_many_newer_notes() {
        // Newest first: ten new ordinary notes, then an old importance-5 rule.
        let mut all: Vec<_> = (0..10).map(|n| rec(n, 2.0, &[])).collect();
        all.push(rec(20, 5.0, &[]));
        let picked = pick_profile(all, 5, &RankingConfig::default());
        assert_eq!(picked.len(), 6);
        assert_eq!(picked[0].content, "note 20", "the old rule leads");
        assert_eq!(contents(&picked[1..]), ["note 0", "note 1", "note 2", "note 3", "note 4"]);
    }

    #[test]
    fn rules_are_ordered_by_importance_then_newest() {
        let all = vec![rec(1, 4.0, &["critical"]), rec(2, 5.0, &[]), rec(3, 4.0, &[]), rec(4, 5.0, &[])];
        let picked = pick_profile(all, 0, &RankingConfig::default());
        // importance 4 without an L0 tag is not a rule; with n_recent=0 it is dropped.
        assert_eq!(contents(&picked), ["note 2", "note 4", "note 1"]);
    }

    #[test]
    fn small_profile_is_returned_whole() {
        let all = vec![rec(1, 1.0, &[]), rec(2, 5.0, &[])];
        let picked = pick_profile(all, 5, &RankingConfig::default());
        assert_eq!(contents(&picked), ["note 2", "note 1"]);
    }
}
