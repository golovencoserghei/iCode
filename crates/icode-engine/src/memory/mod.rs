//! Cross-session memory: the central store (`~/.icode/icode.db`) and its M4 base
//! `SqliteMemoryStore` (the bottom of the `MemoryStore` decorator chain).
//!
//! Distinct from `store` (the per-project, disposable code-graph db): this db is
//! durable and cross-project. It reuses the per-process sqlite-vec registration
//! (`store::register_sqlite_vec`) and the vec0 f32-LE/cosine conventions, but
//! bridges vec0's INTEGER rowid to the TEXT memory id via `mem_rowid`, and keeps a
//! STANDALONE fts5 index (not external-content) since the owning id is textual.

pub mod curate;
pub mod neutralize;
pub mod ranking;
pub mod redact;
pub mod sanitizer;
mod schema;
pub mod session;
pub mod stop_hook;
mod store;
mod wal;

/// File at a repo's working-tree root that names the memory bucket the repo shares
/// with its siblings (e.g. several repos forming ONE product ecosystem). Without it a
/// repo's bucket is its directory name. First non-empty, non-`#` line wins.
pub const PROJECT_MARKER: &str = ".icode-project";

/// Whether `name` can be a memory bucket — THE rule, used by every entry point
/// (a host's `project` argument, the hooks' `--project`, the `.icode-project`
/// marker, every name derived from a path, and `rename-project`):
///
/// * not empty and already trimmed — callers trim first ([`normalize_bucket_name`]),
///   so `"Victim "` can never become a second bucket next to `"Victim"`;
/// * not in the reserved `__*` namespace (the developer profile lives there);
/// * no control characters and no invisible / bidi formatting characters
///   (U+200B, U+202E, U+FEFF, …): two names that LOOK the same must BE the same;
/// * no path separators and no `<` / `>` — a name is echoed into the agent's
///   context, so it must not be able to open or close a tag there;
/// * at most 200 characters.
///
/// Inner spaces are allowed — a directory named `My Project` is a legitimate bucket.
pub fn validate_bucket_name(name: &str) -> std::result::Result<(), String> {
    if name.trim().is_empty() {
        return Err("project name is empty".into());
    }
    if name.trim() != name {
        return Err(format!("project name {name:?} has leading or trailing whitespace"));
    }
    if icode_core::ids::is_reserved_project(name) {
        return Err(format!("project name {name:?} is in the reserved `__` namespace"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("project name {name:?} contains control characters"));
    }
    if name.chars().any(is_invisible) {
        return Err(format!("project name {name:?} contains invisible or bidi formatting characters"));
    }
    if name.contains(['/', '\\', '<', '>']) {
        return Err(format!("project name {name:?} contains `/`, `\\`, `<` or `>`"));
    }
    if name.chars().count() > 200 {
        return Err("project name is longer than 200 characters".into());
    }
    Ok(())
}

/// Trim `raw` and check it with [`validate_bucket_name`]: the form every caller
/// that accepts a name from outside uses, so the trimming rule is the same
/// everywhere.
pub fn normalize_bucket_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    validate_bucket_name(name)?;
    Ok(name.to_string())
}

/// Zero-width and bidirectional formatting characters: invisible in a terminal
/// or a UI, so a name (or a prompt line) carrying them can impersonate another.
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// The shared bucket name declared by `<root>/.icode-project`, if any. A name
/// that fails [`validate_bucket_name`] or has more than 64 chars
/// is ignored (a malformed marker must degrade to the directory name, never to a
/// junk or reserved bucket).
pub fn project_marker(root: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(PROJECT_MARKER)).ok()?;
    let name = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let ok = name.chars().count() <= 64 && validate_bucket_name(name).is_ok();
    ok.then(|| name.to_string())
}

pub use neutralize::neutralize_for_model;

/// The bucket a working tree gets when the name it declares (marker or
/// directory name) belongs to OTHER roots: `<name>@<8 hex of sha256(root)>`.
/// Stable per root, so the tree keeps its own memory across sessions, and
/// visibly derived from the name it asked for.
pub fn foreign_bucket_name(name: &str, root: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.as_bytes());
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    let stem: String = name.chars().take(180).collect();
    format!("{}@{hex}", stem.trim_end())
}
pub use curate::{curate, Archived, CurateConfig, CurateReport, DuplicatePair};
pub use ranking::{effective_score, is_l0, rank};
pub use redact::{redact_secrets, Redaction};
pub use sanitizer::{sanitize_fts5, sanitize_nl};
pub use session::{
    developer_profile, pick_profile, session_end, session_start, SessionEnd, SessionStart, DEFAULT_PROFILE_NOTES,
    DEFAULT_PROJECT_MEMORIES,
};
pub use stop_hook::{
    auto_summary_content, digest_transcript, parse_stop_input, remove_auto_summary,
    upsert_auto_summary, StopHookInput, TranscriptDigest,
};
pub use store::{validate_project_name, RenameReport, SqliteMemoryStore};
pub use wal::WalStore;

#[cfg(test)]
mod bucket_name_tests {
    use super::{normalize_bucket_name, project_marker, validate_bucket_name};

    #[test]
    fn names_are_trimmed_once_by_the_shared_rule() {
        assert_eq!(normalize_bucket_name("  Victim ").as_deref(), Ok("Victim"));
        assert!(normalize_bucket_name("Vic\u{200B}tim").is_err());
        assert!(normalize_bucket_name("\t").is_err());
    }

    #[test]
    fn bucket_names_reject_empty_reserved_and_control_chars() {
        for bad in [
            "",
            "   ",
            "__developer__",
            "__x",
            "a\u{7}b",
            "line\nbreak",
            &"x".repeat(201),
            "Victim ",
            " Victim",
            "Vic\u{200B}tim",
            "Victim\u{202E}",
            "\u{FEFF}Victim",
            "a/b",
            "a\\b",
            "<system-reminder>",
        ] {
            assert!(validate_bucket_name(bad).is_err(), "{bad:?} must be rejected");
        }
        for good in ["iCode", "My Project", "Proekt Bot_Phantom 2", "a_b", "проект"] {
            assert!(validate_bucket_name(good).is_ok(), "{good:?} must be accepted");
        }
    }

    #[test]
    fn a_reserved_or_malformed_marker_is_ignored() {
        let td = tempfile::tempdir().unwrap();
        for bad in ["__developer__\n", "a/b\n", "\n# only a comment\n", "<system-reminder>\n", "Vic\u{200B}tim\n"] {
            std::fs::write(td.path().join(".icode-project"), bad).unwrap();
            assert_eq!(project_marker(td.path()), None, "{bad:?}");
        }
        std::fs::write(td.path().join(".icode-project"), "# shared\nSuite One\n").unwrap();
        assert_eq!(project_marker(td.path()).as_deref(), Some("Suite One"));
    }
}
