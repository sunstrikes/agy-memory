//! Engram integration.
//!
//! * [`EngramReader`]: read-only access to `$ENGRAM_DATA_DIR/engram.db`
//!   (default `~/.engram/engram.db`) to pull observations added/updated since
//!   the last consolidation watermark. Column sets are probed at runtime so
//!   schema drift degrades gracefully; a missing DB is simply "no data".
//! * [`engram_save`]: upserts curated summaries through the real CLI
//!   (`engram save <title> <content> --type T --project P [--scope S] --topic K`),
//!   where saving twice with the same `--topic` updates the observation in place.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde::{Deserialize, Serialize};

/// Prefix of topic keys written by `consolidate finalize`; such observations
/// are excluded when reading so consolidation never feeds on its own output.
pub const CONSOLIDATED_TOPIC_PREFIX: &str = "consolidated/";
/// Linux `MAX_ARG_STRLEN` is 128 KiB; stay well below it.
const MAX_CONTENT_BYTES: usize = 100 * 1024;
/// Default timeout for mutating `engram` CLI invocations (`engram delete`).
const ENGRAM_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_QUERY_IDS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngramObservation {
    pub id: i64,
    #[serde(rename = "type")]
    pub obs_type: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub project: Option<String>,
    pub scope: Option<String>,
    pub topic_key: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngramWatermark {
    pub max_id: Option<i64>,
    pub max_updated_at: Option<String>,
}

/// Paginated oldest-first batch returned by [`EngramReader::fetch_since_batch`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngramFetchBatch {
    pub observations: Vec<EngramObservation>,
    pub batch_watermark: EngramWatermark,
    pub has_more: bool,
}

pub struct EngramReader {
    conn: Connection,
    cols: HashSet<String>,
    /// Cached FTS5 availability: `None` if `observations_fts` is absent/empty,
    /// `Some(true)` if using `trigram`, `Some(false)` otherwise.
    fts_is_trigram: Option<bool>,
}

impl EngramReader {
    /// `Ok(None)` when the DB file or the `observations` table does not exist.
    pub fn open(db_path: &Path) -> Result<Option<EngramReader>> {
        if !db_path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("open {}", db_path.display()))?;
        conn.busy_timeout(Duration::from_millis(2000))?;
        let mut cols = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(observations)")?;
            for name in stmt.query_map([], |r| r.get::<_, String>(1))? {
                cols.insert(name?.to_lowercase());
            }
        }
        if !cols.contains("id") || !cols.contains("content") {
            return Ok(None);
        }
        let fts_is_trigram = detect_fts_trigram(&conn)?;
        Ok(Some(EngramReader { conn, cols, fts_is_trigram }))
    }

    fn col(&self, name: &str) -> String {
        if self.cols.contains(name) { name.to_string() } else { format!("NULL AS {name}") }
    }

    fn base_filters(&self) -> Vec<String> {
        let mut filters = Vec::new();
        if self.cols.contains("deleted_at") {
            filters.push("deleted_at IS NULL".to_string());
        }
        if self.cols.contains("topic_key") {
            filters.push(format!("(topic_key IS NULL OR topic_key NOT LIKE '{CONSOLIDATED_TOPIC_PREFIX}%')"));
        }
        if self.cols.contains("superseded_by_sync_id") {
            filters.push("(superseded_by_sync_id IS NULL OR superseded_by_sync_id = '')".to_string());
        }
        if self.cols.contains("expires_at") {
            filters.push("(expires_at IS NULL OR expires_at = '' OR expires_at > datetime('now'))".to_string());
        }
        filters
    }

    /// Scope filter: the repo's project names (see `RepoInfo::engram_aliases`)
    /// plus cross-project observations when `include_global` is true.
    fn scope_filter(&self, projects: &[String], include_global: bool, params: &mut Vec<String>) -> Option<String> {
        let mut ors = Vec::new();
        if self.cols.contains("project") {
            let placeholders: Vec<String> = projects
                .iter()
                .map(|a| {
                    params.push(a.to_lowercase());
                    format!("?{}", params.len())
                })
                .collect();
            if !placeholders.is_empty() {
                ors.push(format!("LOWER(project) IN ({})", placeholders.join(", ")));
            }
            if include_global {
                ors.push("project IS NULL OR project = '' OR LOWER(project) = 'global'".to_string());
            }
        }
        if include_global && self.cols.contains("scope") {
            ors.push("LOWER(scope) IN ('personal', 'global', 'user')".to_string());
        }
        if !ors.is_empty() {
            Some(format!("({})", ors.join(" OR ")))
        } else if !include_global {
            Some("1 = 0".to_string())
        } else {
            None
        }
    }

    pub fn watermark(&self) -> Result<EngramWatermark> {
        let updated = if self.cols.contains("updated_at") { "MAX(updated_at)" } else { "NULL" };
        let (max_id, max_updated_at) = self.conn.query_row(
            &format!("SELECT MAX(id), {updated} FROM observations"),
            [],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?)),
        )?;
        Ok(EngramWatermark { max_id, max_updated_at })
    }

    /// Oldest-first paginated fetch (`ORDER BY id ASC LIMIT (limit + 1)`) so
    /// more than `limit` pending observations never skip older rows.
    ///
    /// `batch_watermark` is derived strictly from `prev` merged with the
    /// fetched rows (never from the whole table), preserving `prev` if empty.
    pub fn fetch_since_batch(
        &self,
        prev: &EngramWatermark,
        aliases: &[String],
        include_global: bool,
        limit: usize,
    ) -> Result<EngramFetchBatch> {
        let eff_limit = limit.max(1);
        let query_limit = eff_limit.saturating_add(1);
        let mut params: Vec<String> = Vec::new();
        let mut filters = self.base_filters();
        if let Some(scope) = self.scope_filter(aliases, include_global, &mut params) {
            filters.push(scope);
        }
        let mut since_ors = Vec::new();
        if let Some(id) = prev.max_id {
            since_ors.push(format!("id > {id}"));
        }
        if let (Some(ts), true) = (&prev.max_updated_at, self.cols.contains("updated_at")) {
            params.push(ts.clone());
            since_ors.push(format!("updated_at > ?{}", params.len()));
        }
        if !since_ors.is_empty() {
            filters.push(format!("({})", since_ors.join(" OR ")));
        }
        let where_clause = if filters.is_empty() { String::new() } else { format!("WHERE {}", filters.join(" AND ")) };
        let sql = format!(
            "SELECT id, {}, {}, content, {}, {}, {}, {}, {} FROM observations {where_clause} ORDER BY id ASC LIMIT {query_limit}",
            self.col("type"),
            self.col("title"),
            self.col("project"),
            self.col("scope"),
            self.col("topic_key"),
            self.col("created_at"),
            self.col("updated_at"),
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |r| {
            Ok(EngramObservation {
                id: r.get(0)?,
                obs_type: text_col(r, 1)?,
                title: text_col(r, 2)?,
                content: text_col(r, 3)?.unwrap_or_default(),
                project: text_col(r, 4)?,
                scope: text_col(r, 5)?,
                topic_key: text_col(r, 6)?,
                created_at: text_col(r, 7)?,
                updated_at: text_col(r, 8)?,
            })
        })?;
        let mut observations = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = observations.len() > eff_limit;
        observations.truncate(eff_limit);
        let batch_watermark = if observations.is_empty() {
            prev.clone()
        } else {
            let max_id = prev
                .max_id
                .into_iter()
                .chain(observations.iter().map(|o| o.id))
                .max();
            let max_updated_at = prev
                .max_updated_at
                .iter()
                .chain(observations.iter().filter_map(|o| o.updated_at.as_ref()))
                .max()
                .cloned();
            EngramWatermark { max_id, max_updated_at }
        };
        Ok(EngramFetchBatch { observations, batch_watermark, has_more })
    }

    /// Observations for `projects` (+ global scope) created or updated after
    /// the watermark, returned oldest first. Delegates to [`Self::fetch_since_batch`].
    pub fn fetch_since(&self, projects: &[String], since: &EngramWatermark, limit: usize) -> Result<Vec<EngramObservation>> {
        Ok(self.fetch_since_batch(since, projects, true, limit)?.observations)
    }

    /// Search `observations_fts` via tiered FTS5 `MATCH` with recency/pinned-weighted BM25,
    /// returning `(total_matches, page_ids)`.
    ///
    /// Query tiers (evaluated in order, stopping at the first tier with hits):
    /// 1. Strict AND across all whitespace tokens (`"t1" "t2" ...`).
    /// 2. When `tokens.len() >= 3`: Quorum-2 pairwise AND (`("ti" "tj") OR ...`) so multi-word
    ///    recall tolerates 1 paraphrased/missing term while rejecting single generic word matches.
    /// 3. When `tokens.len() >= 2`: High-specificity identifier OR fallback (digits, code/path
    ///    punctuation, CamelCase/ALLCAPS, CJK >= 3 chars, or >= 8-char ASCII terms) — never
    ///    falling back to short generic lowercase words.
    ///
    /// Returns `Ok(None)` when fallback scanning is required:
    /// - `observations_fts` is missing or empty-schema,
    /// - `query` is blank,
    /// - `deleted_only` is true (Engram's FTS triggers exclude soft-deleted rows),
    /// - the FTS table uses the `trigram` tokenizer and any query token has fewer
    ///   than 3 Unicode characters.
    #[allow(clippy::too_many_arguments)]
    pub fn search_fts(
        &self,
        query: &str,
        project: Option<&str>,
        mem_type: Option<&str>,
        important_only: bool,
        deleted_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Option<(usize, Vec<i64>)>> {
        self.search_fts_with_options(
            query,
            project,
            mem_type,
            important_only,
            deleted_only,
            limit,
            offset,
            true,
            true,
            None,
        )
    }

    /// Lower-level FTS5 search exposing strict vs tiered fallback, optional `COUNT(*)` skip
    /// (`need_total = false` runs a single cached `LIMIT` query per tier), and an optional
    /// deterministic reference timestamp (`YYYY-MM-DD HH:MM:SS` UTC) for recency-weighted BM25.
    #[allow(clippy::too_many_arguments)]
    pub fn search_fts_with_options(
        &self,
        query: &str,
        project: Option<&str>,
        mem_type: Option<&str>,
        important_only: bool,
        deleted_only: bool,
        limit: usize,
        offset: usize,
        relaxed_fallback: bool,
        need_total: bool,
        ref_now: Option<&str>,
    ) -> Result<Option<(usize, Vec<i64>)>> {
        if deleted_only {
            return Ok(None);
        }
        let Some(is_trigram) = self.fts_is_trigram else {
            return Ok(None);
        };
        let tokens: Vec<&str> = query.split_whitespace().collect();
        if tokens.is_empty() {
            return Ok(None);
        }
        if is_trigram && tokens.iter().any(|t| t.chars().count() < 3) {
            return Ok(None);
        }
        let tiers = if relaxed_fallback {
            build_fts5_tiered_queries(&tokens)
        } else {
            build_fts5_query(&tokens).into_iter().collect()
        };
        if tiers.is_empty() {
            return Ok(None);
        }

        let mut base_filters = Vec::new();
        let mut base_params: Vec<SqlValue> = Vec::new();
        if self.cols.contains("deleted_at") {
            base_filters.push("o.deleted_at IS NULL".to_string());
        }
        if let Some(proj) = project.map(str::trim).filter(|s| !s.is_empty())
            && self.cols.contains("project")
        {
            if proj.eq_ignore_ascii_case("global") && self.cols.contains("scope") {
                base_filters.push("(LOWER(o.project) = 'global' OR LOWER(o.scope) = 'personal')".to_string());
            } else {
                base_params.push(SqlValue::Text(proj.to_lowercase()));
                base_filters.push(format!("LOWER(o.project) = ?{}", base_params.len() + 1));
            }
        }
        if let Some(kind) = mem_type.map(str::trim).filter(|s| !s.is_empty())
            && self.cols.contains("type")
        {
            base_params.push(SqlValue::Text(kind.to_lowercase()));
            base_filters.push(format!("LOWER(o.type) = ?{}", base_params.len() + 1));
        }
        if important_only {
            let mut imp_ors = Vec::new();
            if self.cols.contains("pinned") {
                imp_ors.push("o.pinned = 1".to_string());
            }
            if self.cols.contains("type") {
                imp_ors.push("LOWER(o.type) IN ('decision', 'architecture', 'preference')".to_string());
            }
            if self.cols.contains("topic_key") {
                imp_ors.push("LOWER(o.topic_key) LIKE 'global/%'".to_string());
            }
            if imp_ors.is_empty() {
                base_filters.push("1 = 0".to_string());
            } else {
                base_filters.push(format!("({})", imp_ors.join(" OR ")));
            }
        }

        let mut where_parts = vec!["observations_fts MATCH ?1".to_string()];
        where_parts.extend(base_filters);
        let where_clause = where_parts.join(" AND ");

        // `CROSS JOIN` forces SQLite to drive from `observations_fts` (virtual FTS5 index)
        // followed by O(1) INTEGER PRIMARY KEY lookups on `o`, preventing the query planner from
        // flipping join order onto `idx_obs_project_lower` and re-scanning FTS5 N times.
        let pin_boost = if self.cols.contains("pinned") {
            " * CASE WHEN o.pinned = 1 THEN 1.15 ELSE 1.0 END"
        } else {
            ""
        };
        let mut rank_extra_param: Option<SqlValue> = None;
        let rank_expr = if self.cols.contains("updated_at") {
            if let Some(ts) = ref_now {
                let ref_idx = base_params.len() + 2;
                rank_extra_param = Some(SqlValue::Text(ts.to_string()));
                format!(
                    "(bm25(observations_fts){pin_boost}) / (1.0 + 0.05 * MAX(0.0, julianday(?{ref_idx}) - julianday(COALESCE(o.updated_at, ?{ref_idx}))))"
                )
            } else {
                format!(
                    "(bm25(observations_fts){pin_boost}) / (1.0 + 0.05 * MAX(0.0, julianday('now') - julianday(COALESCE(o.updated_at, CURRENT_TIMESTAMP))))"
                )
            }
        } else {
            format!("(bm25(observations_fts){pin_boost})")
        };

        let limit_idx = base_params.len() + 2 + usize::from(rank_extra_param.is_some());
        let offset_idx = limit_idx + 1;
        let page_sql = format!(
            "SELECT o.id FROM observations_fts CROSS JOIN observations o ON o.id = observations_fts.rowid \
             WHERE {where_clause} ORDER BY {rank_expr}, o.id DESC LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        if !need_total {
            let mut stmt = self.conn.prepare_cached(&page_sql)?;
            let mut page_params = Vec::with_capacity(base_params.len() + 4);
            for match_expr in tiers {
                page_params.clear();
                page_params.push(SqlValue::Text(match_expr));
                page_params.extend(base_params.iter().cloned());
                if let Some(ref p) = rank_extra_param {
                    page_params.push(p.clone());
                }
                page_params.push(SqlValue::Integer(limit.min(i64::MAX as usize) as i64));
                page_params.push(SqlValue::Integer(offset.min(i64::MAX as usize) as i64));
                let rows = stmt.query_map(params_from_iter(page_params.iter()), |r| r.get::<_, i64>(0))?;
                let ids = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                if !ids.is_empty() {
                    return Ok(Some((ids.len(), ids)));
                }
            }
            return Ok(Some((0, Vec::new())));
        }

        let count_sql = format!(
            "SELECT COUNT(*) FROM observations_fts CROSS JOIN observations o ON o.id = observations_fts.rowid WHERE {where_clause}"
        );
        let mut count_stmt = self.conn.prepare_cached(&count_sql)?;
        let mut chosen: Option<(String, i64)> = None;
        let mut count_params = Vec::with_capacity(base_params.len() + 1);
        for match_expr in tiers {
            count_params.clear();
            count_params.push(SqlValue::Text(match_expr.clone()));
            count_params.extend(base_params.iter().cloned());
            let total: i64 = count_stmt
                .query_row(params_from_iter(count_params.iter()), |r| r.get(0))?;
            if total > 0 {
                chosen = Some((match_expr, total));
                break;
            }
        }

        let Some((match_expr, total)) = chosen else {
            return Ok(Some((0, Vec::new())));
        };

        let mut page_params = Vec::with_capacity(base_params.len() + 4);
        page_params.push(SqlValue::Text(match_expr));
        page_params.extend(base_params);
        if let Some(p) = rank_extra_param {
            page_params.push(p);
        }
        page_params.push(SqlValue::Integer(limit.min(i64::MAX as usize) as i64));
        page_params.push(SqlValue::Integer(offset.min(i64::MAX as usize) as i64));
        let mut page_stmt = self.conn.prepare_cached(&page_sql)?;
        let rows = page_stmt.query_map(params_from_iter(page_params.iter()), |r| r.get::<_, i64>(0))?;
        let ids = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some((total.max(0) as usize, ids)))
    }

    /// Find live observation IDs whose `topic_key` starts with `prefix`
    /// (escaping SQLite LIKE wildcards `\`, `%`, `_`).
    pub fn find_ids_by_topic_prefix(&self, prefix: &str) -> Result<Vec<i64>> {
        if !self.cols.contains("topic_key") {
            return Ok(Vec::new());
        }
        let trimmed = prefix.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = format!("{}%", escape_like(trimmed));
        let deleted = if self.cols.contains("deleted_at") {
            " AND deleted_at IS NULL"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id FROM observations WHERE topic_key LIKE ?1 ESCAPE '\\'{deleted} ORDER BY id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([pattern], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Find live, non-pinned observation IDs matching an exact `topic_key` within the
    /// specified Engram `projects` (used for safe Phase 2 implicit-invalidation soft-deletes).
    pub fn find_ids_by_exact_topic(&self, topic_key: &str, projects: &[String]) -> Result<Vec<i64>> {
        if !self.cols.contains("topic_key") {
            return Ok(Vec::new());
        }
        let trimmed = topic_key.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut filters = vec!["topic_key = ?1".to_string()];
        let mut params: Vec<SqlValue> = vec![SqlValue::Text(trimmed.to_string())];
        if self.cols.contains("deleted_at") {
            filters.push("deleted_at IS NULL".to_string());
        }
        if self.cols.contains("pinned") {
            filters.push("COALESCE(pinned, 0) = 0".to_string());
        }
        if !projects.is_empty() && self.cols.contains("project") {
            let mut scope_ors = Vec::new();
            let mut include_personal = false;
            for p in projects {
                let p = p.trim();
                if p.is_empty() {
                    continue;
                }
                if p.eq_ignore_ascii_case("global") {
                    include_personal = true;
                }
                params.push(SqlValue::Text(p.to_lowercase()));
                scope_ors.push(format!("LOWER(project) = ?{}", params.len()));
            }
            if include_personal && self.cols.contains("scope") {
                scope_ors.push("LOWER(scope) = 'personal'".to_string());
            }
            if !scope_ors.is_empty() {
                filters.push(format!("({})", scope_ors.join(" OR ")));
            }
        }
        let sql = format!(
            "SELECT id FROM observations WHERE {} ORDER BY id ASC",
            filters.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Find live observation IDs matching `query` via strict FTS5 AND (when available)
    /// or safe case-insensitive LIKE fallback across `title`/`content`/`topic_key`.
    /// Never uses relaxed OR fallback so destructive callers (`forget --query`) cannot over-delete.
    pub fn find_ids_matching_query(&self, query: &str) -> Result<Vec<i64>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((_, mut ids)) = self.search_fts_with_options(
            trimmed,
            None,
            None,
            false,
            false,
            MAX_QUERY_IDS,
            0,
            false,
            false,
            None,
        )? {
            ids.sort_unstable();
            return Ok(ids);
        }
        let pattern = format!("%{}%", escape_like(&trimmed.to_lowercase()));
        let mut ors = vec!["LOWER(content) LIKE ?1 ESCAPE '\\'".to_string()];
        if self.cols.contains("title") {
            ors.push("LOWER(title) LIKE ?1 ESCAPE '\\'".to_string());
        }
        if self.cols.contains("topic_key") {
            ors.push("LOWER(topic_key) LIKE ?1 ESCAPE '\\'".to_string());
        }
        let deleted = if self.cols.contains("deleted_at") {
            " AND deleted_at IS NULL"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id FROM observations WHERE ({}){deleted} ORDER BY id ASC LIMIT {MAX_QUERY_IDS}",
            ors.join(" OR ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([pattern], |r| r.get::<_, i64>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Number of live observations for the repo (status reporting).
    pub fn count_for_projects(&self, projects: &[String]) -> Result<i64> {
        let mut params = Vec::new();
        let mut filters = Vec::new();
        if self.cols.contains("deleted_at") {
            filters.push("deleted_at IS NULL".to_string());
        }
        if self.cols.contains("project") && !projects.is_empty() {
            let ph: Vec<String> = projects
                .iter()
                .map(|a| {
                    params.push(a.to_lowercase());
                    format!("?{}", params.len())
                })
                .collect();
            filters.push(format!("LOWER(project) IN ({})", ph.join(", ")));
        }
        let where_clause = if filters.is_empty() { String::new() } else { format!("WHERE {}", filters.join(" AND ")) };
        Ok(self.conn.query_row(
            &format!("SELECT COUNT(*) FROM observations {where_clause}"),
            params_from_iter(params.iter()),
            |r| r.get(0),
        )?)
    }

    pub fn count_all(&self) -> Result<i64> {
        let filter = if self.cols.contains("deleted_at") { "WHERE deleted_at IS NULL" } else { "" };
        Ok(self.conn.query_row(&format!("SELECT COUNT(*) FROM observations {filter}"), [], |r| r.get(0))?)
    }

    /// Fast primary-key lookup of an observation's `topic_key` (used by PostToolUse heat attribution).
    pub fn topic_key_for_id(&self, id: i64) -> Result<Option<String>> {
        if !self.cols.contains("topic_key") {
            return Ok(None);
        }
        let mut sql = "SELECT topic_key FROM observations WHERE id = ?1".to_string();
        if self.cols.contains("deleted_at") {
            sql.push_str(" AND deleted_at IS NULL");
        }
        let res = self.conn.query_row(&sql, [id], |r| text_col(r, 0));
        match res {
            Ok(v) => Ok(v.filter(|s| !s.trim().is_empty())),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Returns all active pinned `consolidated/*` topic keys so cold pruning skips them.
    pub fn pinned_consolidated_topics(&self) -> Result<HashSet<String>> {
        if !self.cols.contains("topic_key") || !self.cols.contains("pinned") {
            return Ok(HashSet::new());
        }
        let mut filters = vec![
            "pinned = 1".to_string(),
            format!("topic_key LIKE '{CONSOLIDATED_TOPIC_PREFIX}%'"),
        ];
        if self.cols.contains("deleted_at") {
            filters.push("deleted_at IS NULL".to_string());
        }
        let sql = format!("SELECT topic_key FROM observations WHERE {}", filters.join(" AND "));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| text_col(r, 0))?;
        let mut out = HashSet::new();
        for row in rows {
            if let Some(tk) = row?.filter(|s| !s.trim().is_empty()) {
                out.insert(tk);
            }
        }
        Ok(out)
    }
}

fn detect_fts_trigram(conn: &Connection) -> Result<Option<bool>> {
    let sql: Option<String> = match conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'observations_fts'",
        [],
        |r| r.get::<_, Option<String>>(0),
    ) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let Some(sql) = sql else {
        return Ok(None);
    };
    let mut stmt = conn.prepare("PRAGMA table_info(observations_fts)")?;
    let mut rows = stmt.query([])?;
    if rows.next()?.is_none() {
        return Ok(None);
    }
    Ok(Some(sql.to_ascii_lowercase().contains("trigram")))
}

/// Read a column as text whatever its storage class (Engram timestamps are
/// TEXT, but be lenient about integers/reals).
fn text_col(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Text(t) | ValueRef::Blob(t) => Some(String::from_utf8_lossy(t).into_owned()),
    })
}

/// Render observations as compact Markdown for the Phase 1 prompt.
pub fn render_observations(observations: &[EngramObservation], max_chars_each: usize) -> String {
    let mut out = String::new();
    for o in observations {
        let title = o.title.as_deref().unwrap_or("(untitled)");
        let kind = o.obs_type.as_deref().unwrap_or("observation");
        let project = o.project.as_deref().filter(|p| !p.is_empty()).unwrap_or("global");
        let when = o.updated_at.as_deref().or(o.created_at.as_deref()).unwrap_or("?");
        out.push_str(&format!("### engram #{} [{kind}] {title}\n", o.id));
        out.push_str(&format!("project: {project}"));
        if let Some(topic) = o.topic_key.as_deref().filter(|t| !t.is_empty()) {
            out.push_str(&format!(" | topic_key: {topic}"));
        }
        out.push_str(&format!(" | updated: {when}\n\n"));
        out.push_str(&crate::transcript::clip(o.content.trim(), max_chars_each));
        out.push_str("\n\n");
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngramUpsert {
    pub title: String,
    pub content: String,
    pub obs_type: String,
    pub project: String,
    pub scope: Option<String>,
    pub topic_key: String,
}

fn quote_fts5_term(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

fn build_fts5_query(tokens: &[&str]) -> Option<String> {
    let quoted: Vec<String> = tokens
        .iter()
        .filter(|t| !t.is_empty())
        .map(|t| quote_fts5_term(t))
        .collect();
    (!quoted.is_empty()).then(|| quoted.join(" "))
}

fn is_high_specificity_token(tok: &str) -> bool {
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return false;
    }
    let char_count = trimmed.chars().count();
    let has_cjk = trimmed.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    if has_cjk {
        return char_count >= 3;
    }
    if trimmed.chars().any(|c| c.is_ascii_digit() || matches!(c, '_' | '/' | '.' | ':' | '-' | '+')) {
        return true;
    }
    let has_internal_upper = trimmed.chars().skip(1).any(|c| c.is_ascii_uppercase());
    let is_all_caps = char_count >= 3 && trimmed.chars().all(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase());
    if has_internal_upper || is_all_caps {
        return true;
    }
    char_count >= 8
}

/// Builds tiered FTS5 queries ordered from highest precision to controlled recall fallback:
/// 1) Strict AND across all tokens;
/// 2) Quorum-2 pairwise AND (`("ti" "tj") OR ...`) when >= 3 distinct tokens exist;
/// 3) High-specificity identifier OR fallback (never matching short generic lowercase words).
pub fn build_fts5_tiered_queries(tokens: &[&str]) -> Vec<String> {
    let mut unique: Vec<&str> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for &t in tokens {
        let trimmed = t.trim();
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_lowercase();
        if seen.insert(low) {
            unique.push(trimmed);
        }
    }
    if unique.is_empty() {
        return Vec::new();
    }

    let mut tiers = Vec::new();
    if let Some(strict) = build_fts5_query(&unique) {
        tiers.push(strict);
    }

    // Tier 2: Quorum-2 pairwise AND over up to 5 tokens (max 10 pairs).
    if unique.len() >= 3 {
        let cap = unique.len().min(5);
        let mut pairs = Vec::new();
        for i in 0..cap {
            for j in (i + 1)..cap {
                pairs.push(format!(
                    "({} {})",
                    quote_fts5_term(unique[i]),
                    quote_fts5_term(unique[j])
                ));
            }
        }
        if !pairs.is_empty() {
            tiers.push(pairs.join(" OR "));
        }
    }

    // Tier 3: High-specificity identifier OR fallback (guards against generic-word false positives).
    if unique.len() >= 2 {
        let specific: Vec<String> = unique
            .iter()
            .copied()
            .filter(|t| is_high_specificity_token(t))
            .take(5)
            .map(quote_fts5_term)
            .collect();
        if !specific.is_empty() {
            let expr = specific.join(" OR ");
            if !tiers.contains(&expr) {
                tiers.push(expr);
            }
        }
    }

    tiers
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Deterministic topic key: `consolidated/<repo_id|global>/<stem>`.
pub fn topic_key(scope_id: &str, slug: &str) -> String {
    format!("{CONSOLIDATED_TOPIC_PREFIX}{scope_id}/{}", crate::repo_id::sanitize_topic_stem(slug))
}

/// Upsert one observation through the `engram` CLI. `data_dir` is passed as
/// `ENGRAM_DATA_DIR` so the CLI writes to the same DB the reader sees.
pub fn engram_save(bin: &Path, data_dir: &Path, up: &EngramUpsert) -> Result<()> {
    let mut content = up.content.clone();
    if content.len() > MAX_CONTENT_BYTES {
        let mut cut = MAX_CONTENT_BYTES;
        while !content.is_char_boundary(cut) {
            cut -= 1;
        }
        content.truncate(cut);
        content.push_str("\n…[truncated]");
    }
    let mut cmd = Command::new(bin);
    cmd.arg("save")
        .arg("--type")
        .arg(&up.obs_type)
        .arg("--project")
        .arg(&up.project)
        .arg("--topic")
        .arg(&up.topic_key);
    if let Some(scope) = &up.scope {
        cmd.arg("--scope").arg(scope);
    }
    // End-of-flags `--` ensures titles or Markdown bullet content starting with `-`
    // are never misparsed as CLI flags by `engram save`.
    cmd.arg("--").arg(&up.title).arg(&content);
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

/// Delete one observation through the `engram` CLI (`engram delete <obs_id> [--hard]`).
pub fn engram_delete(bin: &Path, data_dir: &Path, obs_id: i64, hard: bool) -> Result<()> {
    engram_delete_with_timeout(bin, data_dir, obs_id, hard, ENGRAM_CMD_TIMEOUT)
}

fn engram_delete_with_timeout(
    bin: &Path,
    data_dir: &Path,
    obs_id: i64,
    hard: bool,
    timeout: Duration,
) -> Result<()> {
    if obs_id <= 0 {
        bail!("invalid observation id: {obs_id}");
    }
    let mut cmd = Command::new(bin);
    cmd.arg("delete").arg(obs_id.to_string());
    if hard {
        cmd.arg("--hard");
    }
    let mut child = cmd
        .env("ENGRAM_DATA_DIR", data_dir)
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .current_dir(data_dir.parent().filter(|p| p.is_dir()).unwrap_or(Path::new("/")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {}", bin.display()))?;

    let stdout_handle = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().with_context(|| format!("wait on {}", bin.display()))? {
            break st;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_handle {
                let _ = h.join();
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            bail!(
                "engram delete {obs_id} timed out after {:.1}s",
                timeout.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let _stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if !status.success() {
        bail!(
            "engram delete {obs_id} failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn make_db(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("engram.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE observations (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                project TEXT, scope TEXT, topic_key TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
             INSERT INTO observations (type,title,content,project,scope,topic_key,created_at,updated_at) VALUES
              ('bugfix','fix a','A','proj_1234abcd','project',NULL,'2026-12-01 00:00:00','2026-12-01 00:00:00'),
              ('decision','other','B','other_00000000','project',NULL,'2026-12-01 00:00:01','2026-12-01 00:00:01'),
              ('preference','pref','C','misc','personal',NULL,'2026-12-01 00:00:02','2026-12-01 00:00:02'),
              ('summary','ours','D','proj_1234abcd','project','consolidated/proj__1234abcd/x','2026-12-01 00:00:03','2026-12-01 00:00:03'),
              ('bugfix','raw spelling','E','proj__1234abcd','project',NULL,'2026-12-01 00:00:04','2026-12-01 00:00:04');
             INSERT INTO observations (type,title,content,project,scope,created_at,updated_at,deleted_at) VALUES
              ('bugfix','deleted','F','proj_1234abcd','project','2026-12-01 00:00:05','2026-12-01 00:00:05','2026-12-02');
             INSERT INTO observations (type,title,content,project,scope,created_at,updated_at) VALUES
              ('decision','native','G','cool_repo','project','2026-12-01 00:00:06','2026-12-01 00:00:06');",
        )
        .unwrap();
        path
    }

    #[test]
    fn missing_db_is_none() {
        let tmp = TempDir::new().unwrap();
        assert!(EngramReader::open(&tmp.path().join("engram.db")).unwrap().is_none());
        // A DB without observations table is also "no data".
        let p = tmp.path().join("other.db");
        Connection::open(&p).unwrap().execute_batch("CREATE TABLE x(a)").unwrap();
        assert!(EngramReader::open(&p).unwrap().is_none());
    }

    #[test]
    fn fetches_repo_and_global_since_watermark() {
        let tmp = TempDir::new().unwrap();
        let path = make_db(tmp.path());
        let reader = EngramReader::open(&path).unwrap().unwrap();
        let projects = vec!["cool_repo".to_string(), "proj__1234abcd".to_string(), "proj_1234abcd".to_string()];
        let all = reader.fetch_since(&projects, &EngramWatermark::default(), 100).unwrap();
        let titles: Vec<_> = all.iter().map(|o| o.title.clone().unwrap()).collect();
        assert_eq!(titles, vec!["fix a", "pref", "raw spelling", "native"]);

        let wm = reader.watermark().unwrap();
        assert_eq!(wm.max_id, Some(7));
        assert!(reader.fetch_since(&projects, &wm, 100).unwrap().is_empty());

        // Upsert in place (same id, newer updated_at) is picked up again.
        drop(reader);
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE observations SET content='A2', updated_at='2026-12-03 00:00:00.5' WHERE id=1", [])
            .unwrap();
        let reader = EngramReader::open(&path).unwrap().unwrap();
        let again = reader.fetch_since(&projects, &wm, 100).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].content, "A2");
        assert_eq!(reader.count_for_projects(&projects).unwrap(), 4);
        assert_eq!(reader.count_all().unwrap(), 6);
        // Oldest-first paginated batching never skips older rows when > limit match.
        // Because id=1 was updated above to 2026-12-03 00:00:00.5, batch1's watermark reflects that fetched row.
        let batch1 = reader
            .fetch_since_batch(&EngramWatermark::default(), &projects, true, 2)
            .unwrap();
        assert_eq!(batch1.observations.iter().map(|o| o.id).collect::<Vec<_>>(), vec![1, 3]);
        assert!(batch1.has_more);
        assert_eq!(batch1.batch_watermark.max_id, Some(3));
        assert_eq!(batch1.batch_watermark.max_updated_at.as_deref(), Some("2026-12-03 00:00:00.5"));

        let batch2 = reader
            .fetch_since_batch(&batch1.batch_watermark, &projects, true, 2)
            .unwrap();
        assert_eq!(batch2.observations.iter().map(|o| o.id).collect::<Vec<_>>(), vec![5, 7]);
        assert!(!batch2.has_more);
        assert_eq!(batch2.batch_watermark.max_id, Some(7));

        let batch3 = reader
            .fetch_since_batch(&batch2.batch_watermark, &projects, true, 2)
            .unwrap();
        assert!(batch3.observations.is_empty());
        assert!(!batch3.has_more);
        assert_eq!(batch3.batch_watermark, batch2.batch_watermark);

        // include_global = false excludes personal/global rows (id=3).
        let repo_only = reader
            .fetch_since_batch(&EngramWatermark::default(), &projects, false, 10)
            .unwrap();
        assert_eq!(repo_only.observations.iter().map(|o| o.id).collect::<Vec<_>>(), vec![1, 5, 7]);
        // Empty aliases with include_global = false returns no rows.
        let none = reader
            .fetch_since_batch(&EngramWatermark::default(), &[], false, 10)
            .unwrap();
        assert!(none.observations.is_empty());

        let oldest = reader.fetch_since(&projects, &EngramWatermark::default(), 2).unwrap();
        assert_eq!(oldest.iter().map(|o| o.id).collect::<Vec<_>>(), vec![1, 3]);
        let rendered = render_observations(&again, 100);
        assert!(rendered.contains("engram #1 [bugfix] fix a"));
    }

    #[test]
    fn base_filters_exclude_superseded_and_expired_when_columns_exist() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("engram.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE observations (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                    project TEXT, scope TEXT, topic_key TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT,
                    superseded_by_sync_id TEXT, expires_at TEXT);
                 INSERT INTO observations (title, content, project, scope, superseded_by_sync_id, expires_at) VALUES
                  ('live-null', 'A', 'p', 'project', NULL, NULL),
                  ('live-empty', 'B', 'p', 'project', '', ''),
                  ('live-future', 'C', 'p', 'project', NULL, '2999-01-01 00:00:00'),
                  ('superseded', 'D', 'p', 'project', 'sync-123', NULL),
                  ('expired', 'E', 'p', 'project', NULL, '2000-01-01 00:00:00');",
            )
            .unwrap();
        let reader = EngramReader::open(&path).unwrap().unwrap();
        let rows = reader.fetch_since(&["p".to_string()], &EngramWatermark::default(), 10).unwrap();
        let titles: Vec<_> = rows.iter().map(|o| o.title.clone().unwrap()).collect();
        assert_eq!(titles, vec!["live-null", "live-empty", "live-future"]);
    }

    #[test]
    fn fts_search_quoting_fallback_and_id_helpers() {
        let tmp = TempDir::new().unwrap();
        let no_fts = make_db(tmp.path());
        let reader = EngramReader::open(&no_fts).unwrap().unwrap();
        assert_eq!(reader.search_fts("fix", None, None, false, false, 10, 0).unwrap(), None);
        // LIKE fallback still finds matches when FTS table is absent.
        assert_eq!(reader.find_ids_matching_query("fix a").unwrap(), vec![1]);
        // Topic prefix escapes `_` wildcard so it matches literally.
        assert_eq!(reader.find_ids_by_topic_prefix("consolidated/proj__1234abcd/").unwrap(), vec![4]);
        assert!(reader.find_ids_by_topic_prefix("consolidated/proj_%1234abcd/").unwrap().is_empty());

        let fts_path = tmp.path().join("fts.db");
        Connection::open(&fts_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE observations (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                    tool_name TEXT, project TEXT, scope TEXT, topic_key TEXT, pinned INTEGER DEFAULT 0, deleted_at TEXT);
                 CREATE VIRTUAL TABLE observations_fts USING fts5(
                    title, content, tool_name, type, project, topic_key,
                    tokenize='trigram remove_diacritics 1',
                    content='observations',
                    content_rowid='id'
                 );
                 CREATE TRIGGER obs_fts_insert AFTER INSERT ON observations WHEN new.deleted_at IS NULL BEGIN
                    INSERT INTO observations_fts(rowid, title, content, tool_name, type, project, topic_key)
                    VALUES (new.id, new.title, new.content, new.tool_name, new.type, new.project, new.topic_key);
                 END;
                 INSERT INTO observations (type, title, content, project, scope, topic_key, pinned) VALUES
                  ('decision', 'Fix foo-bar/baz \"quoted\"', 'handle a-b/c OR NOT', 'repo-a', 'project', 'adr/foo_1', 1),
                  ('bugfix', 'Other bug', 'foo-bar/baz detail', 'repo-b', 'project', 'fix/bar_1', 0),
                  ('bugfix', 'Deleted foo-bar/baz', 'foo-bar/baz gone', 'repo-a', 'project', 'del/x', 0);
                 UPDATE observations SET deleted_at = '2026-12-01' WHERE id = 3;",
            )
            .unwrap();
        let fts_reader = EngramReader::open(&fts_path).unwrap().unwrap();
        // Punctuation/quotes/FTS keywords never cause syntax errors.
        let (total, ids) = fts_reader
            .search_fts("foo-bar/baz \"quoted\"", Some("repo-a"), Some("decision"), true, false, 10, 0)
            .unwrap()
            .expect("fts hit");
        assert_eq!(total, 1);
        assert_eq!(ids, vec![1]);
        // Trigram short token (< 3 chars) returns None for LIKE fallback.
        assert_eq!(fts_reader.search_fts("OR", None, None, false, false, 10, 0).unwrap(), None);
        // deleted_only returns None because triggers omit deleted rows from FTS.
        assert_eq!(fts_reader.search_fts("foo-bar", None, None, false, true, 10, 0).unwrap(), None);
        assert_eq!(fts_reader.find_ids_matching_query("foo-bar/baz").unwrap(), vec![1, 2]);
        assert_eq!(fts_reader.find_ids_by_topic_prefix("adr/foo_").unwrap(), vec![1]);
    }

    #[test]
    fn tiered_fts5_lifts_quorum_recall_preserves_abstention_and_weights_recency() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("tiered.db");
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE observations (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                    tool_name TEXT, project TEXT, scope TEXT, topic_key TEXT,
                    pinned INTEGER DEFAULT 0, updated_at TEXT, deleted_at TEXT
                 );
                 CREATE VIRTUAL TABLE observations_fts USING fts5(
                    title, content, tool_name, type, project, topic_key,
                    tokenize='trigram remove_diacritics 1',
                    content='observations',
                    content_rowid='id'
                 );
                 CREATE TRIGGER obs_fts_insert AFTER INSERT ON observations WHEN new.deleted_at IS NULL BEGIN
                    INSERT INTO observations_fts(rowid, title, content, tool_name, type, project, topic_key)
                    VALUES (new.id, new.title, new.content, new.tool_name, new.type, new.project, new.topic_key);
                 END;
                 INSERT INTO observations (type, title, content, project, scope, topic_key, pinned, updated_at) VALUES
                  ('pattern', 'Ray batching', 'single batch call per owner', 'feed-model', 'project', 'feed-model/ray', 0, '2026-12-20 00:00:00'),
                  ('config', 'Dynamic config', 'dynamic config threshold', 'feed-model', 'project', 'feed-model/cfg', 0, '2026-12-20 00:00:00'),
                  ('bugfix', 'PR #148 denormal fix', 'FtzDazGuard fixed blas denormal stall', 'feed-model', 'project', 'feed-model/pr148', 0, '2026-12-21 00:00:00'),
                  ('bugfix', 'CUDA driver 535 workaround', 'CUDA driver 535 bf16 NaN workaround', 'feed-model', 'project', 'feed-model/old-bug', 0, '2026-12-01 00:00:00'),
                  ('config', 'CUDA driver 570 upgrade', 'Cluster rolled out CUDA driver 570 fixing bf16 attention regression permanently', 'feed-model', 'project', 'feed-model/new-drv', 0, '2026-12-23 00:00:00');",
            )
            .unwrap();
        let reader = EngramReader::open(&db_path).unwrap().unwrap();

        // 1) Multi-word negative query with generic words (`dynamic`, `batch`) stays 0 hits!
        let (neg_total, neg_ids) = reader
            .search_fts_with_options(
                "TensorRT dynamic batch",
                Some("feed-model"),
                None,
                false,
                false,
                5,
                0,
                true,
                true,
                Some("2026-12-24 00:00:00"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(neg_total, 0);
        assert!(neg_ids.is_empty());

        // 2) Quorum-2 recovers 2-of-3 match when 1 query term (`Intel`) is absent from the note.
        let (q_total, q_ids) = reader
            .search_fts_with_options(
                "Intel 148 denormal",
                Some("feed-model"),
                None,
                false,
                false,
                5,
                0,
                true,
                true,
                Some("2026-12-24 00:00:00"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(q_total, 1);
        assert_eq!(q_ids, vec![3]);

        // 3) Destructive `find_ids_matching_query` remains strict AND (does not match partial overlap).
        assert!(reader.find_ids_matching_query("Intel 148 denormal").unwrap().is_empty());

        // 4) Recency-weighted BM25 ranks newer `CUDA driver 570` (#5) ahead of older shorter `535` (#4).
        let (_, drv_ids) = reader
            .search_fts_with_options(
                "CUDA driver",
                Some("feed-model"),
                None,
                false,
                false,
                5,
                0,
                true,
                false,
                Some("2026-12-24 00:00:00"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(drv_ids.first().copied(), Some(5), "newer observation should rank #1: {drv_ids:?}");

        // 5) Exact topic lookup filters by project and skips pinned entries.
        assert_eq!(
            reader
                .find_ids_by_exact_topic("feed-model/old-bug", &["feed-model".into()])
                .unwrap(),
            vec![4]
        );
        assert!(
            reader
                .find_ids_by_exact_topic("feed-model/old-bug", &["other-repo".into()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn engram_delete_args_and_timeout_with_mock_script() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("engram");
        fs::create_dir_all(&data_dir).unwrap();
        let log = tmp.path().join("args.log");
        let mock = tmp.path().join("mock-engram");
        fs::write(
            &mock,
            format!("#!/bin/sh\necho \"$ENGRAM_DATA_DIR|$*\" >> \"{}\"\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();

        engram_delete(&mock, &data_dir, 42, false).unwrap();
        engram_delete(&mock, &data_dir, 99, true).unwrap();
        let recorded = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines[0], format!("{}|delete 42", data_dir.display()));
        assert_eq!(lines[1], format!("{}|delete 99 --hard", data_dir.display()));
        assert!(engram_delete(&mock, &data_dir, 0, false).is_err());

        let sleeper = tmp.path().join("sleep-engram");
        fs::write(&sleeper, "#!/bin/sh\nsleep 5\n").unwrap();
        fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o755)).unwrap();
        let err = engram_delete_with_timeout(&sleeper, &data_dir, 7, false, Duration::from_millis(80))
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[test]
    fn tolerates_minimal_schema() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("engram.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE observations (id INTEGER PRIMARY KEY, content TEXT); INSERT INTO observations VALUES (1,'x');")
            .unwrap();
        let reader = EngramReader::open(&path).unwrap().unwrap();
        let rows = reader.fetch_since(&["p".to_string()], &EngramWatermark::default(), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(reader.watermark().unwrap().max_updated_at, None);
    }

    #[test]
    fn topic_keys_are_deterministic() {
        assert_eq!(topic_key("proj__1234abcd", "Fix Login_Bug"), "consolidated/proj__1234abcd/fix-login_bug");
        assert_eq!(topic_key("global", "memory-summary"), "consolidated/global/memory-summary");
        assert_eq!(
            topic_key("global", "2026-12-23_Demo_Rollout-Ab3Z"),
            "consolidated/global/2026-12-23_demo_rollout-Ab3Z"
        );
    }

    /// Runs only when the real binary is installed; uses an isolated data dir.
    #[test]
    fn real_engram_cli_upsert_if_available() {
        let bin = Path::new(crate::config::DEFAULT_ENGRAM_BIN);
        if !bin.is_file() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("engram");
        fs::create_dir_all(&data).unwrap();
        let mut up = EngramUpsert {
            title: "整理摘要".into(),
            content: "第一版 内容".into(),
            obs_type: "summary".into(),
            project: "proj__1234abcd".into(),
            scope: None,
            topic_key: topic_key("proj__1234abcd", "x"),
        };
        engram_save(bin, &data, &up).unwrap();
        up.content = "- 第二版 Markdown 列表内容\n- 含连字符开头".into();
        engram_save(bin, &data, &up).unwrap();
        let conn = Connection::open(data.join("engram.db")).unwrap();
        let (n, content): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(content) FROM observations WHERE topic_key = ?1 AND deleted_at IS NULL",
                [&up.topic_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(content, "- 第二版 Markdown 列表内容\n- 含连字符开头");
    }
}
