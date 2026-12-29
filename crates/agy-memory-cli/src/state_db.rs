//! `~/.agy-memory/state.db`: session watermarks, memory usage heat, consolidation
//! audit log and persisted Phase 1 outputs.
//!
//! The schema is created/upgraded additively on every open (missing tables and
//! columns are added, nothing is dropped), the DB runs in WAL mode with a busy
//! timeout, and [`StateDb::open_resilient`] moves a corrupt file aside instead
//! of failing. Hook callers additionally swallow every error.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use codex_memory_core::phase1_output::Stage1Record;
use codex_memory_core::storage::rollout_summary_file_stem;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

pub const SCHEMA_VERSION: i64 = 6;

/// Session status values.
pub mod status {
    pub const PENDING: &str = "pending";
    pub const EXTRACTED: &str = "extracted";
    pub const NOOP: &str = "noop";
    pub const FAILED: &str = "failed";
    pub const CONSOLIDATED: &str = "consolidated";
    pub const FORGOTTEN: &str = "forgotten";
}

const TABLES: &[(&str, &str)] = &[
    (
        "sessions",
        "CREATE TABLE IF NOT EXISTS sessions (
            conversation_id TEXT PRIMARY KEY,
            source_path TEXT,
            repo_id TEXT,
            last_mtime REAL,
            last_line_count INTEGER,
            consolidated_at TEXT,
            status TEXT
        )",
    ),
    (
        "memory_usage",
        "CREATE TABLE IF NOT EXISTS memory_usage (
            item_key TEXT PRIMARY KEY,
            kind TEXT,
            repo_id TEXT,
            usage_count INTEGER DEFAULT 0,
            last_usage TEXT,
            created_at TEXT
        )",
    ),
    (
        "consolidation_runs",
        "CREATE TABLE IF NOT EXISTS consolidation_runs (
            run_id TEXT PRIMARY KEY,
            started_at TEXT,
            finished_at TEXT,
            repo_id TEXT,
            sessions_processed INTEGER,
            engram_synced INTEGER,
            commit_sha TEXT
        )",
    ),
    (
        "stage1_outputs",
        "CREATE TABLE IF NOT EXISTS stage1_outputs (
            conversation_id TEXT NOT NULL,
            scope TEXT NOT NULL,
            raw_memory TEXT NOT NULL DEFAULT '',
            rollout_summary TEXT NOT NULL DEFAULT '',
            rollout_slug TEXT,
            rollout_path TEXT,
            cwd TEXT,
            git_branch TEXT,
            first_seen_at TEXT,
            source_updated_at TEXT,
            generated_at TEXT,
            run_id TEXT,
            PRIMARY KEY (conversation_id, scope)
        )",
    ),
    (
        "meta",
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT
        )",
    ),
    (
        "external_session_cache",
        "CREATE TABLE IF NOT EXISTS external_session_cache (
            source_path TEXT PRIMARY KEY,
            source_kind TEXT NOT NULL,
            mtime REAL NOT NULL,
            size INTEGER NOT NULL,
            source_id TEXT,
            conversation_id TEXT,
            cwd TEXT,
            repo_id TEXT,
            git_branch TEXT,
            git_remote_url TEXT,
            title TEXT,
            created_at TEXT,
            skip_reason TEXT,
            updated_at TEXT
        )",
    ),
];

/// Columns added after the initial schema: `(table, column, decl)`. Also
/// re-adds any design-spec column missing from a hand-made or older table.
const COLUMNS: &[(&str, &str, &str)] = &[
    ("sessions", "source_path", "TEXT"),
    ("sessions", "repo_id", "TEXT"),
    ("sessions", "last_mtime", "REAL"),
    ("sessions", "last_line_count", "INTEGER"),
    ("sessions", "consolidated_at", "TEXT"),
    ("sessions", "status", "TEXT"),
    ("sessions", "run_id", "TEXT"),
    ("sessions", "updated_at", "TEXT"),
    ("sessions", "fail_count", "INTEGER DEFAULT 0"),
    ("sessions", "retry_after", "TEXT"),
    ("sessions", "last_error", "TEXT"),
    ("sessions", "source_kind", "TEXT"),
    ("memory_usage", "kind", "TEXT"),
    ("memory_usage", "repo_id", "TEXT"),
    ("memory_usage", "usage_count", "INTEGER DEFAULT 0"),
    ("memory_usage", "last_usage", "TEXT"),
    ("memory_usage", "created_at", "TEXT"),
    ("consolidation_runs", "started_at", "TEXT"),
    ("consolidation_runs", "finished_at", "TEXT"),
    ("consolidation_runs", "repo_id", "TEXT"),
    ("consolidation_runs", "sessions_processed", "INTEGER"),
    ("consolidation_runs", "engram_synced", "INTEGER"),
    ("consolidation_runs", "commit_sha", "TEXT"),
    ("consolidation_runs", "status", "TEXT"),
    ("consolidation_runs", "engram_watermark_id", "INTEGER"),
    ("consolidation_runs", "engram_watermark_at", "TEXT"),
    ("consolidation_runs", "staging_dir", "TEXT"),
    ("consolidation_runs", "duration_ms", "INTEGER"),
    ("consolidation_runs", "extracted_count", "INTEGER"),
    ("consolidation_runs", "noop_count", "INTEGER"),
    ("consolidation_runs", "failed_count", "INTEGER"),
    ("consolidation_runs", "error_message", "TEXT"),
    ("consolidation_runs", "lease_expires_at", "TEXT"),
    ("consolidation_runs", "owner_token", "TEXT"),
    ("stage1_outputs", "rollout_slug", "TEXT"),
    ("stage1_outputs", "rollout_path", "TEXT"),
    ("stage1_outputs", "cwd", "TEXT"),
    ("stage1_outputs", "git_branch", "TEXT"),
    ("stage1_outputs", "first_seen_at", "TEXT"),
    ("stage1_outputs", "source_updated_at", "TEXT"),
    ("stage1_outputs", "generated_at", "TEXT"),
    ("stage1_outputs", "run_id", "TEXT"),
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionRow {
    pub conversation_id: String,
    pub source_path: Option<String>,
    pub repo_id: Option<String>,
    pub last_mtime: Option<f64>,
    pub last_line_count: Option<i64>,
    pub consolidated_at: Option<String>,
    pub status: Option<String>,
    pub run_id: Option<String>,
    pub fail_count: i64,
    pub retry_after: Option<String>,
    pub last_error: Option<String>,
}

/// Infer the persisted `sessions.source_kind` value from a conversation ID's namespace prefix.
pub fn infer_source_kind_from_id(conversation_id: &str) -> &'static str {
    if conversation_id.starts_with("claude-") {
        "claude_code"
    } else if conversation_id.starts_with("dsh-") {
        "dsh"
    } else if conversation_id.starts_with("codex-") {
        "codex"
    } else {
        "antigravity"
    }
}

impl SessionRow {
    pub fn source_kind(&self) -> crate::external_sessions::SessionSource {
        crate::external_sessions::SessionSource::from_str_opt(infer_source_kind_from_id(
            &self.conversation_id,
        ))
        .unwrap_or(crate::external_sessions::SessionSource::Antigravity)
    }
}

/// Cached fast-scan metadata for an external session file keyed by `(source_path, mtime, size)`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExternalSessionCacheRow {
    pub source_path: String,
    pub source_kind: String,
    pub mtime: f64,
    pub size: u64,
    pub source_id: Option<String>,
    pub conversation_id: Option<String>,
    pub cwd: Option<String>,
    pub repo_id: Option<String>,
    pub git_branch: Option<String>,
    pub git_remote_url: Option<String>,
    pub title: Option<String>,
    pub created_at: Option<String>,
    pub skip_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageRow {
    pub item_key: String,
    pub kind: Option<String>,
    pub repo_id: Option<String>,
    pub usage_count: i64,
    pub last_usage: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunRow {
    pub run_id: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub repo_id: Option<String>,
    pub sessions_processed: Option<i64>,
    pub engram_synced: Option<i64>,
    pub commit_sha: Option<String>,
    pub status: Option<String>,
    pub engram_watermark_id: Option<i64>,
    pub engram_watermark_at: Option<String>,
    pub staging_dir: Option<String>,
    pub duration_ms: Option<i64>,
    pub extracted_count: Option<i64>,
    pub noop_count: Option<i64>,
    pub failed_count: Option<i64>,
    pub error_message: Option<String>,
    pub lease_expires_at: Option<String>,
    pub owner_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stage1Row {
    pub conversation_id: String,
    /// `global` or a Repo ID.
    pub scope: String,
    pub raw_memory: String,
    pub rollout_summary: String,
    pub rollout_slug: Option<String>,
    pub rollout_path: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub first_seen_at: Option<String>,
    pub source_updated_at: Option<String>,
    pub generated_at: Option<String>,
    pub run_id: Option<String>,
}

pub struct StateDb {
    conn: Connection,
    path: PathBuf,
}

pub fn now_rfc3339(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Parse an RFC3339 or SQLite UTC (`YYYY-MM-DD HH:MM:SS[.fff]`) timestamp.
pub fn parse_utc_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

impl StateDb {
    /// Open (creating parent dirs and schema as needed) with a 3 s busy timeout.
    pub fn open(path: &Path) -> Result<StateDb> {
        Self::open_with_timeout(path, Duration::from_millis(3000))
    }

    pub fn open_with_timeout(path: &Path, busy: Duration) -> Result<StateDb> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(busy)?;
        // WAL may be refused on some filesystems; that is not fatal.
        let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
        let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
        let db = StateDb { conn, path: path.to_path_buf() };
        db.migrate()?;
        Ok(db)
    }

    /// Open an existing `state.db` strictly read-only without creating or migrating it.
    /// Returns `Ok(None)` when the file does not exist.
    pub fn open_readonly(path: &Path) -> Result<Option<StateDb>> {
        Self::open_readonly_with_timeout(path, Duration::from_millis(2000))
    }

    pub fn open_readonly_with_timeout(path: &Path, busy: Duration) -> Result<Option<StateDb>> {
        if !path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open read-only {}", path.display()))?;
        conn.busy_timeout(busy)?;
        let _ = conn.execute_batch("PRAGMA query_only = ON;");
        Ok(Some(StateDb { conn, path: path.to_path_buf() }))
    }

    /// Like [`open`](Self::open), but if the file is not a usable SQLite DB it
    /// is renamed to `state.db.corrupt-<timestamp>` and a fresh DB is created.
    pub fn open_resilient(path: &Path) -> Result<StateDb> {
        match Self::open(path) {
            Ok(db) => Ok(db),
            Err(err) if is_corruption(&err) && path.exists() => {
                let backup = path.with_file_name(format!(
                    "{}.corrupt-{}",
                    path.file_name().and_then(|n| n.to_str()).unwrap_or("state.db"),
                    Utc::now().format("%Y%m%dT%H%M%S")
                ));
                fs::rename(path, &backup)
                    .with_context(|| format!("move corrupt state db to {}", backup.display()))?;
                for suffix in ["-wal", "-shm"] {
                    let side = PathBuf::from(format!("{}{suffix}", path.display()));
                    let _ = fs::remove_file(side);
                }
                eprintln!("agy-memory: state.db was corrupt; moved to {}", backup.display());
                Self::open(path)
            }
            Err(err) => Err(err),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn migrate(&self) -> Result<()> {
        for (_, ddl) in TABLES {
            self.conn.execute_batch(ddl).context("create table")?;
        }
        for (table, column, decl) in COLUMNS {
            if !self.has_column(table, column)? {
                self.conn
                    .execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))
                    .with_context(|| format!("add column {table}.{column}"))?;
            }
        }
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sessions_repo ON sessions(repo_id);
             CREATE INDEX IF NOT EXISTS idx_usage_repo ON memory_usage(repo_id);
             CREATE INDEX IF NOT EXISTS idx_stage1_scope ON stage1_outputs(scope);
             CREATE INDEX IF NOT EXISTS idx_runs_repo_started ON consolidation_runs(repo_id, started_at);
             CREATE INDEX IF NOT EXISTS idx_external_cache_kind ON external_session_cache(source_kind);",
        )?;
        let version: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            self.conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
        }
        Ok(())
    }

    fn table_columns(&self, table: &str) -> Result<HashSet<String>> {
        let mut cols = HashSet::new();
        let mut stmt = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for name in names {
            cols.insert(name?.to_ascii_lowercase());
        }
        Ok(cols)
    }

    fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        Ok(self.table_columns(table)?.contains(&column.to_ascii_lowercase()))
    }

    // ---------------------------------------------------------------- sessions

    fn opt_col_from(cols: &HashSet<String>, col: &str, fallback_expr: &str) -> String {
        if cols.contains(col) {
            col.to_string()
        } else {
            format!("{fallback_expr} AS {col}")
        }
    }

    fn sessions_select(&self) -> String {
        let cols = self.table_columns("sessions").unwrap_or_default();
        let fail_count = if cols.contains("fail_count") {
            "COALESCE(fail_count, 0)".to_string()
        } else {
            "0".to_string()
        };
        let retry_after = Self::opt_col_from(&cols, "retry_after", "NULL");
        let last_error = Self::opt_col_from(&cols, "last_error", "NULL");
        format!(
            "SELECT conversation_id, source_path, repo_id, last_mtime, last_line_count,
                    consolidated_at, status, run_id, {fail_count}, {retry_after}, {last_error}
             FROM sessions"
        )
    }

    fn runs_select_with_cols(&self, cols: &HashSet<String>) -> String {
        let c = |col: &str| Self::opt_col_from(cols, col, "NULL");
        format!(
            "SELECT run_id, started_at, finished_at, repo_id, sessions_processed, engram_synced,
                    commit_sha, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}
             FROM consolidation_runs",
            c("status"),
            c("engram_watermark_id"),
            c("engram_watermark_at"),
            c("staging_dir"),
            c("duration_ms"),
            c("extracted_count"),
            c("noop_count"),
            c("failed_count"),
            c("error_message"),
            c("lease_expires_at"),
            c("owner_token"),
        )
    }

    fn runs_select(&self) -> String {
        let cols = self.table_columns("consolidation_runs").unwrap_or_default();
        self.runs_select_with_cols(&cols)
    }

    pub fn all_sessions(&self) -> Result<HashMap<String, SessionRow>> {
        let mut stmt = self.conn.prepare(&self.sessions_select())?;
        let rows = stmt.query_map([], session_from_row)?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.conversation_id.clone(), row);
        }
        Ok(out)
    }

    pub fn get_session(&self, conversation_id: &str) -> Result<Option<SessionRow>> {
        let sql = format!("{} WHERE conversation_id = ?1", self.sessions_select());
        Ok(self.conn.query_row(&sql, [conversation_id], session_from_row).optional()?)
    }

    pub fn upsert_session(&self, row: &SessionRow, now: DateTime<Utc>) -> Result<()> {
        let source_kind = infer_source_kind_from_id(&row.conversation_id);
        self.conn.execute(
            "INSERT INTO sessions (conversation_id, source_path, repo_id, last_mtime, last_line_count,
                                   consolidated_at, status, run_id, updated_at, fail_count, retry_after, last_error, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(conversation_id) DO UPDATE SET
                source_path = excluded.source_path,
                repo_id = excluded.repo_id,
                last_mtime = excluded.last_mtime,
                last_line_count = excluded.last_line_count,
                consolidated_at = excluded.consolidated_at,
                status = excluded.status,
                run_id = excluded.run_id,
                updated_at = excluded.updated_at,
                fail_count = excluded.fail_count,
                retry_after = excluded.retry_after,
                last_error = excluded.last_error,
                source_kind = excluded.source_kind",
            params![
                row.conversation_id,
                row.source_path,
                row.repo_id,
                row.last_mtime,
                row.last_line_count,
                row.consolidated_at,
                row.status,
                row.run_id,
                now_rfc3339(now),
                row.fail_count,
                row.retry_after,
                row.last_error,
                source_kind
            ],
        )?;
        Ok(())
    }

    /// Record a failed Phase 1 extraction with fixed retry backoff.
    ///
    /// Preserves the previously consolidated `last_mtime` (and `consolidated_at`) whenever
    /// the session already has `consolidated_at IS NOT NULL`, so failed re-extractions never
    /// advance the watermark and retry cleanly after cooldown up to `max_fail_count`.
    #[allow(clippy::too_many_arguments)]
    pub fn mark_session_failed(
        &self,
        conversation_id: &str,
        source_path: &str,
        repo_id: Option<&str>,
        run_id: &str,
        error: &str,
        backoff_secs: i64,
        last_mtime: Option<f64>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let retry_after = now_rfc3339(now + chrono::Duration::seconds(backoff_secs.max(0)));
        let source_kind = infer_source_kind_from_id(conversation_id);
        self.conn.execute(
            "INSERT INTO sessions (conversation_id, source_path, repo_id, last_mtime, status, run_id,
                                   updated_at, fail_count, retry_after, last_error, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10)
             ON CONFLICT(conversation_id) DO UPDATE SET
                source_path = excluded.source_path,
                repo_id = COALESCE(excluded.repo_id, sessions.repo_id),
                last_mtime = CASE
                    WHEN sessions.consolidated_at IS NOT NULL AND trim(sessions.consolidated_at) != ''
                        THEN sessions.last_mtime
                    ELSE COALESCE(excluded.last_mtime, sessions.last_mtime)
                END,
                status = excluded.status,
                run_id = excluded.run_id,
                updated_at = excluded.updated_at,
                fail_count = COALESCE(sessions.fail_count, 0) + 1,
                retry_after = excluded.retry_after,
                last_error = excluded.last_error,
                source_kind = COALESCE(sessions.source_kind, excluded.source_kind)",
            params![
                conversation_id,
                source_path,
                repo_id,
                last_mtime,
                status::FAILED,
                run_id,
                now_rfc3339(now),
                retry_after,
                error,
                source_kind
            ],
        )?;
        Ok(())
    }

    /// Permanently mark a session as forgotten (tombstone) so future consolidation runs
    /// never re-ingest or resurrect the forgotten conversation.
    pub fn mark_session_forgotten(&self, conversation_id: &str, now: DateTime<Utc>) -> Result<usize> {
        let ts = now_rfc3339(now);
        let changed = self.conn.execute(
            "INSERT INTO sessions (conversation_id, status, updated_at, fail_count, retry_after, last_error)
             VALUES (?1, ?2, ?3, 0, NULL, NULL)
             ON CONFLICT(conversation_id) DO UPDATE SET
                status = excluded.status,
                updated_at = excluded.updated_at,
                fail_count = 0,
                retry_after = NULL,
                last_error = NULL",
            params![conversation_id, status::FORGOTTEN, ts],
        )?;
        Ok(changed)
    }

    /// Restore any sessions left in `pending` state for an aborted `run_id`:
    /// - previously consolidated rows return to `consolidated` (keeping `consolidated_at` & `last_mtime`)
    /// - previously failed rows (`fail_count > 0`) return to `failed`
    /// - brand-new never-consolidated rows are deleted so they re-enter cleanly
    pub fn revert_pending_sessions_for_run(&self, run_id: &str, now: DateTime<Utc>) -> Result<usize> {
        let ts = now_rfc3339(now);
        let restored_consolidated = self.conn.execute(
            "UPDATE sessions
             SET status = ?2, updated_at = ?3
             WHERE run_id = ?1
               AND status = ?4
               AND consolidated_at IS NOT NULL
               AND trim(consolidated_at) != ''",
            params![run_id, status::CONSOLIDATED, ts, status::PENDING],
        )?;
        let restored_failed = self.conn.execute(
            "UPDATE sessions
             SET status = ?2, updated_at = ?3
             WHERE run_id = ?1
               AND status = ?4
               AND (consolidated_at IS NULL OR trim(consolidated_at) = '')
               AND COALESCE(fail_count, 0) > 0",
            params![run_id, status::FAILED, ts, status::PENDING],
        )?;
        let removed_fresh = self.conn.execute(
            "DELETE FROM sessions
             WHERE run_id = ?1
               AND status = ?2
               AND (consolidated_at IS NULL OR trim(consolidated_at) = '')
               AND COALESCE(fail_count, 0) = 0",
            params![run_id, status::PENDING],
        )?;
        Ok(restored_consolidated + restored_failed + removed_fresh)
    }

    /// Set only the status/run of a session, creating a pending row if needed
    /// without touching an existing watermark.
    pub fn set_session_status(
        &self,
        conversation_id: &str,
        source_path: &str,
        repo_id: Option<&str>,
        status: &str,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let source_kind = infer_source_kind_from_id(conversation_id);
        self.conn.execute(
            "INSERT INTO sessions (conversation_id, source_path, repo_id, status, run_id, updated_at, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(conversation_id) DO UPDATE SET
                source_path = excluded.source_path,
                repo_id = COALESCE(excluded.repo_id, sessions.repo_id),
                status = excluded.status,
                run_id = excluded.run_id,
                updated_at = excluded.updated_at,
                source_kind = COALESCE(sessions.source_kind, excluded.source_kind)",
            params![conversation_id, source_path, repo_id, status, run_id, now_rfc3339(now), source_kind],
        )?;
        Ok(())
    }

    // --------------------------------------------------- external_session_cache

    /// Load cached fast-scan metadata for external sessions. Returns an empty map gracefully
    /// if reading an older `state.db` that does not yet have `external_session_cache`.
    pub fn load_external_cache(&self) -> Result<HashMap<String, ExternalSessionCacheRow>> {
        let cols = self.table_columns("external_session_cache").unwrap_or_default();
        if cols.is_empty() {
            return Ok(HashMap::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT source_path, source_kind, mtime, size, source_id, conversation_id,
                    cwd, repo_id, git_branch, git_remote_url, title, created_at, skip_reason
             FROM external_session_cache",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ExternalSessionCacheRow {
                source_path: r.get(0)?,
                source_kind: r.get(1)?,
                mtime: r.get(2)?,
                size: r.get::<_, i64>(3)?.max(0) as u64,
                source_id: r.get(4)?,
                conversation_id: r.get(5)?,
                cwd: r.get(6)?,
                repo_id: r.get(7)?,
                git_branch: r.get(8)?,
                git_remote_url: r.get(9)?,
                title: r.get(10)?,
                created_at: r.get(11)?,
                skip_reason: r.get(12)?,
            })
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.source_path.clone(), row);
        }
        Ok(out)
    }

    /// Upsert a batch of fast-scan metadata entries in one transaction.
    pub fn upsert_external_cache_batch(
        &self,
        rows: &[ExternalSessionCacheRow],
        now: DateTime<Utc>,
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ts = now_rfc3339(now);
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO external_session_cache (
                    source_path, source_kind, mtime, size, source_id, conversation_id,
                    cwd, repo_id, git_branch, git_remote_url, title, created_at, skip_reason, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(source_path) DO UPDATE SET
                    source_kind = excluded.source_kind,
                    mtime = excluded.mtime,
                    size = excluded.size,
                    source_id = excluded.source_id,
                    conversation_id = excluded.conversation_id,
                    cwd = excluded.cwd,
                    repo_id = excluded.repo_id,
                    git_branch = excluded.git_branch,
                    git_remote_url = excluded.git_remote_url,
                    title = excluded.title,
                    created_at = excluded.created_at,
                    skip_reason = excluded.skip_reason,
                    updated_at = excluded.updated_at",
            )?;
            for row in rows {
                stmt.execute(params![
                    row.source_path,
                    row.source_kind,
                    row.mtime,
                    row.size as i64,
                    row.source_id,
                    row.conversation_id,
                    row.cwd,
                    row.repo_id,
                    row.git_branch,
                    row.git_remote_url,
                    row.title,
                    row.created_at,
                    row.skip_reason,
                    ts
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------ memory_usage

    /// Increment the usage counter of a memory item (file or Engram entry).
    ///
    /// Normalizes `topic:*` keys to ASCII-lowercase so new writes stay aligned with
    /// Engram v3's lowercased `topic_key` storage while readers remain case-insensitive
    /// for any legacy mixed-case `state.db` rows.
    pub fn record_usage(&self, item_key: &str, kind: &str, repo_id: Option<&str>, now: DateTime<Utc>) -> Result<()> {
        let norm_key = normalize_usage_item_key(item_key);
        let ts = now_rfc3339(now);
        self.conn.execute(
            "INSERT INTO memory_usage (item_key, kind, repo_id, usage_count, last_usage, created_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?4)
             ON CONFLICT(item_key) DO UPDATE SET
                usage_count = COALESCE(memory_usage.usage_count, 0) + 1,
                last_usage = excluded.last_usage,
                kind = COALESCE(memory_usage.kind, excluded.kind),
                repo_id = COALESCE(memory_usage.repo_id, excluded.repo_id)",
            params![norm_key.as_ref(), kind, repo_id, ts],
        )?;
        Ok(())
    }

    pub fn usage(&self, item_key: &str) -> Result<Option<UsageRow>> {
        if item_key.starts_with("topic:") {
            let norm = normalize_usage_item_key(item_key);
            return Ok(self
                .conn
                .query_row(
                    "SELECT item_key, kind, repo_id, COALESCE(usage_count, 0), last_usage, created_at
                     FROM memory_usage WHERE LOWER(item_key) = ?1
                     ORDER BY (item_key = ?1) DESC LIMIT 1",
                    [norm.as_ref()],
                    usage_from_row,
                )
                .optional()?);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT item_key, kind, repo_id, COALESCE(usage_count, 0), last_usage, created_at
                 FROM memory_usage WHERE item_key = ?1",
                [item_key],
                usage_from_row,
            )
            .optional()?)
    }

    pub fn all_usage(&self) -> Result<HashMap<String, UsageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_key, kind, repo_id, COALESCE(usage_count, 0), last_usage, created_at FROM memory_usage",
        )?;
        let rows = stmt.query_map([], usage_from_row)?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.item_key.clone(), row);
        }
        Ok(out)
    }

    // ------------------------------------------------------ consolidation_runs

    pub fn start_run(&self, run_id: &str, repo_id: &str, staging_dir: &Path, now: DateTime<Utc>) -> Result<()> {
        let lease_expires_at = now_rfc3339(now + chrono::Duration::minutes(30));
        self.start_run_with_lease(run_id, repo_id, staging_dir, run_id, &lease_expires_at, now)
    }

    pub fn start_run_with_lease(
        &self,
        run_id: &str,
        repo_id: &str,
        staging_dir: &Path,
        owner_token: &str,
        lease_expires_at: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO consolidation_runs (run_id, started_at, repo_id, status, staging_dir, owner_token, lease_expires_at)
             VALUES (?1, ?2, ?3, 'prepared', ?4, ?5, ?6)
             ON CONFLICT(run_id) DO UPDATE SET
                status = 'prepared',
                staging_dir = excluded.staging_dir,
                owner_token = excluded.owner_token,
                lease_expires_at = excluded.lease_expires_at",
            params![
                run_id,
                now_rfc3339(now),
                repo_id,
                staging_dir.to_string_lossy(),
                owner_token,
                lease_expires_at
            ],
        )?;
        Ok(())
    }

    /// Returns `true` if `run_id` is currently active, owned by `owner_token`, and unexpired.
    pub fn verify_run_owner(&self, run_id: &str, owner_token: &str, now: DateTime<Utc>) -> Result<bool> {
        let Some(row) = self.get_run(run_id)? else {
            return Ok(false);
        };
        if row.finished_at.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            return Ok(false);
        }
        if matches!(row.status.as_deref(), Some("finished" | "failed")) {
            return Ok(false);
        }
        if row.owner_token.as_deref() != Some(owner_token) {
            return Ok(false);
        }
        let fallback = chrono::Duration::minutes(crate::config::IN_FLIGHT_RUN_WINDOW_MINUTES);
        Ok(is_run_lease_active(&row, now, fallback))
    }

    /// Atomically extend a run lease only if `owner_token` still owns the active unfinished
    /// AND unexpired (`lease_expires_at > now`) run. Never resurrects an expired lease.
    pub fn heartbeat_run_lease(
        &self,
        run_id: &str,
        owner_token: &str,
        lease_expires_at: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if !self.verify_run_owner(run_id, owner_token, now)? {
            return Ok(false);
        }
        let now_s = now_rfc3339(now);
        let changed = self.conn.execute(
            "UPDATE consolidation_runs
             SET lease_expires_at = ?3
             WHERE run_id = ?1
               AND owner_token = ?2
               AND (finished_at IS NULL OR trim(finished_at) = '')
               AND COALESCE(status, 'prepared') NOT IN ('finished', 'failed')
               AND lease_expires_at IS NOT NULL
               AND trim(lease_expires_at) != ''
               AND replace(replace(replace(trim(lease_expires_at), 'T', ' '), 'Z', ''), '+00:00', '')
                   > replace(replace(replace(trim(?4), 'T', ' '), 'Z', ''), '+00:00', '')",
            params![run_id, owner_token, lease_expires_at, now_s],
        )?;
        Ok(changed == 1)
    }

    /// Mark any unclosed consolidation run whose lease has expired (`lease_expires_at <= now`,
    /// or legacy rows without `lease_expires_at` older than the fallback window) as failed.
    pub fn expire_stale_runs(&self, now: DateTime<Utc>) -> Result<usize> {
        let cols = self.table_columns("consolidation_runs").unwrap_or_default();
        let status_filter = if cols.contains("status") {
            "AND COALESCE(status, 'prepared') NOT IN ('finished', 'failed')"
        } else {
            ""
        };
        let sql = format!(
            "{} WHERE (finished_at IS NULL OR trim(finished_at) = '') {status_filter}",
            self.runs_select_with_cols(&cols)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows: Vec<RunRow> = stmt.query_map([], run_from_row)?.collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        let fallback = chrono::Duration::minutes(crate::config::IN_FLIGHT_RUN_WINDOW_MINUTES);
        let now_s = now_rfc3339(now);
        let mut expired = 0usize;
        for row in rows {
            if !is_run_lease_active(&row, now, fallback) {
                let changed = self.conn.execute(
                    "UPDATE consolidation_runs
                     SET status = 'failed',
                         finished_at = ?2,
                         error_message = COALESCE(NULLIF(trim(error_message), ''), 'lease expired'),
                         lease_expires_at = NULL
                     WHERE run_id = ?1
                       AND (finished_at IS NULL OR trim(finished_at) = '')
                       AND COALESCE(status, 'prepared') NOT IN ('finished', 'failed')",
                    params![row.run_id, now_s],
                )?;
                expired += changed;
            }
        }
        Ok(expired)
    }

    pub fn extend_run_lease(&self, run_id: &str, lease_expires_at: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE consolidation_runs SET lease_expires_at = ?2 WHERE run_id = ?1",
            params![run_id, lease_expires_at],
        )?;
        Ok(())
    }

    pub fn set_run_status(&self, run_id: &str, status: &str) -> Result<()> {
        self.conn.execute("UPDATE consolidation_runs SET status = ?2 WHERE run_id = ?1", params![run_id, status])?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_run(
        &self,
        run_id: &str,
        repo_id: &str,
        sessions_processed: i64,
        engram_synced: i64,
        commit_sha: Option<&str>,
        engram_watermark_id: Option<i64>,
        engram_watermark_at: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.finish_run_detailed(
            run_id,
            repo_id,
            sessions_processed,
            engram_synced,
            commit_sha,
            engram_watermark_id,
            engram_watermark_at,
            None,
            None,
            None,
            None,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_run_detailed(
        &self,
        run_id: &str,
        repo_id: &str,
        sessions_processed: i64,
        engram_synced: i64,
        commit_sha: Option<&str>,
        engram_watermark_id: Option<i64>,
        engram_watermark_at: Option<&str>,
        duration_ms: Option<i64>,
        extracted_count: Option<i64>,
        noop_count: Option<i64>,
        failed_count: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO consolidation_runs (run_id, started_at, finished_at, repo_id, sessions_processed,
                                             engram_synced, commit_sha, status, engram_watermark_id, engram_watermark_at,
                                             duration_ms, extracted_count, noop_count, failed_count, error_message, lease_expires_at)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, 'finished', ?7, ?8, ?9, ?10, ?11, ?12, NULL, NULL)
             ON CONFLICT(run_id) DO UPDATE SET
                finished_at = excluded.finished_at,
                repo_id = excluded.repo_id,
                sessions_processed = excluded.sessions_processed,
                engram_synced = excluded.engram_synced,
                commit_sha = excluded.commit_sha,
                status = 'finished',
                engram_watermark_id = excluded.engram_watermark_id,
                engram_watermark_at = excluded.engram_watermark_at,
                duration_ms = excluded.duration_ms,
                extracted_count = excluded.extracted_count,
                noop_count = excluded.noop_count,
                failed_count = excluded.failed_count,
                error_message = NULL,
                lease_expires_at = NULL",
            params![
                run_id,
                now_rfc3339(now),
                repo_id,
                sessions_processed,
                engram_synced,
                commit_sha,
                engram_watermark_id,
                engram_watermark_at,
                duration_ms,
                extracted_count,
                noop_count,
                failed_count
            ],
        )?;
        Ok(())
    }

    pub fn fail_run(&self, run_id: &str, error_message: &str, duration_ms: Option<i64>, now: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE consolidation_runs
             SET status = 'failed', finished_at = ?2, error_message = ?3, duration_ms = ?4, lease_expires_at = NULL
             WHERE run_id = ?1",
            params![run_id, now_rfc3339(now), error_message, duration_ms],
        )?;
        Ok(())
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<RunRow>> {
        let sql = format!("{} WHERE run_id = ?1", self.runs_select());
        Ok(self.conn.query_row(&sql, [run_id], run_from_row).optional()?)
    }

    /// Recent runs (newest first) for audit logging and dashboard display.
    pub fn recent_runs(&self, limit: usize) -> Result<Vec<RunRow>> {
        let sql = format!(
            "{} ORDER BY COALESCE(started_at, finished_at, '') DESC, rowid DESC LIMIT ?1",
            self.runs_select()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([limit.max(1) as i64], run_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Most recent finished run (excluding failed runs), optionally restricted to a repo.
    pub fn last_finished_run(&self, repo_id: Option<&str>) -> Result<Option<RunRow>> {
        let cols = self.table_columns("consolidation_runs").unwrap_or_default();
        let status_filter = if cols.contains("status") {
            "AND COALESCE(status, 'finished') != 'failed'"
        } else {
            ""
        };
        let sql = format!(
            "{} WHERE finished_at IS NOT NULL AND trim(finished_at) != ''
               {status_filter}
               AND (?1 IS NULL OR repo_id = ?1)
             ORDER BY finished_at DESC, rowid DESC LIMIT 1",
            self.runs_select_with_cols(&cols)
        );
        Ok(self.conn.query_row(&sql, [repo_id], run_from_row).optional()?)
    }

    /// Returns an active unfinished run lease across the workspace, if any.
    pub fn active_workspace_lease(&self, now: DateTime<Utc>, fallback_window: chrono::Duration) -> Result<Option<RunRow>> {
        let cols = self.table_columns("consolidation_runs").unwrap_or_default();
        let status_filter = if cols.contains("status") {
            "AND COALESCE(status, 'prepared') NOT IN ('finished', 'failed')"
        } else {
            ""
        };
        let sql = format!(
            "{} WHERE (finished_at IS NULL OR trim(finished_at) = '')
               {status_filter}
             ORDER BY started_at DESC, rowid DESC",
            self.runs_select_with_cols(&cols)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], run_from_row)?;
        for row in rows {
            let row = row?;
            if is_run_lease_active(&row, now, fallback_window) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// Returns `true` if `repo_id` (or global workspace when `None`) has an active unfinished lease.
    pub fn has_active_lease_for_scope(
        &self,
        repo_id: Option<&str>,
        now: DateTime<Utc>,
        fallback_window: chrono::Duration,
    ) -> Result<bool> {
        let cols = self.table_columns("consolidation_runs").unwrap_or_default();
        let status_filter = if cols.contains("status") {
            "AND COALESCE(status, 'prepared') NOT IN ('finished', 'failed')"
        } else {
            ""
        };
        let sql = format!(
            "{} WHERE (finished_at IS NULL OR trim(finished_at) = '')
               {status_filter}
               AND (?1 IS NULL OR repo_id = ?1)",
            self.runs_select_with_cols(&cols)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([repo_id], run_from_row)?;
        for row in rows {
            if is_run_lease_active(&row?, now, fallback_window) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns `true` if any unfinished consolidation run has an active lease across the workspace.
    pub fn has_active_workspace_lease(&self, now: DateTime<Utc>, fallback_window: chrono::Duration) -> Result<bool> {
        Ok(self.active_workspace_lease(now, fallback_window)?.is_some())
    }

    /// Returns `true` if any unfinished consolidation run (`finished_at IS NULL`)
    /// was started within `window` of `now`.
    pub fn has_in_flight_run(&self, now: DateTime<Utc>, window: chrono::Duration) -> Result<bool> {
        self.has_active_workspace_lease(now, window)
    }

    /// Delete the `sessions` row (and watermarks/backoff) for a single conversation.
    pub fn reset_session_for_conversation(&self, conv_id: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM sessions WHERE conversation_id = ?1", [conv_id])?)
    }

    /// Delete `sessions` rows for `scope` (`"all"`, `"global"`, or a Repo ID).
    pub fn reset_sessions_for_scope(&self, scope: &str) -> Result<usize> {
        let deleted = if scope == "all" {
            self.conn.execute("DELETE FROM sessions", [])?
        } else if scope == "global" {
            self.conn.execute("DELETE FROM sessions WHERE repo_id IS NULL OR repo_id = 'global'", [])?
        } else {
            self.conn.execute("DELETE FROM sessions WHERE repo_id = ?1", [scope])?
        };
        Ok(deleted)
    }

    /// List sessions currently in `failed` status (most recently updated first).
    pub fn list_failed_sessions(&self, limit: usize) -> Result<Vec<SessionRow>> {
        let cols = self.table_columns("sessions").unwrap_or_default();
        if !cols.contains("status") {
            return Ok(Vec::new());
        }
        let order = if cols.contains("updated_at") {
            "COALESCE(updated_at, '') DESC, rowid DESC"
        } else {
            "rowid DESC"
        };
        let sql = format!(
            "{} WHERE status = ?1 ORDER BY {order} LIMIT ?2",
            self.sessions_select()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![status::FAILED, limit.max(1) as i64], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Reset non-forgotten project-scoped sessions so a subsequent consolidation run can
    /// re-extract cross-project `global_raw_memory` signals into `global/` after `reset --scope global`.
    pub fn mark_project_sessions_for_global_reextract(&self) -> Result<usize> {
        let updated = self.conn.execute(
            "UPDATE sessions
             SET consolidated_at = NULL,
                 status = NULL,
                 last_mtime = NULL,
                 fail_count = 0,
                 retry_after = NULL,
                 last_error = NULL
             WHERE repo_id IS NOT NULL
               AND trim(repo_id) != ''
               AND repo_id != 'global'
               AND COALESCE(status, '') != ?1",
            params![status::FORGOTTEN],
        )?;
        Ok(updated)
    }

    /// Clear persisted Engram watermarks in `consolidation_runs` and `meta` (`engram_watermark:*`)
    /// for a specific scope, or all scopes when `scope` is `None` or `Some("all")`.
    pub fn clear_engram_watermarks_for_scope(&self, scope: Option<&str>) -> Result<usize> {
        let target = scope.map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        let runs_cleared = match target {
            None => self.conn.execute(
                "UPDATE consolidation_runs
                 SET engram_watermark_id = NULL, engram_watermark_at = NULL
                 WHERE engram_watermark_id IS NOT NULL OR engram_watermark_at IS NOT NULL",
                [],
            )?,
            Some(s) => self.conn.execute(
                "UPDATE consolidation_runs
                 SET engram_watermark_id = NULL, engram_watermark_at = NULL
                 WHERE repo_id = ?1
                   AND (engram_watermark_id IS NOT NULL OR engram_watermark_at IS NOT NULL)",
                [s],
            )?,
        };
        let meta_cleared = match target {
            None => self
                .conn
                .execute("DELETE FROM meta WHERE key LIKE 'engram_watermark:%'", [])?,
            Some(s) => self
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", [Self::engram_watermark_meta_key(s)])?,
        };
        Ok(runs_cleared + meta_cleared)
    }

    /// Clear `auto_trigger:*` cooldown entries in `meta` for a specific scope,
    /// or all scopes when `scope` is `None` or `Some("all")`.
    pub fn clear_auto_trigger_meta(&self, scope: Option<&str>) -> Result<usize> {
        let target = scope.map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        let deleted = match target {
            None => self
                .conn
                .execute("DELETE FROM meta WHERE key LIKE 'auto_trigger:%'", [])?,
            Some("global") => self
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", [Self::auto_trigger_meta_key(None)])?,
            Some(s) => self
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", [Self::auto_trigger_meta_key(Some(s))])?,
        };
        Ok(deleted)
    }

    /// Metadata key storing a per-scope Engram composite cursor watermark.
    pub fn engram_watermark_meta_key(scope: &str) -> String {
        format!("engram_watermark:{scope}")
    }

    /// Read the per-scope Engram cursor watermark from `meta`, falling back to
    /// `last_finished_run(Some(scope))` for legacy databases.
    pub fn get_engram_watermark(&self, scope: &str) -> Result<crate::engram::EngramWatermark> {
        if let Some(raw) = self.get_meta(&Self::engram_watermark_meta_key(scope))?
            && let Ok(wm) = serde_json::from_str::<crate::engram::EngramWatermark>(&raw)
        {
            return Ok(wm);
        }
        if let Some(run) = self.last_finished_run(Some(scope))?
            && (run.engram_watermark_id.is_some() || run.engram_watermark_at.is_some())
        {
            return Ok(crate::engram::EngramWatermark {
                max_id: run.engram_watermark_id,
                max_updated_at: run.engram_watermark_at,
            });
        }
        Ok(crate::engram::EngramWatermark::default())
    }

    /// Persist a per-scope Engram cursor watermark in `meta`.
    pub fn set_engram_watermark(&self, scope: &str, wm: &crate::engram::EngramWatermark) -> Result<()> {
        let encoded = serde_json::to_string(wm)?;
        self.set_meta(&Self::engram_watermark_meta_key(scope), &encoded)
    }

    /// Delete `memory_usage` rows matching `scope` (or all rows when `"all"`).
    pub fn delete_usage_for_scope(&self, scope: &str) -> Result<usize> {
        let deleted = if scope == "all" {
            self.conn.execute("DELETE FROM memory_usage", [])?
        } else {
            self.conn.execute("DELETE FROM memory_usage WHERE repo_id = ?1", [scope])?
        };
        Ok(deleted)
    }

    /// Delete `memory_usage` rows matching forgotten rollouts (`file:<rel>`),
    /// consolidated topic keys (`topic:<tk>`), or Engram observation IDs (`engram:<id>`).
    pub fn delete_usage_matching_forget(
        &self,
        rollout_rel_paths: &[String],
        topic_keys: &[String],
        engram_ids: &[i64],
    ) -> Result<usize> {
        let mut deleted = 0usize;
        for rel in rollout_rel_paths {
            let key = format!("file:{}", rel.trim_start_matches('/'));
            deleted += self
                .conn
                .execute("DELETE FROM memory_usage WHERE item_key = ?1", [key])?;
        }
        for tk in topic_keys {
            let key = format!("topic:{}", tk.trim().to_ascii_lowercase());
            deleted += self
                .conn
                .execute("DELETE FROM memory_usage WHERE LOWER(item_key) = ?1", [key])?;
        }
        for id in engram_ids {
            let key = format!("engram:{id}");
            deleted += self
                .conn
                .execute("DELETE FROM memory_usage WHERE item_key = ?1", [key])?;
        }
        Ok(deleted)
    }

    // -------------------------------------------------------------------- meta

    /// Metadata key tracking the last auto-consolidation trigger timestamp for a repo.
    pub fn auto_trigger_meta_key(repo_id: Option<&str>) -> String {
        format!("auto_trigger:{}", repo_id.unwrap_or("global"))
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---------------------------------------------------------- stage1_outputs

    fn stage1_select(&self) -> String {
        let cols = self.table_columns("stage1_outputs").unwrap_or_default();
        let first_seen = if cols.contains("first_seen_at") {
            "COALESCE(first_seen_at, source_updated_at) AS first_seen_at"
        } else {
            "source_updated_at AS first_seen_at"
        };
        format!(
            "SELECT conversation_id, scope, raw_memory, rollout_summary, rollout_slug, rollout_path, cwd,
                    git_branch, {first_seen}, source_updated_at, generated_at, run_id
             FROM stage1_outputs"
        )
    }

    pub fn upsert_stage1(&self, row: &Stage1Row) -> Result<()> {
        self.conn.execute(
            "INSERT INTO stage1_outputs (conversation_id, scope, raw_memory, rollout_summary, rollout_slug,
                                         rollout_path, cwd, git_branch, first_seen_at, source_updated_at, generated_at, run_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, COALESCE(?9, ?10), ?10, ?11, ?12)
             ON CONFLICT(conversation_id, scope) DO UPDATE SET
                raw_memory = excluded.raw_memory,
                rollout_summary = excluded.rollout_summary,
                rollout_slug = excluded.rollout_slug,
                rollout_path = excluded.rollout_path,
                cwd = excluded.cwd,
                git_branch = excluded.git_branch,
                first_seen_at = COALESCE(
                    stage1_outputs.first_seen_at,
                    excluded.first_seen_at,
                    stage1_outputs.source_updated_at,
                    excluded.source_updated_at
                ),
                source_updated_at = excluded.source_updated_at,
                generated_at = excluded.generated_at,
                run_id = excluded.run_id",
            params![
                row.conversation_id,
                row.scope,
                row.raw_memory,
                row.rollout_summary,
                row.rollout_slug,
                row.rollout_path,
                row.cwd,
                row.git_branch,
                row.first_seen_at,
                row.source_updated_at,
                row.generated_at,
                row.run_id
            ],
        )?;
        Ok(())
    }

    pub fn delete_stage1(&self, conversation_id: &str, scope: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM stage1_outputs WHERE conversation_id = ?1 AND scope = ?2",
            params![conversation_id, scope],
        )?;
        Ok(())
    }

    /// Delete all `stage1_outputs` rows produced by `run_id` (used for explicit cleanup/tests).
    pub fn delete_stage1_by_run(&self, run_id: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM stage1_outputs WHERE run_id = ?1", [run_id])?)
    }

    /// Delete all `stage1_outputs` rows for `scope` (or all scopes via `delete_stage1_all`).
    pub fn delete_stage1_for_scope(&self, scope: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM stage1_outputs WHERE scope = ?1", [scope])?)
    }

    /// Delete every row in `stage1_outputs`.
    pub fn delete_stage1_all(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM stage1_outputs", [])?)
    }

    /// Delete all `stage1_outputs` rows belonging to `conv_id` across every scope.
    pub fn delete_stage1_for_conversation(&self, conv_id: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM stage1_outputs WHERE conversation_id = ?1", [conv_id])?)
    }

    /// Distinct scopes currently present in `stage1_outputs`.
    pub fn distinct_stage1_scopes(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT scope FROM stage1_outputs ORDER BY scope")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// List all distinct scopes present in `stage1_outputs`, sorted ascending.
    pub fn list_all_stage1_scopes(&self) -> Result<Vec<String>> {
        self.distinct_stage1_scopes()
    }

    /// List all known non-global project `repo_id`s across `sessions`, `stage1_outputs`,
    /// and `consolidation_runs`, sorted ascending.
    pub fn list_known_repo_ids(&self) -> Result<Vec<String>> {
        let mut out = std::collections::BTreeSet::new();
        for sql in [
            "SELECT DISTINCT repo_id FROM sessions WHERE repo_id IS NOT NULL AND trim(repo_id) != '' AND repo_id != 'global'",
            "SELECT DISTINCT scope FROM stage1_outputs WHERE scope IS NOT NULL AND trim(scope) != '' AND scope != 'global'",
            "SELECT DISTINCT repo_id FROM consolidation_runs WHERE repo_id IS NOT NULL AND trim(repo_id) != '' AND repo_id != 'global'",
        ] {
            if let Ok(mut stmt) = self.conn.prepare(sql)
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for r in rows.flatten() {
                    let trimmed = r.trim();
                    if !trimmed.is_empty() && trimmed != "global" {
                        out.insert(trimmed.to_string());
                    }
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Return all `stage1_outputs` rows across every scope.
    pub fn all_stage1(&self) -> Result<Vec<Stage1Row>> {
        let sql = format!("{} ORDER BY scope, conversation_id", self.stage1_select());
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], stage1_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Delete stage-1 row(s) in `scope` whose derived rollout summary stem matches `stem`
    /// (ASCII-case-insensitively on sanitized stems to match lowercased Engram topic keys).
    pub fn delete_stage1_matching_stem(&self, scope: &str, stem: &str) -> Result<usize> {
        let target_norm = stem.trim().strip_suffix(".md").unwrap_or(stem.trim());
        let target_topic = crate::repo_id::sanitize_topic_stem(target_norm);
        let rows = self.stage1_for_scope(scope)?;
        let mut deleted = 0usize;
        for row in rows {
            let derived = stage1_row_stem(&row, Utc::now());
            let derived_topic = crate::repo_id::sanitize_topic_stem(&derived);
            if derived.eq_ignore_ascii_case(target_norm)
                || derived_topic.eq_ignore_ascii_case(&target_topic)
            {
                self.delete_stage1(&row.conversation_id, scope)?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Delete stage-1 row(s) in `scope` whose derived rollout summary stem matches `stem`.
    pub fn delete_stage1_by_stem(&self, scope: &str, stem: &str) -> Result<usize> {
        self.delete_stage1_matching_stem(scope, stem)
    }

    /// Physically prune stale `stage1_outputs` rows in `scope` older than `max_unused_days`
    /// unless pinned in Engram. Never touches the Engram SQLite database.
    pub fn prune_stale_stage1(
        &self,
        scope: &str,
        max_unused_days: u32,
        usage: &HashMap<String, UsageRow>,
        pinned_topics: &HashSet<String>,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        self.prune_expired_stage1(
            scope,
            max_unused_days,
            &HashSet::new(),
            max_unused_days,
            usage,
            pinned_topics,
            now,
        )
    }

    /// Physically prune expired `stage1_outputs` rows in `scope`, honoring `cited_thread_ids`
    /// (typically computed with `cited_thread_ids_from_summary` which matches BOTH
    /// `rollout_summaries/<file>.md` AND `thread_id=<id>`) with extended `cited_max_unused_days`.
    /// Never touches the Engram SQLite database.
    #[allow(clippy::too_many_arguments)]
    pub fn prune_expired_stage1(
        &self,
        scope: &str,
        max_unused_days: u32,
        cited_thread_ids: &HashSet<String>,
        cited_max_unused_days: u32,
        usage: &HashMap<String, UsageRow>,
        pinned_topics: &HashSet<String>,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        self.prune_stale_stage1_with_citations(
            scope,
            max_unused_days,
            cited_thread_ids,
            cited_max_unused_days,
            usage,
            pinned_topics,
            now,
        )
    }

    /// Physically prune stale `stage1_outputs` rows in `scope`, granting handbook-cited
    /// rollouts (matched by `thread_id`, `<stem>.md`, or `<stem>`) the extended
    /// `cited_max_unused_days` cutoff (project 90d, global 365d).
    /// Never touches the Engram SQLite database.
    #[allow(clippy::too_many_arguments)]
    pub fn prune_stale_stage1_with_citations(
        &self,
        scope: &str,
        max_unused_days: u32,
        cited_keys: &HashSet<String>,
        cited_max_unused_days: u32,
        usage: &HashMap<String, UsageRow>,
        pinned_topics: &HashSet<String>,
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let uncited_cutoff = now - chrono::Duration::days(i64::from(max_unused_days));
        let cited_cutoff = now - chrono::Duration::days(i64::from(cited_max_unused_days));
        let scope_rel = if scope == "global" {
            "global".to_string()
        } else {
            format!("projects/{scope}")
        };
        let pinned_lower: HashSet<String> = pinned_topics
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        let topic_usage = aggregate_topic_usage(usage);
        let rows = self.stage1_for_scope(scope)?;
        let mut pruned = 0usize;
        for row in rows {
            let generated_at = row
                .generated_at
                .as_deref()
                .and_then(parse_utc_timestamp)
                .unwrap_or(now);
            let stem = stage1_row_stem(&row, now);
            let tk_lower = crate::engram::topic_key(scope, &stem).to_ascii_lowercase();
            if pinned_lower.contains(&tk_lower) {
                continue;
            }
            let is_cited = cited_keys.contains(&row.conversation_id)
                || cited_keys.contains(&format!("{stem}.md"))
                || cited_keys.contains(&stem);
            let cutoff = if is_cited { cited_cutoff } else { uncited_cutoff };
            let file_key = format!("file:{scope_rel}/rollout_summaries/{stem}.md");
            let last_file = usage.get(&file_key).and_then(|u| u.last_usage.as_deref()).and_then(parse_utc_timestamp);
            let last_topic = topic_usage.get(&tk_lower).and_then(|(_, last)| *last);
            let effective_activity = last_file.into_iter().chain(last_topic).max().unwrap_or(generated_at);
            if effective_activity < cutoff {
                self.delete_stage1(&row.conversation_id, scope)?;
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    pub fn stage1_for_scope(&self, scope: &str) -> Result<Vec<Stage1Row>> {
        let sql = format!("{} WHERE scope = ?1 ORDER BY conversation_id", self.stage1_select());
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([scope], stage1_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn normalize_usage_item_key(item_key: &str) -> std::borrow::Cow<'_, str> {
    if let Some(tk) = item_key.strip_prefix("topic:") {
        std::borrow::Cow::Owned(format!("topic:{}", tk.trim().to_ascii_lowercase()))
    } else {
        std::borrow::Cow::Borrowed(item_key)
    }
}

/// Aggregate `(usage_count, max_last_usage)` for `topic:<topic_key>` rows in `memory_usage`,
/// normalizing ASCII-case-insensitively so legacy mixed-case rows and Engram v3 lowercase
/// rows coalesce seamlessly.
pub fn aggregate_topic_usage(
    usage: &HashMap<String, UsageRow>,
) -> HashMap<String, (u64, Option<DateTime<Utc>>)> {
    let mut out: HashMap<String, (u64, Option<DateTime<Utc>>)> = HashMap::new();
    for (key, row) in usage {
        if let Some(tk) = key.strip_prefix("topic:") {
            let norm = tk.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            let count = row.usage_count.max(0) as u64;
            let last = row.last_usage.as_deref().and_then(parse_utc_timestamp);
            let entry = out.entry(norm).or_insert((0, None));
            entry.0 = entry.0.saturating_add(count);
            entry.1 = match (entry.1, last) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
    }
    out
}

fn stage1_row_stem(row: &Stage1Row, fallback: DateTime<Utc>) -> String {
    let generated_at = row
        .generated_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .unwrap_or(fallback);
    let source_updated_at = row
        .source_updated_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .unwrap_or(generated_at);
    let first_seen_at = row
        .first_seen_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .or(Some(source_updated_at));
    let rec = Stage1Record {
        thread_id: row.conversation_id.clone(),
        first_seen_at,
        source_updated_at,
        generated_at,
        raw_memory: String::new(),
        rollout_summary: String::new(),
        rollout_slug: row.rollout_slug.clone(),
        rollout_path: PathBuf::new(),
        cwd: PathBuf::new(),
        git_branch: row.git_branch.clone(),
        usage_count: 0,
        last_usage: None,
        pinned: false,
    };
    rollout_summary_file_stem(&rec)
}

fn stage1_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Stage1Row> {
    Ok(Stage1Row {
        conversation_id: r.get(0)?,
        scope: r.get(1)?,
        raw_memory: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        rollout_summary: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        rollout_slug: r.get(4)?,
        rollout_path: r.get(5)?,
        cwd: r.get(6)?,
        git_branch: r.get(7)?,
        first_seen_at: r.get(8)?,
        source_updated_at: r.get(9)?,
        generated_at: r.get(10)?,
        run_id: r.get(11)?,
    })
}

fn is_run_lease_active(row: &RunRow, now: DateTime<Utc>, fallback_window: chrono::Duration) -> bool {
    if let Some(exp_str) = row.lease_expires_at.as_deref()
        && let Some(exp) = parse_utc_timestamp(exp_str)
    {
        return exp > now;
    }
    row.started_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .is_some_and(|started| now.signed_duration_since(started) < fallback_window)
}

fn session_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        conversation_id: r.get(0)?,
        source_path: r.get(1)?,
        repo_id: r.get(2)?,
        last_mtime: r.get(3)?,
        last_line_count: r.get(4)?,
        consolidated_at: r.get(5)?,
        status: r.get(6)?,
        run_id: r.get(7)?,
        fail_count: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
        retry_after: r.get(9)?,
        last_error: r.get(10)?,
    })
}

fn usage_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    Ok(UsageRow {
        item_key: r.get(0)?,
        kind: r.get(1)?,
        repo_id: r.get(2)?,
        usage_count: r.get(3)?,
        last_usage: r.get(4)?,
        created_at: r.get(5)?,
    })
}

fn run_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: r.get(0)?,
        started_at: r.get(1)?,
        finished_at: r.get(2)?,
        repo_id: r.get(3)?,
        sessions_processed: r.get(4)?,
        engram_synced: r.get(5)?,
        commit_sha: r.get(6)?,
        status: r.get(7)?,
        engram_watermark_id: r.get(8)?,
        engram_watermark_at: r.get(9)?,
        staging_dir: r.get(10)?,
        duration_ms: r.get(11)?,
        extracted_count: r.get(12)?,
        noop_count: r.get(13)?,
        failed_count: r.get(14)?,
        error_message: r.get(15)?,
        lease_expires_at: r.get(16)?,
        owner_token: r.get(17)?,
    })
}

fn is_corruption(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(sqlite) = cause.downcast_ref::<rusqlite::Error>() {
            matches!(
                sqlite.sqlite_error_code(),
                Some(rusqlite::ErrorCode::NotADatabase) | Some(rusqlite::ErrorCode::DatabaseCorrupt)
            )
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn db() -> (TempDir, StateDb) {
        let tmp = TempDir::new().unwrap();
        let db = StateDb::open(&tmp.path().join("nested/state.db")).unwrap();
        (tmp, db)
    }

    #[test]
    fn creates_schema_in_wal_mode() {
        let (_tmp, db) = db();
        let mode: String = db.conn().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        for (table, _) in TABLES {
            let n: i64 = db
                .conn()
                .query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1", [table], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1, "{table}");
        }
        let v: i64 = db.conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn migrates_legacy_tables_additively() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (conversation_id TEXT PRIMARY KEY, status TEXT);
                 INSERT INTO sessions VALUES ('c1', 'noop');
                 CREATE TABLE memory_usage (item_key TEXT PRIMARY KEY);",
            )
            .unwrap();
        }
        let db = StateDb::open(&path).unwrap();
        let row = db.get_session("c1").unwrap().unwrap();
        assert_eq!(row.status.as_deref(), Some("noop"));
        assert_eq!(row.last_mtime, None);
        db.record_usage("file:x", "file", None, Utc::now()).unwrap();
        assert_eq!(db.usage("file:x").unwrap().unwrap().usage_count, 1);
        // Re-opening is idempotent.
        drop(db);
        StateDb::open(&path).unwrap();
    }

    #[test]
    fn open_readonly_supports_legacy_v3_schema_without_v4_columns() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (conversation_id TEXT PRIMARY KEY, source_path TEXT, repo_id TEXT,
                    last_mtime REAL, last_line_count INTEGER, consolidated_at TEXT, status TEXT, run_id TEXT);
                 INSERT INTO sessions VALUES ('c1', '/t.jsonl', 'demo__12345678', 10.0, 5, '2026-12-23T00:00:00Z', 'consolidated', 'r1');
                 CREATE TABLE consolidation_runs (run_id TEXT PRIMARY KEY, started_at TEXT, finished_at TEXT,
                    repo_id TEXT, sessions_processed INTEGER, engram_synced INTEGER, commit_sha TEXT, status TEXT);
                 INSERT INTO consolidation_runs VALUES ('r1', '2026-12-23T00:00:00Z', '2026-12-23T00:01:00Z', 'demo__12345678', 1, 2, 'abc', 'finished');",
            )
            .unwrap();
        }
        let ro = StateDb::open_readonly(&path).unwrap().unwrap();
        let sessions = ro.all_sessions().unwrap();
        assert_eq!(sessions["c1"].fail_count, 0);
        assert_eq!(sessions["c1"].retry_after, None);
        let run = ro.last_finished_run(Some("demo__12345678")).unwrap().unwrap();
        assert_eq!(run.commit_sha.as_deref(), Some("abc"));
        assert_eq!(ro.recent_runs(5).unwrap().len(), 1);
        assert!(!ro.has_active_lease_for_scope(Some("demo__12345678"), Utc::now(), chrono::Duration::minutes(30)).unwrap());
    }

    #[test]
    fn corrupt_db_is_moved_aside() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        fs::write(&path, b"this is definitely not sqlite, just garbage bytes......").unwrap();
        assert!(StateDb::open(&path).is_err());
        let db = StateDb::open_resilient(&path).unwrap();
        db.record_usage("k", "file", None, Utc::now()).unwrap();
        let backups: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[test]
    fn usage_counter_increments() {
        let (_tmp, db) = db();
        let t1 = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z").unwrap().with_timezone(&Utc);
        db.record_usage("engram:42", "engram", Some("r__12345678"), t1).unwrap();
        db.record_usage("engram:42", "engram", Some("r__12345678"), t2).unwrap();
        let row = db.usage("engram:42").unwrap().unwrap();
        assert_eq!(row.usage_count, 2);
        assert_eq!(row.last_usage.as_deref(), Some("2026-02-01T00:00:00Z"));
        assert_eq!(row.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(db.all_usage().unwrap().len(), 1);
    }

    #[test]
    fn sessions_and_runs_roundtrip() {
        let (_tmp, db) = db();
        let now = Utc::now();
        db.set_session_status("c1", "/p/t.jsonl", Some("r__12345678"), status::PENDING, "run1", now).unwrap();
        let mut row = db.get_session("c1").unwrap().unwrap();
        assert_eq!(row.status.as_deref(), Some(status::PENDING));
        assert_eq!(row.last_mtime, None);
        row.last_mtime = Some(123.5);
        row.last_line_count = Some(10);
        row.status = Some(status::CONSOLIDATED.into());
        row.consolidated_at = Some(now_rfc3339(now));
        db.upsert_session(&row, now).unwrap();
        // Status update keeps the watermark.
        db.set_session_status("c1", "/p/t.jsonl", None, status::EXTRACTED, "run2", now).unwrap();
        let got = db.get_session("c1").unwrap().unwrap();
        assert_eq!(got.last_mtime, Some(123.5));
        assert_eq!(got.repo_id.as_deref(), Some("r__12345678"));
        assert_eq!(db.all_sessions().unwrap().len(), 1);

        db.start_run("run1", "r__12345678", Path::new("/s"), now).unwrap();
        assert_eq!(db.last_finished_run(None).unwrap(), None);
        db.finish_run("run1", "r__12345678", 3, 2, Some("abc"), Some(7), Some("2026-01-01T00:00:00Z"), now).unwrap();
        let run = db.last_finished_run(Some("r__12345678")).unwrap().unwrap();
        assert_eq!(run.commit_sha.as_deref(), Some("abc"));
        assert_eq!(run.engram_watermark_id, Some(7));
        assert_eq!(run.status.as_deref(), Some("finished"));
        assert!(db.last_finished_run(Some("other__00000000")).unwrap().is_none());
    }

    #[test]
    fn stage1_roundtrip() {
        let (_tmp, db) = db();
        let mut row = Stage1Row {
            conversation_id: "c1".into(),
            scope: "global".into(),
            raw_memory: "m".into(),
            rollout_summary: "s".into(),
            rollout_slug: Some("slug".into()),
            rollout_path: None,
            cwd: None,
            git_branch: None,
            first_seen_at: Some("2026-12-20T23:55:00Z".into()),
            source_updated_at: Some("2026-12-20T23:55:00Z".into()),
            generated_at: Some("2026-12-20T23:56:00Z".into()),
            run_id: Some("r".into()),
        };
        db.upsert_stage1(&row).unwrap();
        row.raw_memory = "m2".into();
        // Resumed multi-day session updates source_updated_at & passes a newer first_seen_at,
        // but DB MUST preserve the original first_seen_at so filename date stays stable.
        row.first_seen_at = Some("2026-12-22T01:00:00Z".into());
        row.source_updated_at = Some("2026-12-22T01:00:00Z".into());
        db.upsert_stage1(&row).unwrap();
        let rows = db.stage1_for_scope("global").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].raw_memory, "m2");
        assert_eq!(rows[0].first_seen_at.as_deref(), Some("2026-12-20T23:55:00Z"));
        assert_eq!(rows[0].source_updated_at.as_deref(), Some("2026-12-22T01:00:00Z"));
        db.delete_stage1("c1", "global").unwrap();
        assert!(db.stage1_for_scope("global").unwrap().is_empty());
    }

    #[test]
    fn meta_roundtrip_and_auto_trigger_key() {
        let (_tmp, db) = db();
        let key = StateDb::auto_trigger_meta_key(Some("demo__12345678"));
        assert_eq!(key, "auto_trigger:demo__12345678");
        assert_eq!(StateDb::auto_trigger_meta_key(None), "auto_trigger:global");
        assert_eq!(db.get_meta(&key).unwrap(), None);
        db.set_meta(&key, "2026-12-23T09:00:00Z").unwrap();
        assert_eq!(db.get_meta(&key).unwrap().as_deref(), Some("2026-12-23T09:00:00Z"));
        db.set_meta(&key, "2026-12-23T10:30:00Z").unwrap();
        assert_eq!(db.get_meta(&key).unwrap().as_deref(), Some("2026-12-23T10:30:00Z"));
    }

    #[test]
    fn in_flight_run_respects_window_and_timestamp_formats() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let window = chrono::Duration::minutes(30);
        assert!(!db.has_in_flight_run(now, window).unwrap());

        // Stale unfinished run (35 min ago) does not block.
        db.start_run("stale", "r__12345678", Path::new("/s"), now - chrono::Duration::minutes(35)).unwrap();
        assert!(!db.has_in_flight_run(now, window).unwrap());

        // Recent unfinished run (10 min ago) blocks.
        db.start_run("active", "r__12345678", Path::new("/s"), now - chrono::Duration::minutes(10)).unwrap();
        assert!(db.has_in_flight_run(now, window).unwrap());

        // Finishing the run clears the in-flight status.
        db.finish_run("active", "r__12345678", 1, 0, None, None, None, now).unwrap();
        assert!(!db.has_in_flight_run(now, window).unwrap());

        // SQLite space-separated UTC datetime format is also recognized.
        db.conn()
            .execute(
                "INSERT INTO consolidation_runs (run_id, started_at, repo_id) VALUES ('sqlfmt', '2026-12-23 09:50:00', 'r__12345678')",
                [],
            )
            .unwrap();
        assert!(db.has_in_flight_run(now, window).unwrap());
    }

    #[test]
    fn leases_fail_run_session_backoff_prune_and_recent_runs() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let fallback = chrono::Duration::minutes(30);

        let exp = now_rfc3339(now + chrono::Duration::minutes(20));
        db.start_run_with_lease("r1", "repo-a", Path::new("/s1"), "tok1", &exp, now).unwrap();
        assert!(db.has_active_lease_for_scope(Some("repo-a"), now, fallback).unwrap());
        assert!(!db.has_active_lease_for_scope(Some("repo-b"), now, fallback).unwrap());
        assert!(db.active_workspace_lease(now, fallback).unwrap().is_some());

        // fail_run immediately releases lease and records audit row.
        db.fail_run("r1", "summary missing heading", Some(1234), now + chrono::Duration::seconds(5)).unwrap();
        assert!(!db.has_active_lease_for_scope(Some("repo-a"), now, fallback).unwrap());
        assert!(db.last_finished_run(Some("repo-a")).unwrap().is_none(), "failed run must not count as finished");
        let recent = db.recent_runs(5).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].status.as_deref(), Some("failed"));
        assert_eq!(recent[0].error_message.as_deref(), Some("summary missing heading"));
        assert_eq!(recent[0].duration_ms, Some(1234));

        // Session backoff increments fail_count and sets retry_after.
        db.mark_session_failed("s1", "/t.jsonl", Some("repo-a"), "r1", "bad json", 3600, Some(100.0), now).unwrap();
        let s = db.get_session("s1").unwrap().unwrap();
        assert_eq!(s.fail_count, 1);
        assert_eq!(s.status.as_deref(), Some(status::FAILED));
        assert!(s.retry_after.is_some());

        // Prune stale stage1 respects pinned topics and topic heat.
        let old_ts = now_rfc3339(now - chrono::Duration::days(45));
        let fresh_ts = now_rfc3339(now - chrono::Duration::days(2));
        for (cid, slug, gen_ts) in [("old-cold", "cold", &old_ts), ("old-pin", "pin", &old_ts), ("old-hot", "hot", &old_ts), ("fresh", "fresh", &fresh_ts)] {
            db.upsert_stage1(&Stage1Row {
                conversation_id: cid.into(),
                scope: "repo-a".into(),
                raw_memory: "m".into(),
                rollout_summary: "s".into(),
                rollout_slug: Some(slug.into()),
                rollout_path: None,
                cwd: None,
                git_branch: None,
                first_seen_at: Some(gen_ts.clone()),
                source_updated_at: Some(gen_ts.clone()),
                generated_at: Some(gen_ts.clone()),
                run_id: Some("r1".into()),
            }).unwrap();
        }
        let rows = db.stage1_for_scope("repo-a").unwrap();
        let stem_of = |cid: &str| {
            let r = rows.iter().find(|r| r.conversation_id == cid).unwrap();
            let gen_dt = parse_utc_timestamp(r.generated_at.as_deref().unwrap()).unwrap();
            let rec = Stage1Record {
                thread_id: r.conversation_id.clone(),
                first_seen_at: r.first_seen_at.as_deref().and_then(parse_utc_timestamp),
                source_updated_at: gen_dt,
                generated_at: gen_dt,
                raw_memory: String::new(),
                rollout_summary: String::new(),
                rollout_slug: r.rollout_slug.clone(),
                rollout_path: PathBuf::new(),
                cwd: PathBuf::new(),
                git_branch: None,
                usage_count: 0,
                last_usage: None,
                pinned: false,
            };
            rollout_summary_file_stem(&rec)
        };
        let pin_stem = stem_of("old-pin");
        let hot_stem = stem_of("old-hot");
        let pinned = HashSet::from([crate::engram::topic_key("repo-a", &pin_stem)]);
        let hot_key = format!("topic:{}", crate::engram::topic_key("repo-a", &hot_stem));
        db.record_usage(&hot_key, "topic", Some("repo-a"), now - chrono::Duration::days(1)).unwrap();
        let usage = db.all_usage().unwrap();
        let pruned = db.prune_stale_stage1("repo-a", 30, &usage, &pinned, now).unwrap();
        assert_eq!(pruned, 1);
        let remaining: Vec<String> = db.stage1_for_scope("repo-a").unwrap().into_iter().map(|r| r.conversation_id).collect();
        assert_eq!(remaining, vec!["fresh", "old-hot", "old-pin"]);

        // delete_stage1_by_stem removes the matching entry.
        assert_eq!(db.delete_stage1_by_stem("repo-a", &pin_stem).unwrap(), 1);
        assert_eq!(db.stage1_for_scope("repo-a").unwrap().len(), 2);
    }

    #[test]
    fn ownership_heartbeat_citations_and_control_helpers() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let exp1 = now_rfc3339(now + chrono::Duration::minutes(15));
        let exp2 = now_rfc3339(now + chrono::Duration::minutes(45));
        db.start_run_with_lease("r-own", "repo-a", Path::new("/s"), "tok-a", &exp1, now).unwrap();

        assert!(db.verify_run_owner("r-own", "tok-a", now).unwrap());
        assert!(!db.verify_run_owner("r-own", "tok-b", now).unwrap());
        assert!(db.heartbeat_run_lease("r-own", "tok-a", &exp2, now).unwrap());
        assert!(!db.heartbeat_run_lease("r-own", "tok-b", &exp2, now).unwrap());
        assert!(db.has_active_workspace_lease(now, chrono::Duration::minutes(30)).unwrap());
        assert_eq!(db.get_run("r-own").unwrap().unwrap().lease_expires_at.as_deref(), Some(exp2.as_str()));

        db.fail_run("r-own", "aborted", None, now).unwrap();
        assert!(!db.verify_run_owner("r-own", "tok-a", now).unwrap());
        assert!(!db.heartbeat_run_lease("r-own", "tok-a", &exp2, now).unwrap());
        assert!(!db.has_active_workspace_lease(now, chrono::Duration::minutes(30)).unwrap());

        // Index exists.
        let idx_count: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_runs_repo_started'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 1);

        // Citation-extended pruning (30d uncited, 90d cited).
        let ts_60d = now_rfc3339(now - chrono::Duration::days(60));
        let ts_120d = now_rfc3339(now - chrono::Duration::days(120));
        for (cid, slug, ts, run_id) in [
            ("c-uncited", "uncited", &ts_60d, "r-keep"),
            ("c-cited", "cited", &ts_60d, "r-keep"),
            ("c-cited-old", "cited_old", &ts_120d, "r-drop"),
        ] {
            db.upsert_stage1(&Stage1Row {
                conversation_id: cid.into(),
                scope: "repo-c".into(),
                raw_memory: "m".into(),
                rollout_summary: "s".into(),
                rollout_slug: Some(slug.into()),
                rollout_path: None,
                cwd: None,
                git_branch: None,
                first_seen_at: Some(ts.clone()),
                source_updated_at: Some(ts.clone()),
                generated_at: Some(ts.clone()),
                run_id: Some(run_id.into()),
            })
            .unwrap();
        }
        let rows = db.stage1_for_scope("repo-c").unwrap();
        let cited_stem = stage1_row_stem(rows.iter().find(|r| r.conversation_id == "c-cited").unwrap(), now);
        let cited_old_stem = stage1_row_stem(rows.iter().find(|r| r.conversation_id == "c-cited-old").unwrap(), now);
        let cited = HashSet::from([format!("{cited_stem}.md"), format!("{cited_old_stem}.md")]);
        let pruned = db
            .prune_stale_stage1_with_citations("repo-c", 30, &cited, 90, &HashMap::new(), &HashSet::new(), now)
            .unwrap();
        assert_eq!(pruned, 2);
        let rem: Vec<_> = db.stage1_for_scope("repo-c").unwrap().into_iter().map(|r| r.conversation_id).collect();
        assert_eq!(rem, vec!["c-cited"]);

        // delete_stage1_by_run / delete_stage1_for_conversation / delete_stage1_for_scope / reset_sessions / list_failed_sessions.
        assert_eq!(db.delete_stage1_by_run("r-keep").unwrap(), 1);
        assert!(db.stage1_for_scope("repo-c").unwrap().is_empty());

        db.mark_session_failed("sf1", "/a.jsonl", Some("repo-a"), "r1", "err", 60, None, now).unwrap();
        db.mark_session_failed("sf2", "/b.jsonl", Some("repo-b"), "r1", "err", 60, None, now + chrono::Duration::seconds(1)).unwrap();
        let failed = db.list_failed_sessions(10).unwrap();
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0].conversation_id, "sf2");
        assert_eq!(db.reset_sessions_for_scope("repo-a").unwrap(), 1);
        assert_eq!(db.list_failed_sessions(10).unwrap().len(), 1);
        assert_eq!(db.reset_session_for_conversation("sf2").unwrap(), 1);
        assert!(db.list_failed_sessions(10).unwrap().is_empty());
    }

    #[test]
    fn heartbeat_never_resurrects_expired_lease_and_expire_stale_runs_marks_failed() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let expired_at = now_rfc3339(now - chrono::Duration::seconds(1));
        let fresh_exp = now_rfc3339(now + chrono::Duration::minutes(20));

        db.start_run_with_lease("r-stale", "repo-a", Path::new("/s1"), "r-stale", &expired_at, now - chrono::Duration::minutes(40))
            .unwrap();
        db.start_run_with_lease("r-live", "repo-b", Path::new("/s2"), "r-live", &fresh_exp, now)
            .unwrap();

        // Expired lease MUST NOT resurrect via heartbeat!
        let extended = now_rfc3339(now + chrono::Duration::minutes(30));
        assert!(!db.heartbeat_run_lease("r-stale", "r-stale", &extended, now).unwrap());
        assert!(db.heartbeat_run_lease("r-live", "r-live", &extended, now).unwrap());

        // expire_stale_runs closes r-stale as failed ('lease expired') without touching r-live.
        assert_eq!(db.expire_stale_runs(now).unwrap(), 1);
        let stale = db.get_run("r-stale").unwrap().unwrap();
        assert_eq!(stale.status.as_deref(), Some("failed"));
        assert_eq!(stale.error_message.as_deref(), Some("lease expired"));
        assert!(stale.finished_at.is_some());
        assert!(stale.lease_expires_at.is_none());

        let live = db.get_run("r-live").unwrap().unwrap();
        assert_eq!(live.status.as_deref(), Some("prepared"));
        assert!(live.finished_at.is_none());
    }

    #[test]
    fn mark_session_failed_preserves_consolidated_mtime_and_forgotten_tombstone() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let consolidated_at = now_rfc3339(now - chrono::Duration::hours(2));
        db.upsert_session(
            &SessionRow {
                conversation_id: "resumed-1".into(),
                source_path: Some("/t.jsonl".into()),
                repo_id: Some("repo-a".into()),
                last_mtime: Some(1000.0),
                last_line_count: Some(10),
                consolidated_at: Some(consolidated_at.clone()),
                status: Some(status::CONSOLIDATED.into()),
                run_id: Some("r1".into()),
                fail_count: 0,
                retry_after: None,
                last_error: None,
            },
            now,
        )
        .unwrap();

        // Failed re-extraction on a newer mtime (2000.0) MUST preserve consolidated last_mtime (1000.0).
        db.mark_session_failed(
            "resumed-1",
            "/t.jsonl",
            Some("repo-a"),
            "r2",
            "timeout",
            3600,
            Some(2000.0),
            now,
        )
        .unwrap();
        let row = db.get_session("resumed-1").unwrap().unwrap();
        assert_eq!(row.status.as_deref(), Some(status::FAILED));
        assert_eq!(row.fail_count, 1);
        assert_eq!(row.last_mtime, Some(1000.0));
        assert_eq!(row.consolidated_at.as_deref(), Some(consolidated_at.as_str()));
        assert!(row.retry_after.is_some());

        // mark_session_forgotten sets permanent tombstone and clears error/retry state.
        assert_eq!(db.mark_session_forgotten("resumed-1", now).unwrap(), 1);
        let f = db.get_session("resumed-1").unwrap().unwrap();
        assert_eq!(f.status.as_deref(), Some(status::FORGOTTEN));
        assert_eq!(f.fail_count, 0);
        assert_eq!(f.retry_after, None);
        assert_eq!(f.last_error, None);

        // mark_project_sessions_for_global_reextract resets consolidated project sessions
        // while NEVER un-forgetting tombstones.
        db.upsert_session(
            &SessionRow {
                conversation_id: "proj-ok".into(),
                source_path: Some("/p.jsonl".into()),
                repo_id: Some("repo-a".into()),
                last_mtime: Some(500.0),
                last_line_count: Some(5),
                consolidated_at: Some(consolidated_at),
                status: Some(status::CONSOLIDATED.into()),
                run_id: Some("r1".into()),
                fail_count: 0,
                retry_after: None,
                last_error: None,
            },
            now,
        )
        .unwrap();
        assert_eq!(db.mark_project_sessions_for_global_reextract().unwrap(), 1);
        assert_eq!(db.get_session("resumed-1").unwrap().unwrap().status.as_deref(), Some(status::FORGOTTEN));
        let re = db.get_session("proj-ok").unwrap().unwrap();
        assert_eq!(re.consolidated_at, None);
        assert_eq!(re.status, None);
        assert_eq!(re.last_mtime, None);
    }

    #[test]
    fn prune_expired_stage1_honors_cited_thread_ids_and_scope_helpers() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-23T10:00:00Z").unwrap().with_timezone(&Utc);
        let ts_60d = now_rfc3339(now - chrono::Duration::days(60));
        for cid in ["tid-cited", "tid-uncited"] {
            db.upsert_stage1(&Stage1Row {
                conversation_id: cid.into(),
                scope: "repo-z".into(),
                raw_memory: "m".into(),
                rollout_summary: "s".into(),
                rollout_slug: Some(cid.into()),
                rollout_path: None,
                cwd: None,
                git_branch: None,
                first_seen_at: Some(ts_60d.clone()),
                source_updated_at: Some(ts_60d.clone()),
                generated_at: Some(ts_60d.clone()),
                run_id: Some("r1".into()),
            })
            .unwrap();
        }
        let cited_tids = HashSet::from(["tid-cited".to_string()]);
        let pruned = db
            .prune_expired_stage1("repo-z", 30, &cited_tids, 90, &HashMap::new(), &HashSet::new(), now)
            .unwrap();
        assert_eq!(pruned, 1);
        let rem = db.stage1_for_scope("repo-z").unwrap();
        assert_eq!(rem.len(), 1);
        assert_eq!(rem[0].conversation_id, "tid-cited");

        // Watermark, cooldown, and scope discovery helpers.
        db.finish_run("r-w1", "repo-z", 1, 0, None, Some(42), Some("2026-12-20T00:00:00Z"), now).unwrap();
        db.set_engram_watermark("global", &crate::engram::EngramWatermark {
            max_id: Some(7),
            max_updated_at: Some("2026-12-20 00:00:00".into()),
        }).unwrap();
        db.set_meta(&StateDb::auto_trigger_meta_key(Some("repo-z")), "2026-12-23T09:00:00Z").unwrap();
        db.set_meta(&StateDb::auto_trigger_meta_key(None), "2026-12-23T09:00:00Z").unwrap();

        assert_eq!(db.list_all_stage1_scopes().unwrap(), vec!["repo-z"]);
        assert_eq!(db.list_known_repo_ids().unwrap(), vec!["repo-z"]);

        assert!(db.clear_engram_watermarks_for_scope(Some("repo-z")).unwrap() >= 1);
        assert_eq!(db.get_engram_watermark("repo-z").unwrap().max_id, None);
        assert_eq!(db.get_engram_watermark("global").unwrap().max_id, Some(7));

        assert_eq!(db.clear_auto_trigger_meta(Some("repo-z")).unwrap(), 1);
        assert!(db.get_meta(&StateDb::auto_trigger_meta_key(Some("repo-z"))).unwrap().is_none());
        assert!(db.get_meta(&StateDb::auto_trigger_meta_key(None)).unwrap().is_some());
        assert_eq!(db.clear_auto_trigger_meta(None).unwrap(), 1);
    }

    #[test]
    fn prune_and_usage_match_mixed_case_hash4_against_lowercased_engram_topics() {
        let (_tmp, db) = db();
        let now = DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z").unwrap().with_timezone(&Utc);
        let old_ts = now_rfc3339(now - chrono::Duration::days(45));

        // Pick conversation IDs whose Base62 `-<hash4>` contains at least one uppercase letter.
        let mut mixed_ids = Vec::new();
        for idx in 0..100 {
            let cid = format!("conv-mixed-case-{idx}");
            let row = Stage1Row {
                conversation_id: cid.clone(),
                scope: "demo-repo__682b7cf6".into(),
                raw_memory: "m".into(),
                rollout_summary: "s".into(),
                rollout_slug: Some("foo".into()),
                rollout_path: None,
                cwd: None,
                git_branch: None,
                first_seen_at: Some(old_ts.clone()),
                source_updated_at: Some(old_ts.clone()),
                generated_at: Some(old_ts.clone()),
                run_id: Some("r1".into()),
            };
            let stem = stage1_row_stem(&row, now);
            if stem.chars().any(|c| c.is_ascii_uppercase()) {
                mixed_ids.push((row, stem));
                if mixed_ids.len() == 4 {
                    break;
                }
            }
        }
        assert_eq!(mixed_ids.len(), 4, "expected 4 mixed-case Base62 stems");
        for (row, _) in &mixed_ids {
            db.upsert_stage1(row).unwrap();
        }
        let (pin_row, pin_stem) = &mixed_ids[0];
        let (hot_lower_row, hot_lower_stem) = &mixed_ids[1];
        let (hot_legacy_row, hot_legacy_stem) = &mixed_ids[2];
        let (cold_row, _) = &mixed_ids[3];

        // 1) Pinned topic stored lowercased by real engram 3.9.0 protects mixed-case stem.
        let pinned = HashSet::from([format!(
            "consolidated/demo-repo__682b7cf6/{}",
            crate::repo_id::sanitize_topic_stem(pin_stem).to_ascii_lowercase()
        )]);

        // 2) Lowercased `topic:` heat from hooks protects mixed-case stem.
        let hot_lower_key = format!(
            "topic:consolidated/demo-repo__682b7cf6/{}",
            crate::repo_id::sanitize_topic_stem(hot_lower_stem).to_ascii_lowercase()
        );
        db.record_usage(&hot_lower_key, "topic", Some("demo-repo__682b7cf6"), now - chrono::Duration::days(1))
            .unwrap();

        // 3) Legacy mixed-case `topic:` row directly in SQLite ALSO protects mixed-case stem.
        let hot_legacy_mixed_key = format!(
            "topic:consolidated/demo-repo__682b7cf6/{}",
            crate::repo_id::sanitize_topic_stem(hot_legacy_stem)
        );
        assert!(hot_legacy_mixed_key.chars().any(|c| c.is_ascii_uppercase()));
        let recent_ts = now_rfc3339(now - chrono::Duration::days(1));
        db.conn()
            .execute(
                "INSERT INTO memory_usage (item_key, kind, repo_id, usage_count, last_usage, created_at)
                 VALUES (?1, 'topic', 'demo-repo__682b7cf6', 2, ?2, ?2)",
                params![&hot_legacy_mixed_key, &recent_ts],
            )
            .unwrap();

        let usage = db.all_usage().unwrap();
        let pruned = db
            .prune_stale_stage1("demo-repo__682b7cf6", 30, &usage, &pinned, now)
            .unwrap();
        assert_eq!(pruned, 1, "only cold row should be pruned");
        let rem: HashSet<String> = db
            .stage1_for_scope("demo-repo__682b7cf6")
            .unwrap()
            .into_iter()
            .map(|r| r.conversation_id)
            .collect();
        assert!(rem.contains(&pin_row.conversation_id));
        assert!(rem.contains(&hot_lower_row.conversation_id));
        assert!(rem.contains(&hot_legacy_row.conversation_id));
        assert!(!rem.contains(&cold_row.conversation_id));

        // 4) delete_usage_matching_forget removes BOTH legacy mixed-case and canonical lowercase `topic:` rows.
        let deleted_usage = db
            .delete_usage_matching_forget(
                &[],
                &[
                    crate::engram::topic_key("demo-repo__682b7cf6", hot_lower_stem),
                    crate::engram::topic_key("demo-repo__682b7cf6", hot_legacy_stem),
                ],
                &[],
            )
            .unwrap();
        assert_eq!(deleted_usage, 2);
        assert!(db.all_usage().unwrap().is_empty());

        // 5) delete_stage1_by_stem matches when given a lowercased topic stem.
        assert_eq!(
            db.delete_stage1_by_stem("demo-repo__682b7cf6", &pin_stem.to_ascii_lowercase())
                .unwrap(),
            1
        );
    }
}
