//! Read-only adapters for discovering, fast-scanning, previewing, and parsing
//! external coding-agent sessions (Claude Code, DSH, Codex) into `agy-memory`'s
//! unified Codex V2 consolidation pipeline.
//!
//! Architecture follows `dsh-tui`'s `src/dsh-adapter/migrate/*` and `sessions/*`:
//! - Adapters are strictly read-only against external source directories.
//! - Fast scan reads bounded head/tail windows so listing & `SessionStart` hooks
//!   remain fast without decompressing/parsing full rollouts.
//! - Full parse normalizes every source into [`ParsedTranscript`] with redact-before-clip
//!   sanitization and tiered provenance (`EvidenceTier`).
//! - External IDs are deterministically namespaced (`claude-<id>`, `dsh-<id>`, `codex-<id>`)
//!   with filename-safe characters so they never collide with Antigravity UUIDs.

pub mod claude_code;
pub mod codex;
pub mod dsh;
pub mod zstd_util;

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::repo_id::{
    RepoInfo, canonical_or_lexical, find_git_root, hash8, resolve_repo, resolve_repo_from_remote_url,
};
use crate::transcript::{EvidenceTier, ParsedTranscript, infer_workspace_from_paths};

/// Maximum single external transcript artifact accepted (64 MiB, matching `dsh-tui`).
pub const MAX_EXTERNAL_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum JSONL line bytes accepted during full parsing.
pub const MAX_EXTERNAL_LINE_BYTES: usize = 1024 * 1024;
/// Title character cap (matching `dsh-tui` `TITLE_MAX_CHARS`).
pub const TITLE_MAX_CHARS: usize = 80;

/// Origin of a session tracked by `agy-memory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    #[default]
    Antigravity,
    ClaudeCode,
    Dsh,
    Codex,
}

impl SessionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionSource::Antigravity => "antigravity",
            SessionSource::ClaudeCode => "claude_code",
            SessionSource::Dsh => "dsh",
            SessionSource::Codex => "codex",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            SessionSource::Antigravity => "Antigravity",
            SessionSource::ClaudeCode => "Claude Code",
            SessionSource::Dsh => "DSH",
            SessionSource::Codex => "Codex",
        }
    }

    pub fn is_external(self) -> bool {
        !matches!(self, SessionSource::Antigravity)
    }

    pub fn as_external(self) -> Option<ExternalSourceKind> {
        match self {
            SessionSource::Antigravity => None,
            SessionSource::ClaudeCode => Some(ExternalSourceKind::ClaudeCode),
            SessionSource::Dsh => Some(ExternalSourceKind::Dsh),
            SessionSource::Codex => Some(ExternalSourceKind::Codex),
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "antigravity" | "agy" => Some(SessionSource::Antigravity),
            "claude" | "claude_code" | "claudecode" | "cc" => Some(SessionSource::ClaudeCode),
            "dsh" | "dsh_tui" | "dshtui" => Some(SessionSource::Dsh),
            "codex" => Some(SessionSource::Codex),
            _ => None,
        }
    }
}

/// Supported external coding-agent session sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalSourceKind {
    ClaudeCode,
    Dsh,
    Codex,
}

impl ExternalSourceKind {
    pub const ALL: [ExternalSourceKind; 3] = [
        ExternalSourceKind::ClaudeCode,
        ExternalSourceKind::Dsh,
        ExternalSourceKind::Codex,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ExternalSourceKind::ClaudeCode => "claude_code",
            ExternalSourceKind::Dsh => "dsh",
            ExternalSourceKind::Codex => "codex",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            ExternalSourceKind::ClaudeCode => "Claude Code",
            ExternalSourceKind::Dsh => "DSH",
            ExternalSourceKind::Codex => "Codex",
        }
    }

    pub fn id_prefix(self) -> &'static str {
        match self {
            ExternalSourceKind::ClaudeCode => "claude",
            ExternalSourceKind::Dsh => "dsh",
            ExternalSourceKind::Codex => "codex",
        }
    }

    pub fn to_session_source(self) -> SessionSource {
        match self {
            ExternalSourceKind::ClaudeCode => SessionSource::ClaudeCode,
            ExternalSourceKind::Dsh => SessionSource::Dsh,
            ExternalSourceKind::Codex => SessionSource::Codex,
        }
    }

    pub fn parse_cli(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "claude" | "claude_code" | "claudecode" | "cc" => Some(ExternalSourceKind::ClaudeCode),
            "dsh" | "dsh_tui" | "dshtui" => Some(ExternalSourceKind::Dsh),
            "codex" => Some(ExternalSourceKind::Codex),
            _ => None,
        }
    }
}

/// Parse one or more CLI `--source` values (accepts `"all"`, comma-separated lists, or aliases).
pub fn parse_external_sources_arg(raw_values: &[String]) -> Result<Vec<ExternalSourceKind>> {
    if raw_values.is_empty() {
        return Ok(ExternalSourceKind::ALL.to_vec());
    }
    let mut out = Vec::new();
    for raw in raw_values {
        for piece in raw.split(',') {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("all") {
                for kind in ExternalSourceKind::ALL {
                    if !out.contains(&kind) {
                        out.push(kind);
                    }
                }
                continue;
            }
            let Some(kind) = ExternalSourceKind::parse_cli(trimmed) else {
                bail!(
                    "unknown external source `{trimmed}`; expected one of: claude, claude_code, dsh, codex, all"
                );
            };
            if !out.contains(&kind) {
                out.push(kind);
            }
        }
    }
    if out.is_empty() {
        Ok(ExternalSourceKind::ALL.to_vec())
    } else {
        Ok(out)
    }
}

/// Deterministic, cross-platform filename-safe conversation ID for an external session.
///
/// Examples:
/// - `claude-4010d23a-e17e-4755-835b-352863b4f113`
/// - `dsh-3204f36a-4923-42fa-b304-e3d30a307f57`
/// - `codex-01a2bb4f-8c27-7db2-a362-8dafc667f9ba`
pub fn make_external_conversation_id(kind: ExternalSourceKind, source_id: &str) -> String {
    let trimmed = source_id.trim();
    let prefix = kind.id_prefix();
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.trim_matches('-');
    let lossless = !clean.is_empty() && clean == trimmed && clean.len() <= 96;
    if lossless {
        format!("{prefix}-{clean}")
    } else {
        let digest = hash8(&format!("{prefix}:{trimmed}"));
        let stem: String = clean.chars().take(64).collect();
        let stem = stem.trim_end_matches('-');
        if stem.is_empty() {
            format!("{prefix}-{digest}")
        } else {
            format!("{prefix}-{stem}-{digest}")
        }
    }
}

/// Expand leading `~` or `~/` against `home`.
pub fn expand_root_path(raw: &str, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// Resolve root directories to scan for `kind`.
///
/// Precedence:
/// 1. Explicit non-empty `custom_roots` from `config.json`.
/// 2. Source-native env overrides (`CLAUDE_CONFIG_DIR`, `DSH_TUI_SESSION_ROOT`/`DSH_HOME`, `CODEX_HOME`) when `use_env` is true.
/// 3. Default home locations (`~/.claude/projects`, `~/.dsh/sessions`, `~/.codex/sessions`).
pub fn resolve_source_roots(
    kind: ExternalSourceKind,
    home: &Path,
    custom_roots: &[String],
    include_archived: bool,
    use_env: bool,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = custom_roots
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| expand_root_path(s, home))
        .collect();

    if roots.is_empty() {
        match kind {
            ExternalSourceKind::ClaudeCode => {
                let base = if use_env {
                    env::var("CLAUDE_CONFIG_DIR")
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                        .map(|v| expand_root_path(&v, home))
                        .unwrap_or_else(|| home.join(".claude"))
                } else {
                    home.join(".claude")
                };
                roots.push(base.join("projects"));
            }
            ExternalSourceKind::Dsh => {
                let sessions_root = if use_env {
                    if let Some(explicit) =
                        env::var("DSH_TUI_SESSION_ROOT").ok().filter(|v| !v.trim().is_empty())
                    {
                        expand_root_path(&explicit, home)
                    } else if let Some(dsh_home) =
                        env::var("DSH_HOME").ok().filter(|v| !v.trim().is_empty())
                    {
                        expand_root_path(&dsh_home, home).join("sessions")
                    } else {
                        home.join(".dsh").join("sessions")
                    }
                } else {
                    home.join(".dsh").join("sessions")
                };
                roots.push(sessions_root);
            }
            ExternalSourceKind::Codex => {
                let codex_home = if use_env {
                    env::var("CODEX_HOME")
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                        .map(|v| expand_root_path(&v, home))
                        .unwrap_or_else(|| home.join(".codex"))
                } else {
                    home.join(".codex")
                };
                roots.push(codex_home.join("sessions"));
                if include_archived {
                    roots.push(codex_home.join("archived_sessions"));
                }
            }
        }
    } else if kind == ExternalSourceKind::Codex && include_archived {
        // When custom roots point to a `sessions` dir, also include sibling `archived_sessions` if present.
        let mut extras = Vec::new();
        for root in &roots {
            if root.file_name().and_then(|n| n.to_str()) == Some("sessions")
                && let Some(parent) = root.parent()
            {
                let arch = parent.join("archived_sessions");
                if !roots.contains(&arch) && !extras.contains(&arch) {
                    extras.push(arch);
                }
            }
        }
        roots.extend(extras);
    }

    roots
}

/// Stat-level file candidate discovered on disk before opening/reading.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredExternalFile {
    pub source_kind: ExternalSourceKind,
    pub path: PathBuf,
    pub mtime: f64,
    pub size: u64,
    /// True when the source holds a live OS write lock (e.g. DSH `session.lock`).
    pub active_lock: bool,
}

/// Fast-scan metadata derived from bounded head/tail reads without full parsing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuickScanMeta {
    pub source_kind: ExternalSourceKind,
    pub source_id: String,
    pub conversation_id: String,
    pub cwd: Option<PathBuf>,
    pub git_branch: Option<String>,
    pub git_remote_url: Option<String>,
    pub title: Option<String>,
    pub created_at: Option<String>,
    /// Non-empty when this artifact is not a root user session (`subagent`, `migrated_copy`,
    /// `no_prompt`, `consolidation_session`, `mismatched_session_id`, `too_large`, `unreadable`).
    pub skip_reason: Option<String>,
}

/// Result of full-parsing an external transcript.
#[derive(Debug, Clone)]
pub struct ParsedExternalSession {
    pub source_kind: ExternalSourceKind,
    pub source_id: String,
    pub conversation_id: String,
    pub cwd: Option<PathBuf>,
    pub git_remote_url: Option<String>,
    pub title: Option<String>,
    pub is_subagent: bool,
    pub is_migrated_copy: bool,
    pub is_consolidation: bool,
    pub transcript: ParsedTranscript,
}

/// One redacted turn snippet for the MCP App UI session preview drawer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewTurn {
    pub role: String,
    pub tier: EvidenceTier,
    pub created_at: Option<String>,
    pub text: String,
}

/// Redacted preview payload returned by `ui_preview_external_session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalSessionPreview {
    pub conversation_id: String,
    pub source_kind: ExternalSourceKind,
    pub source_label: String,
    pub source_path: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub repo_id: Option<String>,
    pub git_branch: Option<String>,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub user_turns: usize,
    pub total_entries: usize,
    pub size_bytes: u64,
    pub turns: Vec<PreviewTurn>,
}

// ------------------------------------------------------------ shared helpers

const INJECTED_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<system-reminder>",
    "<user_instructions>",
    "<local-command-caveat>",
    "<local-command-stdout>",
    "<command-name>",
    "<command-message>",
    "<task-notification>",
    "<permissions>",
    "<user_info>",
    "# agents.md instructions",
    "# context from my ide setup:",
];

/// Returns true when user-role text begins with known harness injection markers.
pub fn is_injected_text(text: &str) -> bool {
    let head: String = text.trim_start().chars().take(64).collect();
    let lower = head.to_ascii_lowercase();
    INJECTED_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// Remove `<tag>...</tag>` spans (case-sensitive, matching `dsh-tui` `parse/injection.ts`).
pub fn remove_tag_spans(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    if !text.contains(&open) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        match after_open.find(&close) {
            Some(end) => rest = &after_open[end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn strip_system_reminders(text: &str) -> String {
    if !text.contains("<system-reminder>") {
        return text.trim().to_string();
    }
    remove_tag_spans(text, "system-reminder").trim().to_string()
}

fn extract_user_query_bodies(text: &str) -> Vec<String> {
    const OPEN: &str = "<user_query>";
    const CLOSE: &str = "</user_query>";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        match after.find(CLOSE) {
            Some(end) => {
                let body = after[..end].trim();
                if !body.is_empty() {
                    out.push(body.to_string());
                }
                rest = &after[end + CLOSE.len()..];
            }
            None => {
                let body = after.trim();
                if !body.is_empty() {
                    out.push(body.to_string());
                }
                break;
            }
        }
    }
    out
}

/// Unwrap `<user_query>` / interjection notices / pasted-content wrappers for clean titles/prompts.
pub fn unwrap_user_text(text: &str) -> String {
    let lead = text.trim_start();
    let mut body = if text.contains("<user_query>") {
        let queries = extract_user_query_bodies(text);
        if !queries.is_empty() {
            queries.join("\n\n")
        } else {
            text.to_string()
        }
    } else if let Some(rest) = lead
        .strip_prefix("The user interrupted the previous turn:")
        .or_else(|| lead.strip_prefix("The user sent a message while you were working:"))
    {
        rest.to_string()
    } else {
        text.to_string()
    };
    if body.contains("pasted_content") {
        body = strip_open_or_close_tag(&body, "pasted_content");
    }
    body.trim().to_string()
}

fn strip_open_or_close_tag(text: &str, tag: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    while !rest.is_empty() {
        let next_open = rest.find(&open_prefix);
        let next_close = rest.find(&close_tag);
        match (next_open, next_close) {
            (Some(o), Some(c)) if c < o => {
                out.push_str(&rest[..c]);
                out.push(' ');
                rest = &rest[c + close_tag.len()..];
            }
            (Some(o), _) => {
                out.push_str(&rest[..o]);
                if let Some(gt) = rest[o..].find('>') {
                    out.push(' ');
                    rest = &rest[o + gt + 1..];
                } else {
                    out.push_str(&rest[o..]);
                    break;
                }
            }
            (None, Some(c)) => {
                out.push_str(&rest[..c]);
                out.push(' ');
                rest = &rest[c + close_tag.len()..];
            }
            (None, None) => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Normalize and redact a candidate title to a single clean line of at most [`TITLE_MAX_CHARS`] characters.
/// Redaction always runs BEFORE clipping so secrets/private spans are never leaked into titles or caches.
pub fn normalize_title(raw: &str) -> Option<String> {
    let redacted = codex_memory_core::redact::redact_text(raw);
    let flat: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    let count = flat.chars().count();
    if count <= TITLE_MAX_CHARS {
        return Some(flat);
    }
    let prefix: String = flat.chars().take(TITLE_MAX_CHARS.saturating_sub(1)).collect();
    Some(format!("{}…", prefix.trim_end()))
}

pub fn millis_to_rfc3339(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    DateTime::<Utc>::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
}

pub fn secs_f64_to_rfc3339(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    DateTime::<Utc>::from_timestamp_millis((secs * 1000.0) as i64)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Extract absolute path hints from a JSON tool arguments object.
pub fn collect_path_hints_from_value(val: &Value, hints: &mut Vec<PathBuf>) {
    if hints.len() >= 2000 {
        return;
    }
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let lk = k.to_ascii_lowercase();
                if matches!(
                    lk.as_str(),
                    "command" | "commandline" | "cmd" | "content" | "prompt" | "message" | "description"
                ) {
                    continue;
                }
                match v {
                    Value::String(s) => {
                        let first = s.split_whitespace().next().unwrap_or("");
                        if first.starts_with('/') && first.len() > 1 && hints.len() < 2000 {
                            hints.push(PathBuf::from(first.trim_end_matches(['"', '\'', ',', ';'])));
                        }
                    }
                    Value::Object(_) | Value::Array(_) => collect_path_hints_from_value(v, hints),
                    _ => {}
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if hints.len() >= 2000 {
                    break;
                }
                collect_path_hints_from_value(item, hints);
            }
        }
        _ => {}
    }
}

/// Extract path hints from a raw JSON arguments string (used by Codex & DSH tool calls).
pub fn collect_path_hints_from_json_str(raw: &str, hints: &mut Vec<PathBuf>) {
    if hints.len() >= 2000 || !raw.contains('/') {
        return;
    }
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        collect_path_hints_from_value(&val, hints);
    }
}

/// Format a tool call summary from tool name and JSON arguments (Object or JSON string).
pub fn format_tool_call_summary(name: &str, args_val: Option<&Value>, args_str: Option<&str>) -> String {
    let parsed_owned;
    let obj = match args_val.and_then(Value::as_object) {
        Some(map) => Some(map),
        None => match args_str.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
            Some(v) => {
                parsed_owned = v;
                parsed_owned.as_object()
            }
            None => None,
        },
    };
    match obj.and_then(crate::transcript::summarize_tool_args) {
        Some(summary) => format!("{name}({summary})"),
        None => name.to_string(),
    }
}

fn is_non_project_dir(path: &Path, home: &Path, ignore: &[PathBuf]) -> bool {
    if path.as_os_str().is_empty() || path == Path::new("/") {
        return true;
    }
    let canon = canonical_or_lexical(path);
    let canon_home = canonical_or_lexical(home);
    if canon == Path::new("/") || canon == canon_home {
        return true;
    }
    let tmp_dirs = [
        canonical_or_lexical(&std::env::temp_dir()),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/tmp"),
    ];
    let matches_ignored_root = |root: &Path| -> bool {
        if canon == root {
            return true;
        }
        // When tests place `home` inside `/tmp/.tmp...`, do not treat `/tmp` as ignoring
        // subdirectories beneath `home` itself (e.g. `<tmp>/home/my-repo`), while still
        // rejecting `/tmp` directly and any `/tmp/...` sibling outside `home`.
        if canon_home.starts_with(root) && canon.starts_with(&canon_home) {
            return false;
        }
        canon.starts_with(root)
    };
    if tmp_dirs.iter().any(|t| matches_ignored_root(t)) {
        return true;
    }
    ignore.iter().any(|ign| {
        let ci = canonical_or_lexical(ign);
        matches_ignored_root(&ci)
    })
}

/// Normalize and scrub a git remote URL so credentials (userinfo, query tokens, secrets)
/// are never persisted into `state.db` (`external_session_cache`) or transcripts, while
/// keeping exact `resolve_repo_from_remote_url` identity (`host/owner/repo`).
pub fn sanitize_git_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag).trim();
    let normalized = crate::repo_id::normalize_remote_url(without_query)?;
    let redacted = codex_memory_core::redact::redact_text(&normalized);
    let clean = redacted.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

/// Resolve workspace & `RepoInfo` for an external session strictly following the agreed policy:
/// 1. Live `cwd` on disk (excluding `/`, `$HOME`, `/tmp`, and ignored dirs) -> `resolve_repo(cwd)`.
/// 2. Explicit `git_remote_url` (e.g. Codex `session_meta.git.repository_url`) -> `resolve_repo_from_remote_url`.
/// 3. Live git root inferred from `path_hints` -> `resolve_repo(inferred)`.
/// 4. Otherwise `(None, None)` (falls back to `global` scope — never creates ghost dead-path `projects/` dirs).
pub fn resolve_external_repo(
    cwd: Option<&Path>,
    git_remote_url: Option<&str>,
    path_hints: &[PathBuf],
    home: &Path,
    ignore: &[PathBuf],
) -> (Option<PathBuf>, Option<RepoInfo>) {
    if let Some(ws) = cwd
        && ws.is_dir()
    {
        let canon_ws = canonical_or_lexical(ws);
        let canon_home = canonical_or_lexical(home);
        if canon_ws != Path::new("/") && canon_ws != canon_home {
            if let Some(git_root) = find_git_root(&canon_ws)
                && git_root != Path::new("/")
                && git_root != canon_home
            {
                let info = resolve_repo(&git_root);
                if matches!(info.source, crate::repo_id::RepoIdSource::Remote(_)) {
                    return (Some(git_root), Some(info));
                }
            }
            if !is_non_project_dir(&canon_ws, home, ignore) {
                let resolved_ws = find_git_root(&canon_ws).unwrap_or(canon_ws);
                if !is_non_project_dir(&resolved_ws, home, ignore) {
                    let info = resolve_repo(&resolved_ws);
                    return (Some(resolved_ws), Some(info));
                }
            }
        }
    }

    if let Some(url) = git_remote_url
        && let Some(info) = resolve_repo_from_remote_url(url)
    {
        return (cwd.map(Path::to_path_buf), Some(info));
    }

    if !path_hints.is_empty()
        && let Some(inferred) = infer_workspace_from_paths(path_hints, ignore, home)
        && !is_non_project_dir(&inferred, home, ignore)
    {
        let info = resolve_repo(&inferred);
        return (Some(inferred), Some(info));
    }

    (None, None)
}

/// Default ignored paths for workspace inference (caches, temp dirs, memory/agent metadata dirs).
pub fn default_ignore_paths(home: &Path, memory_root: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".gemini"),
        home.join(".claude"),
        home.join(".codex"),
        home.join(".dsh"),
        home.join(".dsh-tui"),
        memory_root.to_path_buf(),
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/tmp"),
        PathBuf::from("/proc"),
        PathBuf::from("/dev"),
    ]
}

// ------------------------------------------------------------ adapter dispatch

/// Discover external session files on disk (stat-only, sorted newest-first by mtime).
pub fn discover_external_files(
    kind: ExternalSourceKind,
    roots: &[PathBuf],
    limit: usize,
) -> Vec<DiscoveredExternalFile> {
    discover_external_files_with_lock_cutoff(kind, roots, limit, None)
}

/// Like [`discover_external_files`], allowing callers with a time window to skip lock probes
/// on files older than `min_lock_probe_mtime`.
pub fn discover_external_files_with_lock_cutoff(
    kind: ExternalSourceKind,
    roots: &[PathBuf],
    limit: usize,
    min_lock_probe_mtime: Option<f64>,
) -> Vec<DiscoveredExternalFile> {
    let mut files = match kind {
        ExternalSourceKind::ClaudeCode => claude_code::discover_files(roots),
        ExternalSourceKind::Dsh => dsh::discover_files_with_lock_cutoff(roots, min_lock_probe_mtime),
        ExternalSourceKind::Codex => codex::discover_files(roots),
    };
    files.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
    if limit > 0 && files.len() > limit {
        files.truncate(limit);
    }
    files
}

/// Fast head/tail scan for one external session artifact.
pub fn quick_scan_external_file(
    kind: ExternalSourceKind,
    path: &Path,
    mtime: f64,
    size: u64,
    home: &Path,
) -> QuickScanMeta {
    if size > MAX_EXTERNAL_ARTIFACT_BYTES {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("oversized")
            .to_string();
        return QuickScanMeta {
            source_kind: kind,
            source_id: stem.clone(),
            conversation_id: make_external_conversation_id(kind, &stem),
            cwd: None,
            git_branch: None,
            git_remote_url: None,
            title: None,
            created_at: secs_f64_to_rfc3339(mtime),
            skip_reason: Some("too_large".to_string()),
        };
    }
    match kind {
        ExternalSourceKind::ClaudeCode => claude_code::quick_scan(path, mtime, size, home),
        ExternalSourceKind::Dsh => dsh::quick_scan(path, mtime, size),
        ExternalSourceKind::Codex => codex::quick_scan(path, mtime, size),
    }
}

/// Full bounded parse of an external session artifact into a unified [`ParsedExternalSession`].
pub fn parse_external_session(kind: ExternalSourceKind, path: &Path) -> Result<ParsedExternalSession> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_EXTERNAL_ARTIFACT_BYTES {
        bail!(
            "external session {} exceeds {} bytes limit",
            path.display(),
            MAX_EXTERNAL_ARTIFACT_BYTES
        );
    }
    match kind {
        ExternalSourceKind::ClaudeCode => claude_code::parse_full(path),
        ExternalSourceKind::Dsh => dsh::parse_full(path),
        ExternalSourceKind::Codex => codex::parse_full(path),
    }
}

/// Build a redacted preview of an external session for the UI drawer.
pub fn preview_external_session(
    kind: ExternalSourceKind,
    path: &Path,
    home: &Path,
    memory_root: &Path,
    max_turns: usize,
) -> Result<ExternalSessionPreview> {
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let parsed = parse_external_session(kind, path)?;
    let ignore = default_ignore_paths(home, memory_root);
    let (workspace, repo_info) = resolve_external_repo(
        parsed.cwd.as_deref(),
        parsed.git_remote_url.as_deref(),
        &parsed.transcript.path_hints,
        home,
        &ignore,
    );
    let limit = max_turns.clamp(1, 40);
    let dialog_entries: Vec<PreviewTurn> = parsed
        .transcript
        .entries
        .iter()
        .filter(|e| matches!(e.tier, EvidenceTier::Human | EvidenceTier::Final | EvidenceTier::Commentary))
        .map(|e| PreviewTurn {
            role: match e.tier {
                EvidenceTier::Human => "user".to_string(),
                _ => "assistant".to_string(),
            },
            tier: e.tier,
            created_at: e.created_at.clone(),
            text: crate::transcript::clip(&e.text, 600),
        })
        .collect();
    let start = dialog_entries.len().saturating_sub(limit);
    let turns = dialog_entries[start..].to_vec();

    Ok(ExternalSessionPreview {
        conversation_id: parsed.conversation_id,
        source_kind: kind,
        source_label: kind.display_label().to_string(),
        source_path: path.display().to_string(),
        title: parsed.title,
        cwd: workspace
            .or(parsed.cwd)
            .map(|p| p.display().to_string()),
        repo_id: repo_info.map(|r| r.repo_id),
        git_branch: parsed.transcript.git_branch,
        first_ts: parsed.transcript.first_ts,
        last_ts: parsed.transcript.last_ts,
        user_turns: parsed.transcript.user_turns,
        total_entries: parsed.transcript.entries.len(),
        size_bytes,
        turns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn external_conversation_id_is_deterministic_and_filename_safe() {
        assert_eq!(
            make_external_conversation_id(
                ExternalSourceKind::ClaudeCode,
                "4010d23a-e17e-4755-835b-352863b4f113"
            ),
            "claude-4010d23a-e17e-4755-835b-352863b4f113"
        );
        assert_eq!(
            make_external_conversation_id(ExternalSourceKind::Dsh, "abc_123"),
            "dsh-abc_123"
        );
        let tricky = make_external_conversation_id(ExternalSourceKind::Codex, "../weird:id/name");
        assert!(tricky.starts_with("codex-"));
        assert!(!tricky.contains('/'));
        assert!(!tricky.contains(':'));
        assert!(!tricky.contains(".."));
    }

    #[test]
    fn resolve_external_repo_handles_live_cwd_remote_fallback_and_tmp_global() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo_dir = home.join("my-repo");
        crate::repo_id::tests::fake_git(
            &repo_dir,
            Some("[remote \"origin\"]\n\turl = https://github.com/org/my-repo.git\n"),
        );
        let expected = resolve_repo(&repo_dir).repo_id;
        let ignore = default_ignore_paths(&home, &home.join(".agy-memory"));

        // 1. Live git cwd resolves directly.
        let (ws1, info1) = resolve_external_repo(Some(&repo_dir), None, &[], &home, &ignore);
        assert_eq!(info1.as_ref().map(|r| r.repo_id.as_str()), Some(expected.as_str()));
        assert!(ws1.is_some());

        // 2. Deleted worktree cwd + git remote URL recovers identical remote-based repo_id.
        let dead_wt = home.join("deleted-worktree");
        let (_, info2) = resolve_external_repo(
            Some(&dead_wt),
            Some("git@github.com:org/my-repo.git"),
            &[],
            &home,
            &ignore,
        );
        assert_eq!(info2.as_ref().map(|r| r.repo_id.as_str()), Some(expected.as_str()));

        // 3. Deleted cwd without remote URL or live hints falls back to global (None).
        let (ws3, info3) = resolve_external_repo(Some(&dead_wt), None, &[], &home, &ignore);
        assert!(ws3.is_none());
        assert!(info3.is_none());

        // 4. /tmp and $HOME fall back to global (None).
        let (_, info_tmp) = resolve_external_repo(Some(Path::new("/tmp")), None, &[], &home, &ignore);
        assert!(info_tmp.is_none());
        let (_, info_home) = resolve_external_repo(Some(&home), None, &[], &home, &ignore);
        assert!(info_home.is_none());
    }

    #[test]
    fn injection_stripping_and_unwrapping() {
        assert!(is_injected_text("  <environment_context>\nfoo"));
        assert!(is_injected_text("<system-reminder>abc</system-reminder>"));
        assert!(!is_injected_text("Fix the bug in config.rs"));
        assert_eq!(
            strip_system_reminders("Hello <system-reminder>secret</system-reminder> world"),
            "Hello  world"
        );
        assert_eq!(
            unwrap_user_text("prefix <user_query>real question</user_query> suffix"),
            "real question"
        );
    }

    #[test]
    fn sanitize_git_remote_url_strips_pat_and_preserves_repo_identity() {
        let raw = format!(
            "https://{}{}@github.com/Org/My-Repo.git?token=secret#main",
            "ghp_", "1234567890abcdefghijklmnop1234567890"
        );
        let clean = sanitize_git_remote_url(&raw).expect("sanitized url");
        assert_eq!(clean, "github.com/org/my-repo");
        assert!(!clean.contains("ghp_"));
        assert!(!clean.contains("secret"));

        let from_raw = crate::repo_id::resolve_repo_from_remote_url(
            "https://github.com/Org/My-Repo.git",
        )
        .unwrap();
        let from_clean = crate::repo_id::resolve_repo_from_remote_url(&clean).unwrap();
        assert_eq!(from_raw.repo_id, from_clean.repo_id);
        assert_eq!(from_raw.engram_project, from_clean.engram_project);
    }
}
