//! Antigravity transcript discovery, repo association, eligibility and parsing.
//!
//! Layout: `<appDataDir>/brain/<conversation-id>/.system_generated/logs/transcript.jsonl`
//! where `appDataDir` is `~/.gemini/antigravity` (App) or
//! `~/.gemini/antigravity-cli` (CLI). Each line is one step:
//! `{"step_index", "source", "type", "status", "created_at", "content",
//!   "tool_calls"?, "exit_code"?, "error"?, ...}` with `type` one of
//! `USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC` (tool results), `SYSTEM_MESSAGE`,
//! `ERROR_MESSAGE`, `CHECKPOINT`.
//!
//! Workspace association comes from `<appDataDir>/conversation_summaries.db`
//! (`workspace_uris`, `parent_conversation_id`), opened read-only, with a
//! fallback heuristic over absolute paths seen in tool-call arguments.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use codex_memory_core::redact::redact_text;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;

use crate::repo_id::{find_git_root, resolve_repo};
use crate::state_db::{SessionRow, parse_utc_timestamp};

/// Sessions modified more recently than this are considered still active (10 min default).
pub const MIN_IDLE_SECS: f64 = (crate::config::DEFAULT_MIN_IDLE_MINUTES as f64) * 60.0;
/// Default maximum Phase 1 failure retries before skipping a failed session.
pub const DEFAULT_MAX_FAIL_COUNT: i64 = crate::config::DEFAULT_MAX_FAIL_COUNT;
/// Default UTF-8 byte budget for a rendered Phase 1 session transcript
/// (fits inside one `read_file` 46,080-byte / 800-line window with prompt framing).
pub const DEFAULT_PHASE1_MAX_CHARS: usize = crate::config::DEFAULT_PHASE1_MAX_CHARS;
/// Default rendered line ceiling per Phase 1 transcript so staged files stay <= 760 lines.
pub const DEFAULT_PHASE1_MAX_LINES: usize = 720;
/// Max characters retained for a single successful tool output (~1k tokens).
pub const TOOL_OUTPUT_MAX_CHARS: usize = 4_000;
/// Max lines retained for a single successful tool output so one tool call cannot starve the line budget.
pub const TOOL_OUTPUT_MAX_LINES: usize = 120;
/// Max characters for any single rendered evidence row.
pub const MAX_ROW_CHARS: usize = 6_000;
/// Max UTF-8 bytes for any single rendered evidence row (matches upstream Codex `MAX_ROW_BYTES`).
pub const MAX_ROW_BYTES: usize = 10_000;
/// Max lines for any single rendered evidence row.
pub const MAX_ROW_LINES: usize = 160;
/// Max tail bytes read from giant rollout transcripts (matches upstream Codex `MAX_ROLLOUT_BYTES`).
pub const MAX_ROLLOUT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of transcripts returned by [`discover_sessions`] (newest by mtime).
pub const THREAD_SCAN_LIMIT: usize = 5_000;
/// Skip pathological JSONL lines exceeding 1 MiB.
const MAX_LINE_BYTES: usize = 1024 * 1024;
pub(crate) const USER_MAX_CHARS: usize = 6_000;
pub(crate) const ASSISTANT_MAX_CHARS: usize = 4_000;
pub(crate) const TOOL_ERROR_MAX_CHARS: usize = 3_000;
pub(crate) const CHECKPOINT_MAX_CHARS: usize = 4_000;
const TOOL_ARG_MAX_CHARS: usize = 200;
const TOOL_ARG_RICH_MAX_CHARS: usize = 600;
const TOOL_CALL_MAX_CHARS: usize = 1_500;
const MAX_TOOLS_PER_STEP: usize = 6;
const MIN_TRUNCATED_ROW_BYTES: usize = 64;
const SUMMARY_DB_BUSY_TIMEOUT_MS: u64 = 2_000;
const SUMMARY_DB_RETRY_DELAYS_MS: &[u64] = &[100, 250];
const OMITTED_MARKER: &str = "[... response items omitted ...]";
/// Orchestration/bookkeeping tools that carry no durable signal.
const NOISE_TOOLS: &[&str] = &[
    "update_focus",
    "read_board",
    "post_message",
    "swarm_wait",
    "swarm",
    "manage_task",
    "schedule",
    "list_plugin_accounts",
    "task_boundary",
    "notify_user",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionFile {
    pub conversation_id: String,
    pub transcript_path: PathBuf,
    /// `<appDataDir>` (parent of the `brain` dir).
    pub app_data_dir: PathBuf,
    /// Seconds since the Unix epoch.
    pub mtime: f64,
    pub size: u64,
}

/// List conversations with a non-empty `transcript.jsonl`, bounded to the newest
/// [`THREAD_SCAN_LIMIT`] sessions by mtime. When the same conversation exists
/// under several brain dirs the newest copy wins.
pub fn discover_sessions(brain_dirs: &[PathBuf]) -> Vec<SessionFile> {
    discover_sessions_limited(brain_dirs, THREAD_SCAN_LIMIT)
}

fn discover_sessions_limited(brain_dirs: &[PathBuf], limit: usize) -> Vec<SessionFile> {
    let mut by_id: HashMap<String, SessionFile> = HashMap::new();
    for brain in brain_dirs {
        let Ok(entries) = fs::read_dir(brain) else { continue };
        let app_data_dir = brain.parent().map(Path::to_path_buf).unwrap_or_else(|| brain.clone());
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().to_string();
            if id.starts_with('.') {
                continue;
            }
            let transcript = entry.path().join(".system_generated").join("logs").join("transcript.jsonl");
            let Ok(meta) = fs::metadata(&transcript) else { continue };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let file = SessionFile {
                conversation_id: id.clone(),
                transcript_path: transcript,
                app_data_dir: app_data_dir.clone(),
                mtime,
                size: meta.len(),
            };
            match by_id.get(&id) {
                Some(existing) if existing.mtime >= mtime => {}
                _ => {
                    by_id.insert(id, file);
                }
            }
        }
    }
    let mut out: Vec<SessionFile> = by_id.into_values().collect();
    out.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| a.conversation_id.cmp(&b.conversation_id)));
    out.truncate(limit);
    out
}

// ------------------------------------------------------------------ index

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConversationMeta {
    pub workspace_paths: Vec<PathBuf>,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    /// Antigravity reports the conversation as running or with background
    /// work in flight (`status` RUNNING or `not_fully_idle`).
    pub active: bool,
    /// Conversation was killed or lost a battle comparison.
    pub excluded: bool,
    /// Optional nesting depth from `conversation_summaries.db`.
    pub nesting_depth: Option<i64>,
    /// Timestamp used to prefer fresher metadata across multiple DBs.
    pub last_modified_time: Option<String>,
    /// Source `<appDataDir>` whose DB supplied this entry.
    pub app_data_dir: Option<PathBuf>,
}

/// Read-only view over Antigravity's `conversation_summaries.db` files.
#[derive(Debug, Default, Clone)]
pub struct ConversationIndex {
    map: HashMap<String, ConversationMeta>,
    by_dir: HashMap<PathBuf, HashMap<String, ConversationMeta>>,
    /// `<appDataDir>` paths whose existing `conversation_summaries.db` failed to load.
    failed_dirs: HashSet<PathBuf>,
    /// True if any existing `conversation_summaries.db` could not be opened or read.
    load_failed: bool,
}

fn is_sqlite_busy_or_locked(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<rusqlite::Error>().is_some_and(|sql_err| {
            matches!(
                sql_err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            )
        })
    })
}

fn is_fresher_timestamp(existing: Option<&str>, candidate: Option<&str>) -> bool {
    match (existing, candidate) {
        (None, Some(_)) => true,
        (Some(old), Some(new)) => match (parse_utc_timestamp(old), parse_utc_timestamp(new)) {
            (Some(old_dt), Some(new_dt)) => new_dt > old_dt,
            _ => new > old,
        },
        _ => false,
    }
}

impl ConversationIndex {
    /// Load every `<appDataDir>/conversation_summaries.db` that exists.
    ///
    /// Missing DB files are ignored, but when an existing DB cannot be opened or
    /// read (locked, corrupt, permission error), the index records `load_failed = true`
    /// so [`is_eligible`] fails closed rather than letting active/excluded/subagent
    /// sessions slip through.
    pub fn load(app_data_dirs: &[PathBuf]) -> ConversationIndex {
        Self::load_with_busy_timeout(app_data_dirs, SUMMARY_DB_BUSY_TIMEOUT_MS, SUMMARY_DB_RETRY_DELAYS_MS)
    }

    /// Like [`ConversationIndex::load`], with caller-bounded SQLite busy timeout and retry delays
    /// (used by UI and SessionStart hooks so DB contention cannot stall interactive paths for seconds).
    pub fn load_with_busy_timeout(
        app_data_dirs: &[PathBuf],
        busy_timeout_ms: u64,
        retry_delays_ms: &[u64],
    ) -> ConversationIndex {
        let mut index = ConversationIndex::default();
        let mut seen = HashSet::new();
        for dir in app_data_dirs {
            if !seen.insert(dir.clone()) {
                continue;
            }
            let db = dir.join("conversation_summaries.db");
            if db.is_file()
                && let Err(err) = index.load_db_with_retry(&db, dir, busy_timeout_ms, retry_delays_ms)
            {
                index.load_failed = true;
                index.failed_dirs.insert(dir.clone());
                eprintln!(
                    "agy-memory: failed to read {} (failing closed): {err:#}",
                    db.display()
                );
            }
        }
        index
    }

    fn load_db_with_retry(
        &mut self,
        db: &Path,
        source_app_dir: &Path,
        busy_timeout_ms: u64,
        retry_delays_ms: &[u64],
    ) -> Result<()> {
        let mut last_err = None;
        for attempt in 0..=retry_delays_ms.len() {
            match self.load_db(db, source_app_dir, busy_timeout_ms) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let retryable = is_sqlite_busy_or_locked(&err);
                    last_err = Some(err);
                    if retryable && let Some(&delay_ms) = retry_delays_ms.get(attempt) {
                        std::thread::sleep(Duration::from_millis(delay_ms));
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.expect("load_db_with_retry loop executed at least once"))
    }

    fn load_db(&mut self, db: &Path, source_app_dir: &Path, busy_timeout_ms: u64) -> Result<()> {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
        let mut cols = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(conversation_summaries)")?;
            for name in stmt.query_map([], |r| r.get::<_, String>(1))? {
                cols.insert(name?.to_lowercase());
            }
        }
        if !cols.contains("conversation_id") {
            return Ok(());
        }
        let col = |name: &'static str| if cols.contains(name) { name } else { "NULL" };
        let active_expr = match (cols.contains("status"), cols.contains("not_fully_idle")) {
            (true, true) => "(status LIKE '%RUNNING%' OR not_fully_idle)",
            (true, false) => "(status LIKE '%RUNNING%')",
            (false, true) => "(not_fully_idle != 0)",
            (false, false) => "0",
        };
        let killed_expr = if cols.contains("killed") { "killed" } else { "0" };
        let updated_expr = if cols.contains("last_modified_time") {
            "last_modified_time"
        } else if cols.contains("updated_at") {
            "updated_at"
        } else {
            "NULL"
        };
        let sql = format!(
            "SELECT conversation_id, {}, {}, {}, {active_expr}, {killed_expr}, {}, {}, {}, {updated_expr} \
             FROM conversation_summaries",
            col("workspace_uris"),
            col("parent_conversation_id"),
            col("title"),
            col("battle_id"),
            col("winning_conversation_id"),
            col("nesting_depth"),
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0) != 0,
                r.get::<_, Option<i64>>(5).unwrap_or(None).unwrap_or(0) == 1,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8).unwrap_or(None),
                r.get::<_, Option<String>>(9)?,
            ))
        })?;
        let mut loaded_rows = Vec::new();
        for row_res in rows {
            loaded_rows.push(row_res?);
        }
        let dir_map = self.by_dir.entry(source_app_dir.to_path_buf()).or_default();
        for row in loaded_rows {
            let (Some(id), uris, parent, title, active, killed, battle_id, winning_id, nesting_depth, updated) = row
            else {
                continue;
            };
            let id_trimmed = id.trim();
            if id_trimmed.is_empty() {
                continue;
            }
            let battle_non_empty = battle_id.as_deref().is_some_and(|s| !s.trim().is_empty());
            let winner_trimmed = winning_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let lost_battle = battle_non_empty && winner_trimmed.is_some_and(|w| w != id_trimmed);
            let meta = ConversationMeta {
                workspace_paths: parse_workspace_uris(uris.as_deref().unwrap_or("")),
                parent_id: parent.filter(|p| !p.trim().is_empty()),
                title: title.filter(|t| !t.trim().is_empty()),
                active,
                excluded: killed || lost_battle,
                nesting_depth,
                last_modified_time: updated.filter(|s| !s.trim().is_empty()),
                app_data_dir: Some(source_app_dir.to_path_buf()),
            };
            dir_map.insert(id.clone(), meta.clone());
            match self.map.get(&id) {
                None => {
                    self.map.insert(id, meta);
                }
                Some(existing)
                    if is_fresher_timestamp(
                        existing.last_modified_time.as_deref(),
                        meta.last_modified_time.as_deref(),
                    ) =>
                {
                    self.map.insert(id, meta);
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// True when any existing `conversation_summaries.db` failed to load (fail-closed signal).
    pub fn load_failed(&self) -> bool {
        self.load_failed
    }

    /// True when `app_data_dir`'s existing `conversation_summaries.db` failed to load.
    pub fn is_dir_failed(&self, app_data_dir: &Path) -> bool {
        self.failed_dirs.contains(app_data_dir)
    }

    /// Mark the index as failed-to-load (for tests or degraded callers).
    pub fn mark_load_failed(&mut self, app_data_dir: Option<&Path>) {
        self.load_failed = true;
        if let Some(dir) = app_data_dir {
            self.failed_dirs.insert(dir.to_path_buf());
        }
    }

    pub fn insert(&mut self, id: &str, meta: ConversationMeta) {
        self.map.insert(id.to_string(), meta);
    }

    pub fn get(&self, id: &str) -> Option<&ConversationMeta> {
        self.map.get(id)
    }

    /// Prefer metadata from the specific `app_data_dir`, falling back to the
    /// freshest cross-directory entry.
    pub fn meta_for_dir(&self, id: &str, app_data_dir: &Path) -> Option<&ConversationMeta> {
        self.by_dir
            .get(app_data_dir)
            .and_then(|m| m.get(id))
            .or_else(|| self.map.get(id))
    }

    pub fn is_subagent(&self, id: &str) -> bool {
        self.map.get(id).is_some_and(|m| m.parent_id.is_some())
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.map.get(id).is_some_and(|m| m.active)
    }

    pub fn is_excluded(&self, id: &str) -> bool {
        self.map.get(id).is_some_and(|m| m.excluded)
    }

    /// First workspace of the conversation, else of its nearest ancestor.
    pub fn workspace_for(&self, id: &str) -> Option<PathBuf> {
        let mut cur = id.to_string();
        for _ in 0..8 {
            let meta = self.map.get(&cur)?;
            if let Some(ws) = meta.workspace_paths.first() {
                return Some(ws.clone());
            }
            cur = meta.parent_id.clone()?;
        }
        None
    }

    /// First workspace preferring metadata from `app_data_dir`.
    pub fn workspace_for_dir(&self, id: &str, app_data_dir: &Path) -> Option<PathBuf> {
        let mut cur = id.to_string();
        for _ in 0..8 {
            let meta = self.meta_for_dir(&cur, app_data_dir)?;
            if let Some(ws) = meta.workspace_paths.first() {
                return Some(ws.clone());
            }
            cur = meta.parent_id.clone()?;
        }
        None
    }
}

/// Parse a `workspace_uris` JSON array (`["file:///abs/path", ...]`); also
/// accepts plain paths and a single bare string.
pub fn parse_workspace_uris(raw: &str) -> Vec<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let items: Vec<String> = match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(arr)) => arr.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Ok(Value::String(s)) => vec![s],
        _ => vec![raw.to_string()],
    };
    items.iter().filter_map(|s| uri_to_path(s)).collect()
}

/// `file:///a%20b` -> `/a b`; plain absolute paths pass through.
pub fn uri_to_path(s: &str) -> Option<PathBuf> {
    let s = s.trim();
    let is_win_drive = |r: &str| {
        let b = r.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let path = if let Some(rest) = s.strip_prefix("file://") {
        let rest_norm = rest.replace('\\', "/");
        if is_win_drive(&rest_norm) {
            percent_decode(&rest_norm)
        } else {
            // Drop an optional authority (`file://localhost/abs`).
            let rest_path = if rest_norm.starts_with('/') {
                rest_norm.as_str()
            } else {
                let idx = rest_norm.find('/')?;
                &rest_norm[idx..]
            };
            let decoded = percent_decode(rest_path);
            if let Some(after_slash) = decoded.strip_prefix('/')
                && is_win_drive(after_slash)
            {
                after_slash.to_string()
            } else {
                decoded
            }
        }
    } else if s.starts_with('/') {
        s.to_string()
    } else if is_win_drive(s)
        && s.as_bytes().get(2).is_some_and(|c| matches!(*c, b'/' | b'\\'))
    {
        s.to_string()
    } else {
        return None;
    };
    let trimmed = path.trim_end_matches(['/', '\\']);
    Some(PathBuf::from(if trimmed.is_empty() { "/" } else { trimmed }))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------ eligibility

#[derive(Debug, Clone)]
pub struct EligibilityOpts {
    pub days: i64,
    pub min_idle_secs: f64,
    pub max_fail_count: i64,
    pub current_conversation: Option<String>,
    pub include_subagents: bool,
    pub now: DateTime<Utc>,
}

impl Default for EligibilityOpts {
    fn default() -> Self {
        Self {
            days: 30,
            min_idle_secs: MIN_IDLE_SECS,
            max_fail_count: DEFAULT_MAX_FAIL_COUNT,
            current_conversation: None,
            include_subagents: false,
            now: Utc::now(),
        }
    }
}

impl EligibilityOpts {
    /// Construct eligibility options wired to runtime configuration in `ctx`
    /// (`ctx.min_idle_secs()`, `ctx.max_fail_count()`, and `ctx.current_time()`).
    pub fn for_ctx(ctx: &crate::config::Ctx, max_age_days: i64) -> Self {
        Self {
            days: max_age_days,
            min_idle_secs: ctx.min_idle_secs(),
            max_fail_count: ctx.max_fail_count(),
            current_conversation: None,
            include_subagents: false,
            now: ctx.current_time(),
        }
    }

    /// Backwards-compatible constructor using the Codex V2 `MIN_IDLE_SECS` (`600s`) default.
    pub fn new(days: i64, now: DateTime<Utc>) -> Self {
        EligibilityOpts {
            days,
            min_idle_secs: MIN_IDLE_SECS,
            max_fail_count: DEFAULT_MAX_FAIL_COUNT,
            current_conversation: None,
            include_subagents: false,
            now,
        }
    }
}

fn starts_with_consolidate_command(trimmed_lower: &str) -> bool {
    if let Some(rest) = trimmed_lower.strip_prefix("/consolidate-memory") {
        return rest.is_empty() || rest.starts_with(char::is_whitespace);
    }
    trimmed_lower.starts_with("# consolidate persistent memory (`/consolidate-memory`)")
}

pub(crate) fn is_consolidation_title(title: &str) -> bool {
    let low = title.trim().to_ascii_lowercase();
    starts_with_consolidate_command(&low) || low == "consolidate-memory"
}

pub(crate) fn is_consolidation_user_prompt(cleaned_prompt: &str) -> bool {
    let low = cleaned_prompt.trim().to_ascii_lowercase();
    starts_with_consolidate_command(&low)
        || low.contains("<command-name>/consolidate-memory</command-name>")
}

/// Detect whether a root session is a `/consolidate-memory` consolidation run
/// (via DB title or a bounded peek of its first `USER_INPUT` step).
pub fn is_consolidation_session(path: &Path, title: Option<&str>) -> bool {
    if title.is_some_and(is_consolidation_title) {
        return true;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut total_bytes = 0usize;
    let mut inspected = 0usize;
    const MAX_INSPECT_LINES: usize = 16;
    const MAX_INSPECT_BYTES: usize = 64 * 1024;
    while inspected < MAX_INSPECT_LINES && total_bytes < MAX_INSPECT_BYTES {
        let Ok(Some(chunk)) = read_bounded_line(&mut reader, MAX_INSPECT_BYTES) else {
            break;
        };
        let BoundedLine::Ok(bytes) = chunk else {
            inspected += 1;
            continue;
        };
        total_bytes = total_bytes.saturating_add(bytes.len());
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        inspected += 1;
        let text = String::from_utf8_lossy(&bytes);
        let Ok(step) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if step.get("type").and_then(Value::as_str) == Some("USER_INPUT") {
            let content = extract_step_content(&step);
            let cleaned = clean_user_input(&content);
            return is_consolidation_user_prompt(&cleaned);
        }
    }
    false
}

/// Is the session eligible for consolidation (ignoring repo association)?
pub fn is_eligible(
    file: &SessionFile,
    state: Option<&SessionRow>,
    index: &ConversationIndex,
    opts: &EligibilityOpts,
) -> bool {
    if file.size == 0 {
        return false;
    }
    // Fail closed whenever an existing conversation_summaries.db could not be read,
    // preventing active/excluded/subagent sessions from slipping through.
    if index.load_failed() || index.is_dir_failed(&file.app_data_dir) {
        return false;
    }
    if opts.current_conversation.as_deref() == Some(file.conversation_id.as_str()) {
        return false;
    }
    let now = opts.now.timestamp_millis() as f64 / 1000.0;
    let age = now - file.mtime;
    if age < opts.min_idle_secs {
        return false;
    }
    if age > (opts.days.max(0) as f64) * 86_400.0 {
        return false;
    }
    let meta = index.meta_for_dir(&file.conversation_id, &file.app_data_dir);
    if meta.is_some_and(|m| m.excluded) {
        return false;
    }
    if !opts.include_subagents && meta.is_some_and(|m| m.parent_id.is_some()) {
        return false;
    }
    if meta.is_some_and(|m| m.active) {
        return false;
    }
    let state_eligible = match state {
        None => true,
        Some(row) => {
            if row.status.as_deref() == Some("forgotten") {
                return false;
            }
            let mtime_advanced = row.last_mtime.is_none_or(|last| file.mtime > last + 0.5);
            if row.status.as_deref() == Some("failed") {
                if row.fail_count >= opts.max_fail_count {
                    return false;
                }
                if let Some(retry_str) = row.retry_after.as_deref()
                    && let Some(retry_at) = parse_utc_timestamp(retry_str)
                    && retry_at > opts.now
                {
                    return false;
                }
                true
            } else {
                if let Some(retry_str) = row.retry_after.as_deref()
                    && let Some(retry_at) = parse_utc_timestamp(retry_str)
                    && retry_at > opts.now
                    && !mtime_advanced
                {
                    return false;
                }
                row.consolidated_at.is_none() || mtime_advanced
            }
        }
    };
    if !state_eligible {
        return false;
    }
    !is_consolidation_session(&file.transcript_path, meta.and_then(|m| m.title.as_deref()))
}

/// Repo association using only the index (cheap; used by hooks).
pub struct RepoResolver {
    cache: HashMap<PathBuf, String>,
}

impl Default for RepoResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl RepoResolver {
    pub fn new() -> Self {
        RepoResolver { cache: HashMap::new() }
    }

    pub fn repo_for_workspace(&mut self, ws: &Path) -> String {
        if let Some(id) = self.cache.get(ws) {
            return id.clone();
        }
        let id = resolve_repo(ws).repo_id;
        self.cache.insert(ws.to_path_buf(), id.clone());
        id
    }
}

/// Pick the most frequent git root among absolute paths referenced by the
/// transcript, ignoring paths under `ignore` (Antigravity data dirs, temp dirs).
pub fn infer_workspace_from_paths(paths: &[PathBuf], ignore: &[PathBuf], home: &Path) -> Option<PathBuf> {
    let mut counts: HashMap<PathBuf, usize> = HashMap::new();
    let mut dir_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    for p in paths {
        if ignore.iter().any(|i| p.starts_with(i)) {
            continue;
        }
        let mut dir = p.clone();
        while !dir.is_dir() {
            if !dir.pop() {
                break;
            }
        }
        if dir.as_os_str().is_empty() || dir == Path::new("/") || dir == home {
            continue;
        }
        let root = dir_cache.entry(dir.clone()).or_insert_with(|| find_git_root(&dir)).clone();
        if let Some(root) = root
            && root != home && root != Path::new("/") {
                *counts.entry(root).or_default() += 1;
            }
    }
    counts.into_iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0))).map(|(root, _)| root)
}

// ---------------------------------------------------------------- parsing

/// Codex V2-style evidence provenance tiers, ordered highest to lowest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceTier {
    Human,
    Final,
    OtherAgent,
    Commentary,
    ToolError,
    Tool,
}

impl EvidenceTier {
    pub const ALL_BY_PRIORITY: [EvidenceTier; 6] = [
        EvidenceTier::Human,
        EvidenceTier::Final,
        EvidenceTier::OtherAgent,
        EvidenceTier::Commentary,
        EvidenceTier::ToolError,
        EvidenceTier::Tool,
    ];

    fn label(self) -> &'static str {
        match self {
            EvidenceTier::Human => "human user",
            EvidenceTier::Final => "assistant final",
            EvidenceTier::OtherAgent => "other agent",
            EvidenceTier::Commentary => "assistant commentary",
            EvidenceTier::ToolError => "tool error",
            EvidenceTier::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TranscriptEntry {
    pub step_index: i64,
    pub tier: EvidenceTier,
    pub created_at: Option<String>,
    /// Already redacted.
    pub text: String,
}

#[derive(Debug, Clone, Default)]
struct PendingToolCall {
    name: String,
    question_summary: Option<String>,
    /// True when emitted inside any multi-tool `PLANNER_RESPONSE`.
    in_parallel_batch: bool,
    /// True when emitted inside a multi-tool `PLANNER_RESPONSE` mixing noise and non-noise tools.
    in_mixed_parallel_batch: bool,
}

#[derive(Debug, Clone)]
struct BackfillTarget {
    entry_idx: Option<usize>,
    is_user_input: bool,
    was_human: bool,
    created_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ParsedTranscript {
    pub line_count: usize,
    pub bad_lines: usize,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub user_turns: usize,
    /// Historical git branch extracted from transcript evidence (never live `.git/HEAD`).
    pub git_branch: Option<String>,
    pub entries: Vec<TranscriptEntry>,
    /// Absolute paths seen in tool-call arguments (for repo inference).
    #[serde(skip)]
    pub path_hints: Vec<PathBuf>,
}

enum BoundedLine {
    Ok(Vec<u8>),
    Oversized,
}

/// Read one `\n`-delimited line without ever allocating more than `max_bytes` bytes.
fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<Option<BoundedLine>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        saw_any = true;
        let (chunk, found_nl) = match avail.iter().position(|&b| b == b'\n') {
            Some(pos) => (&avail[..pos], true),
            None => (avail, false),
        };
        let consume_len = if found_nl { chunk.len() + 1 } else { chunk.len() };
        if !oversized {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(consume_len);
        if found_nl {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if oversized {
        Ok(Some(BoundedLine::Oversized))
    } else {
        Ok(Some(BoundedLine::Ok(buf)))
    }
}

pub fn parse_transcript(path: &Path) -> Result<ParsedTranscript> {
    parse_transcript_with_max_bytes(path, MAX_ROLLOUT_BYTES)
}

fn parse_transcript_with_max_bytes(path: &Path, max_rollout_bytes: usize) -> Result<ParsedTranscript> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut out = ParsedTranscript::default();
    let mut pending_calls: VecDeque<PendingToolCall> = VecDeque::new();
    let mut pending_questions: VecDeque<String> = VecDeque::new();
    let mut backfill: HashMap<i64, BackfillTarget> = HashMap::new();
    let mut git_branch_step: Option<i64> = None;

    let mut reader = if max_rollout_bytes > 0 && file_len > max_rollout_bytes as u64 {
        // Peek first line (bounded) only for session start timestamp, then seek to bounded tail window.
        {
            let mut head_reader = BufReader::new(&mut file);
            if let Ok(Some(BoundedLine::Ok(first_bytes))) = read_bounded_line(&mut head_reader, MAX_LINE_BYTES) {
                let first_text = String::from_utf8_lossy(&first_bytes);
                if let Ok(first_step) = serde_json::from_str::<Value>(&first_text)
                    && let Some(ts) = first_step.get("created_at").and_then(Value::as_str)
                {
                    out.first_ts = Some(ts.to_string());
                }
            }
        }
        let tail_start = file_len - max_rollout_bytes as u64;
        file.seek(SeekFrom::Start(tail_start))
            .with_context(|| format!("seek tail of {}", path.display()))?;
        let mut tail_reader = BufReader::new(file);
        // Discard the partial line at `tail_start` with 0-byte buffer cap so we start on a clean JSONL boundary.
        let _ = read_bounded_line(&mut tail_reader, 0);
        tail_reader
    } else {
        BufReader::new(file)
    };

    while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_LINE_BYTES) {
        match line {
            BoundedLine::Oversized => {
                out.line_count += 1;
                out.bad_lines += 1;
            }
            BoundedLine::Ok(bytes) => {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                out.line_count += 1;
                let text = String::from_utf8_lossy(&bytes);
                match serde_json::from_str::<Value>(&text) {
                    Ok(step) => parse_step(
                        &step,
                        &mut out,
                        &mut pending_calls,
                        &mut pending_questions,
                        &mut backfill,
                        &mut git_branch_step,
                    ),
                    Err(_) => out.bad_lines += 1,
                }
            }
        }
    }
    if !backfill.is_empty() {
        backfill_from_full(
            &path.with_file_name("transcript_full.jsonl"),
            &mut out,
            &backfill,
            &mut git_branch_step,
        );
    }
    Ok(out)
}

fn set_git_branch(out: &mut ParsedTranscript, branch_step: &mut Option<i64>, step_index: i64, branch: String) {
    if branch_step.is_none_or(|prev| step_index >= prev) {
        out.git_branch = Some(branch);
        *branch_step = Some(step_index);
    }
}

fn has_truncated_content(step: &Value) -> bool {
    step.get("truncated_fields")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("content")))
}

fn backfill_from_full(
    full_path: &Path,
    out: &mut ParsedTranscript,
    targets: &HashMap<i64, BackfillTarget>,
    git_branch_step: &mut Option<i64>,
) {
    let Ok(mut file) = File::open(full_path) else { return };
    let max_full_scan = (MAX_ROLLOUT_BYTES as u64) * 4;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = if file_len > max_full_scan {
        if file.seek(SeekFrom::Start(file_len - max_full_scan)).is_err() {
            return;
        }
        let mut r = BufReader::new(file);
        let _ = read_bounded_line(&mut r, 0);
        r
    } else {
        BufReader::new(file)
    };
    let mut found: HashMap<i64, String> = HashMap::with_capacity(targets.len());
    while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_LINE_BYTES) {
        if found.len() == targets.len() {
            break;
        }
        let BoundedLine::Ok(bytes) = line else { continue };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let Ok(step) = serde_json::from_str::<Value>(&text) else { continue };
        let Some(step_index) = step.get("step_index").and_then(Value::as_i64) else { continue };
        if !targets.contains_key(&step_index) {
            continue;
        }
        let content = extract_step_content(&step);
        if !content.is_empty() {
            found.insert(step_index, content);
        }
    }
    if found.is_empty() {
        return;
    }
    let mut target_steps: Vec<i64> = targets.keys().copied().collect();
    target_steps.sort_unstable();
    let mut inserted_new = false;
    for step_index in target_steps {
        let target = &targets[&step_index];
        let Some(full_content) = found.get(&step_index) else { continue };
        if let Some(branch) = extract_git_branch(full_content) {
            set_git_branch(out, git_branch_step, step_index, branch);
        }
        // ALWAYS redact before clipping so <private> / <agy-memory-context> crossing clip
        // boundaries are never severed and leaked.
        let (tier, bounded) = if target.is_user_input {
            let cleaned = clean_user_input(full_content);
            if looks_like_subagent_notification(&cleaned) {
                if target.was_human {
                    out.user_turns = out.user_turns.saturating_sub(1);
                }
                (EvidenceTier::OtherAgent, sanitize_and_clip(&cleaned, CHECKPOINT_MAX_CHARS))
            } else {
                if !target.was_human {
                    out.user_turns += 1;
                }
                (EvidenceTier::Human, sanitize_and_clip(&cleaned, USER_MAX_CHARS))
            }
        } else {
            (EvidenceTier::Final, sanitize_and_clip(full_content, ASSISTANT_MAX_CHARS))
        };
        let text = bound_sanitized_row(&bounded);
        if text.is_empty() {
            continue;
        }
        if let Some(idx) = target.entry_idx
            && let Some(entry) = out.entries.get_mut(idx)
        {
            entry.tier = tier;
            entry.text = text;
        } else {
            out.entries.push(TranscriptEntry {
                step_index,
                tier,
                created_at: target.created_at.clone(),
                text,
            });
            inserted_new = true;
        }
    }
    if inserted_new {
        out.entries.sort_by_key(|e| e.step_index);
    }
}

pub(crate) fn is_valid_branch_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 128 {
        return false;
    }
    if raw.starts_with('-') || raw.starts_with('/') || raw.starts_with('.') || raw.ends_with('/') || raw.ends_with('.') {
        return false;
    }
    if raw.contains("..") {
        return false;
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return false;
    }
    !matches!(
        raw.to_ascii_lowercase().as_str(),
        "none" | "null" | "unknown" | "n/a" | "detached" | "head"
    )
}

fn take_branch_token(rest: &str, allow_semicolon: bool) -> Option<String> {
    let trimmed = rest.trim_start();
    let (token, after) = if let Some(inner) = trimmed.strip_prefix('`') {
        let end = inner.find('`')?;
        (&inner[..end], &inner[end + 1..])
    } else if let Some(inner) = trimmed.strip_prefix('\'') {
        let end = inner.find('\'')?;
        (&inner[..end], &inner[end + 1..])
    } else if let Some(inner) = trimmed.strip_prefix('"') {
        let end = inner.find('"')?;
        (&inner[..end], &inner[end + 1..])
    } else {
        let end = trimmed
            .find(|c: char| c.is_whitespace() || matches!(c, '`' | '\'' | '"' | ';' | '&' | '|' | ',' | '(' | ')' | '{' | '}'))
            .unwrap_or(trimmed.len());
        (&trimmed[..end], &trimmed[end..])
    };
    // Reject Rust/JSON field expressions like `git_branch: unit_branch.clone(),`.
    if let Some(next_ch) = after.chars().next()
        && (matches!(next_ch, ',' | '(' | ')' | '{' | '}' | ':') || (!allow_semicolon && next_ch == ';'))
    {
        return None;
    }
    is_valid_branch_name(token).then(|| token.to_string())
}

pub(crate) fn extract_checkout_branch(text: &str) -> Option<String> {
    let mut found = None;
    for needle in ["git checkout -b ", "git switch -c "] {
        let mut rest = text;
        while let Some(idx) = rest.find(needle) {
            let after = &rest[idx + needle.len()..];
            if let Some(branch) = take_branch_token(after, true) {
                found = Some(branch);
            }
            rest = after;
        }
    }
    found
}

pub(crate) fn extract_git_branch(text: &str) -> Option<String> {
    let mut found = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let stripped = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim_start();
        if let Some(idx) = line.find("Git: branch `") {
            let after = &line[idx + "Git: branch `".len()..];
            if let Some(end) = after.find('`') {
                let candidate = &after[..end];
                if is_valid_branch_name(candidate) {
                    found = Some(candidate.to_string());
                }
            }
        }
        if let Some(rest) = stripped.strip_prefix("git_branch:")
            && let Some(branch) = take_branch_token(rest, false)
        {
            found = Some(branch);
        }
        if let Some(rest) = stripped.strip_prefix("On branch ")
            && let Some(branch) = take_branch_token(rest, false)
        {
            found = Some(branch);
        }
        if let Some(rest) = stripped
            .strip_prefix("Switched to a new branch ")
            .or_else(|| stripped.strip_prefix("Switched to branch "))
            && let Some(branch) = take_branch_token(rest, false)
        {
            found = Some(branch);
        }
    }
    found
}

/// Count non-blank lines (cheap watermark helper).
pub fn count_lines(path: &Path) -> usize {
    let Ok(file) = File::open(path) else { return 0 };
    BufReader::new(file).split(b'\n').flatten().filter(|l| !l.iter().all(u8::is_ascii_whitespace)).count()
}

static DATA_URI_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)data:image/[a-z0-9.+-]+(?:;[^;,\s\x22'\x29\x3e\x5d\x7d]*)*;base64,[A-Za-z0-9+/=_-]+")
        .expect("valid data:image regex")
});
static DATA_URI_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)data:audio/[a-z0-9.+-]+(?:;[^;,\s\x22'\x29\x3e\x5d\x7d]*)*;base64,[A-Za-z0-9+/=_-]+")
        .expect("valid data:audio regex")
});
static INLINE_JSON_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)\{[^{}]*"mime_?type"\s*:\s*"image/[^"]+"[^{}]*"data"\s*:\s*"[A-Za-z0-9+/=\s_-]{32,}"[^{}]*\}"#,
    )
    .expect("valid inline json image regex")
});
static INLINE_JSON_IMAGE_REV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)\{[^{}]*"data"\s*:\s*"[A-Za-z0-9+/=\s_-]{32,}"[^{}]*"mime_?type"\s*:\s*"image/[^"]+"[^{}]*\}"#,
    )
    .expect("valid inline json image rev regex")
});
static INLINE_JSON_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)\{[^{}]*"mime_?type"\s*:\s*"audio/[^"]+"[^{}]*"data"\s*:\s*"[A-Za-z0-9+/=\s_-]{32,}"[^{}]*\}"#,
    )
    .expect("valid inline json audio regex")
});
static INLINE_JSON_AUDIO_REV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)\{[^{}]*"data"\s*:\s*"[A-Za-z0-9+/=\s_-]{32,}"[^{}]*"mime_?type"\s*:\s*"audio/[^"]+"[^{}]*\}"#,
    )
    .expect("valid inline json audio rev regex")
});
static RAW_BASE64_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:iVBORw0KGgo|/9j/4AAQ|R0lGOD[ld]h)[A-Za-z0-9+/=]{64,}")
        .expect("valid raw base64 image regex")
});
static RAW_BASE64_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:T2dnUw|ZkxhQw|SUQz[A-Za-z0-9+/=]{2})[A-Za-z0-9+/=]{64,}")
        .expect("valid raw base64 audio regex")
});

fn has_inline_media_hint(text: &str) -> bool {
    let bytes = text.as_bytes();
    let has_ascii_ci = |needle: &[u8]| {
        bytes
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    };
    has_ascii_ci(b"data:image/")
        || has_ascii_ci(b"data:audio/")
        || has_ascii_ci(b"image/")
        || has_ascii_ci(b"audio/")
        || text.contains("iVBORw0KGgo")
        || text.contains("/9j/4AAQ")
        || text.contains("R0lGOD")
        || text.contains("T2dnUw")
        || text.contains("ZkxhQw")
        || text.contains("SUQz")
}

/// Replace inline base64/binary image and audio payloads with `[image omitted]` / `[audio omitted]`.
pub fn omit_inline_media(text: &str) -> Cow<'_, str> {
    if text.is_empty() || !has_inline_media_hint(text) {
        return Cow::Borrowed(text);
    }
    let s = DATA_URI_IMAGE_RE.replace_all(text, "[image omitted]");
    let s = DATA_URI_AUDIO_RE.replace_all(&s, "[audio omitted]");
    let s = INLINE_JSON_IMAGE_RE.replace_all(&s, "[image omitted]");
    let s = INLINE_JSON_IMAGE_REV_RE.replace_all(&s, "[image omitted]");
    let s = INLINE_JSON_AUDIO_RE.replace_all(&s, "[audio omitted]");
    let s = INLINE_JSON_AUDIO_REV_RE.replace_all(&s, "[audio omitted]");
    let s = RAW_BASE64_IMAGE_RE.replace_all(&s, "[image omitted]");
    let s = RAW_BASE64_AUDIO_RE.replace_all(&s, "[audio omitted]");
    Cow::Owned(s.into_owned())
}

fn media_placeholder_for_part(part: &Value) -> Option<&'static str> {
    let obj = part.as_object()?;
    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
        let low = ty.to_ascii_lowercase();
        if matches!(low.as_str(), "input_image" | "image" | "image_url" | "output_image") {
            return Some("[image omitted]");
        }
        if matches!(low.as_str(), "input_audio" | "audio" | "output_audio") {
            return Some("[audio omitted]");
        }
    }
    for key in ["mimeType", "mime_type"] {
        if let Some(mime) = obj.get(key).and_then(Value::as_str) {
            let low = mime.to_ascii_lowercase();
            if low.starts_with("image/") {
                return Some("[image omitted]");
            }
            if low.starts_with("audio/") {
                return Some("[audio omitted]");
            }
        }
    }
    if let Some(inline) = obj.get("inlineData").or_else(|| obj.get("inline_data"))
        && let Some(ph) = media_placeholder_for_part(inline)
    {
        return Some(ph);
    }
    if obj.contains_key("image_url") || obj.contains_key("imageUrl") {
        return Some("[image omitted]");
    }
    if obj.contains_key("input_audio") || obj.contains_key("audio") {
        return Some("[audio omitted]");
    }
    None
}

fn extract_step_content(step: &Value) -> String {
    let mut parts = Vec::new();
    match step.get("content") {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                parts.push(s.clone());
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(ph) = media_placeholder_for_part(item) {
                    parts.push(ph.to_string());
                } else if let Some(s) = item.as_str() {
                    parts.push(s.to_string());
                } else if let Some(s) = item.get("text").and_then(Value::as_str) {
                    parts.push(s.to_string());
                }
            }
        }
        Some(other @ Value::Object(_)) => {
            if let Some(ph) = media_placeholder_for_part(other) {
                parts.push(ph.to_string());
            } else if let Some(s) = other.get("text").and_then(Value::as_str) {
                parts.push(s.to_string());
            }
        }
        _ => {}
    }
    for media_key in ["attachments", "media", "images"] {
        if let Some(arr) = step.get(media_key).and_then(Value::as_array) {
            for item in arr {
                if let Some(ph) = media_placeholder_for_part(item) {
                    parts.push(ph.to_string());
                } else if media_key == "images" {
                    parts.push("[image omitted]".to_string());
                }
            }
        }
    }
    parts.join("\n")
}

/// ALWAYS strip media and redact secrets/private blocks BEFORE clipping.
pub(crate) fn sanitize_and_clip(raw: &str, max_chars: usize) -> String {
    let media_clean = omit_inline_media(raw);
    let redacted = redact_text(media_clean.trim());
    clip(redacted.trim(), max_chars)
}

/// ALWAYS strip media and redact secrets/private blocks BEFORE line/char clipping.
pub(crate) fn sanitize_and_clip_tool(raw: &str, max_lines: usize, max_chars: usize) -> String {
    let media_clean = omit_inline_media(raw);
    let redacted = redact_text(media_clean.trim());
    let line_capped = clip_lines(redacted.trim(), max_lines);
    clip(&line_capped, max_chars)
}

/// Final per-row bound on already-redacted text (enforcing lines, chars, and UTF-8 bytes).
pub(crate) fn bound_sanitized_row(redacted_text: &str) -> String {
    let trimmed = redacted_text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let line_capped = clip_lines(trimmed, MAX_ROW_LINES);
    let char_capped = clip(&line_capped, MAX_ROW_CHARS);
    clip_bytes(&char_capped, MAX_ROW_BYTES).trim().to_string()
}

fn summarize_ask_question(args: Option<&serde_json::Map<String, Value>>) -> Option<String> {
    let raw = args?.get("questions")?;
    let parsed: Value = match raw {
        Value::String(s) => serde_json::from_str(s).ok()?,
        other => other.clone(),
    };
    let arr = parsed.as_array()?;
    let qs: Vec<String> = arr
        .iter()
        .filter_map(|item| item.get("question").and_then(Value::as_str).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    (!qs.is_empty()).then(|| qs.join(" | "))
}

fn is_dismissed_answer(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    low.is_empty()
        || matches!(
            low.as_str(),
            "dismissed"
                | "cancelled"
                | "canceled"
                | "skipped"
                | "none"
                | "n/a"
                | "(dismissed)"
                | "(cancelled)"
                | "(canceled)"
                | "(skipped)"
                | "(no answer)"
                | "no answer"
                | "user dismissed"
                | "user cancelled"
                | "user canceled"
        )
        || low.starts_with("user dismissed")
        || low.starts_with("user cancelled")
        || low.starts_with("user canceled")
}

fn strip_answer_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('A')?;
    let colon = rest.find(':')?;
    if colon == 0 || !rest[..colon].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(rest[colon + 1..].trim())
}

/// Validate that a `GENERIC` tool output genuinely matches an `ask_question` user-answer shape
/// (non-empty answer text, not dismissed/error/arbitrary JSON/unrelated tool output).
fn is_valid_ask_question_reply(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() || is_dismissed_answer(trimmed) {
        return false;
    }
    let low_start = trimmed.to_ascii_lowercase();
    if low_start.starts_with("error:") || low_start.starts_with("failed:") {
        return false;
    }
    // Shape 1: Antigravity ask_question text format (`Duration: ...\nA1: <non-empty answer>`).
    if trimmed.starts_with("Duration:") {
        let mut saw_answer_key = false;
        let mut has_non_empty_answer = false;
        for line in trimmed.lines().skip(1) {
            let l = line.trim();
            if let Some(rest) = strip_answer_prefix(l) {
                saw_answer_key = true;
                if !is_dismissed_answer(rest) {
                    has_non_empty_answer = true;
                }
            } else if saw_answer_key && !is_dismissed_answer(l) {
                has_non_empty_answer = true;
            }
        }
        return saw_answer_key && has_non_empty_answer;
    }
    // Shape 2: Codex RequestUserInputResponse JSON (`{"answers": {"q1": {"answers": ["..."]}}}`).
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed)
            && let Some(Value::Object(answers)) = obj.get("answers")
        {
            return answers.values().any(|entry| {
                entry
                    .get("answers")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|s| !is_dismissed_answer(s))
                    })
                    || entry.as_str().is_some_and(|s| !is_dismissed_answer(s))
            });
        }
        return false;
    }
    // Shape 3: Direct `A1: <non-empty answer>` format without Duration header.
    if let Some(first_line) = trimmed.lines().next()
        && let Some(rest) = strip_answer_prefix(first_line.trim())
    {
        if !is_dismissed_answer(rest) {
            return true;
        }
        return trimmed.lines().skip(1).any(|l| {
            let lt = l.trim();
            let val = strip_answer_prefix(lt).unwrap_or(lt);
            !is_dismissed_answer(val)
        });
    }
    false
}

fn looks_like_subagent_notification(body: &str) -> bool {
    let trimmed = body.trim_start();
    trimmed.starts_with("<subagent_notification>")
        || (trimmed.starts_with("Message Type:") && trimmed.contains("Sender:"))
}

fn parse_step(
    step: &Value,
    out: &mut ParsedTranscript,
    pending_calls: &mut VecDeque<PendingToolCall>,
    pending_questions: &mut VecDeque<String>,
    backfill: &mut HashMap<i64, BackfillTarget>,
    git_branch_step: &mut Option<i64>,
) {
    let step_type = step.get("type").and_then(Value::as_str).unwrap_or("");
    let step_index = step.get("step_index").and_then(Value::as_i64).unwrap_or(-1);
    let created_at = step.get("created_at").and_then(Value::as_str).map(str::to_string);
    if let Some(ts) = &created_at {
        if out.first_ts.is_none() {
            out.first_ts = Some(ts.clone());
        }
        out.last_ts = Some(ts.clone());
    }
    let content = extract_step_content(step);
    // Structured metadata field on the step itself (never untrusted GENERIC tool output).
    if let Some(branch) = step
        .get("git_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|b| is_valid_branch_name(b))
    {
        set_git_branch(out, git_branch_step, step_index, branch.to_string());
    }
    // Never run extract_git_branch on GENERIC tool outputs (reading docs containing
    // `git_branch: foo` must not pollute the session's branch) or skipped CHECKPOINTs.
    if matches!(step_type, "USER_INPUT" | "SYSTEM_MESSAGE")
        && let Some(branch) = extract_git_branch(&content)
    {
        set_git_branch(out, git_branch_step, step_index, branch);
    }
    // Belt-and-suspenders: redact BEFORE bounding row length/bytes/lines.
    let push = |out: &mut ParsedTranscript, tier: EvidenceTier, raw: String| -> Option<usize> {
        let media_clean = omit_inline_media(&raw);
        let redacted = redact_text(media_clean.trim());
        let text = bound_sanitized_row(&redacted);
        if !text.is_empty() {
            let idx = out.entries.len();
            out.entries.push(TranscriptEntry { step_index, tier, created_at: created_at.clone(), text });
            Some(idx)
        } else {
            None
        }
    };
    match step_type {
        "USER_INPUT" => {
            pending_calls.clear();
            pending_questions.clear();
            let cleaned = clean_user_input(&content);
            let (entry_idx, was_human) = if looks_like_subagent_notification(&cleaned) {
                (push(out, EvidenceTier::OtherAgent, sanitize_and_clip(&cleaned, CHECKPOINT_MAX_CHARS)), false)
            } else {
                out.user_turns += 1;
                (push(out, EvidenceTier::Human, sanitize_and_clip(&cleaned, USER_MAX_CHARS)), true)
            };
            if step_index >= 0 && has_truncated_content(step) {
                backfill.insert(
                    step_index,
                    BackfillTarget { entry_idx, is_user_input: true, was_human, created_at },
                );
            }
        }
        "PLANNER_RESPONSE" => {
            pending_calls.clear();
            pending_questions.clear();
            let calls = step.get("tool_calls").and_then(Value::as_array);
            let has_calls = calls.is_some_and(|c| !c.is_empty());
            let mut text = sanitize_and_clip(&content, ASSISTANT_MAX_CHARS);
            if let Some(calls) = calls {
                collect_path_hints(calls, &mut out.path_hints);
                let has_noise = calls.iter().any(|c| {
                    NOISE_TOOLS.contains(&c.get("name").and_then(Value::as_str).unwrap_or("tool"))
                });
                let has_non_noise = calls.iter().any(|c| {
                    !NOISE_TOOLS.contains(&c.get("name").and_then(Value::as_str).unwrap_or("tool"))
                });
                let in_parallel_batch = calls.len() > 1;
                let in_mixed_parallel_batch = in_parallel_batch && has_noise && has_non_noise;
                for call in calls {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                    if name == "run_command"
                        && let Some(cmd) = call
                            .get("args")
                            .and_then(Value::as_object)
                            .and_then(|a| a.get("CommandLine"))
                            .map(decode_arg)
                        && let Some(branch) = extract_checkout_branch(&cmd)
                    {
                        set_git_branch(out, git_branch_step, step_index, branch);
                    }
                    let question_summary = if name == "ask_question" {
                        let q = summarize_ask_question(call.get("args").and_then(Value::as_object));
                        if let Some(ref qs) = q {
                            pending_questions.push_back(qs.clone());
                        }
                        q
                    } else {
                        None
                    };
                    pending_calls.push_back(PendingToolCall {
                        name,
                        question_summary,
                        in_parallel_batch,
                        in_mixed_parallel_batch,
                    });
                }
                let summary = summarize_tool_calls(calls);
                if !summary.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("[tools] ");
                    text.push_str(&summary);
                }
            }
            let tier = if has_calls { EvidenceTier::Commentary } else { EvidenceTier::Final };
            let entry_idx = push(out, tier, text);
            if !has_calls && step_index >= 0 && has_truncated_content(step) {
                backfill.insert(
                    step_index,
                    BackfillTarget { entry_idx, is_user_input: false, was_human: false, created_at },
                );
            }
        }
        "GENERIC" => {
            let pending = pending_calls.pop_front();
            let exit_code = step.get("exit_code").and_then(Value::as_i64);
            let status = step.get("status").and_then(Value::as_str).unwrap_or("");
            let error = step.get("error").and_then(Value::as_str).unwrap_or("");
            let failed = exit_code.is_some_and(|c| c != 0) || status == "ERROR" || !error.is_empty();
            let body = if !error.is_empty() {
                error.to_string()
            } else {
                tool_output_body(&content)
            };
            let trimmed_body = body.trim();
            if failed {
                let mut text = String::new();
                if let Some(code) = exit_code.filter(|c| *c != 0) {
                    text.push_str(&format!("exit_code={code}: "));
                }
                text.push_str(&sanitize_and_clip(trimmed_body, TOOL_ERROR_MAX_CHARS));
                push(out, EvidenceTier::ToolError, text);
            } else if is_valid_ask_question_reply(trimmed_body) {
                let question = if pending.as_ref().is_some_and(|p| p.name == "ask_question") {
                    let q = pending.and_then(|p| p.question_summary);
                    if q.is_some() {
                        let _ = pending_questions.pop_front();
                    }
                    q
                } else {
                    pending_questions.pop_front()
                };
                let sanitized_reply = sanitize_and_clip(trimmed_body, USER_MAX_CHARS);
                let text = match question {
                    Some(q) => {
                        let clean_q = sanitize_and_clip(&q, TOOL_ARG_RICH_MAX_CHARS);
                        format!("Assistant question: {clean_q}\nHuman reply: {sanitized_reply}")
                    }
                    None => format!("Human reply: {sanitized_reply}"),
                };
                push(out, EvidenceTier::Human, text);
            } else if pending
                .as_ref()
                .is_some_and(|p| matches!(p.name.as_str(), "invoke_subagent" | "send_message"))
                || looks_like_subagent_notification(trimmed_body)
            {
                push(
                    out,
                    EvidenceTier::OtherAgent,
                    sanitize_and_clip(trimmed_body, TOOL_OUTPUT_MAX_CHARS),
                );
            } else if let Some(p) = pending
                .as_ref()
                .filter(|p| !p.in_mixed_parallel_batch && NOISE_TOOLS.contains(&p.name.as_str()))
            {
                let _ = p;
            } else if !trimmed_body.is_empty() {
                // If FIFO popped an `ask_question` whose shape did NOT match a valid answer:
                // - in a parallel batch, preserve `pending_questions` for the real reply and avoid
                //   mislabeling an unrelated tool output as `[ask_question]`;
                // - for a standalone dismissed/empty `ask_question`, consume the pending question
                //   and keep it at `EvidenceTier::Tool` (never `Human`).
                let mismatched_ask_q = pending.as_ref().is_some_and(|p| p.name == "ask_question");
                if mismatched_ask_q && pending.as_ref().is_some_and(|p| !p.in_parallel_batch) {
                    let _ = pending_questions.pop_front();
                }
                let prefix = pending
                    .as_ref()
                    .filter(|p| !(p.name == "ask_question" && p.in_parallel_batch))
                    .map(|p| format!("[{}] ", p.name))
                    .unwrap_or_default();
                let sanitized = sanitize_and_clip_tool(trimmed_body, TOOL_OUTPUT_MAX_LINES, TOOL_OUTPUT_MAX_CHARS);
                push(out, EvidenceTier::Tool, format!("{prefix}{sanitized}"));
            }
        }
        "ERROR_MESSAGE" => {
            let err = step.get("error").and_then(Value::as_str).unwrap_or("").trim();
            let msg = step.get("message").and_then(Value::as_str).unwrap_or("").trim();
            let body = if !content.trim().is_empty() {
                content.trim()
            } else if !err.is_empty() {
                err
            } else {
                msg
            };
            if !body.is_empty() {
                let sanitized = sanitize_and_clip(body, TOOL_ERROR_MAX_CHARS);
                push(out, EvidenceTier::ToolError, format!("[error] {sanitized}"));
            }
        }
        "CHECKPOINT" => {
            pending_calls.clear();
            pending_questions.clear();
            // Skip compaction checkpoints (mirrors upstream RolloutItem::Compacted => None);
            // never label them as EvidenceTier::OtherAgent.
        }
        "SYSTEM_MESSAGE" if looks_like_subagent_notification(&content) => {
            push(
                out,
                EvidenceTier::OtherAgent,
                sanitize_and_clip(&content, CHECKPOINT_MAX_CHARS),
            );
        }
        _ => {}
    }
}

/// Keep the `<USER_REQUEST>` body; drop harness metadata blocks.
pub fn clean_user_input(content: &str) -> String {
    if let (Some(start), Some(end)) = (content.find("<USER_REQUEST>"), content.rfind("</USER_REQUEST>"))
        && end > start {
            return content[start + "<USER_REQUEST>".len()..end].trim().to_string();
        }
    let mut text = content.to_string();
    for tag in ["ADDITIONAL_METADATA", "USER_SETTINGS_CHANGE", "EPHEMERAL_MESSAGE", "SYSTEM_MESSAGE"] {
        text = strip_tag_blocks(&text, tag);
    }
    text.trim().to_string()
}

fn strip_tag_blocks(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Tool step content starts with `Created At: ...\nCompleted At: ...\n`; for
/// commands the interesting part follows `Command output:`.
fn tool_output_body(content: &str) -> String {
    if let Some(idx) = content.find("Command output:") {
        return content[idx + "Command output:".len()..].replace('\r', "");
    }
    content
        .lines()
        .filter(|l| !l.starts_with("Created At:") && !l.starts_with("Completed At:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tool-call argument values are JSON-encoded strings (`"\"npm test\""`).
fn decode_arg(v: &Value) -> String {
    match v {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::String(inner)) => inner,
            _ => s.clone(),
        },
        other => other.to_string(),
    }
}

fn sanitize_single_line_arg(raw: &str, max_chars: usize) -> String {
    let media_clean = omit_inline_media(raw);
    let redacted = redact_text(media_clean.trim());
    let flat = redacted.trim().replace(['\r', '\n'], " ");
    clip(&flat, max_chars)
}

pub(crate) fn summarize_tool_args(args: &serde_json::Map<String, Value>) -> Option<String> {
    const PRIMARY_KEYS: &[&str] = &[
        "CommandLine",
        "command",
        "Path",
        "path",
        "file_path",
        "AbsolutePath",
        "TargetFile",
        "Query",
        "query",
        "Url",
        "url",
        "SearchPath",
        "Pattern",
        "ToolName",
        "tool_name",
        "filename",
    ];
    const META_KEYS: &[&str] = &[
        "ServerName",
        "server_name",
        "title",
        "Title",
        "topic_key",
        "TopicKey",
        "topic",
        "type",
        "obs_type",
        "project",
        "Project",
        "scope",
    ];
    const RICH_KEYS: &[&str] = &[
        "Target",
        "Replacement",
        "ReplacementContent",
        "CodeContent",
        "Edits",
        "edits",
        "ReplacementChunks",
        "Content",
        "content",
        "note",
        "Arguments",
        "arguments",
    ];

    let mut fields: Vec<String> = Vec::new();
    let mut used_key: Option<&str> = None;

    for &k in PRIMARY_KEYS {
        if let Some(v) = args.get(k) {
            let val = sanitize_single_line_arg(&decode_arg(v), TOOL_ARG_MAX_CHARS);
            if !val.is_empty() {
                fields.push(val);
                used_key = Some(k);
                break;
            }
        }
    }
    for &k in META_KEYS {
        if used_key == Some(k) {
            continue;
        }
        if let Some(v) = args.get(k) {
            let val = sanitize_single_line_arg(&decode_arg(v), TOOL_ARG_MAX_CHARS);
            if !val.is_empty() {
                fields.push(format!("{k}={val}"));
            }
        }
    }
    for &k in RICH_KEYS {
        if let Some(v) = args.get(k) {
            let decoded = decode_arg(v);
            let val = if let Value::Array(arr) = v {
                let raw_json = serde_json::to_string(arr).unwrap_or(decoded);
                format!(
                    "{} item(s): {}",
                    arr.len(),
                    sanitize_single_line_arg(&raw_json, TOOL_ARG_RICH_MAX_CHARS)
                )
            } else {
                sanitize_single_line_arg(&decoded, TOOL_ARG_RICH_MAX_CHARS)
            };
            if !val.is_empty() {
                fields.push(format!("{k}={val}"));
            }
        }
    }
    if fields.is_empty() {
        None
    } else {
        Some(clip(&fields.join(", "), TOOL_CALL_MAX_CHARS))
    }
}

fn summarize_tool_calls(calls: &[Value]) -> String {
    let mut parts = Vec::new();
    let mut skipped = 0usize;
    for call in calls {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
        if NOISE_TOOLS.contains(&name) {
            continue;
        }
        if parts.len() >= MAX_TOOLS_PER_STEP {
            skipped += 1;
            continue;
        }
        let args = call.get("args").and_then(Value::as_object);
        match args.and_then(summarize_tool_args) {
            Some(arg_summary) => parts.push(format!("{name}({arg_summary})")),
            None => parts.push(name.to_string()),
        }
    }
    if skipped > 0 {
        parts.push(format!("+{skipped} more"));
    }
    parts.join("; ")
}

fn collect_path_hints(calls: &[Value], hints: &mut Vec<PathBuf>) {
    for call in calls {
        let Some(args) = call.get("args").and_then(Value::as_object) else { continue };
        for (key, v) in args {
            let value = decode_arg(v);
            let lk = key.to_ascii_lowercase();
            if lk == "commandline" || lk == "content" || lk.contains("message") || lk.contains("prompt") {
                continue;
            }
            let first = value.split_whitespace().next().unwrap_or("");
            if first.starts_with('/') && first.len() > 1 && hints.len() < 2000 {
                hints.push(PathBuf::from(first.trim_end_matches(['"', '\'', ',', ';'])));
            }
        }
    }
}

/// Char-boundary-safe clip with an ellipsis marker.
pub fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str(" …[truncated]");
    out
}

/// Line-count clip keeping head + tail lines when a verbose tool output exceeds `max_lines`.
pub fn clip_lines(s: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= max_lines {
        return s.to_string();
    }
    let head = max_lines / 2;
    let tail = max_lines.saturating_sub(head + 1);
    let mut out = Vec::with_capacity(max_lines);
    out.extend_from_slice(&lines[..head]);
    out.push("…[lines omitted]…");
    if tail > 0 {
        out.extend_from_slice(&lines[lines.len() - tail..]);
    }
    out.join("\n")
}

/// UTF-8 byte-boundary-safe clip with an ellipsis marker, guaranteeing `out.len() <= max_bytes`.
fn clip_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    const SUFFIX: &str = " …[truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str(SUFFIX);
    out
}

fn count_str_lines(s: &str) -> usize {
    if s.is_empty() { 0 } else { s.bytes().filter(|&b| b == b'\n').count() + 1 }
}

/// Render parsed transcript using Codex V2-style tiered provenance budgeting:
/// selects newest evidence first within each priority tier (`Human > Final >
/// OtherAgent > Commentary > ToolError > Tool`), then renders selected items in
/// original chronological order while collapsing omitted gaps.
///
/// Enforces BOTH a UTF-8 byte ceiling (`max_bytes`) and a line ceiling
/// (`DEFAULT_PHASE1_MAX_LINES`) so staged files fit inside a single `read_file` call.
pub fn render_transcript(parsed: &ParsedTranscript, max_bytes: usize) -> String {
    render_transcript_bounded(parsed, max_bytes, DEFAULT_PHASE1_MAX_LINES)
}

fn truncate_row_to_budget(text: &str, max_bytes: usize, max_lines: usize) -> Option<String> {
    if max_lines < 2 || max_bytes <= MIN_TRUNCATED_ROW_BYTES {
        return None;
    }
    let (header, body) = match text.split_once('\n') {
        Some((h, b)) => (h, b),
        None => {
            let trimmed = clip_bytes(text, max_bytes);
            return (!trimmed.is_empty()).then_some(trimmed);
        }
    };
    let header_plus_nl = header.len() + 1;
    if max_bytes < header_plus_nl + 16 {
        return None;
    }
    let body_max_lines = max_lines - 1;
    let body_max_bytes = max_bytes - header_plus_nl;
    let body_lines_capped = if count_str_lines(body) > body_max_lines {
        if body_max_lines == 1 {
            let first = body
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            format!("{first} …[truncated]")
        } else {
            clip_lines(body, body_max_lines)
        }
    } else {
        body.to_string()
    };
    let body_final = clip_bytes(&body_lines_capped, body_max_bytes);
    if body_final.trim().is_empty() {
        return None;
    }
    let out = format!("{header}\n{body_final}");
    if out.len() <= max_bytes && count_str_lines(&out) <= max_lines {
        Some(out)
    } else {
        None
    }
}

pub fn render_transcript_bounded(parsed: &ParsedTranscript, max_bytes: usize, max_lines: usize) -> String {
    let rows: Vec<(EvidenceTier, String)> = parsed
        .entries
        .iter()
        .map(|e| {
            let ts = e.created_at.as_deref().unwrap_or("?");
            let formatted = format!("[{} | {ts}]\n{}", e.tier.label(), e.text);
            let line_capped = clip_lines(&formatted, MAX_ROW_LINES);
            let char_capped = clip(&line_capped, MAX_ROW_CHARS);
            (e.tier, clip_bytes(&char_capped, MAX_ROW_BYTES))
        })
        .collect();

    if rows.is_empty() || max_bytes == 0 || max_lines == 0 {
        return String::new();
    }

    let separator_bytes = 2usize; // "\n\n"
    let separator_lines = 1usize; // one blank line between chunks
    let total_bytes: usize = rows
        .iter()
        .map(|(_, s)| s.len() + separator_bytes)
        .sum::<usize>()
        .saturating_sub(separator_bytes);
    let total_lines: usize = rows
        .iter()
        .map(|(_, s)| count_str_lines(s) + separator_lines)
        .sum::<usize>()
        .saturating_sub(separator_lines);
    if total_bytes <= max_bytes && total_lines <= max_lines {
        return rows.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join("\n\n");
    }

    // Exact omitted-marker and separator accounting inside the selection loop so
    // post-hoc clipping never slices off the newest tail turns.
    let omitted_len = OMITTED_MARKER.len();
    let omitted_lines = 1usize;
    let mut selected: Vec<Option<String>> = vec![None; rows.len()];
    let mut sel_count = 0usize;
    let mut sel_bytes = 0usize;
    let mut sel_lines = 0usize;
    let mut gap_count = 1usize;

    let cost = |count: usize, bytes: usize, lines: usize, gaps: usize| -> (usize, usize) {
        let chunks = count + gaps;
        let sep_count = chunks.saturating_sub(1);
        (
            bytes + gaps * omitted_len + sep_count * separator_bytes,
            lines + gaps * omitted_lines + sep_count * separator_lines,
        )
    };

    for tier in EvidenceTier::ALL_BY_PRIORITY {
        for (idx, (row_tier, text)) in rows.iter().enumerate().rev() {
            if *row_tier != tier {
                continue;
            }
            let left_is_gap = idx > 0 && selected[idx - 1].is_none();
            let right_is_gap = idx + 1 < rows.len() && selected[idx + 1].is_none();
            let new_gaps = if left_is_gap && right_is_gap {
                gap_count + 1
            } else if !left_is_gap && !right_is_gap {
                gap_count.saturating_sub(1)
            } else {
                gap_count
            };
            let row_lines = count_str_lines(text);
            let (full_bytes, full_lines) = cost(sel_count + 1, sel_bytes + text.len(), sel_lines + row_lines, new_gaps);
            let chosen = if full_bytes <= max_bytes && full_lines <= max_lines {
                text.clone()
            } else {
                // Truncate exceeding rows to fit remaining budget for ALL EvidenceTiers
                // (mirrors upstream Codex rollout_input.rs:265-296) instead of dropping
                // high-priority Human/Final/ToolError entries.
                let (overhead_bytes, overhead_lines) = cost(sel_count + 1, sel_bytes, sel_lines, new_gaps);
                let avail_bytes = max_bytes.saturating_sub(overhead_bytes);
                let avail_lines = max_lines.saturating_sub(overhead_lines);
                let Some(trimmed) = truncate_row_to_budget(text, avail_bytes, avail_lines) else {
                    continue;
                };
                let (t_bytes, t_lines) =
                    cost(sel_count + 1, sel_bytes + trimmed.len(), sel_lines + count_str_lines(&trimmed), new_gaps);
                if t_bytes <= max_bytes && t_lines <= max_lines {
                    trimmed
                } else {
                    continue;
                }
            };
            sel_count += 1;
            sel_bytes += chosen.len();
            sel_lines += count_str_lines(&chosen);
            gap_count = new_gaps;
            selected[idx] = Some(chosen);
        }
    }

    if sel_count == 0 {
        return String::new();
    }
    let mut chunks = Vec::new();
    let mut in_gap = false;
    for slot in selected {
        match slot {
            Some(text) => {
                chunks.push(text);
                in_gap = false;
            }
            None if !in_gap => {
                chunks.push(OMITTED_MARKER.to_string());
                in_gap = true;
            }
            None => {}
        }
    }
    let mut rendered = chunks.join("\n\n");
    if count_str_lines(&rendered) > max_lines {
        rendered = clip_lines(&rendered, max_lines);
    }
    if rendered.len() > max_bytes {
        return clip_bytes(&rendered, max_bytes);
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_transcript(brain: &Path, id: &str, lines: &[Value]) -> PathBuf {
        let dir = brain.join(id).join(".system_generated/logs");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let mut f = File::create(&path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        path
    }

    #[test]
    fn parses_real_shaped_steps_and_redacts() {
        let tmp = TempDir::new().unwrap();
        let lines = vec![
            serde_json::json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-23T08:00:00Z",
                "content":"<USER_REQUEST>\n修复 bug, key sk-proj-abcdefghijklmnopqrstuvwxyz0123456789 <private>my secret</private> <agy-memory-context>old memory</agy-memory-context>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: x\n</ADDITIONAL_METADATA>"}),
            serde_json::json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-23T08:00:01Z",
                "thinking":"hidden chain of thought","content":"先看代码。",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"\"cargo test\"","Cwd":"\"/work/repo\""}},{"name":"update_focus","args":{"focus":"\"x\""}},{"name":"read_file","args":{"Path":"\"/work/repo/src/lib.rs\""}},{"name":"ask_question","args":{"questions":[{"question":"用哪种策略？"}]}}]}),
            serde_json::json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","exit_code":101,"created_at":"2026-12-23T08:00:02Z",
                "content":"Created At: a\nCompleted At: b\nCommand exited with code 101.\n\nCommand output:\nerror[E0308]: mismatched types\r\n"}),
            serde_json::json!({"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-23T08:00:03Z","content":"ok update_focus"}),
            serde_json::json!({"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-23T08:00:04Z","content":"Created At: a\nCompleted At: b\npub fn demo() -> i32 { 42 }"}),
            serde_json::json!({"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-23T08:00:05Z","content":"Duration: 5s\nA1: (Recommended) 分层保留"}),
            serde_json::json!({"step_index":6,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"GenerateContent failed","created_at":"2026-12-23T08:00:06Z","content":"x"}),
            serde_json::json!({"step_index":7,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-23T08:00:07Z","content":"noise"}),
            serde_json::json!({"step_index":8,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-23T08:00:08Z","content":"# Resuming\ncheckpoint body must be skipped"}),
            serde_json::json!({"step_index":9,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"ERROR","created_at":"2026-12-23T08:00:09Z","content":"upstream rate limit exceeded"}),
        ];
        let path = write_transcript(tmp.path(), "c1", &lines);
        // A corrupt line must not abort parsing.
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{not json\n").unwrap();

        let parsed = parse_transcript(&path).unwrap();
        assert_eq!(parsed.line_count, 11);
        assert_eq!(parsed.bad_lines, 1);
        assert_eq!(parsed.user_turns, 1);
        assert_eq!(parsed.first_ts.as_deref(), Some("2026-12-23T08:00:00Z"));
        let tiers: Vec<_> = parsed.entries.iter().map(|e| e.tier).collect();
        assert_eq!(
            tiers,
            vec![
                EvidenceTier::Human,
                EvidenceTier::Commentary,
                EvidenceTier::ToolError,
                EvidenceTier::Tool, // conservatively retained from mixed parallel batch
                EvidenceTier::Tool,
                EvidenceTier::Human,
                EvidenceTier::ToolError,
                EvidenceTier::ToolError, // ERROR_MESSAGE retained; CHECKPOINT skipped
            ]
        );
        let rendered = render_transcript(&parsed, 100_000);
        assert!(rendered.contains("修复 bug"));
        assert!(!rendered.contains("sk-proj-abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!rendered.contains("my secret"));
        assert!(!rendered.contains("old memory"));
        assert!(!rendered.contains("checkpoint body must be skipped"));
        assert!(rendered.contains("[error] upstream rate limit exceeded"));
        assert!(!rendered.contains("ADDITIONAL_METADATA"));
        assert!(!rendered.contains("hidden chain of thought"));
        assert!(rendered.contains("run_command(cargo test)"));
        assert!(rendered.contains("read_file(/work/repo/src/lib.rs)"));
        assert!(rendered.contains("ok update_focus"));
        assert!(rendered.contains("exit_code=101: error[E0308]: mismatched types"));
        assert!(rendered.contains("[read_file] pub fn demo() -> i32 { 42 }"));
        assert!(rendered.contains("Assistant question: 用哪种策略？"));
        assert!(rendered.contains("Human reply: Duration: 5s\nA1: (Recommended) 分层保留"));
        assert!(rendered.contains("GenerateContent failed"));
        assert!(!rendered.contains("noise"));
        assert!(parsed.path_hints.contains(&PathBuf::from("/work/repo")));
        assert_eq!(count_lines(&path), 11);
    }

    #[test]
    fn pure_noise_batch_dropped_while_mixed_parallel_retained() {
        let tmp = TempDir::new().unwrap();
        let lines = vec![
            serde_json::json!({"step_index":0,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[{"name":"update_focus","args":{}},{"name":"manage_task","args":{}}]}),
            serde_json::json!({"step_index":1,"type":"GENERIC","status":"DONE","content":"pure noise 1"}),
            serde_json::json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"pure noise 2"}),
            serde_json::json!({"step_index":3,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[{"name":"update_focus","args":{}},{"name":"read_file","args":{"Path":"\"/a/b.rs\""}}]}),
            serde_json::json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"important output arriving first"}),
            serde_json::json!({"step_index":5,"type":"GENERIC","status":"DONE","content":"focus ok"}),
        ];
        let path = write_transcript(tmp.path(), "par", &lines);
        let parsed = parse_transcript(&path).unwrap();
        let rendered = render_transcript(&parsed, 50_000);
        assert!(!rendered.contains("pure noise 1"));
        assert!(!rendered.contains("pure noise 2"));
        assert!(rendered.contains("important output arriving first"));
    }

    #[test]
    fn backfills_truncated_user_and_final_from_transcript_full() {
        let tmp = TempDir::new().unwrap();
        let lines = vec![
            serde_json::json!({"step_index":0,"type":"USER_INPUT","created_at":"t0",
                "content":"<USER_REQUEST>\nshort", "truncated_fields":["content"]}),
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":"t1",
                "content":"partial final", "truncated_fields":["content"]}),
            serde_json::json!({"step_index":2,"type":"PLANNER_RESPONSE","created_at":"t2",
                "content":"thinking only", "truncated_fields":["thinking"]}),
        ];
        let path = write_transcript(tmp.path(), "bf", &lines);
        let full_path = path.with_file_name("transcript_full.jsonl");
        let mut f = File::create(&full_path).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nFULL_USER_REQUEST_BODY sk-proj-abcdefghijklmnopqrstuvwxyz0123456789\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>"})
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","content":"FULL_FINAL_ANSWER_BODY"})
        )
        .unwrap();
        // Oversized line for step 99 should be skipped safely without affecting others.
        let mut big = serde_json::json!({"step_index":99,"type":"USER_INPUT","content":"x"}).to_string();
        big.push_str(&" ".repeat(MAX_LINE_BYTES));
        writeln!(f, "{big}").unwrap();
        drop(f);

        let parsed = parse_transcript(&path).unwrap();
        assert_eq!(parsed.user_turns, 1);
        assert!(parsed.entries[0].text.contains("FULL_USER_REQUEST_BODY"));
        assert!(!parsed.entries[0].text.contains("ADDITIONAL_METADATA"));
        assert!(!parsed.entries[0].text.contains("sk-proj-abcdefghijklmnopqrstuvwxyz0123456789"));
        assert_eq!(parsed.entries[1].text, "FULL_FINAL_ANSWER_BODY");
        assert_eq!(parsed.entries[2].text, "thinking only");
    }

    #[test]
    fn extracts_historical_git_branch_without_false_positives() {
        assert_eq!(
            extract_git_branch("[agy-fast startup snapshot] root=/repo Git: branch `feat/snap-1` dirty=0").as_deref(),
            Some("feat/snap-1")
        );
        assert_eq!(extract_git_branch("git_branch: release/v2.0\n").as_deref(), Some("release/v2.0"));
        assert_eq!(extract_git_branch("On branch fix/multi-gap\n").as_deref(), Some("fix/multi-gap"));
        assert_eq!(extract_git_branch("Switched to a new branch 'feat/new-one'\n").as_deref(), Some("feat/new-one"));
        assert_eq!(extract_checkout_branch("git status && git checkout -b feat/cmd-branch && ls").as_deref(), Some("feat/cmd-branch"));
        assert_eq!(extract_checkout_branch("git checkout -b feat/semi; cargo test").as_deref(), Some("feat/semi"));
        assert_eq!(extract_git_branch("git_branch: main;"), None);
        assert_eq!(extract_git_branch("pub git_branch: Option<String>,"), None);
        assert_eq!(extract_git_branch("git_branch: unit_branch.clone(),"), None);
        assert_eq!(extract_git_branch("no branch here"), None);

        let tmp = TempDir::new().unwrap();
        let lines = vec![
            serde_json::json!({"step_index":0,"type":"SYSTEM_MESSAGE","content":"[agy-fast startup snapshot] Git: branch `main`"}),
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"\"git checkout -b feat/history\""}}]}),
        ];
        let path = write_transcript(tmp.path(), "br", &lines);
        assert_eq!(parse_transcript(&path).unwrap().git_branch.as_deref(), Some("feat/history"));

        // Backfilling an earlier truncated step (step 0: main) must NOT clobber a later branch (step 5: feat/new).
        let bf_lines = vec![
            serde_json::json!({"step_index":0,"type":"USER_INPUT","created_at":"t0",
                "content":"<USER_REQUEST>\nshort", "truncated_fields":["content"]}),
            serde_json::json!({"step_index":5,"type":"PLANNER_RESPONSE","created_at":"t5","content":"",
                "tool_calls":[{"name":"run_command","args":{"CommandLine":"\"git checkout -b feat/new; cargo test\""}}]}),
            serde_json::json!({"step_index":2,"type":"PLANNER_RESPONSE","created_at":"t2",
                "content":"partial", "truncated_fields":["content"]}),
        ];
        let bf_path = write_transcript(tmp.path(), "br_bf", &bf_lines);
        let mut full = File::create(bf_path.with_file_name("transcript_full.jsonl")).unwrap();
        writeln!(
            full,
            "{}",
            serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\n[agy-fast startup snapshot] Git: branch `main`\n</USER_REQUEST>"})
        )
        .unwrap();
        writeln!(
            full,
            "{}",
            serde_json::json!({"step_index":2,"type":"PLANNER_RESPONSE","content":"git_branch: feat/mid"})
        )
        .unwrap();
        drop(full);
        assert_eq!(parse_transcript(&bf_path).unwrap().git_branch.as_deref(), Some("feat/new"));

        // Backfilling multiple steps where the latest step carries the branch picks the highest step_index deterministically.
        let bf_later = vec![
            serde_json::json!({"step_index":1,"type":"USER_INPUT","created_at":"t1",
                "content":"<USER_REQUEST>\nshort", "truncated_fields":["content"]}),
            serde_json::json!({"step_index":9,"type":"USER_INPUT","created_at":"t9",
                "content":"<USER_REQUEST>\nshort", "truncated_fields":["content"]}),
        ];
        let bf_later_path = write_transcript(tmp.path(), "br_bf2", &bf_later);
        let mut full2 = File::create(bf_later_path.with_file_name("transcript_full.jsonl")).unwrap();
        writeln!(
            full2,
            "{}",
            serde_json::json!({"step_index":1,"type":"USER_INPUT","content":"<USER_REQUEST>\nOn branch feat/early\n</USER_REQUEST>"})
        )
        .unwrap();
        writeln!(
            full2,
            "{}",
            serde_json::json!({"step_index":9,"type":"USER_INPUT","content":"<USER_REQUEST>\nOn branch feat/latest\n</USER_REQUEST>"})
        )
        .unwrap();
        drop(full2);
        assert_eq!(parse_transcript(&bf_later_path).unwrap().git_branch.as_deref(), Some("feat/latest"));

        let none_path = write_transcript(tmp.path(), "nobr", &[serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"hello"})]);
        assert_eq!(parse_transcript(&none_path).unwrap().git_branch, None);
    }

    #[test]
    fn render_multi_gap_omitted_markers_never_clip_newest_tail() {
        let mut entries = Vec::new();
        for i in 0..16 {
            entries.push(TranscriptEntry {
                step_index: i * 2,
                tier: EvidenceTier::Human,
                created_at: Some(format!("t{i}")),
                text: format!("H{i}"),
            });
            entries.push(TranscriptEntry {
                step_index: i * 2 + 1,
                tier: EvidenceTier::Tool,
                created_at: Some(format!("t{i}b")),
                text: "T".repeat(400),
            });
        }
        entries.push(TranscriptEntry {
            step_index: 99,
            tier: EvidenceTier::Final,
            created_at: Some("tend".into()),
            text: "TAIL_FINAL_MUST_SURVIVE".into(),
        });
        let parsed = ParsedTranscript { entries, ..Default::default() };
        // Budget fits all high-tier entries plus exact 16-gap omitted markers (957 bytes),
        // whereas naive single-marker accounting would exceed max_bytes and clip the tail.
        let out = render_transcript_bounded(&parsed, 960, 200);
        assert!(out.len() <= 960, "bytes={} > 960", out.len());
        assert!(out.lines().count() <= 200);
        assert!(out.contains("TAIL_FINAL_MUST_SURVIVE"), "tail clipped: {out}");
        assert!(out.contains("H15"), "newest human clipped: {out}");
        assert!(!out.contains("…[truncated]"), "exact accounting should not post-hoc truncate: {out}");
        assert!(out.matches(OMITTED_MARKER).count() >= 5, "expected multiple gaps: {out}");
    }

    #[test]
    fn render_prioritizes_tiers_and_keeps_chronological_order() {
        let parsed = ParsedTranscript {
            entries: vec![
                TranscriptEntry {
                    step_index: 0,
                    tier: EvidenceTier::Human,
                    created_at: Some("t0".into()),
                    text: "HUMAN_EARLY_REQUEST".into(),
                },
                TranscriptEntry {
                    step_index: 1,
                    tier: EvidenceTier::Tool,
                    created_at: Some("t1".into()),
                    text: format!("TOOL_BULK {}", "x".repeat(600)),
                },
                TranscriptEntry {
                    step_index: 2,
                    tier: EvidenceTier::Human,
                    created_at: Some("t2".into()),
                    text: "HUMAN_LATE_CORRECTION".into(),
                },
                TranscriptEntry {
                    step_index: 3,
                    tier: EvidenceTier::Final,
                    created_at: Some("t3".into()),
                    text: "ASSISTANT_FINAL_ANSWER".into(),
                },
            ],
            ..Default::default()
        };
        let out = render_transcript(&parsed, 170);
        assert!(out.chars().count() <= 170, "len={}", out.chars().count());
        assert!(out.contains("HUMAN_EARLY_REQUEST"), "{out}");
        assert!(out.contains("HUMAN_LATE_CORRECTION"), "{out}");
        assert!(out.contains("ASSISTANT_FINAL_ANSWER"), "{out}");
        assert!(!out.contains("TOOL_BULK"), "low-tier tool output should drop first when budget only fits high tiers: {out}");
        assert!(out.contains(OMITTED_MARKER), "{out}");
        let p0 = out.find("HUMAN_EARLY_REQUEST").unwrap();
        let p2 = out.find("HUMAN_LATE_CORRECTION").unwrap();
        let p3 = out.find("ASSISTANT_FINAL_ANSWER").unwrap();
        assert!(p0 < p2 && p2 < p3, "chronological order must be preserved");
    }

    #[test]
    fn render_enforces_utf8_byte_and_line_limits_for_single_read_file() {
        let mut entries = Vec::new();
        for i in 0..40 {
            entries.push(TranscriptEntry {
                step_index: i * 2,
                tier: EvidenceTier::Human,
                created_at: Some(format!("t{i}")),
                text: format!("中文需求第{i}条：请保持简洁并输出验证命令。"),
            });
            entries.push(TranscriptEntry {
                step_index: i * 2 + 1,
                tier: EvidenceTier::Tool,
                created_at: Some(format!("t{i}b")),
                text: (0..40).map(|l| format!("log line {i}-{l}: {}", "中文日志".repeat(12))).collect::<Vec<_>>().join("\n"),
            });
        }
        let parsed = ParsedTranscript { entries, ..Default::default() };
        let rendered = render_transcript(&parsed, DEFAULT_PHASE1_MAX_CHARS);
        assert!(rendered.len() <= DEFAULT_PHASE1_MAX_CHARS, "bytes={} > {}", rendered.len(), DEFAULT_PHASE1_MAX_CHARS);
        assert!(rendered.lines().count() <= DEFAULT_PHASE1_MAX_LINES, "lines={} > {}", rendered.lines().count(), DEFAULT_PHASE1_MAX_LINES);
        assert!(rendered.contains("中文需求第39条"), "latest human message must be retained");
    }

    #[test]
    fn discovery_and_eligibility() {
        let tmp = TempDir::new().unwrap();
        let app = tmp.path().join(".gemini/antigravity/brain");
        let cli = tmp.path().join(".gemini/antigravity-cli/brain");
        let line = serde_json::json!({"type":"USER_INPUT","content":"hi"});
        write_transcript(&app, "a", std::slice::from_ref(&line));
        write_transcript(&cli, "b", std::slice::from_ref(&line));
        // Empty transcript and dir without transcript are ignored.
        let empty = app.join("e/.system_generated/logs");
        fs::create_dir_all(&empty).unwrap();
        File::create(empty.join("transcript.jsonl")).unwrap();
        fs::create_dir_all(app.join("no-transcript")).unwrap();

        let sessions = discover_sessions(&[app.clone(), cli.clone(), tmp.path().join("missing")]);
        let ids: HashSet<_> = sessions.iter().map(|s| s.conversation_id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["a", "b"]));
        let b = sessions.iter().find(|s| s.conversation_id == "b").unwrap();
        assert!(b.app_data_dir.ends_with(".gemini/antigravity-cli"));

        let a = sessions.iter().find(|s| s.conversation_id == "a").unwrap().clone();
        let mut index = ConversationIndex::default();
        let now = DateTime::<Utc>::from_timestamp(a.mtime as i64, 0).unwrap();
        let mut opts = EligibilityOpts::new(7, now);
        // Too fresh.
        assert!(!is_eligible(&a, None, &index, &opts));
        opts.now = now + chrono::Duration::seconds(660);
        assert!(is_eligible(&a, None, &index, &opts));
        // Current conversation is skipped.
        opts.current_conversation = Some("a".into());
        assert!(!is_eligible(&a, None, &index, &opts));
        opts.current_conversation = None;
        // Outside the window.
        opts.now = now + chrono::Duration::days(8);
        assert!(!is_eligible(&a, None, &index, &opts));
        opts.now = now + chrono::Duration::seconds(660);
        // Already consolidated at this mtime -> not eligible; newer mtime -> eligible.
        let mut row = SessionRow {
            conversation_id: "a".into(),
            source_path: None,
            repo_id: None,
            last_mtime: Some(a.mtime),
            last_line_count: Some(1),
            consolidated_at: Some("2026-01-01T00:00:00Z".into()),
            status: Some("consolidated".into()),
            run_id: None,
            fail_count: 0,
            retry_after: None,
            last_error: None,
        };
        assert!(!is_eligible(&a, Some(&row), &index, &opts));
        row.last_mtime = Some(a.mtime - 10.0);
        assert!(is_eligible(&a, Some(&row), &index, &opts));
        // Retry backoff blocks until retry_after passes or file mtime advances.
        row.last_mtime = Some(a.mtime);
        row.consolidated_at = None;
        row.retry_after = Some((opts.now + chrono::Duration::seconds(600)).to_rfc3339());
        assert!(!is_eligible(&a, Some(&row), &index, &opts));
        row.last_mtime = Some(a.mtime - 10.0);
        assert!(is_eligible(&a, Some(&row), &index, &opts));
        row.last_mtime = Some(a.mtime);
        row.retry_after = Some((opts.now - chrono::Duration::seconds(10)).to_rfc3339());
        assert!(is_eligible(&a, Some(&row), &index, &opts));
        row.retry_after = None;
        // Pending (abandoned run) rows stay eligible.
        assert!(is_eligible(&a, Some(&row), &index, &opts));
        // Subagent conversations are skipped by default.
        index.insert("a", ConversationMeta { parent_id: Some("p".into()), ..Default::default() });
        assert!(!is_eligible(&a, None, &index, &opts));
        opts.include_subagents = true;
        assert!(is_eligible(&a, None, &index, &opts));
        // Conversations Antigravity reports as running are skipped.
        index.insert("a", ConversationMeta { active: true, ..Default::default() });
        assert!(!is_eligible(&a, None, &index, &opts));
    }

    #[test]
    fn index_reads_summaries_db_and_inherits_parent_workspace() {
        let tmp = TempDir::new().unwrap();
        let app = tmp.path().join("app");
        fs::create_dir_all(&app).unwrap();
        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text, workspace_uris text NOT NULL,
                parent_conversation_id text NOT NULL DEFAULT '', status text NOT NULL DEFAULT '',
                not_fully_idle numeric NOT NULL DEFAULT false, PRIMARY KEY(conversation_id));
             INSERT INTO conversation_summaries VALUES ('p', 'Parent', '[\"file:///root/my%20repo\"]', '', 'CASCADE_RUN_STATUS_IDLE', 0);
             INSERT INTO conversation_summaries VALUES ('c', '', '', 'p', 'CASCADE_RUN_STATUS_RUNNING', 0);
             INSERT INTO conversation_summaries VALUES ('n', '', '[]', '', 'CASCADE_RUN_STATUS_IDLE', 1);",
        )
        .unwrap();
        drop(conn);
        let index = ConversationIndex::load(&[app.clone(), app.clone(), tmp.path().join("missing")]);
        assert_eq!(index.workspace_for("p"), Some(PathBuf::from("/root/my repo")));
        assert_eq!(index.workspace_for("c"), Some(PathBuf::from("/root/my repo")));
        assert!(index.is_subagent("c"));
        assert!(!index.is_subagent("p"));
        assert_eq!(index.workspace_for("n"), None);
        assert_eq!(index.workspace_for("unknown"), None);
        assert_eq!(index.get("p").unwrap().title.as_deref(), Some("Parent"));
        assert!(!index.is_active("p"));
        assert!(index.is_active("c"));
        assert!(index.is_active("n"));
    }

    #[test]
    fn index_handles_killed_battle_loser_nesting_depth_and_fresher_dir_metadata() {
        let tmp = TempDir::new().unwrap();
        let app_old = tmp.path().join("app_old");
        let app_new = tmp.path().join("app_new");
        fs::create_dir_all(&app_old).unwrap();
        fs::create_dir_all(&app_new).unwrap();
        let c1 = Connection::open(app_old.join("conversation_summaries.db")).unwrap();
        c1.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text,
                workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false,
                killed numeric NOT NULL DEFAULT 0, battle_id text NOT NULL DEFAULT '',
                winning_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0,
                last_modified_time text);
             INSERT INTO conversation_summaries VALUES ('shared', 'Old Title', '[\"file:///old\"]', '', 'IDLE', 0, 0, '', '', 0, '2026-12-01T00:00:00Z');
             INSERT INTO conversation_summaries VALUES ('killed1', 'Killed', '[]', '', 'IDLE', 0, 1, '', '', 0, '2026-12-01T00:00:00Z');
             INSERT INTO conversation_summaries VALUES ('battle_win', 'Win', '[]', '', 'IDLE', 0, 0, 'b1', 'battle_win', 0, '2026-12-01T00:00:00Z');
             INSERT INTO conversation_summaries VALUES ('battle_lose', 'Lose', '[]', '', 'IDLE', 0, 0, 'b1', 'battle_win', 2, '2026-12-01T00:00:00Z');",
        )
        .unwrap();
        drop(c1);
        let c2 = Connection::open(app_new.join("conversation_summaries.db")).unwrap();
        c2.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text,
                workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false,
                killed numeric NOT NULL DEFAULT 0, battle_id text NOT NULL DEFAULT '',
                winning_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0,
                last_modified_time text);
             INSERT INTO conversation_summaries VALUES ('shared', 'New Title', '[\"file:///new\"]', '', 'IDLE', 0, 0, '', '', 1, '2026-12-02T00:00:00Z');",
        )
        .unwrap();
        drop(c2);

        let index = ConversationIndex::load(&[app_old.clone(), app_new.clone()]);
        assert!(index.is_excluded("killed1"));
        assert!(!index.is_excluded("battle_win"));
        assert!(index.is_excluded("battle_lose"));
        assert_eq!(index.get("battle_lose").unwrap().nesting_depth, Some(2));
        // Fresher metadata wins globally.
        assert_eq!(index.get("shared").unwrap().title.as_deref(), Some("New Title"));
        assert_eq!(index.workspace_for("shared"), Some(PathBuf::from("/new")));
        // Per-dir lookup prefers the matching SessionFile's app_data_dir.
        assert_eq!(index.workspace_for_dir("shared", &app_old), Some(PathBuf::from("/old")));
        assert_eq!(index.workspace_for_dir("shared", &app_new), Some(PathBuf::from("/new")));

        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let mut opts = EligibilityOpts::new(7, now);
        opts.include_subagents = true;
        let mk = |id: &str| SessionFile {
            conversation_id: id.into(),
            transcript_path: tmp.path().join(id),
            app_data_dir: app_old.clone(),
            mtime: 1_800_000_000.0 - 600.0,
            size: 10,
        };
        assert!(!is_eligible(&mk("killed1"), None, &index, &opts));
        assert!(!is_eligible(&mk("battle_lose"), None, &index, &opts));
        assert!(is_eligible(&mk("battle_win"), None, &index, &opts));
    }

    #[test]
    fn workspace_uri_parsing() {
        assert_eq!(parse_workspace_uris(r#"["file:///a/b/", "file://localhost/c"]"#), vec![PathBuf::from("/a/b"), PathBuf::from("/c")]);
        assert_eq!(parse_workspace_uris("/plain/path"), vec![PathBuf::from("/plain/path")]);
        assert!(parse_workspace_uris("").is_empty());
        assert!(parse_workspace_uris("[\"relative\"]").is_empty());
        assert_eq!(uri_to_path("file:///x%2"), Some(PathBuf::from("/x%2")));
    }

    #[test]
    fn infers_workspace_from_tool_paths() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("work/repo");
        crate::repo_id::tests::fake_git(&repo, None);
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(home.join(".gemini/x")).unwrap();
        crate::repo_id::tests::fake_git(&home.join(".gemini/x"), None);
        let paths = vec![
            repo.join("src/lib.rs"),
            repo.join("src/missing.rs"),
            repo.clone(),
            home.join(".gemini/x/y"),
            home.join(".gemini/x/z"),
            home.join(".gemini/x/w"),
            PathBuf::from("/proc/whatever"),
        ];
        let ignore = vec![home.join(".gemini"), PathBuf::from("/proc")];
        assert_eq!(infer_workspace_from_paths(&paths, &ignore, &home), Some(repo));
        assert_eq!(infer_workspace_from_paths(&[], &ignore, &home), None);
    }

    #[test]
    fn user_input_cleaning() {
        assert_eq!(clean_user_input("<USER_REQUEST>\n do it \n</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"), "do it");
        assert_eq!(clean_user_input("plain <ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA> text"), "plain  text");
        assert_eq!(clip("你好世界", 2), "你好 …[truncated]");
    }

    #[test]
    fn redact_runs_before_clip_across_clip_boundaries() {
        let tmp = TempDir::new().unwrap();
        let pad_before = "A".repeat(USER_MAX_CHARS - 20);
        let secret_private = "TOP_SECRET_PRIVATE_CROSSING_BOUNDARY";
        let secret_ctx = "STALE_MEMORY_CONTEXT_CROSSING_BOUNDARY";
        let big_user = format!(
            "<USER_REQUEST>\n{pad_before}<private>{secret_private}{}</private><agy-memory-context>{secret_ctx}{}</agy-memory-context>\n</USER_REQUEST>",
            "P".repeat(200),
            "M".repeat(200),
        );
        let big_tool_arg = format!(
            "{}<private>SECRET_IN_TOOL_ARG{}</private>",
            "B".repeat(TOOL_ARG_RICH_MAX_CHARS - 10),
            "Z".repeat(100)
        );
        let big_tool_output = format!(
            "{}\n<private>\nSECRET_LINE_IN_TOOL_OUT\n{}\n</private>\nAFTER_OK",
            (0..TOOL_OUTPUT_MAX_LINES)
                .map(|i| format!("line-{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            "S".repeat(500),
        );
        let lines = vec![
            serde_json::json!({"step_index":0,"type":"USER_INPUT","content":big_user}),
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[{"name":"write_file","args":{"Path":"\"/repo/a.txt\"","Content":serde_json::to_string(&big_tool_arg).unwrap()}}]}),
            serde_json::json!({"step_index":2,"type":"GENERIC","status":"DONE","content":big_tool_output}),
        ];
        let path = write_transcript(tmp.path(), "redact_clip", &lines);
        let parsed = parse_transcript(&path).unwrap();
        let rendered = render_transcript(&parsed, 100_000);
        assert!(!rendered.contains(secret_private), "private block leaked across user clip: {rendered}");
        assert!(!rendered.contains(secret_ctx), "agy-memory-context leaked across user clip: {rendered}");
        assert!(!rendered.contains("SECRET_IN_TOOL_ARG"), "private block leaked across tool arg clip: {rendered}");
        assert!(!rendered.contains("SECRET_LINE_IN_TOOL_OUT"), "private block leaked across tool line clip: {rendered}");
        assert!(rendered.contains("[REDACTED_PRIVATE]"));
    }

    #[test]
    fn render_truncates_all_tiers_and_bounds_row_bytes_and_lines() {
        // 1) Oversized rows are truncated (not dropped!) for ALL EvidenceTiers.
        for tier in EvidenceTier::ALL_BY_PRIORITY {
            let single = ParsedTranscript {
                entries: vec![TranscriptEntry {
                    step_index: 0,
                    tier,
                    created_at: Some("t0".into()),
                    text: format!("TIER_HEAD_{tier:?} {} TIER_TAIL", "x".repeat(4_000)),
                }],
                ..Default::default()
            };
            let out = render_transcript_bounded(&single, 500, 50);
            assert!(
                !out.is_empty(),
                "oversized {tier:?} entry must be truncated, never dropped to empty"
            );
            assert!(out.len() <= 500, "{tier:?} bytes={} > 500", out.len());
            assert!(out.contains(&format!("TIER_HEAD_{tier:?}")), "{tier:?}: {out}");
        }

        // Combined Human + Final where Final exceeds remaining budget truncates Final instead of dropping it.
        let parsed = ParsedTranscript {
            entries: vec![
                TranscriptEntry {
                    step_index: 0,
                    tier: EvidenceTier::Human,
                    created_at: Some("t0".into()),
                    text: "HUMAN_SHORT_PROMPT".into(),
                },
                TranscriptEntry {
                    step_index: 1,
                    tier: EvidenceTier::Final,
                    created_at: Some("t1".into()),
                    text: format!("FINAL_HEAD {} FINAL_TAIL", "y".repeat(4_000)),
                },
            ],
            ..Default::default()
        };
        let out = render_transcript_bounded(&parsed, 500, 50);
        assert!(out.len() <= 500, "bytes={} > 500", out.len());
        assert!(out.contains("HUMAN_SHORT_PROMPT"), "{out}");
        assert!(out.contains("FINAL_HEAD"), "Final tier should be truncated and kept: {out}");

        // 2) Single huge CJK + multiline row is bounded by MAX_ROW_BYTES and MAX_ROW_LINES.
        let cjk_multiline = (0..300)
            .map(|i| format!("第{i}行：{}", "中文内容测试".repeat(20)))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed_big = ParsedTranscript {
            entries: vec![TranscriptEntry {
                step_index: 0,
                tier: EvidenceTier::Human,
                created_at: Some("t0".into()),
                text: cjk_multiline,
            }],
            ..Default::default()
        };
        let big_out = render_transcript_bounded(&parsed_big, 50_000, 1_000);
        assert!(big_out.len() <= MAX_ROW_BYTES, "row bytes={} > {}", big_out.len(), MAX_ROW_BYTES);
        assert!(
            count_str_lines(&big_out) <= MAX_ROW_LINES,
            "row lines={} > {}",
            count_str_lines(&big_out),
            MAX_ROW_LINES
        );
    }

    #[test]
    fn eligibility_failed_reextraction_fail_cap_forgotten_tombstone_and_for_ctx() {
        let tmp = TempDir::new().unwrap();
        let ctx = crate::config::Ctx::for_home(tmp.path());
        assert_eq!(MIN_IDLE_SECS, 600.0);
        let ctx_opts = EligibilityOpts::for_ctx(&ctx, 14);
        assert_eq!(ctx_opts.min_idle_secs, 600.0);
        assert_eq!(ctx_opts.max_fail_count, 3);
        assert_eq!(ctx_opts.days, 14);
        assert_eq!(EligibilityOpts::default().min_idle_secs, 600.0);
        assert_eq!(EligibilityOpts::default().max_fail_count, 3);

        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let mut opts = EligibilityOpts {
            days: 7,
            min_idle_secs: 600.0,
            max_fail_count: 3,
            current_conversation: None,
            include_subagents: false,
            now,
        };
        let file = SessionFile {
            conversation_id: "s1".into(),
            transcript_path: tmp.path().join("s1.jsonl"),
            app_data_dir: tmp.path().to_path_buf(),
            mtime: 1_800_000_000.0 - 700.0,
            size: 100,
        };
        let index = ConversationIndex::default();

        // Idle < 600s is ineligible; >= 600s is eligible.
        let mut fresh = file.clone();
        fresh.mtime = 1_800_000_000.0 - 599.0;
        assert!(!is_eligible(&fresh, None, &index, &opts));
        assert!(is_eligible(&file, None, &index, &opts));

        // 1) `forgotten` tombstone is NEVER eligible, even if mtime advances.
        let forgotten = SessionRow {
            conversation_id: "s1".into(),
            source_path: None,
            repo_id: None,
            last_mtime: Some(file.mtime - 1000.0),
            last_line_count: Some(1),
            consolidated_at: None,
            status: Some("forgotten".into()),
            run_id: None,
            fail_count: 0,
            retry_after: None,
            last_error: None,
        };
        assert!(!is_eligible(&file, Some(&forgotten), &index, &opts));

        // 2) `failed` row with consolidated_at.is_some() AND unchanged mtime IS eligible
        //    once retry_after has passed and fail_count < max_fail_count.
        let mut failed = SessionRow {
            conversation_id: "s1".into(),
            source_path: None,
            repo_id: None,
            last_mtime: Some(file.mtime),
            last_line_count: Some(10),
            consolidated_at: Some("2026-01-01T00:00:00Z".into()),
            status: Some("failed".into()),
            run_id: None,
            fail_count: 2,
            retry_after: Some((now - chrono::Duration::seconds(1)).to_rfc3339()),
            last_error: Some("timeout".into()),
        };
        assert!(is_eligible(&file, Some(&failed), &index, &opts));

        // Future retry_after blocks failed row even if mtime advanced.
        failed.last_mtime = Some(file.mtime - 50.0);
        failed.retry_after = Some((now + chrono::Duration::seconds(60)).to_rfc3339());
        assert!(!is_eligible(&file, Some(&failed), &index, &opts));

        // fail_count >= max_fail_count permanently skips failed row.
        failed.retry_after = None;
        failed.fail_count = 3;
        assert!(!is_eligible(&file, Some(&failed), &index, &opts));
        opts.max_fail_count = 4;
        assert!(is_eligible(&file, Some(&failed), &index, &opts));
    }

    #[test]
    fn conversation_index_fails_closed_on_corrupt_db_and_excludes_consolidation_sessions() {
        let tmp = TempDir::new().unwrap();
        let app = tmp.path().join("app");
        fs::create_dir_all(&app).unwrap();
        // Write a corrupt SQLite file at conversation_summaries.db.
        fs::write(app.join("conversation_summaries.db"), b"not a valid sqlite database").unwrap();
        let corrupt_idx = ConversationIndex::load(std::slice::from_ref(&app));
        assert!(corrupt_idx.load_failed());
        assert!(corrupt_idx.is_dir_failed(&app));

        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let opts = EligibilityOpts {
            days: 7,
            min_idle_secs: 600.0,
            max_fail_count: 3,
            current_conversation: None,
            include_subagents: false,
            now,
        };
        let normal_path = write_transcript(
            &app.join("brain"),
            "normal",
            &[serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nFix /consolidate-memory test bug\n</USER_REQUEST>"})],
        );
        let mk_file = |id: &str, path: PathBuf| SessionFile {
            conversation_id: id.into(),
            transcript_path: path,
            app_data_dir: app.clone(),
            mtime: 1_800_000_000.0 - 700.0,
            size: 100,
        };
        // Corrupt DB fails closed -> ineligible.
        assert!(!is_eligible(&mk_file("normal", normal_path.clone()), None, &corrupt_idx, &opts));

        // Healthy index: normal session discussing /consolidate-memory in the middle of prompt stays eligible.
        let mut healthy = ConversationIndex::default();
        healthy.insert("normal", ConversationMeta { title: Some("Fix /consolidate-memory test bug".into()), ..Default::default() });
        assert!(is_eligible(&mk_file("normal", normal_path), None, &healthy, &opts));

        // Root /consolidate-memory session detected by title -> excluded.
        healthy.insert("by-title", ConversationMeta { title: Some("/consolidate-memory --days 7".into()), ..Default::default() });
        assert!(!is_eligible(&mk_file("by-title", tmp.path().join("missing.jsonl")), None, &healthy, &opts));

        // Root /consolidate-memory session detected by first user prompt -> excluded.
        let cmd_path = write_transcript(
            &app.join("brain"),
            "by-prompt",
            &[serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\n/consolidate-memory\n</USER_REQUEST>"})],
        );
        assert!(!is_eligible(&mk_file("by-prompt", cmd_path), None, &healthy, &opts));

        // Brief exclusive SQLite write lock (< 2000ms busy_timeout) recovers cleanly without failing closed.
        let lock_app = tmp.path().join("lock_app");
        fs::create_dir_all(&lock_app).unwrap();
        let lock_db = lock_app.join("conversation_summaries.db");
        {
            let conn = Connection::open(&lock_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text,
                    workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                    status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false);
                 INSERT INTO conversation_summaries VALUES ('s-locked', 'Locked OK', '[]', '', 'IDLE', 0);",
            )
            .unwrap();
        }
        let db_for_thread = lock_db.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = Connection::open(&db_for_thread).unwrap();
            conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            conn.execute_batch("COMMIT;").unwrap();
        });
        rx.recv().unwrap();
        let recovered = ConversationIndex::load(std::slice::from_ref(&lock_app));
        holder.join().unwrap();
        assert!(!recovered.load_failed(), "brief SQLite lock should succeed within 2000ms busy_timeout");
        assert_eq!(recovered.get("s-locked").and_then(|m| m.title.as_deref()), Some("Locked OK"));
    }

    #[test]
    fn fidelity_ask_question_guard_tools_git_branch_media_tail_and_scan_limit() {
        let tmp = TempDir::new().unwrap();

        // 1) ask_question output-shape guard: out-of-order parallel tool + dismissed answer + valid JSON answer.
        let lines = vec![
            serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nCheck image data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ and audio data:audio/wav;base64,UklGRiQAAABXQVZF\n</USER_REQUEST>"}),
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[
                    {"name":"ask_question","args":{"questions":[{"question":"Proceed?"}]}},
                    {"name":"edit_file","args":{"Path":"\"/repo/src/a.rs\"","Target":"\"old_fn()\"","Replacement":"\"new_fn()\""}},
                    {"name":"write_file","args":{"Path":"\"/repo/src/b.rs\"","Content":"\"pub fn created() {}\""}},
                    {"name":"apply_edits","args":{"path":"\"/repo/src/c.rs\"","edits":[{"line":1,"text":"updated"}]}},
                    {"name":"mem_save","args":{"title":"\"SQLite Lock Fix\"","topic_key":"\"db/busy-timeout\"","project":"\"demo\"","type":"\"bugfix\"","content":"\"Set busy_timeout to 2000ms\""}}
                ]}),
            // Unrelated JSON / code tool output arrives while ask_question is at head of FIFO -> MUST NOT become Human!
            serde_json::json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"{\"ok\":true,\"files\":[\"a.rs\"]}"}),
            // Doc output containing `git_branch: polluted-doc-branch` -> MUST NOT set parsed.git_branch!
            serde_json::json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"git_branch: polluted-doc-branch\nOn branch also-polluted\nGit: branch `nope`"}),
            // Actual ask_question reply arrives later in parallel batch -> promoted to Human with preserved question!
            serde_json::json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"{\"answers\":{\"q1\":{\"answers\":[\"Yes, ship it\"]}}}"}),
            // Standalone dismissed ask_question -> MUST NOT become Human.
            serde_json::json!({"step_index":5,"type":"PLANNER_RESPONSE","content":"",
                "tool_calls":[{"name":"ask_question","args":{"questions":[{"question":"Extra?"}]}}]}),
            serde_json::json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"Duration: 1s\nA1: dismissed"}),
            // Structured content array with input_image & input_audio.
            serde_json::json!({"step_index":7,"type":"USER_INPUT","content":[
                {"type":"input_text","text":"See screenshot"},
                {"type":"input_image","image_url":"data:image/jpeg;base64,/9j/4AAQ"},
                {"type":"input_audio","input_audio":{"data":"AAAA","format":"wav"}}
            ]}),
        ];
        let path = write_transcript(tmp.path(), "fid", &lines);
        let parsed = parse_transcript(&path).unwrap();
        assert_eq!(parsed.git_branch, None, "GENERIC tool outputs must never pollute git_branch");
        let rendered = render_transcript(&parsed, 100_000);
        // Media placeholders present, raw base64 gone.
        assert!(rendered.contains("[image omitted]"), "{rendered}");
        assert!(rendered.contains("[audio omitted]"), "{rendered}");
        assert!(!rendered.contains("iVBORw0KGgoAAAANSUhEUgAAAAE"), "{rendered}");
        assert!(!rendered.contains("UklGRiQAAABXQVZF"), "{rendered}");
        // Expanded tool summaries preserved.
        assert!(rendered.contains("edit_file(/repo/src/a.rs"), "{rendered}");
        assert!(rendered.contains("Replacement=new_fn()"), "{rendered}");
        assert!(rendered.contains("write_file(/repo/src/b.rs, Content=pub fn created() {})"), "{rendered}");
        assert!(rendered.contains("apply_edits(/repo/src/c.rs"), "{rendered}");
        assert!(rendered.contains("mem_save(title=SQLite Lock Fix, topic_key=db/busy-timeout, type=bugfix, project=demo, content=Set busy_timeout to 2000ms)"), "{rendered}");
        // Out-of-order JSON tool output stayed Tool, NOT Human, and was NOT mislabeled as [ask_question].
        let step2 = parsed.entries.iter().find(|e| e.step_index == 2).unwrap();
        assert_eq!(step2.tier, EvidenceTier::Tool);
        assert!(!step2.text.starts_with("[ask_question]"), "unrelated parallel output mislabeled: {}", step2.text);
        // Real ask_question reply became Human with preserved question.
        let step4 = parsed.entries.iter().find(|e| e.step_index == 4).unwrap();
        assert_eq!(step4.tier, EvidenceTier::Human);
        assert!(step4.text.contains("Assistant question: Proceed?"));
        assert!(step4.text.contains("Yes, ship it"));
        // Dismissed ask_question stayed Tool, NOT Human.
        let step6 = parsed.entries.iter().find(|e| e.step_index == 6).unwrap();
        assert_eq!(step6.tier, EvidenceTier::Tool);

        // 2) Reverse/tail bounded scan reads only the newest tail window when file > max_rollout_bytes.
        let mut big_lines = Vec::new();
        for i in 0..40 {
            big_lines.push(serde_json::json!({
                "step_index": i,
                "type": "USER_INPUT",
                "created_at": format!("2026-12-23T08:{i:02}:00Z"),
                "content": format!("TURN_{i:02}_{}", "x".repeat(120)),
            }));
        }
        let big_path = write_transcript(tmp.path(), "tail_scan", &big_lines);
        let tail_parsed = parse_transcript_with_max_bytes(&big_path, 1_500).unwrap();
        assert_eq!(tail_parsed.first_ts.as_deref(), Some("2026-12-23T08:00:00Z"));
        assert!(tail_parsed.entries.iter().any(|e| e.text.contains("TURN_39_")));
        assert!(!tail_parsed.entries.iter().any(|e| e.text.contains("TURN_00_")));
        assert_eq!(tail_parsed.bad_lines, 0, "partial head line at seek boundary must be discarded cleanly");

        // 3) discover_sessions_limited enforces THREAD_SCAN_LIMIT (keeping newest by mtime).
        assert_eq!(THREAD_SCAN_LIMIT, 5_000);
        let brain = tmp.path().join("cap_brain");
        for i in 0..5 {
            write_transcript(&brain, &format!("s{i}"), &[serde_json::json!({"type":"USER_INPUT","content":"hi"})]);
            std::thread::sleep(Duration::from_millis(12));
        }
        let top2 = discover_sessions_limited(&[brain], 2);
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].conversation_id, "s4");
        assert_eq!(top2[1].conversation_id, "s3");
    }
}
