//! Backend data access and mutations for `agy-memory mcp-ui`.
//!
//! Read operations strictly open `engram.db` and `state.db` in read-only mode
//! (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`) and never modify disk
//! state. Memory deletions and topic-keyed creates/updates delegate to the
//! `engram` CLI so Engram v3 tombstones and sync mutations stay intact; pin
//! toggles and non-topic metadata edits use short `IMMEDIATE` SQLite
//! transactions with `PRAGMA busy_timeout = 5000` and `PRAGMA foreign_keys = ON`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use codex_memory_core::extensions::{add_ad_hoc_note, list_ad_hoc_notes, remove_ad_hoc_note};
use codex_memory_core::prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_GLOBAL_MEMORY_MAX_BYTES,
    DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS, DEFAULT_PROJECT_MEMORY_MAX_BYTES,
    TokenBudgets,
};
use codex_memory_core::redact::{estimate_tokens, redact_text};
use codex_memory_core::storage::{
    validate_memory_handbook_strict, validate_memory_summary, validate_memory_summary_strict,
};
use codex_memory_core::workspace::compute_workspace_diff;
use codex_memory_core::workspace_lock::MemoryWorkspaceLock;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{
    BACKEND_GATEWAY, ConfigData, ConfigState, Ctx, IN_FLIGHT_RUN_WINDOW_MINUTES,
    load_config_state, save_config_data,
};
use crate::control::ForgetReport;
use crate::engram::{
    CONSOLIDATED_TOPIC_PREFIX, EngramReader, EngramUpsert, engram_delete, engram_save, topic_key,
};
use crate::hooks::BACKLOG_WINDOW_DAYS;
use crate::sessions::{count_backlog_global, count_backlog_with_rows};
use crate::state_db::{RunRow, SessionRow, StateDb, UsageRow, now_rfc3339};

const ENGRAM_READ_TIMEOUT_MS: u64 = 2000;
const ENGRAM_WRITE_TIMEOUT_MS: u64 = 5000;
const PREVIEW_MAX_CHARS: usize = 220;
const DEFAULT_LIST_LIMIT: usize = 50;
pub const DEFAULT_DASHBOARD_INIT_LIMIT: usize = 25;
const MAX_LIST_LIMIT: usize = 200;
const MAX_RUNS: usize = 20;
const WORKSPACE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------ schemas

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSummary {
    pub name: String,
    pub active_count: usize,
    pub search_hits: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TypeSummary {
    pub name: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopRecalledItem {
    pub id: i64,
    pub title: String,
    pub project: String,
    pub mem_type: String,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SummaryBudgetItem {
    pub scope: String,
    pub label: String,
    pub exists: bool,
    pub chars: usize,
    pub max_chars: usize,
    pub est_tokens: usize,
    pub max_tokens: usize,
    pub over_budget: bool,
    pub valid_v1: bool,
    pub injection_count: i64,
    pub last_injected: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LastConsolidationInfo {
    pub finished_at: Option<String>,
    pub commit_sha: Option<String>,
    pub sessions_processed: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverviewData {
    pub active_memories: usize,
    pub deleted_memories: usize,
    pub important_memories: usize,
    pub total_exact_recalls: i64,
    pub total_search_hits: i64,
    pub projects: Vec<ProjectSummary>,
    pub types: Vec<TypeSummary>,
    pub top_recalled: Vec<TopRecalledItem>,
    pub summaries: Vec<SummaryBudgetItem>,
    pub backlog_sessions: usize,
    pub auto_consolidate_enabled: bool,
    pub auto_model: String,
    pub manual_model: String,
    pub last_consolidation: Option<LastConsolidationInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListMemoriesParams {
    pub query: Option<String>,
    pub project: Option<String>,
    pub mem_type: Option<String>,
    #[serde(default)]
    pub important_only: bool,
    #[serde(default)]
    pub deleted_only: bool,
    pub sort_by: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryListItem {
    pub id: i64,
    pub title: String,
    pub preview: String,
    pub mem_type: String,
    pub project: String,
    pub scope: String,
    pub topic_key: Option<String>,
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    pub revision_count: i64,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub is_important: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListMemoriesResponse {
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub items: Vec<MemoryListItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryDetailResponse {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub mem_type: String,
    pub project: String,
    pub scope: String,
    pub topic_key: Option<String>,
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    pub revision_count: i64,
    pub duplicate_count: i64,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub is_important: bool,
    pub paired_rollout_rel_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MutateMemoryParams {
    pub action: String,
    #[serde(default)]
    pub ids: Vec<i64>,
    #[serde(default)]
    pub force_pinned: bool,
    pub title: Option<String>,
    pub content: Option<String>,
    pub mem_type: Option<String>,
    pub project: Option<String>,
    pub scope: Option<String>,
    pub topic_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MutateMemoryResponse {
    pub ok: bool,
    pub affected: usize,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_blocked_ids: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forget_report: Option<ForgetReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveLeaseInfo {
    pub run_id: String,
    pub repo_id: Option<String>,
    pub status: String,
    pub started_at: Option<String>,
    pub lease_expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedSessionItem {
    pub conversation_id: String,
    pub repo_id: Option<String>,
    pub fail_count: i64,
    pub retry_after: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpsStatus {
    pub active_lease: Option<ActiveLeaseInfo>,
    pub failed_sessions: Vec<FailedSessionItem>,
    pub backlog_global: usize,
    pub phase1_backend: String,
    pub phase2_model: String,
    pub gateway_url: String,
    pub ad_hoc_notes_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TriggerConsolidateResult {
    pub ok: bool,
    pub started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_lease: Option<ActiveLeaseInfo>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdHocNoteItem {
    pub filename: String,
    pub created_at: String,
    pub size_bytes: u64,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScopeListItem {
    pub scope: String,
    pub label: String,
    pub has_summary: bool,
    pub has_memory_md: bool,
    pub rollout_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandbookSummaryDoc {
    pub rel_path: String,
    pub exists: bool,
    pub content: String,
    pub chars: usize,
    pub max_chars: usize,
    pub est_tokens: usize,
    pub max_tokens: usize,
    pub over_budget: bool,
    pub valid_v1: bool,
    pub usage_count: i64,
    pub last_usage: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandbookMemoryDoc {
    pub rel_path: String,
    pub exists: bool,
    pub content: String,
    pub chars: usize,
    pub max_bytes: usize,
    pub over_budget: bool,
    pub est_tokens: usize,
    pub usage_count: i64,
    pub last_usage: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RolloutListItem {
    pub rel_path: String,
    pub filename: String,
    pub created_at: String,
    pub size_bytes: u64,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub paired_engram_topic: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BaselineInfo {
    pub sha: String,
    pub short_sha: String,
    pub date: String,
    pub message: String,
    pub dirty_files_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsolidationRunItem {
    pub run_id: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub repo_id: Option<String>,
    pub status: String,
    pub duration_ms: Option<i64>,
    pub sessions_processed: i64,
    pub extracted_count: Option<i64>,
    pub noop_count: Option<i64>,
    pub failed_count: Option<i64>,
    pub engram_synced: i64,
    pub commit_sha: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandbooksResponse {
    pub selected_scope: String,
    pub scopes: Vec<ScopeListItem>,
    pub memory_summary: HandbookSummaryDoc,
    pub memory_md: HandbookMemoryDoc,
    pub rollouts: Vec<RolloutListItem>,
    pub ad_hoc_notes: Vec<AdHocNoteItem>,
    pub ops: OpsStatus,
    pub baseline: Option<BaselineInfo>,
    pub runs: Vec<ConsolidationRunItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RolloutDetailResponse {
    pub rel_path: String,
    pub filename: String,
    pub content: String,
    pub created_at: String,
    pub size_bytes: u64,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub paired_engram_topic: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MutateHandbookParams {
    pub action: String,
    pub rel_path: Option<String>,
    #[serde(default)]
    pub also_soft_delete_engram: bool,
    pub scope: Option<String>,
    pub file: Option<String>,
    pub content: Option<String>,
    pub slug: Option<String>,
    pub filename: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MutateHandbookResponse {
    pub ok: bool,
    pub action: String,
    pub commit_sha: Option<String>,
    pub engram_soft_deleted: usize,
    pub stage1_deleted: usize,
    pub message: String,
}

// --------------------------------------------------------- internal helpers

#[derive(Debug, Clone)]
struct RawObservationMeta {
    id: i64,
    title: String,
    mem_type: String,
    project: String,
    scope: String,
    topic_key: Option<String>,
    pinned: bool,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
    revision_count: i64,
}

#[derive(Debug, Clone)]
struct RawObservation {
    id: i64,
    title: String,
    content: String,
    mem_type: String,
    project: String,
    scope: String,
    topic_key: Option<String>,
    pinned: bool,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
    revision_count: i64,
    duplicate_count: i64,
}

#[derive(Default)]
struct StateSnapshot {
    usage: UsageIndex,
    sessions: HashMap<String, SessionRow>,
    last_run: Option<RunRow>,
}

fn load_state_snapshot(ctx: &Ctx) -> StateSnapshot {
    let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) else {
        return StateSnapshot::default();
    };
    let usage = match db.all_usage() {
        Ok(rows) => UsageIndex::from_rows(rows),
        Err(err) => {
            eprintln!("agy-memory mcp-ui: failed to read memory_usage: {err:#}");
            UsageIndex::default()
        }
    };
    let sessions = match db.all_sessions() {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!("agy-memory mcp-ui: failed to read sessions: {err:#}");
            HashMap::new()
        }
    };
    let last_run = db.last_finished_run(None).ok().flatten();
    StateSnapshot { usage, sessions, last_run }
}

#[derive(Default)]
struct UsageIndex {
    engram_by_id: HashMap<i64, (i64, Option<String>)>,
    file_by_rel: HashMap<String, (i64, Option<String>)>,
    topic_by_key: HashMap<String, (i64, Option<String>)>,
    search_by_project_lower: HashMap<String, i64>,
    total_exact_recalls: i64,
    total_search_hits: i64,
}

impl UsageIndex {
    fn from_rows(rows: HashMap<String, UsageRow>) -> Self {
        let mut idx = Self::default();
        for (key, row) in rows {
            let count = row.usage_count.max(0);
            if let Some(rest) = key.strip_prefix("engram:") {
                if let Ok(id) = rest.parse::<i64>() {
                    idx.total_exact_recalls += count;
                    idx.engram_by_id.insert(id, (count, row.last_usage));
                } else if let Some(proj) = rest.strip_prefix("mem_search:") {
                    idx.total_search_hits += count;
                    let norm = proj.trim().to_ascii_lowercase();
                    if !norm.is_empty() && norm != "all" && norm != "*" {
                        *idx.search_by_project_lower.entry(norm).or_insert(0) += count;
                    }
                }
            } else if let Some(rel) = key.strip_prefix("file:") {
                idx.total_exact_recalls += count;
                idx.file_by_rel.insert(rel.to_string(), (count, row.last_usage));
            } else if let Some(tk) = key.strip_prefix("topic:") {
                // Paired `topic:*` rows mirror `engram:<id>` recalls for rollout heat
                // attribution (matching `consolidate::stage1_records`), so do NOT
                // double-count them in `total_exact_recalls`.
                idx.topic_by_key.insert(tk.to_string(), (count, row.last_usage));
            }
        }
        idx
    }

    fn engram_usage(&self, id: i64) -> (i64, Option<String>) {
        self.engram_by_id.get(&id).cloned().unwrap_or((0, None))
    }

    fn file_usage(&self, rel: &str) -> (i64, Option<String>) {
        self.file_by_rel.get(rel).cloned().unwrap_or((0, None))
    }

    /// Merge `file:<rel>` and `topic:<tk>` usage matching `consolidate::stage1_records`.
    fn rollout_usage(&self, rel: &str, tk: &str) -> (i64, Option<String>) {
        let (fc, fl) = self.file_by_rel.get(rel).cloned().unwrap_or((0, None));
        let (tc, tl) = self.topic_by_key.get(tk).cloned().unwrap_or((0, None));
        let last = match (fl, tl) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        (fc.saturating_add(tc), last)
    }
}

pub fn compute_is_important(pinned: bool, mem_type: &str, topic_key: Option<&str>, usage_count: i64) -> bool {
    if pinned || usage_count > 0 {
        return true;
    }
    if matches!(mem_type.to_ascii_lowercase().as_str(), "decision" | "architecture" | "preference") {
        return true;
    }
    if let Some(tk) = topic_key
        && tk.to_ascii_lowercase().starts_with("global/")
    {
        return true;
    }
    false
}

fn load_usage_readonly(ctx: &Ctx) -> UsageIndex {
    match StateDb::open_readonly(&ctx.state_db_path()) {
        Ok(Some(db)) => match db.all_usage() {
            Ok(rows) => UsageIndex::from_rows(rows),
            Err(err) => {
                eprintln!("agy-memory mcp-ui: failed to read memory_usage: {err:#}");
                UsageIndex::default()
            }
        },
        Ok(None) => UsageIndex::default(),
        Err(err) => {
            eprintln!("agy-memory mcp-ui: failed to open state.db read-only: {err:#}");
            UsageIndex::default()
        }
    }
}

fn open_engram_readonly(db_path: &Path) -> Result<Option<(Connection, HashSet<String>)>> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open read-only {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_millis(ENGRAM_READ_TIMEOUT_MS))?;
    let _ = conn.execute_batch("PRAGMA query_only = ON;");
    let cols = table_columns(&conn, "observations")?;
    if !cols.contains("id") || !cols.contains("content") {
        return Ok(None);
    }
    Ok(Some((conn, cols)))
}

fn open_engram_readwrite(db_path: &Path) -> Result<(Connection, HashSet<String>)> {
    if !db_path.is_file() {
        bail!("Engram database does not exist at {}", db_path.display());
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open read-write {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_millis(ENGRAM_WRITE_TIMEOUT_MS))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    let cols = table_columns(&conn, "observations")?;
    if !cols.contains("id") || !cols.contains("content") {
        bail!("Engram database at {} does not have a valid `observations` table", db_path.display());
    }
    Ok((conn, cols))
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut cols = HashSet::new();
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    for name in stmt.query_map([], |r| r.get::<_, String>(1))? {
        cols.insert(name?.to_ascii_lowercase());
    }
    Ok(cols)
}

fn text_col(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Text(t) | ValueRef::Blob(t) => Some(String::from_utf8_lossy(t).into_owned()),
    })
}

fn int_col(r: &rusqlite::Row<'_>, idx: usize, default: i64) -> rusqlite::Result<i64> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => default,
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) => f as i64,
        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).trim().parse().unwrap_or(default),
    })
}

fn bool_col(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<bool> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => false,
        ValueRef::Integer(i) => i != 0,
        ValueRef::Real(f) => f != 0.0,
        ValueRef::Text(t) | ValueRef::Blob(t) => {
            let s = String::from_utf8_lossy(t);
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        }
    })
}

fn col_or_null(cols: &HashSet<String>, name: &str) -> String {
    if cols.contains(name) { name.to_string() } else { format!("NULL AS {name}") }
}

fn observation_meta_select_sql(cols: &HashSet<String>) -> String {
    format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM observations",
        col_or_null(cols, "title"),
        col_or_null(cols, "type"),
        col_or_null(cols, "project"),
        col_or_null(cols, "scope"),
        col_or_null(cols, "topic_key"),
        col_or_null(cols, "pinned"),
        col_or_null(cols, "created_at"),
        col_or_null(cols, "updated_at"),
        col_or_null(cols, "deleted_at"),
        col_or_null(cols, "revision_count"),
    )
}

fn observation_meta_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawObservationMeta> {
    let created_at = text_col(r, 7)?.unwrap_or_default();
    let updated_at = text_col(r, 8)?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| created_at.clone());
    Ok(RawObservationMeta {
        id: r.get(0)?,
        title: text_col(r, 1)?.unwrap_or_default(),
        mem_type: text_col(r, 2)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "observation".to_string()),
        project: text_col(r, 3)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "global".to_string()),
        scope: text_col(r, 4)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "project".to_string()),
        topic_key: text_col(r, 5)?.filter(|s| !s.trim().is_empty()),
        pinned: bool_col(r, 6)?,
        created_at,
        updated_at,
        deleted_at: text_col(r, 9)?.filter(|s| !s.trim().is_empty()),
        revision_count: int_col(r, 10, 1)?,
    })
}

fn load_observations_meta_from_conn(conn: &Connection, cols: &HashSet<String>) -> Result<Vec<RawObservationMeta>> {
    let sql = observation_meta_select_sql(cols);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], observation_meta_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_content_by_ids(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(out);
    }
    let placeholders = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT id, content FROM observations WHERE id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let params = rusqlite::params_from_iter(ids.iter().copied());
    let rows = stmt.query_map(params, |r| Ok((r.get::<_, i64>(0)?, text_col(r, 1)?.unwrap_or_default())))?;
    for row in rows {
        let (id, content) = row?;
        out.insert(id, content);
    }
    Ok(out)
}

fn observation_select_sql(cols: &HashSet<String>) -> String {
    format!(
        "SELECT id, {}, content, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM observations",
        col_or_null(cols, "title"),
        col_or_null(cols, "type"),
        col_or_null(cols, "project"),
        col_or_null(cols, "scope"),
        col_or_null(cols, "topic_key"),
        col_or_null(cols, "pinned"),
        col_or_null(cols, "created_at"),
        col_or_null(cols, "updated_at"),
        col_or_null(cols, "deleted_at"),
        col_or_null(cols, "revision_count"),
        col_or_null(cols, "duplicate_count"),
    )
}

fn observation_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawObservation> {
    let created_at = text_col(r, 8)?.unwrap_or_default();
    let updated_at = text_col(r, 9)?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| created_at.clone());
    Ok(RawObservation {
        id: r.get(0)?,
        title: text_col(r, 1)?.unwrap_or_default(),
        content: text_col(r, 2)?.unwrap_or_default(),
        mem_type: text_col(r, 3)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "observation".to_string()),
        project: text_col(r, 4)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "global".to_string()),
        scope: text_col(r, 5)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "project".to_string()),
        topic_key: text_col(r, 6)?.filter(|s| !s.trim().is_empty()),
        pinned: bool_col(r, 7)?,
        created_at,
        updated_at,
        deleted_at: text_col(r, 10)?.filter(|s| !s.trim().is_empty()),
        revision_count: int_col(r, 11, 1)?,
        duplicate_count: int_col(r, 12, 1)?,
    })
}

fn load_all_observations(ctx: &Ctx) -> Result<Vec<RawObservation>> {
    let Some((conn, cols)) = open_engram_readonly(&ctx.engram_db_path())? else {
        return Ok(Vec::new());
    };
    let sql = observation_select_sql(&cols);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], observation_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_observation_by_id(ctx: &Ctx, id: i64) -> Result<Option<RawObservation>> {
    let Some((conn, cols)) = open_engram_readonly(&ctx.engram_db_path())? else {
        return Ok(None);
    };
    let sql = format!("{} WHERE id = ?1", observation_select_sql(&cols));
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map([id], observation_from_row)?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

fn load_active_consolidated_topics(ctx: &Ctx, scope: &str) -> HashSet<String> {
    let Ok(Some((conn, cols))) = open_engram_readonly(&ctx.engram_db_path()) else {
        return HashSet::new();
    };
    if !cols.contains("topic_key") {
        return HashSet::new();
    }
    let deleted_filter = if cols.contains("deleted_at") {
        "AND deleted_at IS NULL"
    } else {
        ""
    };
    let prefix = format!("{CONSOLIDATED_TOPIC_PREFIX}{scope}/%");
    let sql = format!("SELECT topic_key FROM observations WHERE topic_key LIKE ?1 {deleted_filter}");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return HashSet::new();
    };
    let Ok(rows) = stmt.query_map([prefix], |r| r.get::<_, Option<String>>(0)) else {
        return HashSet::new();
    };
    rows.filter_map(|r| r.ok().flatten()).collect()
}

fn make_preview(content: &str) -> String {
    let mut out = String::with_capacity(content.len().min(PREVIEW_MAX_CHARS + 8));
    let mut count = 0usize;
    let mut in_ws = true;
    let mut truncated = false;
    for ch in content.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                in_ws = true;
            }
            continue;
        }
        if in_ws && count > 0 {
            if count >= PREVIEW_MAX_CHARS {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
        }
        if count >= PREVIEW_MAX_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
        in_ws = false;
    }
    if truncated {
        if out.chars().count() >= PREVIEW_MAX_CHARS {
            out.pop();
        }
        out.push('…');
    }
    out
}

fn now_sqlite_utc(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn discover_project_scopes(memory_root: &Path) -> Vec<String> {
    let projects_dir = memory_root.join("projects");
    let Ok(entries) = fs::read_dir(projects_dir) else {
        return Vec::new();
    };
    let mut scopes = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() && !ft.is_symlink() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                scopes.push(name);
            }
        }
    }
    scopes.sort();
    scopes
}

fn scope_dir_for(memory_root: &Path, scope: &str) -> Result<PathBuf> {
    if scope == "global" {
        return Ok(memory_root.join("global"));
    }
    validate_scope_segment(scope)?;
    Ok(memory_root.join("projects").join(scope))
}

fn scope_rel_prefix(scope: &str) -> String {
    if scope == "global" {
        "global".to_string()
    } else {
        format!("projects/{scope}")
    }
}

fn validate_scope_segment(scope: &str) -> Result<()> {
    if scope.is_empty()
        || scope == "."
        || scope == ".."
        || scope.contains('/')
        || scope.contains('\\')
        || scope.contains('\0')
        || scope.starts_with('.')
    {
        bail!("invalid scope name: {scope:?}");
    }
    Ok(())
}

fn read_summary_budget(memory_root: &Path, scope: &str, usage: &UsageIndex) -> SummaryBudgetItem {
    let (label, max_chars, max_tokens, rel_path, file_path) = if scope == "global" {
        (
            "Global 全局".to_string(),
            DEFAULT_GLOBAL_MAX_CHARS,
            DEFAULT_GLOBAL_MAX_TOKENS,
            "global/memory_summary.md".to_string(),
            memory_root.join("global/memory_summary.md"),
        )
    } else {
        (
            scope.to_string(),
            DEFAULT_PROJECT_MAX_CHARS,
            DEFAULT_PROJECT_MAX_TOKENS,
            format!("projects/{scope}/memory_summary.md"),
            memory_root.join("projects").join(scope).join("memory_summary.md"),
        )
    };
    let (injection_count, last_injected) = usage.file_usage(&rel_path);
    match fs::read_to_string(&file_path) {
        Ok(text) => {
            let chars = text.chars().count();
            let est_tokens = estimate_tokens(&text);
            let over_budget = chars > max_chars || est_tokens > max_tokens;
            let valid_v1 = validate_memory_summary(&text).is_ok();
            SummaryBudgetItem {
                scope: scope.to_string(),
                label,
                exists: true,
                chars,
                max_chars,
                est_tokens,
                max_tokens,
                over_budget,
                valid_v1,
                injection_count,
                last_injected,
            }
        }
        Err(_) => SummaryBudgetItem {
            scope: scope.to_string(),
            label,
            exists: false,
            chars: 0,
            max_chars,
            est_tokens: 0,
            max_tokens,
            over_budget: false,
            valid_v1: false,
            injection_count,
            last_injected,
        },
    }
}

fn count_rollout_md(scope_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(scope_dir.join("rollout_summaries")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
                && e.path().extension().is_some_and(|x| x == "md")
        })
        .count()
}

fn extract_rollout_created_at(content: &str, filename: &str, path: &Path) -> String {
    for line in content.lines().take(12) {
        if let Some(rest) = line.strip_prefix("updated_at:") {
            let v = rest.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    // Filenames follow `YYYY-MM-DD_<slug>-<hash4>.md`.
    if filename.len() >= 10 {
        let prefix = &filename[..10];
        let b = prefix.as_bytes();
        if b[4] == b'-'
            && b[7] == b'-'
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[5..7].iter().all(u8::is_ascii_digit)
            && b[8..10].iter().all(u8::is_ascii_digit)
        {
            return format!("{prefix}T00:00:00Z");
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| now_rfc3339(DateTime::<Utc>::from(t)))
        .unwrap_or_default()
}

/// Resolve a `consolidated/<scope>/<sanitized_stem>` topic key back to a rollout file if present.
fn find_paired_rollout(memory_root: &Path, topic_key_str: Option<&str>) -> Option<String> {
    let tk = topic_key_str?;
    let rest = tk.strip_prefix(CONSOLIDATED_TOPIC_PREFIX)?;
    let (scope, target_stem) = rest.split_once('/')?;
    if scope.is_empty() || target_stem.is_empty() || target_stem == "memory-summary" {
        return None;
    }
    let scope_dir = scope_dir_for(memory_root, scope).ok()?;
    let rollouts_dir = scope_dir.join("rollout_summaries");
    let entries = fs::read_dir(&rollouts_dir).ok()?;
    let prefix = scope_rel_prefix(scope);
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|x| x != "md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if topic_key(scope, stem) == tk {
            let filename = entry.file_name().to_string_lossy().to_string();
            return Some(format!("{prefix}/rollout_summaries/{filename}"));
        }
    }
    None
}

/// Strictly validate and resolve a relative Markdown path inside `memory_root`.
/// Rejects absolute paths, `..`, NUL bytes, non-`.md` files, and any symlink or
/// canonicalized path escaping `memory_root`.
fn resolve_safe_markdown_path(memory_root: &Path, rel_path: &str) -> Result<(String, PathBuf)> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\\') {
        bail!("invalid path: {rel_path:?}");
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        bail!("absolute paths are not allowed: {rel_path:?}");
    }
    let mut parts = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s.starts_with('.') {
                    bail!("hidden or empty path segment not allowed: {rel_path:?}");
                }
                parts.push(s.into_owned());
            }
            _ => bail!("path traversal or non-normal segment rejected: {rel_path:?}"),
        }
    }
    if parts.is_empty() || !trimmed.ends_with(".md") {
        bail!("only .md files inside memory root are allowed: {rel_path:?}");
    }
    if !matches!(parts[0].as_str(), "global" | "projects") {
        bail!("path must be under global/ or projects/: {rel_path:?}");
    }
    let normalized = parts.join("/");
    let canon_root = fs::canonicalize(memory_root)
        .with_context(|| format!("memory root does not exist: {}", memory_root.display()))?;

    // Check every intermediate component + leaf for symlinks BEFORE canonicalizing.
    let mut cur = memory_root.to_path_buf();
    for seg in &parts {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur)
            .with_context(|| format!("path does not exist: {normalized}"))?;
        if meta.file_type().is_symlink() {
            bail!("symlinks are not permitted inside memory root: {normalized}");
        }
    }
    let canon_target = fs::canonicalize(&cur)
        .with_context(|| format!("cannot resolve path: {normalized}"))?;
    if !canon_target.starts_with(&canon_root) {
        bail!("path escapes memory root: {normalized}");
    }
    if !canon_target.is_file() {
        bail!("path is not a regular file: {normalized}");
    }
    Ok((normalized, canon_target))
}

/// Verify a normalized relative path is specifically a file directly inside `rollout_summaries/`
/// and return `(scope, filename, stem)`.
fn parse_rollout_rel_path(normalized_rel: &str) -> Result<(String, String, String)> {
    let parts: Vec<&str> = normalized_rel.split('/').collect();
    let (scope, filename) = match parts.as_slice() {
        ["global", "rollout_summaries", file] => ("global".to_string(), (*file).to_string()),
        ["projects", repo_id, "rollout_summaries", file] => ((*repo_id).to_string(), (*file).to_string()),
        _ => bail!(
            "delete_rollout only permits files directly inside rollout_summaries/ (got {normalized_rel:?})"
        ),
    };
    let Some(stem) = filename.strip_suffix(".md").map(str::to_string) else {
        bail!("rollout file must end with .md: {normalized_rel:?}");
    };
    if stem.is_empty() {
        bail!("invalid rollout filename: {normalized_rel:?}");
    }
    Ok((scope, filename, stem))
}

fn read_baseline_info(memory_root: &Path) -> Option<BaselineInfo> {
    if !memory_root.join(".git").exists() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(memory_root)
        .args(["log", "-1", "--format=%H%x1f%h%x1f%cI%x1f%s"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    let mut parts = line.splitn(4, '\u{1f}');
    let sha = parts.next()?.trim().to_string();
    let short_sha = parts.next()?.trim().to_string();
    let date = parts.next()?.trim().to_string();
    let message = parts.next()?.trim().to_string();
    if sha.is_empty() {
        return None;
    }
    let dirty_files_count = compute_workspace_diff(memory_root)
        .map(|d| d.changes.len())
        .unwrap_or(0);
    Some(BaselineInfo {
        sha,
        short_sha,
        date,
        message,
        dirty_files_count,
    })
}

fn load_recent_runs(ctx: &Ctx, limit: usize) -> Vec<ConsolidationRunItem> {
    let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) else {
        return Vec::new();
    };
    db.recent_runs(limit)
        .unwrap_or_default()
        .into_iter()
        .map(|r| ConsolidationRunItem {
            run_id: r.run_id,
            started_at: r.started_at,
            finished_at: r.finished_at,
            repo_id: r.repo_id,
            status: r.status.unwrap_or_else(|| "finished".to_string()),
            duration_ms: r.duration_ms,
            sessions_processed: r.sessions_processed.unwrap_or(0),
            extracted_count: r.extracted_count,
            noop_count: r.noop_count,
            failed_count: r.failed_count,
            engram_synced: r.engram_synced.unwrap_or(0),
            commit_sha: r.commit_sha,
            error_message: r.error_message,
        })
        .collect()
}

// ------------------------------------------------------------- tool handlers

fn build_overview_from_meta(
    ctx: &Ctx,
    state: &StateSnapshot,
    observations: &[RawObservationMeta],
) -> OverviewData {
    let cfg_state = load_config_state(&ctx.config_path());
    let usage = &state.usage;

    let mut active_memories = 0usize;
    let mut deleted_memories = 0usize;
    let mut important_memories = 0usize;
    let mut project_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut type_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut recalled_candidates: Vec<TopRecalledItem> = Vec::new();

    for obs in observations {
        if obs.deleted_at.is_some() {
            deleted_memories += 1;
            continue;
        }
        active_memories += 1;
        let (usage_count, last_usage) = usage.engram_usage(obs.id);
        if compute_is_important(obs.pinned, &obs.mem_type, obs.topic_key.as_deref(), usage_count) {
            important_memories += 1;
        }
        *project_counts.entry(obs.project.clone()).or_insert(0) += 1;
        *type_counts.entry(obs.mem_type.clone()).or_insert(0) += 1;
        if usage_count > 0 {
            recalled_candidates.push(TopRecalledItem {
                id: obs.id,
                title: obs.title.clone(),
                project: obs.project.clone(),
                mem_type: obs.mem_type.clone(),
                usage_count,
                last_usage,
                pinned: obs.pinned,
            });
        }
    }

    let mut projects: Vec<ProjectSummary> = project_counts
        .into_iter()
        .map(|(name, active_count)| {
            let search_hits = usage
                .search_by_project_lower
                .get(&name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            ProjectSummary { name, active_count, search_hits }
        })
        .collect();
    projects.sort_by(|a, b| b.active_count.cmp(&a.active_count).then_with(|| a.name.cmp(&b.name)));

    let mut types: Vec<TypeSummary> = type_counts
        .into_iter()
        .map(|(name, count)| TypeSummary { name, count })
        .collect();
    types.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    recalled_candidates.sort_by(|a, b| {
        b.usage_count
            .cmp(&a.usage_count)
            .then_with(|| b.last_usage.cmp(&a.last_usage))
            .then_with(|| b.id.cmp(&a.id))
    });
    recalled_candidates.truncate(5);

    let mut summaries = vec![read_summary_budget(&ctx.memory_root, "global", usage)];
    for repo_id in discover_project_scopes(&ctx.memory_root) {
        summaries.push(read_summary_budget(&ctx.memory_root, &repo_id, usage));
    }

    let backlog_sessions = count_backlog_with_rows(ctx, &state.sessions, None, None, BACKLOG_WINDOW_DAYS);
    let last_consolidation = state.last_run.as_ref().map(|r| LastConsolidationInfo {
        finished_at: r.finished_at.clone(),
        commit_sha: r.commit_sha.clone(),
        sessions_processed: r.sessions_processed.unwrap_or(0),
    });

    OverviewData {
        active_memories,
        deleted_memories,
        important_memories,
        total_exact_recalls: usage.total_exact_recalls,
        total_search_hits: usage.total_search_hits,
        projects,
        types,
        top_recalled: recalled_candidates,
        summaries,
        backlog_sessions,
        auto_consolidate_enabled: cfg_state.effective.auto_consolidate.enabled,
        auto_model: cfg_state.effective.auto_consolidate.model,
        manual_model: cfg_state.effective.manual_consolidate.model,
        last_consolidation,
    }
}

fn list_memories_from_meta(
    conn: Option<&Connection>,
    usage: &UsageIndex,
    observations: &[RawObservationMeta],
    params: &ListMemoriesParams,
) -> Result<ListMemoriesResponse> {
    let project_filter = params
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let type_filter = params
        .mem_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut matched: Vec<(&RawObservationMeta, i64, Option<String>, bool)> = Vec::new();
    for obs in observations {
        let is_deleted = obs.deleted_at.is_some();
        if params.deleted_only != is_deleted {
            continue;
        }
        if let Some(ref pf) = project_filter
            && obs.project.to_ascii_lowercase() != *pf
        {
            continue;
        }
        if let Some(ref tf) = type_filter
            && obs.mem_type.to_ascii_lowercase() != *tf
        {
            continue;
        }
        let (usage_count, last_usage) = usage.engram_usage(obs.id);
        let is_important =
            compute_is_important(obs.pinned, &obs.mem_type, obs.topic_key.as_deref(), usage_count);
        if params.important_only && !is_important {
            continue;
        }
        matched.push((obs, usage_count, last_usage, is_important));
    }

    let sort_mode = params.sort_by.as_deref().unwrap_or("created").trim().to_ascii_lowercase();
    match sort_mode.as_str() {
        "usage" => matched.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
                .then_with(|| b.0.id.cmp(&a.0.id))
        }),
        "updated" => matched.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at).then_with(|| b.0.id.cmp(&a.0.id))),
        _ => matched.sort_by(|a, b| b.0.created_at.cmp(&a.0.created_at).then_with(|| b.0.id.cmp(&a.0.id))),
    }

    let total = matched.len();
    let limit = params.limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);
    let offset = params.offset.unwrap_or(0);
    let page: Vec<_> = matched.into_iter().skip(offset).take(limit).collect();

    let page_ids: Vec<i64> = page.iter().map(|(obs, _, _, _)| obs.id).collect();
    let contents = match conn {
        Some(c) => load_content_by_ids(c, &page_ids)?,
        None => HashMap::new(),
    };

    let items = page
        .into_iter()
        .map(|(obs, usage_count, last_usage, is_important)| {
            let preview = contents.get(&obs.id).map(|c| make_preview(c)).unwrap_or_default();
            MemoryListItem {
                id: obs.id,
                title: obs.title.clone(),
                preview,
                mem_type: obs.mem_type.clone(),
                project: obs.project.clone(),
                scope: obs.scope.clone(),
                topic_key: obs.topic_key.clone(),
                pinned: obs.pinned,
                created_at: obs.created_at.clone(),
                updated_at: obs.updated_at.clone(),
                deleted_at: obs.deleted_at.clone(),
                revision_count: obs.revision_count,
                usage_count,
                last_usage,
                is_important,
            }
        })
        .collect();

    Ok(ListMemoriesResponse { total, limit, offset, items })
}

/// Single-pass startup loader for `open_memory_dashboard`:
/// opens `state.db` and `engram.db` once each, computes overview KPIs from
/// metadata only, and fetches `content` only for the first page of rows.
pub fn get_dashboard_init(ctx: &Ctx) -> Result<(OverviewData, ListMemoriesResponse)> {
    let state = load_state_snapshot(ctx);
    let engram_conn = open_engram_readonly(&ctx.engram_db_path())?;
    let observations = match engram_conn.as_ref() {
        Some((conn, cols)) => load_observations_meta_from_conn(conn, cols)?,
        None => Vec::new(),
    };
    let overview = build_overview_from_meta(ctx, &state, &observations);
    let init_params = ListMemoriesParams {
        sort_by: Some("usage".to_string()),
        limit: Some(DEFAULT_DASHBOARD_INIT_LIMIT),
        offset: Some(0),
        ..Default::default()
    };
    let initial_memories = list_memories_from_meta(
        engram_conn.as_ref().map(|(c, _)| c),
        &state.usage,
        &observations,
        &init_params,
    )?;
    Ok((overview, initial_memories))
}

pub fn get_overview(ctx: &Ctx) -> Result<OverviewData> {
    let state = load_state_snapshot(ctx);
    let observations = match open_engram_readonly(&ctx.engram_db_path())? {
        Some((conn, cols)) => load_observations_meta_from_conn(&conn, &cols)?,
        None => Vec::new(),
    };
    Ok(build_overview_from_meta(ctx, &state, &observations))
}

const FTS_IMPORTANT_SCAN_LIMIT: usize = 10_000;
const SQL_IN_CHUNK_SIZE: usize = 500;

fn load_observations_meta_by_ids(conn: &Connection, cols: &HashSet<String>, ids: &[i64]) -> Result<Vec<RawObservationMeta>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = std::iter::repeat_n("?", chunk.len()).collect::<Vec<_>>().join(",");
        let sql = format!("{} WHERE id IN ({placeholders})", observation_meta_select_sql(cols));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().copied()), observation_meta_from_row)?;
        for row in rows {
            let obs = row?;
            by_id.insert(obs.id, obs);
        }
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

fn load_observations_by_ids(conn: &Connection, cols: &HashSet<String>, ids: &[i64]) -> Result<Vec<RawObservation>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(",");
    let sql = format!("{} WHERE id IN ({placeholders})", observation_select_sql(cols));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter().copied()), observation_from_row)?;
    let mut by_id = HashMap::with_capacity(ids.len());
    for row in rows {
        let obs = row?;
        by_id.insert(obs.id, obs);
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

fn validate_memory_type(raw: &str) -> Result<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty()
        || norm.len() > 40
        || !norm
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        bail!("invalid mem_type: {raw:?} (expected [a-z0-9_-], <= 40 chars)");
    }
    Ok(norm)
}

fn validate_memory_project(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 120 || trimmed.chars().any(char::is_control) {
        bail!("invalid project: must be a non-empty single-line string (<= 120 chars)");
    }
    Ok(trimmed.to_string())
}

fn validate_memory_scope(raw: Option<&str>) -> Result<Option<String>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = s.to_ascii_lowercase();
    if !matches!(lower.as_str(), "project" | "personal" | "global") {
        bail!("invalid scope: {s:?} (expected project, personal, or global)");
    }
    Ok(Some(lower))
}

fn validate_memory_topic_key(raw: Option<&str>) -> Result<String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    if s.len() > 200 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid topic_key: must be <= 200 chars without whitespace or control chars");
    }
    Ok(s.to_string())
}

fn engram_save_optional_topic(bin: &Path, data_dir: &Path, up: &EngramUpsert) -> Result<()> {
    if !up.topic_key.is_empty() {
        return engram_save(bin, data_dir, up);
    }
    const MAX_ARG_CONTENT_BYTES: usize = 100 * 1024;
    let mut body = up.content.clone();
    if body.len() > MAX_ARG_CONTENT_BYTES {
        let mut cut = MAX_ARG_CONTENT_BYTES;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
        body.push_str("\n…[truncated]");
    }
    let mut cmd = Command::new(bin);
    cmd.arg("save")
        .arg("--type")
        .arg(&up.obs_type)
        .arg("--project")
        .arg(&up.project);
    if let Some(sc) = &up.scope {
        cmd.arg("--scope").arg(sc);
    }
    cmd.arg("--").arg(&up.title).arg(&body);
    let output = cmd
        .env("ENGRAM_DATA_DIR", data_dir)
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .current_dir(data_dir.parent().filter(|p| p.is_dir()).unwrap_or(Path::new("/")))
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("spawn {}", bin.display()))?;
    if !output.status.success() {
        bail!(
            "engram save failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn require_engram_bin(ctx: &Ctx) -> Result<PathBuf> {
    ctx.engram_bin().ok_or_else(|| {
        anyhow!("未找到 engram 可执行文件（请检查 PATH 或 AGY_MEMORY_ENGRAM_BIN），拒绝绕过 Engram CLI 执行写操作")
    })
}

fn active_lease_from_row(row: RunRow) -> ActiveLeaseInfo {
    ActiveLeaseInfo {
        run_id: row.run_id,
        repo_id: row.repo_id,
        status: row.status.unwrap_or_else(|| "prepared".to_string()),
        started_at: row.started_at,
        lease_expires_at: row.lease_expires_at,
    }
}

fn effective_phase2_model_label(cfg: &ConfigData) -> String {
    if cfg.phase1.backend == BACKEND_GATEWAY {
        if !cfg.phase2.gateway_model.trim().is_empty() {
            return cfg.phase2.gateway_model.clone();
        }
        if !cfg.phase1.gateway_model.trim().is_empty() {
            return cfg.phase1.gateway_model.clone();
        }
    }
    cfg.manual_consolidate.model.clone()
}

pub fn list_memories(ctx: &Ctx, params: &ListMemoriesParams) -> Result<ListMemoriesResponse> {
    let usage = load_usage_readonly(ctx);
    let raw_query = params.query.as_deref().unwrap_or("").trim();
    let query_terms: Vec<String> = raw_query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    // Fast path when no free-text search term is supplied: scan metadata only,
    // sort/paginate, and fetch `content` solely for the visible page rows.
    if query_terms.is_empty() {
        let engram_conn = open_engram_readonly(&ctx.engram_db_path())?;
        let observations = match engram_conn.as_ref() {
            Some((conn, cols)) => load_observations_meta_from_conn(conn, cols)?,
            None => Vec::new(),
        };
        return list_memories_from_meta(
            engram_conn.as_ref().map(|(c, _)| c),
            &usage,
            &observations,
            params,
        );
    }

    let limit = params.limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, MAX_LIST_LIMIT);
    let offset = params.offset.unwrap_or(0);
    let project_arg = params.project.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let type_arg = params.mem_type.as_deref().map(str::trim).filter(|s| !s.is_empty());

    // FTS5 fast path: avoids loading all observation bodies into RAM.
    let db_path = ctx.engram_db_path();
    let Some(reader) = EngramReader::open(&db_path)? else {
        return Ok(ListMemoriesResponse {
            total: 0,
            limit,
            offset,
            items: Vec::new(),
        });
    };
    if params.important_only {
        // `search_fts` cannot evaluate `state.db` `usage_count > 0` importance, so
        // fetch matching IDs without `important_only`, filter metadata against `UsageIndex`,
        // and fetch bodies only for the visible page.
        if let Some((_, matched_ids)) = reader.search_fts(
            raw_query,
            project_arg,
            type_arg,
            false,
            params.deleted_only,
            FTS_IMPORTANT_SCAN_LIMIT,
            0,
        )? {
            let Some((conn, cols)) = open_engram_readonly(&db_path)? else {
                return Ok(ListMemoriesResponse { total: 0, limit, offset, items: Vec::new() });
            };
            let metas = load_observations_meta_by_ids(&conn, &cols, &matched_ids)?;
            let filtered: Vec<(RawObservationMeta, i64, Option<String>)> = metas
                .into_iter()
                .filter_map(|obs| {
                    let (usage_count, last_usage) = usage.engram_usage(obs.id);
                    compute_is_important(obs.pinned, &obs.mem_type, obs.topic_key.as_deref(), usage_count)
                        .then_some((obs, usage_count, last_usage))
                })
                .collect();
            let total = filtered.len();
            let page: Vec<_> = filtered.into_iter().skip(offset).take(limit).collect();
            let page_ids: Vec<i64> = page.iter().map(|(obs, _, _)| obs.id).collect();
            let contents = load_content_by_ids(&conn, &page_ids)?;
            let items = page
                .into_iter()
                .map(|(obs, usage_count, last_usage)| {
                    let preview = contents.get(&obs.id).map(|c| make_preview(c)).unwrap_or_default();
                    MemoryListItem {
                        id: obs.id,
                        title: obs.title,
                        preview,
                        mem_type: obs.mem_type,
                        project: obs.project,
                        scope: obs.scope,
                        topic_key: obs.topic_key,
                        pinned: obs.pinned,
                        created_at: obs.created_at,
                        updated_at: obs.updated_at,
                        deleted_at: obs.deleted_at,
                        revision_count: obs.revision_count,
                        usage_count,
                        last_usage,
                        is_important: true,
                    }
                })
                .collect();
            return Ok(ListMemoriesResponse { total, limit, offset, items });
        }
    } else if let Some((total, ids)) = reader.search_fts(
        raw_query,
        project_arg,
        type_arg,
        false,
        params.deleted_only,
        limit,
        offset,
    )? {
        let items = if ids.is_empty() {
            Vec::new()
        } else if let Some((conn, cols)) = open_engram_readonly(&db_path)? {
            load_observations_by_ids(&conn, &cols, &ids)?
                .into_iter()
                .map(|obs| {
                    let (usage_count, last_usage) = usage.engram_usage(obs.id);
                    let is_important = compute_is_important(
                        obs.pinned,
                        &obs.mem_type,
                        obs.topic_key.as_deref(),
                        usage_count,
                    );
                    let preview = make_preview(&obs.content);
                    MemoryListItem {
                        id: obs.id,
                        title: obs.title,
                        preview,
                        mem_type: obs.mem_type,
                        project: obs.project,
                        scope: obs.scope,
                        topic_key: obs.topic_key,
                        pinned: obs.pinned,
                        created_at: obs.created_at,
                        updated_at: obs.updated_at,
                        deleted_at: obs.deleted_at,
                        revision_count: obs.revision_count,
                        usage_count,
                        last_usage,
                        is_important,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        return Ok(ListMemoriesResponse { total, limit, offset, items });
    }

    // Fallback linear scan ONLY when `search_fts` returns `Ok(None)`
    // (missing `observations_fts`, `deleted_only`, or short trigram token).
    let observations = load_all_observations(ctx)?;
    let project_filter = project_arg.map(str::to_ascii_lowercase);
    let type_filter = type_arg.map(str::to_ascii_lowercase);

    let mut matched: Vec<(RawObservation, i64, Option<String>, bool)> = Vec::new();
    for obs in observations {
        let is_deleted = obs.deleted_at.is_some();
        if params.deleted_only != is_deleted {
            continue;
        }
        if let Some(ref pf) = project_filter
            && obs.project.to_ascii_lowercase() != *pf
        {
            continue;
        }
        if let Some(ref tf) = type_filter
            && obs.mem_type.to_ascii_lowercase() != *tf
        {
            continue;
        }
        let haystack = format!(
            "{}\n{}\n{}\n{}\n{}",
            obs.title.to_ascii_lowercase(),
            obs.content.to_ascii_lowercase(),
            obs.topic_key.as_deref().unwrap_or("").to_ascii_lowercase(),
            obs.project.to_ascii_lowercase(),
            obs.mem_type.to_ascii_lowercase(),
        );
        if !query_terms.iter().all(|term| haystack.contains(term)) {
            continue;
        }
        let (usage_count, last_usage) = usage.engram_usage(obs.id);
        let is_important =
            compute_is_important(obs.pinned, &obs.mem_type, obs.topic_key.as_deref(), usage_count);
        if params.important_only && !is_important {
            continue;
        }
        matched.push((obs, usage_count, last_usage, is_important));
    }

    let sort_mode = params.sort_by.as_deref().unwrap_or("created").trim().to_ascii_lowercase();
    match sort_mode.as_str() {
        "usage" => matched.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
                .then_with(|| b.0.id.cmp(&a.0.id))
        }),
        "updated" => matched.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at).then_with(|| b.0.id.cmp(&a.0.id))),
        _ => matched.sort_by(|a, b| b.0.created_at.cmp(&a.0.created_at).then_with(|| b.0.id.cmp(&a.0.id))),
    }

    let total = matched.len();
    let items = matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(obs, usage_count, last_usage, is_important)| {
            let preview = make_preview(&obs.content);
            MemoryListItem {
                id: obs.id,
                title: obs.title,
                preview,
                mem_type: obs.mem_type,
                project: obs.project,
                scope: obs.scope,
                topic_key: obs.topic_key,
                pinned: obs.pinned,
                created_at: obs.created_at,
                updated_at: obs.updated_at,
                deleted_at: obs.deleted_at,
                revision_count: obs.revision_count,
                usage_count,
                last_usage,
                is_important,
            }
        })
        .collect();

    Ok(ListMemoriesResponse { total, limit, offset, items })
}

pub fn get_memory_detail(ctx: &Ctx, id: i64) -> Result<MemoryDetailResponse> {
    let obs = load_observation_by_id(ctx, id)?
        .ok_or_else(|| anyhow!("memory #{id} not found"))?;
    let usage = load_usage_readonly(ctx);
    let (usage_count, last_usage) = usage.engram_usage(obs.id);
    let is_important =
        compute_is_important(obs.pinned, &obs.mem_type, obs.topic_key.as_deref(), usage_count);
    let paired_rollout_rel_path = find_paired_rollout(&ctx.memory_root, obs.topic_key.as_deref());

    Ok(MemoryDetailResponse {
        id: obs.id,
        title: obs.title,
        content: obs.content,
        mem_type: obs.mem_type,
        project: obs.project,
        scope: obs.scope,
        topic_key: obs.topic_key,
        pinned: obs.pinned,
        created_at: obs.created_at,
        updated_at: obs.updated_at,
        deleted_at: obs.deleted_at,
        revision_count: obs.revision_count,
        duplicate_count: obs.duplicate_count,
        usage_count,
        last_usage,
        is_important,
        paired_rollout_rel_path,
    })
}

pub fn mutate_memory(ctx: &Ctx, req: &MutateMemoryParams) -> Result<MutateMemoryResponse> {
    let action = req.action.trim();
    match action {
        "create" => {
            let raw_title = req.title.as_deref().unwrap_or("").trim();
            if raw_title.is_empty() || raw_title.len() > 200 || raw_title.chars().any(char::is_control) {
                bail!("title must be a non-empty single-line string (<= 200 chars)");
            }
            let title = redact_text(raw_title);
            let raw_content = req.content.as_deref().unwrap_or("");
            if raw_content.trim().is_empty() {
                bail!("content must be non-empty");
            }
            let content = redact_text(raw_content);
            let mem_type = validate_memory_type(req.mem_type.as_deref().unwrap_or("manual"))?;
            let project = validate_memory_project(req.project.as_deref().unwrap_or("global"))?;
            let scope = validate_memory_scope(req.scope.as_deref())?;
            let topic_key_str = validate_memory_topic_key(req.topic_key.as_deref())?;
            let bin = require_engram_bin(ctx)?;
            engram_save_optional_topic(
                &bin,
                &ctx.engram_data_dir,
                &EngramUpsert {
                    title: title.clone(),
                    content,
                    obs_type: mem_type,
                    project,
                    scope,
                    topic_key: topic_key_str,
                },
            )?;
            return Ok(MutateMemoryResponse {
                ok: true,
                affected: 1,
                action: action.to_string(),
                pinned_blocked_ids: None,
                forget_report: None,
                message: Some(format!("已创建记忆：{title}")),
            });
        }
        "update" => {
            let Some(&id) = req.ids.first() else {
                bail!("update requires one memory id");
            };
            let existing = load_observation_by_id(ctx, id)?
                .ok_or_else(|| anyhow!("memory #{id} not found"))?;
            let raw_title = req.title.as_deref().unwrap_or(&existing.title).trim();
            if raw_title.is_empty() || raw_title.len() > 200 || raw_title.chars().any(char::is_control) {
                bail!("title must be a non-empty single-line string (<= 200 chars)");
            }
            let title = redact_text(raw_title);
            let raw_content = req.content.as_deref().unwrap_or(&existing.content);
            if raw_content.trim().is_empty() {
                bail!("content must be non-empty");
            }
            let content = redact_text(raw_content);
            let mem_type = validate_memory_type(req.mem_type.as_deref().unwrap_or(&existing.mem_type))?;

            if let Some(existing_tk) = existing.topic_key.as_deref().filter(|s| !s.trim().is_empty()) {
                let bin = require_engram_bin(ctx)?;
                engram_save_optional_topic(
                    &bin,
                    &ctx.engram_data_dir,
                    &EngramUpsert {
                        title,
                        content,
                        obs_type: mem_type,
                        project: existing.project,
                        scope: (!existing.scope.trim().is_empty()).then_some(existing.scope),
                        topic_key: existing_tk.to_string(),
                    },
                )?;
            } else {
                let (mut conn, cols) = open_engram_readwrite(&ctx.engram_db_path())?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let now_sql = now_sqlite_utc(ctx.now);
                let mut assignments = vec!["content = ?1".to_string()];
                let mut args: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(content)];
                if cols.contains("title") {
                    args.push(rusqlite::types::Value::Text(title.clone()));
                    assignments.push(format!("title = ?{}", args.len()));
                }
                if cols.contains("type") {
                    args.push(rusqlite::types::Value::Text(mem_type));
                    assignments.push(format!("type = ?{}", args.len()));
                }
                if cols.contains("updated_at") {
                    args.push(rusqlite::types::Value::Text(now_sql));
                    assignments.push(format!("updated_at = ?{}", args.len()));
                }
                args.push(rusqlite::types::Value::Integer(id));
                let sql = format!("UPDATE observations SET {} WHERE id = ?{}", assignments.join(", "), args.len());
                let changed = tx.execute(&sql, rusqlite::params_from_iter(args.iter()))?;
                if changed == 0 {
                    bail!("memory #{id} not found");
                }
                tx.commit()?;
            }
            return Ok(MutateMemoryResponse {
                ok: true,
                affected: 1,
                action: action.to_string(),
                pinned_blocked_ids: None,
                forget_report: None,
                message: Some(format!("已更新记忆 #{id}")),
            });
        }
        "forget" => {
            let Some(&id) = req.ids.first() else {
                bail!("forget requires one memory id");
            };
            let report = crate::control::forget_by_engram_id(ctx, id, false)?;
            let ok = report.engram_errors.is_empty() || !report.deleted_engram_ids.is_empty();
            let message = if !report.engram_errors.is_empty() {
                format!(
                    "遗忘 #{id} 部分失败：{}（已清理 rollout {} 个，stage1 {} 条）",
                    report.engram_errors.join("; "),
                    report.deleted_rollouts.len(),
                    report.deleted_stage1
                )
            } else {
                format!(
                    "已彻底遗忘记忆 #{id}（Engram {} 条，rollout {} 份，stage1 {} 条，会话 {} 个）",
                    report.deleted_engram_ids.len(),
                    report.deleted_rollouts.len(),
                    report.deleted_stage1,
                    report.deleted_sessions
                )
            };
            return Ok(MutateMemoryResponse {
                ok,
                affected: report.deleted_engram_ids.len() + report.deleted_rollouts.len() + report.deleted_stage1,
                action: action.to_string(),
                pinned_blocked_ids: None,
                forget_report: Some(report),
                message: Some(message),
            });
        }
        "pin" | "unpin" | "soft_delete" | "batch_soft_delete" | "restore" | "hard_delete" => {}
        _ => bail!("unsupported ui_mutate_memory action: {action:?}"),
    }

    let mut ids: Vec<i64> = req.ids.clone();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(MutateMemoryResponse {
            ok: false,
            affected: 0,
            action: action.to_string(),
            pinned_blocked_ids: None,
            forget_report: None,
            message: Some("未指定任何记忆 ID".to_string()),
        });
    }

    if matches!(action, "soft_delete" | "batch_soft_delete" | "hard_delete") {
        let mut target_ids = Vec::with_capacity(ids.len());
        if let Some((conn, cols)) = open_engram_readonly(&ctx.engram_db_path())? {
            let has_pinned = cols.contains("pinned");
            let has_deleted = cols.contains("deleted_at");
            let mut blocked = Vec::new();
            let select_sql = format!(
                "SELECT {}, {} FROM observations WHERE id = ?1",
                if has_pinned { "COALESCE(pinned, 0)" } else { "0" },
                if has_deleted { "deleted_at" } else { "NULL" },
            );
            let mut stmt = conn.prepare(&select_sql)?;
            for &id in &ids {
                let mut rows = stmt.query([id])?;
                if let Some(row) = rows.next()? {
                    let is_pinned = bool_col(row, 0)?;
                    let is_deleted = text_col(row, 1)?.is_some_and(|s| !s.trim().is_empty());
                    if action != "hard_delete" && is_deleted {
                        continue;
                    }
                    if !req.force_pinned && is_pinned {
                        blocked.push(id);
                    }
                    target_ids.push(id);
                }
            }
            if !blocked.is_empty() {
                return Ok(MutateMemoryResponse {
                    ok: false,
                    affected: 0,
                    action: action.to_string(),
                    pinned_blocked_ids: Some(blocked.clone()),
                    forget_report: None,
                    message: Some(format!(
                        "包含 {} 条已置顶记忆 ({:?})，请先取消置顶或确认强制删除。",
                        blocked.len(),
                        blocked
                    )),
                });
            }
        } else {
            bail!("Engram database does not exist at {}", ctx.engram_db_path().display());
        }

        if target_ids.is_empty() {
            return Ok(MutateMemoryResponse {
                ok: true,
                affected: 0,
                action: action.to_string(),
                pinned_blocked_ids: None,
                forget_report: None,
                message: Some(format!("操作 {action} 已完成，影响 0 条记忆")),
            });
        }

        let bin = require_engram_bin(ctx)?;
        let hard = action == "hard_delete";
        let mut affected = 0usize;
        for id in target_ids {
            engram_delete(&bin, &ctx.engram_data_dir, id, hard)
                .with_context(|| format!("engram delete #{id} (hard={hard})"))?;
            affected += 1;
        }
        return Ok(MutateMemoryResponse {
            ok: true,
            affected,
            action: action.to_string(),
            pinned_blocked_ids: None,
            forget_report: None,
            message: Some(format!("操作 {action} 已完成，影响 {affected} 条记忆")),
        });
    }

    let (mut conn, cols) = open_engram_readwrite(&ctx.engram_db_path())?;
    let has_pinned = cols.contains("pinned");
    let has_deleted = cols.contains("deleted_at");
    let has_updated = cols.contains("updated_at");

    if matches!(action, "pin" | "unpin") && !has_pinned {
        bail!("observations table is missing required column `pinned`");
    }
    if action == "restore" && !has_deleted {
        bail!("observations table is missing required column `deleted_at`");
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now_sql = now_sqlite_utc(ctx.now);
    let mut affected = 0usize;
    match action {
        "pin" | "unpin" => {
            // Do NOT touch `updated_at` so pinning never triggers pointless re-ingestion.
            let val: i64 = if action == "pin" { 1 } else { 0 };
            let mut stmt = tx.prepare("UPDATE observations SET pinned = ?1 WHERE id = ?2")?;
            for &id in &ids {
                affected += stmt.execute(params![val, id])?;
            }
        }
        "restore" => {
            if has_updated {
                let mut stmt = tx.prepare(
                    "UPDATE observations SET deleted_at = NULL, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NOT NULL",
                )?;
                for &id in &ids {
                    affected += stmt.execute(params![&now_sql, id])?;
                }
            } else {
                let mut stmt =
                    tx.prepare("UPDATE observations SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL")?;
                for &id in &ids {
                    affected += stmt.execute(params![id])?;
                }
            }
        }
        _ => unreachable!(),
    }

    tx.commit()?;
    Ok(MutateMemoryResponse {
        ok: true,
        affected,
        action: action.to_string(),
        pinned_blocked_ids: None,
        forget_report: None,
        message: Some(format!("操作 {action} 已完成，影响 {affected} 条记忆")),
    })
}

pub fn get_handbooks(ctx: &Ctx, scope: Option<&str>) -> Result<HandbooksResponse> {
    let selected_scope = match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            if s != "global" {
                validate_scope_segment(s)?;
            }
            s.to_string()
        }
        None => "global".to_string(),
    };

    let usage = load_usage_readonly(ctx);

    let mut scope_names = vec!["global".to_string()];
    scope_names.extend(discover_project_scopes(&ctx.memory_root));

    let mut scopes = Vec::with_capacity(scope_names.len());
    for sc in &scope_names {
        let dir = scope_dir_for(&ctx.memory_root, sc)?;
        scopes.push(ScopeListItem {
            scope: sc.clone(),
            label: if sc == "global" { "Global 全局".to_string() } else { sc.clone() },
            has_summary: dir.join("memory_summary.md").is_file(),
            has_memory_md: dir.join("MEMORY.md").is_file(),
            rollout_count: count_rollout_md(&dir),
        });
    }

    let sel_dir = scope_dir_for(&ctx.memory_root, &selected_scope)?;
    let prefix = scope_rel_prefix(&selected_scope);
    let (max_chars, max_tokens) = if selected_scope == "global" {
        (DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS)
    } else {
        (DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS)
    };

    let summary_rel = format!("{prefix}/memory_summary.md");
    let (sum_usage, sum_last) = usage.file_usage(&summary_rel);
    let memory_summary = match fs::read_to_string(sel_dir.join("memory_summary.md")) {
        Ok(content) => {
            let chars = content.chars().count();
            let est_tokens = estimate_tokens(&content);
            let over_budget = chars > max_chars || est_tokens > max_tokens;
            let valid_v1 = validate_memory_summary(&content).is_ok();
            HandbookSummaryDoc {
                rel_path: summary_rel,
                exists: true,
                content,
                chars,
                max_chars,
                est_tokens,
                max_tokens,
                over_budget,
                valid_v1,
                usage_count: sum_usage,
                last_usage: sum_last,
            }
        }
        Err(_) => HandbookSummaryDoc {
            rel_path: summary_rel,
            exists: false,
            content: String::new(),
            chars: 0,
            max_chars,
            est_tokens: 0,
            max_tokens,
            over_budget: false,
            valid_v1: false,
            usage_count: sum_usage,
            last_usage: sum_last,
        },
    };

    let mem_rel = format!("{prefix}/MEMORY.md");
    let (mem_usage, mem_last) = usage.file_usage(&mem_rel);
    let max_bytes = if selected_scope == "global" {
        DEFAULT_GLOBAL_MEMORY_MAX_BYTES
    } else {
        DEFAULT_PROJECT_MEMORY_MAX_BYTES
    };
    let memory_md = match fs::read_to_string(sel_dir.join("MEMORY.md")) {
        Ok(content) => {
            let chars = content.chars().count();
            let over_budget = content.len() > max_bytes;
            let est_tokens = estimate_tokens(&content);
            HandbookMemoryDoc {
                rel_path: mem_rel,
                exists: true,
                content,
                chars,
                max_bytes,
                over_budget,
                est_tokens,
                usage_count: mem_usage,
                last_usage: mem_last,
            }
        }
        Err(_) => HandbookMemoryDoc {
            rel_path: mem_rel,
            exists: false,
            content: String::new(),
            chars: 0,
            max_bytes,
            over_budget: false,
            est_tokens: 0,
            usage_count: mem_usage,
            last_usage: mem_last,
        },
    };

    let active_topics = load_active_consolidated_topics(ctx, &selected_scope);
    let mut rollouts = Vec::new();
    if let Ok(entries) = fs::read_dir(sel_dir.join("rollout_summaries")) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_file() || ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "md") {
                continue;
            }
            let filename = entry.file_name().to_string_lossy().to_string();
            let rel_path = format!("{prefix}/rollout_summaries/{filename}");
            let content = fs::read_to_string(&path).unwrap_or_default();
            let size_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(content.len() as u64);
            let created_at = extract_rollout_created_at(&content, &filename, &path);
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let candidate_topic = topic_key(&selected_scope, stem);
            let (u_count, u_last) = usage.rollout_usage(&rel_path, &candidate_topic);
            let paired_engram_topic = active_topics.contains(&candidate_topic).then_some(candidate_topic);
            rollouts.push(RolloutListItem {
                rel_path,
                filename,
                created_at,
                size_bytes,
                usage_count: u_count,
                last_usage: u_last,
                paired_engram_topic,
            });
        }
    }
    rollouts.sort_by(|a, b| b.filename.cmp(&a.filename));

    let ad_hoc_notes: Vec<AdHocNoteItem> = list_ad_hoc_notes(&ctx.memory_root)
        .unwrap_or_default()
        .into_iter()
        .map(|n| AdHocNoteItem {
            filename: n.filename,
            created_at: n.created_at,
            size_bytes: n.size_bytes,
            content: n.content,
        })
        .collect();
    let ops = get_ops_status(ctx)?;
    let baseline = read_baseline_info(&ctx.memory_root);
    let runs = load_recent_runs(ctx, MAX_RUNS);

    Ok(HandbooksResponse {
        selected_scope,
        scopes,
        memory_summary,
        memory_md,
        rollouts,
        ad_hoc_notes,
        ops,
        baseline,
        runs,
    })
}

pub fn get_rollout_detail(ctx: &Ctx, rel_path: &str) -> Result<RolloutDetailResponse> {
    let (normalized, abs_path) = resolve_safe_markdown_path(&ctx.memory_root, rel_path)?;
    let content = fs::read_to_string(&abs_path)
        .with_context(|| format!("read {normalized}"))?;
    let size_bytes = fs::metadata(&abs_path).map(|m| m.len()).unwrap_or(content.len() as u64);
    let filename = abs_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| normalized.clone());
    let created_at = extract_rollout_created_at(&content, &filename, &abs_path);
    let usage = load_usage_readonly(ctx);
    let parsed_rollout = parse_rollout_rel_path(&normalized).ok();
    let (usage_count, last_usage) = if let Some((scope, _, stem)) = parsed_rollout.as_ref() {
        let tk = topic_key(scope, stem);
        usage.rollout_usage(&normalized, &tk)
    } else {
        usage.file_usage(&normalized)
    };

    let paired_engram_topic = parsed_rollout.and_then(|(scope, _, stem)| {
        let tk = topic_key(&scope, &stem);
        let active = load_active_consolidated_topics(ctx, &scope);
        active.contains(&tk).then_some(tk)
    });

    Ok(RolloutDetailResponse {
        rel_path: normalized,
        filename,
        content,
        created_at,
        size_bytes,
        usage_count,
        last_usage,
        paired_engram_topic,
    })
}

pub fn mutate_handbook(ctx: &Ctx, req: &MutateHandbookParams) -> Result<MutateHandbookResponse> {
    match req.action.trim() {
        "delete_rollout" => {
            let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?;
            let rel_path = req
                .rel_path
                .as_deref()
                .ok_or_else(|| anyhow!("delete_rollout requires `rel_path`"))?;
            let (normalized, abs_path) = resolve_safe_markdown_path(&ctx.memory_root, rel_path)?;
            let (scope, filename, stem) = parse_rollout_rel_path(&normalized)?;

            // Resolve paired Engram IDs and verify `engram` CLI availability BEFORE removing the rollout file.
            let mut engram_ids = Vec::new();
            let mut engram_bin = None;
            if req.also_soft_delete_engram && ctx.engram_db_path().is_file() {
                let tk = topic_key(&scope, &stem);
                if let Some((conn, cols)) = open_engram_readonly(&ctx.engram_db_path())?
                    && cols.contains("topic_key")
                {
                    let deleted_filter = if cols.contains("deleted_at") {
                        " AND deleted_at IS NULL"
                    } else {
                        ""
                    };
                    let sql = format!("SELECT id FROM observations WHERE topic_key = ?1{deleted_filter} ORDER BY id ASC");
                    let mut stmt = conn.prepare(&sql)?;
                    for row in stmt.query_map([&tk], |r| r.get::<_, i64>(0))? {
                        engram_ids.push(row?);
                    }
                }
                if !engram_ids.is_empty() {
                    engram_bin = Some(require_engram_bin(ctx)?);
                }
            }

            // Do NOT commit or reset git baseline here so the deletion stays visible in the
            // next Phase 2 `phase2_workspace_diff.md` and automatically cleans up stale references.
            fs::remove_file(&abs_path).with_context(|| format!("delete {normalized}"))?;

            let mut stage1_deleted = 0usize;
            if ctx.state_db_path().is_file()
                && let Ok(db) = StateDb::open_with_timeout(&ctx.state_db_path(), Duration::from_millis(ENGRAM_WRITE_TIMEOUT_MS))
            {
                stage1_deleted = db.delete_stage1_by_stem(&scope, &stem).unwrap_or(0);
            }

            let mut engram_soft_deleted = 0usize;
            if let Some(bin) = engram_bin {
                for id in engram_ids {
                    engram_delete(&bin, &ctx.engram_data_dir, id, false)
                        .with_context(|| format!("engram delete #{id} (hard=false)"))?;
                    engram_soft_deleted += 1;
                }
            }

            Ok(MutateHandbookResponse {
                ok: true,
                action: "delete_rollout".to_string(),
                commit_sha: None,
                engram_soft_deleted,
                stage1_deleted,
                message: format!("已删除 {filename}，下次整理时将自动清理手册中的关联引用"),
            })
        }
        "save_handbook" => {
            let scope = req
                .scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("save_handbook requires `scope`"))?;
            let file = req
                .file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("save_handbook requires `file`"))?;
            if !matches!(file, "MEMORY.md" | "memory_summary.md") {
                bail!("save_handbook only permits `MEMORY.md` or `memory_summary.md` (got {file:?})");
            }
            let raw_content = req
                .content
                .as_deref()
                .ok_or_else(|| anyhow!("save_handbook requires `content`"))?;
            let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?;
            let scope_dir = scope_dir_for(&ctx.memory_root, scope)?;
            let redacted = redact_text(raw_content);
            let budgets = TokenBudgets::default();
            if file == "memory_summary.md" {
                let (max_tokens, max_chars) = if scope == "global" {
                    (budgets.global_max_tokens, budgets.global_max_chars)
                } else {
                    (budgets.project_max_tokens, budgets.project_max_chars)
                };
                validate_memory_summary_strict(&redacted, max_tokens, max_chars)
                    .map_err(|e| anyhow!("{e}"))?;
            } else {
                let max_bytes = if scope == "global" {
                    DEFAULT_GLOBAL_MEMORY_MAX_BYTES
                } else {
                    DEFAULT_PROJECT_MEMORY_MAX_BYTES
                };
                validate_memory_handbook_strict(&redacted, max_bytes)
                    .map_err(|e| anyhow!("{e}"))?;
            }
            if let Ok(meta) = fs::symlink_metadata(&scope_dir)
                && meta.file_type().is_symlink()
            {
                bail!("refusing to write through symlinked scope dir: {scope}");
            }
            fs::create_dir_all(&scope_dir).with_context(|| format!("create {}", scope_dir.display()))?;
            let target = scope_dir.join(file);
            if let Ok(meta) = fs::symlink_metadata(&target)
                && meta.file_type().is_symlink()
            {
                bail!("refusing to overwrite symlink: {}", target.display());
            }
            let tmp_path = scope_dir.join(format!(".{file}.tmp"));
            {
                let mut f = fs::File::create(&tmp_path)
                    .with_context(|| format!("create {}", tmp_path.display()))?;
                f.write_all(redacted.as_bytes())
                    .with_context(|| format!("write {}", tmp_path.display()))?;
                f.sync_all()
                    .with_context(|| format!("sync {}", tmp_path.display()))?;
            }
            fs::rename(&tmp_path, &target)
                .with_context(|| format!("rename {} -> {}", tmp_path.display(), target.display()))?;

            // Intentionally leave git worktree dirty so next Phase 2 sees and preserves the manual edit.
            Ok(MutateHandbookResponse {
                ok: true,
                action: "save_handbook".to_string(),
                commit_sha: None,
                engram_soft_deleted: 0,
                stage1_deleted: 0,
                message: format!("已保存 {scope}/{file}（工作区保持脏状态以便下次整理保留人工修改）"),
            })
        }
        "add_note" => {
            let slug = req
                .slug
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("note");
            let content = req
                .content
                .as_deref()
                .ok_or_else(|| anyhow!("add_note requires `content`"))?;
            let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?;
            let note = add_ad_hoc_note(&ctx.memory_root, slug, content, ctx.now)
                .map_err(|e| anyhow!("{e}"))?;
            Ok(MutateHandbookResponse {
                ok: true,
                action: "add_note".to_string(),
                commit_sha: None,
                engram_soft_deleted: 0,
                stage1_deleted: 0,
                message: format!("已添加 Ad-hoc 笔记：{}", note.filename),
            })
        }
        "delete_note" => {
            let filename = req
                .filename
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("delete_note requires `filename`"))?;
            let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?;
            let removed = remove_ad_hoc_note(&ctx.memory_root, filename)
                .map_err(|e| anyhow!("{e}"))?;
            Ok(MutateHandbookResponse {
                ok: removed,
                action: "delete_note".to_string(),
                commit_sha: None,
                engram_soft_deleted: 0,
                stage1_deleted: 0,
                message: if removed {
                    format!("已删除 Ad-hoc 笔记：{filename}")
                } else {
                    format!("未找到 Ad-hoc 笔记：{filename}")
                },
            })
        }
        "reset_scope" => {
            let scope = req
                .scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("reset_scope requires `scope`"))?;
            let res = crate::control::reset_scope(ctx, scope)?;
            let commit_sha = res.get("commit_sha").and_then(Value::as_str).map(str::to_string);
            let engram_errors = res
                .get("engram_errors")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let message = if engram_errors > 0 {
                format!("已重置作用域 {scope}（有 {engram_errors} 条 Engram 清理告警）")
            } else {
                format!("已重置作用域 {scope}")
            };
            Ok(MutateHandbookResponse {
                ok: true,
                action: "reset_scope".to_string(),
                commit_sha,
                engram_soft_deleted: res
                    .get("deleted_engram_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0),
                stage1_deleted: res
                    .get("deleted_stage1")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                message,
            })
        }
        other => bail!("unsupported ui_mutate_handbook action: {other:?}"),
    }
}

pub fn get_ops_status(ctx: &Ctx) -> Result<OpsStatus> {
    let cfg_state = load_config_state(&ctx.config_path());
    let fallback_window = chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES);
    let (active_lease, failed_sessions) = match StateDb::open_readonly(&ctx.state_db_path())? {
        Some(db) => {
            let lease = db
                .active_workspace_lease(ctx.now, fallback_window)?
                .map(active_lease_from_row);
            let failed = db
                .list_failed_sessions(20)?
                .into_iter()
                .map(|s| FailedSessionItem {
                    conversation_id: s.conversation_id,
                    repo_id: s.repo_id,
                    fail_count: s.fail_count,
                    retry_after: s.retry_after,
                    last_error: s.last_error,
                })
                .collect();
            (lease, failed)
        }
        None => (None, Vec::new()),
    };
    let backlog_global = count_backlog_global(ctx, None, BACKLOG_WINDOW_DAYS);
    let ad_hoc_notes_count = list_ad_hoc_notes(&ctx.memory_root).map(|v| v.len()).unwrap_or(0);
    let phase1_backend = cfg_state.effective.phase1.backend.clone();
    let phase2_model = effective_phase2_model_label(&cfg_state.effective);
    let gateway_url = cfg_state.effective.phase1.gateway_url.clone();

    Ok(OpsStatus {
        active_lease,
        failed_sessions,
        backlog_global,
        phase1_backend,
        phase2_model,
        gateway_url,
        ad_hoc_notes_count,
    })
}

pub fn trigger_consolidate(ctx: &Ctx) -> Result<TriggerConsolidateResult> {
    let cfg_state = load_config_state(&ctx.config_path());
    if cfg_state.effective.phase1.backend != BACKEND_GATEWAY {
        return Ok(TriggerConsolidateResult {
            ok: false,
            started: false,
            pid: None,
            active_lease: None,
            message: "当前处于 native 模式，请在聊天中使用 /consolidate-memory，或在配置页切换 Phase 1 为 gateway 模式后再一键整理。".to_string(),
        });
    }
    let fallback_window = chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES);
    if let Some(db) = StateDb::open_readonly(&ctx.state_db_path())?
        && let Some(lease) = db.active_workspace_lease(ctx.now, fallback_window)?
    {
        let info = active_lease_from_row(lease);
        return Ok(TriggerConsolidateResult {
            ok: false,
            started: false,
            pid: None,
            active_lease: Some(info.clone()),
            message: format!("已有整理任务正在运行 ({})，请等待完成或先释放租约。", info.run_id),
        });
    }
    let exe = std::env::current_exe().context("resolve current executable")?;
    let child = Command::new(exe)
        .args(["consolidate", "auto"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn detached consolidate auto")?;
    let pid = child.id();
    Ok(TriggerConsolidateResult {
        ok: true,
        started: true,
        pid: Some(pid),
        active_lease: None,
        message: format!("已在后台启动全量整理任务 (pid={pid})"),
    })
}

pub fn release_lease(ctx: &Ctx, run_id: &str) -> Result<Value> {
    crate::consolidate::fail(ctx, run_id, "released via UI")
}

pub fn check_update(
    ctx: &Ctx,
    channel: Option<&str>,
    include_engram: bool,
) -> Result<crate::updater::UpdateCheckResult> {
    crate::updater::check_updates(ctx, channel, include_engram)
}

pub fn apply_update(
    ctx: &Ctx,
    target: &str,
    channel: Option<&str>,
    force: bool,
) -> Result<crate::updater::UpdateApplyResult> {
    match target.trim().to_ascii_lowercase().as_str() {
        "engram" => crate::updater::apply_engram_update(ctx, force),
        "agy_memory" | "agy-memory" | "self" | "" => {
            crate::updater::apply_agy_memory_update(ctx, channel, force)
        }
        other => bail!("unsupported update target: {other:?}"),
    }
}

pub fn get_config(ctx: &Ctx) -> ConfigState {
    load_config_state(&ctx.config_path())
}

pub fn fetch_gateway_models(
    ctx: &Ctx,
    gateway_url: Option<&str>,
    gateway_api_key_env: Option<&str>,
) -> crate::gateway::GatewayProbeResult {
    let url = gateway_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.phase1.gateway_url);
    let key_env = gateway_api_key_env
        .map(str::trim)
        .filter(|s| !s.is_empty());
    crate::gateway::probe_gateway(url, key_env)
}

pub fn save_config(ctx: &Ctx, data: &ConfigData) -> Result<Value> {
    save_config_data(&ctx.memory_root, data)?;
    let state = load_config_state(&ctx.config_path());
    Ok(json!({
        "config": state.config,
        "effective": state.effective,
        "env_overrides": state.env_overrides,
        "config_path": state.config_path,
        "model_presets": state.model_presets,
        "saved": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_engram_with_fts(path: &Path) -> Connection {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, project TEXT NOT NULL, directory TEXT NOT NULL);
             INSERT INTO sessions VALUES ('s1', 'demo-repo', '/ws/demo-repo');
             CREATE TABLE observations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                tool_name TEXT,
                project TEXT,
                scope TEXT NOT NULL DEFAULT 'project',
                topic_key TEXT,
                revision_count INTEGER NOT NULL DEFAULT 1,
                duplicate_count INTEGER NOT NULL DEFAULT 1,
                pinned BOOLEAN NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                deleted_at TEXT
             );
             CREATE VIRTUAL TABLE observations_fts USING fts5(
                title, content, tool_name, type, project, topic_key,
                -- Omit `remove_diacritics 1` (SQLite 3.45+) so mock-engram's system Python sqlite3
                -- works on older runners such as Ubuntu 22.04 (SQLite 3.37).
                tokenize='trigram',
                content='observations',
                content_rowid='id'
             );
             CREATE TRIGGER obs_fts_insert AFTER INSERT ON observations
                WHEN new.deleted_at IS NULL BEGIN
                    INSERT INTO observations_fts(rowid, title, content, tool_name, type, project, topic_key)
                    VALUES (new.id, new.title, new.content, new.tool_name, new.type, new.project, new.topic_key);
                END;
             CREATE TRIGGER obs_fts_delete BEFORE DELETE ON observations
                WHEN old.deleted_at IS NULL BEGIN
                    DELETE FROM observations_fts WHERE rowid = old.id;
                END;
             CREATE TRIGGER obs_fts_update BEFORE UPDATE ON observations
                WHEN old.deleted_at IS NULL BEGIN
                    DELETE FROM observations_fts WHERE rowid = old.id;
                END;
             CREATE TRIGGER obs_fts_update_insert AFTER UPDATE ON observations
                WHEN new.deleted_at IS NULL BEGIN
                    INSERT INTO observations_fts(rowid, title, content, tool_name, type, project, topic_key)
                    VALUES (new.id, new.title, new.content, new.tool_name, new.type, new.project, new.topic_key);
                END;",
        )
        .unwrap();
        conn
    }

    fn write_mock_engram_bin(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("mock-engram");
        let script = r#"#!/usr/bin/env python3
import os, sqlite3, sys
from datetime import datetime, timezone

db = os.path.join(os.environ["ENGRAM_DATA_DIR"], "engram.db")
os.makedirs(os.path.dirname(db), exist_ok=True)
conn = sqlite3.connect(db)
args = sys.argv[1:]
now = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")
cmd = args[0] if args else ""

if cmd == "delete":
    obs_id = int(args[1])
    hard = "--hard" in args[2:]
    if hard:
        conn.execute("DELETE FROM observations WHERE id = ?", (obs_id,))
    else:
        conn.execute("UPDATE observations SET deleted_at = ?, updated_at = ? WHERE id = ?", (now, now, obs_id))
    conn.commit()
elif cmd == "save":
    obs_type, project, scope, topic = "manual", "global", "project", None
    pos = []
    i = 1
    while i < len(args):
        if args[i] == "--":
            pos.extend(args[i + 1:])
            break
        elif args[i] == "--type": obs_type = args[i + 1]; i += 2
        elif args[i] == "--project": project = args[i + 1]; i += 2
        elif args[i] == "--scope": scope = args[i + 1]; i += 2
        elif args[i] == "--topic": topic = args[i + 1]; i += 2
        else:
            pos.append(args[i])
            i += 1
    title, content = pos[0], pos[1]
    if topic:
        row = conn.execute("SELECT id FROM observations WHERE topic_key = ? AND deleted_at IS NULL", (topic,)).fetchone()
        if row:
            conn.execute(
                "UPDATE observations SET title=?, content=?, type=?, project=?, scope=?, revision_count=revision_count+1, updated_at=? WHERE id=?",
                (title, content, obs_type, project, scope, now, row[0]),
            )
            conn.commit()
            sys.exit(0)
    conn.execute(
        "INSERT INTO observations (session_id, type, title, content, project, scope, topic_key, created_at, updated_at) VALUES ('s1',?,?,?,?,?,?,?,?)",
        (obs_type, title, content, project, scope, topic, now, now),
    )
    conn.commit()
else:
    sys.stderr.write(f"unknown cmd: {cmd}\n")
    sys.exit(2)
"#;
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn memory_lifecycle_pinned_guard_and_fts5_integrity() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let conn = create_engram_with_fts(&ctx.engram_db_path());
        conn.execute_batch(
            "INSERT INTO observations (session_id, type, title, content, project, scope, topic_key, pinned, created_at, updated_at) VALUES
             ('s1', 'decision', 'ADR 001 RingBuffer', 'Ring buffer design decision', 'demo-repo', 'project', 'adr/ring-buffer', 0, '2026-12-20 10:00:00', '2026-12-20 10:00:00'),
             ('s1', 'bugfix', 'Fix CUDA stream', 'Fixed stream hol blocking', 'demo-repo', 'project', NULL, 0, '2026-12-21 10:00:00', '2026-12-22 10:00:00'),
             ('s1', 'summary', 'Global pref', 'Always reply in Chinese', 'global', 'personal', 'global/language', 0, '2026-12-22 10:00:00', '2026-12-22 10:00:00');",
        )
        .unwrap();
        drop(conn);

        // Missing engram binary must refuse soft_delete / hard_delete / create cleanly.
        ctx.engram_bin_override = Some(tmp.path().join("nonexistent-engram"));
        assert!(
            mutate_memory(
                &ctx,
                &MutateMemoryParams { action: "soft_delete".into(), ids: vec![2], ..Default::default() },
            )
            .is_err()
        );
        assert!(
            mutate_memory(
                &ctx,
                &MutateMemoryParams {
                    action: "create".into(),
                    title: Some("New mem".into()),
                    content: Some("Body".into()),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // Wire mock engram CLI.
        ctx.engram_bin_override = Some(write_mock_engram_bin(tmp.path()));

        // Record usage for id=2 and search hits.
        let sdb = StateDb::open(&ctx.state_db_path()).unwrap();
        sdb.record_usage("engram:2", "engram", Some("demo-repo"), ctx.now).unwrap();
        sdb.record_usage("engram:2", "engram", Some("demo-repo"), ctx.now).unwrap();
        sdb.record_usage("engram:mem_search:demo-repo", "engram", Some("demo-repo"), ctx.now).unwrap();
        drop(sdb);

        // Overview counts and joins.
        let ov = get_overview(&ctx).unwrap();
        assert_eq!(ov.active_memories, 3);
        assert_eq!(ov.deleted_memories, 0);
        assert_eq!(ov.important_memories, 3); // decision + usage_count>0 + global/ topic
        assert_eq!(ov.total_exact_recalls, 2);
        assert_eq!(ov.total_search_hits, 1);
        assert_eq!(ov.top_recalled.len(), 1);
        assert_eq!(ov.top_recalled[0].id, 2);
        assert_eq!(ov.top_recalled[0].usage_count, 2);

        // FTS5 query path finds RingBuffer and short trigram falls back to linear scan.
        let fts_res = list_memories(
            &ctx,
            &ListMemoriesParams {
                query: Some("RingBuffer".into()),
                project: Some("demo-repo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fts_res.total, 1);
        assert_eq!(fts_res.items[0].id, 1);
        // FTS5 + `important_only: true` must retain id=2 (bugfix, unpinned, no global/ topic,
        // important solely via `state.db` `usage_count > 0`).
        let fts_imp_usage = list_memories(
            &ctx,
            &ListMemoriesParams {
                query: Some("CUDA stream".into()),
                important_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fts_imp_usage.total, 1);
        assert_eq!(fts_imp_usage.items[0].id, 2);
        assert!(fts_imp_usage.items[0].is_important);
        assert_eq!(fts_imp_usage.items[0].usage_count, 2);
        let fallback_res = list_memories(
            &ctx,
            &ListMemoriesParams { query: Some("hi".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(fallback_res.total, 1, "2-char trigram query must fall back to linear scan (matches Chinese)");
        assert_eq!(fallback_res.items[0].id, 3);

        // Single-pass dashboard init matches get_overview + default list_memories.
        let (init_ov, init_list) = get_dashboard_init(&ctx).unwrap();
        assert_eq!(init_ov.active_memories, ov.active_memories);
        assert_eq!(init_ov.total_exact_recalls, ov.total_exact_recalls);
        assert_eq!(init_list.total, 3);
        assert_eq!(init_list.limit, DEFAULT_DASHBOARD_INIT_LIMIT);
        assert_eq!(init_list.items[0].id, 2);
        assert_eq!(init_list.items[0].usage_count, 2);
        assert!(init_list.items[0].preview.contains("stream hol blocking"));

        // Pin id=1 WITHOUT modifying `updated_at`.
        let before_pin = get_memory_detail(&ctx, 1).unwrap().updated_at;
        let r_pin = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "pin".into(), ids: vec![1], ..Default::default() },
        )
        .unwrap();
        assert!(r_pin.ok);
        assert_eq!(r_pin.affected, 1);
        let after_pin = get_memory_detail(&ctx, 1).unwrap();
        assert!(after_pin.pinned);
        assert_eq!(after_pin.updated_at, before_pin, "pin must not modify updated_at");

        // Unforced soft_delete blocked by pinned guard!
        let r_blocked = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "soft_delete".into(), ids: vec![1, 2], ..Default::default() },
        )
        .unwrap();
        assert!(!r_blocked.ok);
        assert_eq!(r_blocked.affected, 0);
        assert_eq!(r_blocked.pinned_blocked_ids, Some(vec![1]));

        // Verify id=2 was NOT mutated either (atomic refusal).
        let active_after_block = list_memories(&ctx, &ListMemoriesParams::default()).unwrap();
        assert_eq!(active_after_block.total, 3);

        // Force soft_delete id=1 via engram CLI -> disappears from active & FTS5, appears in recycle bin.
        let r_force = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "soft_delete".into(), ids: vec![1], force_pinned: true, ..Default::default() },
        )
        .unwrap();
        assert!(r_force.ok);
        assert_eq!(r_force.affected, 1);

        let fts_hits: i64 = Connection::open(ctx.engram_db_path())
            .unwrap()
            .query_row("SELECT COUNT(*) FROM observations_fts WHERE observations_fts MATCH '\"RingBuffer\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_hits, 0, "soft-deleted observation must be removed from FTS5");

        let bin = list_memories(
            &ctx,
            &ListMemoriesParams { deleted_only: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(bin.total, 1);
        assert_eq!(bin.items[0].id, 1);

        // Restore id=1 -> back in active & FTS5.
        let r_restore = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "restore".into(), ids: vec![1], ..Default::default() },
        )
        .unwrap();
        assert!(r_restore.ok);
        assert_eq!(r_restore.affected, 1);

        let fts_hits_after_restore: i64 = Connection::open(ctx.engram_db_path())
            .unwrap()
            .query_row("SELECT COUNT(*) FROM observations_fts WHERE observations_fts MATCH '\"RingBuffer\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_hits_after_restore, 1, "restored observation must reappear in FTS5");

        // Create (without topic_key) + update (without topic_key) + update (with topic_key via CLI).
        let r_create = mutate_memory(
            &ctx,
            &MutateMemoryParams {
                action: "create".into(),
                title: Some("Manual note".into()),
                content: Some("Body sk-abcdefghijklmnopqrstuvwxyz123456".into()),
                mem_type: Some("manual".into()),
                project: Some("demo-repo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_create.ok);
        let created = list_memories(
            &ctx,
            &ListMemoriesParams { query: Some("Manual note".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(created.total, 1);
        let created_id = created.items[0].id;
        assert!(!created.items[0].preview.contains("sk-abcdefghijklmnopqrstuvwxyz"));

        let r_upd_sql = mutate_memory(
            &ctx,
            &MutateMemoryParams {
                action: "update".into(),
                ids: vec![created_id],
                title: Some("Manual note v2".into()),
                content: Some("Updated body".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_upd_sql.ok);
        assert_eq!(get_memory_detail(&ctx, created_id).unwrap().title, "Manual note v2");

        let r_upd_cli = mutate_memory(
            &ctx,
            &MutateMemoryParams {
                action: "update".into(),
                ids: vec![1],
                content: Some("Ring buffer updated via CLI".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_upd_cli.ok);
        assert_eq!(get_memory_detail(&ctx, 1).unwrap().revision_count, 2);

        // Hard delete id=1 (force_pinned since still pinned) + check FTS5 integrity.
        let r_hard = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "hard_delete".into(), ids: vec![1], force_pinned: true, ..Default::default() },
        )
        .unwrap();
        assert!(r_hard.ok);
        assert_eq!(r_hard.affected, 1);

        // Forget id=created_id cross-store.
        let r_forget = mutate_memory(
            &ctx,
            &MutateMemoryParams { action: "forget".into(), ids: vec![created_id], ..Default::default() },
        )
        .unwrap();
        assert!(r_forget.ok);
        assert!(get_memory_detail(&ctx, created_id).is_err());

        let check_conn = Connection::open(ctx.engram_db_path()).unwrap();
        check_conn
            .execute("INSERT INTO observations_fts(observations_fts) VALUES('integrity-check')", [])
            .unwrap();
        let fts_after_hard: i64 = check_conn
            .query_row("SELECT COUNT(*) FROM observations_fts WHERE observations_fts MATCH '\"RingBuffer\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_after_hard, 0);
    }

    #[test]
    fn usage_index_merges_topic_rows_and_paired_rollout_preserves_hash4() {
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        ctx.memory_paths().ensure_root_layout().unwrap();

        let stem = "2026-12-23_Demo__Rollout-Ab3Z";
        let rel = format!("global/rollout_summaries/{stem}.md");
        fs::write(ctx.memory_root.join(&rel), "thread_id: t1\nupdated_at: 2026-12-23T08:00:00Z\n\nBody\n").unwrap();
        let tk = topic_key("global", stem);
        assert!(tk.ends_with("-Ab3Z"), "tk={tk}");
        assert_eq!(find_paired_rollout(&ctx.memory_root, Some(&tk)).as_deref(), Some(rel.as_str()));
        // Legacy lowercased hash4 must NOT match after clean cutover.
        let legacy_lower = tk.replace("-Ab3Z", "-ab3z");
        assert_eq!(find_paired_rollout(&ctx.memory_root, Some(&legacy_lower)), None);

        // Merge file:* + topic:* usage without double-counting total_exact_recalls.
        let sdb = StateDb::open(&ctx.state_db_path()).unwrap();
        sdb.record_usage(&format!("file:{rel}"), "file", Some("global"), ctx.now).unwrap();
        sdb.record_usage(&format!("topic:{tk}"), "topic", Some("global"), ctx.now).unwrap();
        sdb.record_usage(&format!("topic:{tk}"), "topic", Some("global"), ctx.now).unwrap();
        sdb.record_usage("engram:42", "engram", Some("global"), ctx.now).unwrap();
        drop(sdb);

        let hb = get_handbooks(&ctx, Some("global")).unwrap();
        assert_eq!(hb.rollouts.len(), 1);
        assert_eq!(hb.rollouts[0].usage_count, 3);
        let det = get_rollout_detail(&ctx, &rel).unwrap();
        assert_eq!(det.usage_count, 3);
        let ov = get_overview(&ctx).unwrap();
        assert_eq!(ov.total_exact_recalls, 2, "must count file:+engram: without double-counting topic:");
    }

    #[test]
    fn save_handbook_notes_ops_lease_and_phase2_config_roundtrip() {
        use codex_memory_core::workspace::{commit_baseline, ensure_git_repo};
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        ctx.memory_paths().ensure_root_layout().unwrap();
        ensure_git_repo(&ctx.memory_root).unwrap();

        let valid_summary = "v1\n## User preferences & facts\n- Chinese\n## Active projects & decisions\n- None\n## Reusable solutions & pitfalls\n- None\n## Memory index\n- None\n";
        fs::write(ctx.global_dir().join("memory_summary.md"), valid_summary).unwrap();
        fs::write(ctx.global_dir().join("MEMORY.md"), "# Global\n- Fact A\n").unwrap();
        commit_baseline(&ctx.memory_root, "seed").unwrap();

        // Strict validation rejects malformed summary and oversized MEMORY.md.
        assert!(
            mutate_handbook(
                &ctx,
                &MutateHandbookParams {
                    action: "save_handbook".into(),
                    scope: Some("global".into()),
                    file: Some("memory_summary.md".into()),
                    content: Some("missing v1 header".into()),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            mutate_handbook(
                &ctx,
                &MutateHandbookParams {
                    action: "save_handbook".into(),
                    scope: Some("global".into()),
                    file: Some("MEMORY.md".into()),
                    content: Some("x".repeat(DEFAULT_GLOBAL_MEMORY_MAX_BYTES + 1)),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // Valid save leaves git worktree dirty and redacts secrets.
        let saved = mutate_handbook(
            &ctx,
            &MutateHandbookParams {
                action: "save_handbook".into(),
                scope: Some("global".into()),
                file: Some("MEMORY.md".into()),
                content: Some("# Global\n- Edited sk-abcdefghijklmnopqrstuvwxyz123456\n".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(saved.ok);
        let hb = get_handbooks(&ctx, Some("global")).unwrap();
        assert_eq!(hb.memory_md.max_bytes, DEFAULT_GLOBAL_MEMORY_MAX_BYTES);
        assert!(!hb.memory_md.over_budget);
        assert!(!hb.memory_md.content.contains("sk-abcdefghijklmnopqrstuvwxyz"));
        assert_eq!(hb.baseline.unwrap().dirty_files_count, 1);

        // Ad-hoc notes add / list / delete.
        let added = mutate_handbook(
            &ctx,
            &MutateHandbookParams {
                action: "add_note".into(),
                slug: Some("pref-lang".into()),
                content: Some("Always respond concisely in Chinese.".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(added.ok);
        let hb_notes = get_handbooks(&ctx, Some("global")).unwrap();
        assert_eq!(hb_notes.ad_hoc_notes.len(), 1);
        assert_eq!(hb_notes.ops.ad_hoc_notes_count, 1);
        let note_file = hb_notes.ad_hoc_notes[0].filename.clone();
        let removed = mutate_handbook(
            &ctx,
            &MutateHandbookParams {
                action: "delete_note".into(),
                filename: Some(note_file),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(removed.ok);
        assert!(get_handbooks(&ctx, Some("global")).unwrap().ad_hoc_notes.is_empty());

        // Ops status reports active lease + failed session, and release_lease frees it.
        let sdb = StateDb::open(&ctx.state_db_path()).unwrap();
        sdb.start_run("run-ui-lease", "global", &ctx.staging_root().join("run-ui-lease"), ctx.now).unwrap();
        sdb.mark_session_failed("conv-fail-1", "/tmp/s", Some("demo"), "run-prev", "timeout", 3600, None, ctx.now).unwrap();
        drop(sdb);

        let ops = get_ops_status(&ctx).unwrap();
        assert_eq!(ops.active_lease.as_ref().map(|l| l.run_id.as_str()), Some("run-ui-lease"));
        assert_eq!(ops.failed_sessions.len(), 1);
        assert_eq!(ops.failed_sessions[0].conversation_id, "conv-fail-1");

        release_lease(&ctx, "run-ui-lease").unwrap();
        assert!(get_ops_status(&ctx).unwrap().active_lease.is_none());

        // Config round-trip for phase2 + auto_consolidate.cooldown_minutes.
        let mut cfg = ConfigData::default();
        cfg.auto_consolidate.cooldown_minutes = 120;
        cfg.phase2.gateway_model = "gpt-5.4-mini".into();
        cfg.phase2.disable_thinking = true;
        cfg.phase2.reasoning_effort = "high".into();
        let saved_cfg = save_config(&ctx, &cfg).unwrap();
        assert_eq!(saved_cfg["effective"]["auto_consolidate"]["cooldown_minutes"], 120);
        assert_eq!(saved_cfg["effective"]["phase2"]["gateway_model"], "gpt-5.4-mini");
        assert_eq!(saved_cfg["effective"]["phase2"]["disable_thinking"], true);
        assert_eq!(saved_cfg["effective"]["phase2"]["reasoning_effort"], "high");
        let loaded = get_config(&ctx);
        assert_eq!(loaded.config.auto_consolidate.cooldown_minutes, 120);
        assert_eq!(loaded.config.phase2, cfg.phase2);
    }

    #[test]
    fn handbook_path_traversal_rollout_delete_leaves_dirty_diff_and_returns_audit_runs() {
        use codex_memory_core::workspace::{commit_baseline, ensure_git_repo};
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        ctx.engram_bin_override = Some(write_mock_engram_bin(tmp.path()));
        ctx.memory_paths().ensure_root_layout().unwrap();
        ensure_git_repo(&ctx.memory_root).unwrap();

        // Seed global files + one rollout + paired Engram observation.
        fs::write(ctx.global_dir().join("memory_summary.md"), "v1\n- Rule 1\n").unwrap();
        fs::write(ctx.global_dir().join("MEMORY.md"), "# Global\n- Fact A\n").unwrap();
        let rollout_name = "2026-12-23_demo_rollout-abcd.md";
        let rollout_rel = format!("global/rollout_summaries/{rollout_name}");
        fs::write(
            ctx.global_dir().join("rollout_summaries").join(rollout_name),
            "thread_id: t1\nupdated_at: 2026-12-23T08:00:00Z\n\nSummary body\n",
        )
        .unwrap();
        let _c1 = commit_baseline(&ctx.memory_root, "seed handbooks").unwrap().unwrap();

        let tk = topic_key("global", "2026-12-23_demo_rollout-abcd");
        let conn = create_engram_with_fts(&ctx.engram_db_path());
        conn.execute(
            "INSERT INTO observations (session_id, type, title, content, project, scope, topic_key) VALUES ('s1', 'summary', 'Demo', 'Body', 'global', 'personal', ?1)",
            [&tk],
        )
        .unwrap();
        drop(conn);

        // Seed a consolidation run audit row.
        let sdb = StateDb::open(&ctx.state_db_path()).unwrap();
        sdb.start_run("run-audit-1", "demo__12345678", Path::new("/tmp/s"), ctx.now).unwrap();
        sdb.fail_run("run-audit-1", "budget exceeded", Some(2500), ctx.now).unwrap();
        drop(sdb);

        // Path traversal & non-rollout protections.
        for bad in [
            "../etc/passwd",
            "/etc/passwd",
            "global/../../secret.md",
            "global/rollout_summaries/../../MEMORY.md",
            "state.db",
            "global/not-md.txt",
        ] {
            assert!(get_rollout_detail(&ctx, bad).is_err(), "should reject {bad}");
        }
        for protected in ["global/memory_summary.md", "global/MEMORY.md"] {
            let res = mutate_handbook(
                &ctx,
                &MutateHandbookParams {
                    action: "delete_rollout".into(),
                    rel_path: Some(protected.into()),
                    also_soft_delete_engram: false,
                    ..Default::default()
                },
            );
            assert!(res.is_err(), "must forbid deleting {protected}");
        }

        // Valid detail lookup + paired topic detection + audit run visibility.
        let hb = get_handbooks(&ctx, Some("global")).unwrap();
        assert_eq!(hb.rollouts.len(), 1);
        assert_eq!(hb.rollouts[0].paired_engram_topic.as_deref(), Some(tk.as_str()));
        assert_eq!(hb.runs.len(), 1);
        assert_eq!(hb.runs[0].status, "failed");
        assert_eq!(hb.runs[0].error_message.as_deref(), Some("budget exceeded"));
        assert!(hb.baseline.is_some());

        // Delete rollout + paired Engram soft-delete WITHOUT committing git baseline.
        let del = mutate_handbook(
            &ctx,
            &MutateHandbookParams {
                action: "delete_rollout".into(),
                rel_path: Some(rollout_rel.clone()),
                also_soft_delete_engram: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(del.ok);
        assert!(del.commit_sha.is_none());
        assert_eq!(del.engram_soft_deleted, 1);
        assert!(!ctx.memory_root.join(&rollout_rel).exists());

        // Baseline must show 1 pending dirty file for next Phase 2 diff cleanup.
        let hb_after = get_handbooks(&ctx, Some("global")).unwrap();
        assert_eq!(hb_after.baseline.unwrap().dirty_files_count, 1);

        // Verify paired Engram observation was soft-deleted.
        let active_engram: i64 = Connection::open(ctx.engram_db_path())
            .unwrap()
            .query_row("SELECT COUNT(*) FROM observations WHERE deleted_at IS NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(active_engram, 0);

        // Unsupported revert_to_commit action is rejected.
        assert!(
            mutate_handbook(
                &ctx,
                &MutateHandbookParams {
                    action: "revert_to_commit".into(),
                    rel_path: None,
                    also_soft_delete_engram: false,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }
}
