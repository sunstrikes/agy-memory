//! Isolated Engram v3.9.0 DB builder and query backends (direct SQLite FTS5,
//! warm `engram mcp --tools=agent` JSON-RPC stdio client, and cold `engram search` CLI).
//!
//! Always operates inside a fresh `tempfile::TempDir` with `ENGRAM_DATA_DIR` overridden;
//! never reads or modifies the user's real `~/.engram/`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use agy_memory_cli::engram::EngramReader;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use codex_memory_core::redact::estimate_tokens;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, params, params_from_iter};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::dataset::{BenchRecord, GLOBAL_SCOPE};

pub const DEFAULT_ENGRAM_BIN: &str = "/usr/local/bin/engram";
/// Max preview chars per search hit for direct FTS5 / lexical backends so reply token counts
/// match compact preview semantics (`engram mem_search`) rather than dumping full 24 KB transcripts.
pub const PREVIEW_SNIPPET_CHARS: usize = 300;

/// Uniform return type for all search backends (replaces raw 3-tuples).
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub ids: Vec<String>,
    pub reply_tokens: usize,
    pub latency_ms: f64,
}

pub fn compact_snippet(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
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

fn engram_command(engram_bin: &Path, data_dir: &Path) -> Command {
    let mut cmd = Command::new(engram_bin);
    cmd.env("ENGRAM_DATA_DIR", data_dir)
        .env("ENGRAM_NO_UPDATE_CHECK", "1");
    cmd
}

fn resolve_row_id(id_map: &HashMap<i64, String>, obs_id: i64) -> String {
    id_map
        .get(&obs_id)
        .cloned()
        .unwrap_or_else(|| format!("filler-{obs_id}"))
}

pub struct IsolatedEngramDb {
    _tmp: TempDir,
    pub data_dir: PathBuf,
    pub engram_bin: PathBuf,
    pub total_rows: usize,
    pub id_map: HashMap<i64, String>,
    ref_now_sql: String,
    reader: EngramReader,
    read_conn: Connection,
}

impl IsolatedEngramDb {
    /// Creates an isolated temp Engram database initialized by `engram save`, then
    /// bulk-inserts `records` (optionally deduplicating by `(project, scope, topic_key)`,
    /// matching Engram's scoped topic upsert semantics) plus realistic filler rows up to
    /// `target_rows` (with 50% assigned to `filler_project` so scale sweeps stress the
    /// active project's index rather than skipping all filler rows).
    pub fn build(
        engram_bin: &Path,
        records: &[BenchRecord],
        now: DateTime<Utc>,
        upsert_by_topic: bool,
        target_rows: usize,
        filler_project: &str,
    ) -> Result<Self> {
        let tmp = TempDir::new().context("create temp dir for isolated engram db")?;
        let data_dir = tmp.path().join("engram-data");
        std::fs::create_dir_all(&data_dir)?;
        let db_path = data_dir.join("engram.db");

        // Bootstrap the exact production schema and triggers via the real `engram` binary.
        let init_out = engram_command(engram_bin, &data_dir)
            .args([
                "save",
                "bootstrap",
                "isolated benchmark schema init marker",
                "--type",
                "config",
                "--project",
                "__bench_init__",
                "--topic",
                "bench/init",
            ])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("spawn {} save for schema init", engram_bin.display()))?;
        if !init_out.status.success() {
            bail!(
                "engram schema bootstrap failed: {}",
                String::from_utf8_lossy(&init_out.stderr).trim()
            );
        }

        let mut conn = Connection::open(&db_path).context("open isolated engram.db")?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        let session_id: String = conn.query_row(
            "SELECT session_id FROM observations LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        // Remove the bootstrap row so it never interferes with counts or rankings.
        conn.execute("DELETE FROM observations", [])?;

        let effective_records: Vec<&BenchRecord> = if upsert_by_topic {
            // Keep the newest record per `(engram_project, engram_scope, topic_key)`.
            let mut best: HashMap<(&str, &str, &str), &BenchRecord> = HashMap::new();
            for r in records {
                let key = (
                    r.engram_project.as_str(),
                    r.engram_scope.as_str(),
                    r.topic_key.as_str(),
                );
                best.entry(key)
                    .and_modify(|cur| {
                        if r.age_days < cur.age_days {
                            *cur = r;
                        }
                    })
                    .or_insert(r);
            }
            let mut kept: Vec<&BenchRecord> = best.into_values().collect();
            kept.sort_by(|a, b| a.id.cmp(&b.id));
            kept
        } else {
            records.iter().collect()
        };

        let mut id_map = HashMap::with_capacity(effective_records.len());
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO observations (
                    session_id, type, title, content, project, scope, topic_key,
                    pinned, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            )?;
            for r in &effective_records {
                let ts = r.created_at_sql(now);
                stmt.execute(params![
                    session_id,
                    r.obs_type,
                    r.title,
                    r.content,
                    r.engram_project,
                    r.engram_scope,
                    r.topic_key,
                    if r.pinned { 1 } else { 0 },
                    ts,
                ])?;
                let row_id = tx.last_insert_rowid();
                id_map.insert(row_id, r.id.clone());
            }

            let existing = effective_records.len();
            if target_rows > existing {
                let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
                let active_proj = if filler_project.trim().is_empty() {
                    "feed-model"
                } else {
                    filler_project
                };
                let filler_n = target_rows - existing;
                for i in 0..filler_n {
                    // 50% of filler rows populate the active `filler_project` with varied
                    // vocabulary so FTS5 posting lists and project filters genuinely scale.
                    let (proj, title, content) = match i % 4 {
                        0 => (
                            active_proj,
                            format!("Pipeline worker checkpoint log #{i}"),
                            format!(
                                "Recorded epoch {i} telemetry snapshot on node-{} with queue latency {} ms and config checksum verified.",
                                i % 64,
                                10 + (i % 40)
                            ),
                        ),
                        1 => (
                            active_proj,
                            format!("Routine build and session trace #{i}"),
                            format!(
                                "Archived incremental artifact {i} for branch release-{}; cache hit rate {}% with zero regression.",
                                i % 16,
                                70 + (i % 29)
                            ),
                        ),
                        2 => (
                            "other-service",
                            format!("Auxiliary collector scrape #{i}"),
                            format!(
                                "Background metric sweep #{i} for collector shard {} completed within nominal budget.",
                                i % 32
                            ),
                        ),
                        _ => (
                            "docs-site",
                            format!("Handbook formatting revision #{i}"),
                            format!(
                                "Normalized table alignment and heading anchors in documentation revision #{i}."
                            ),
                        ),
                    };
                    stmt.execute(params![
                        session_id,
                        "discovery",
                        title,
                        content,
                        proj,
                        "project",
                        format!("filler/{proj}/item-{i}"),
                        0,
                        ts,
                    ])?;
                }
            }
        }
        tx.commit()?;
        let total_rows: usize =
            conn.query_row("SELECT COUNT(*) FROM observations", [], |r| r.get::<_, i64>(0))?
                as usize;
        drop(conn);

        let read_conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        read_conn.busy_timeout(Duration::from_millis(2000))?;
        let reader = EngramReader::open(&db_path)?
            .context("open production EngramReader on isolated benchmark db")?;
        let ref_now_sql = now.format("%Y-%m-%d %H:%M:%S").to_string();

        Ok(Self {
            _tmp: tmp,
            data_dir,
            engram_bin: engram_bin.to_path_buf(),
            total_rows,
            id_map,
            ref_now_sql,
            reader,
            read_conn,
        })
    }

    fn collect_rows(
        &self,
        mut rows: rusqlite::Rows<'_>,
    ) -> Result<Vec<(String, String, String)>> {
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let title: String = row.get(1)?;
            let content: String = row.get(2)?;
            out.push((resolve_row_id(&self.id_map, id), title, content));
        }
        Ok(out)
    }

    fn fetch_ranked_rows(&self, obs_ids: &[i64]) -> Result<Vec<(String, String, String)>> {
        let mut out = Vec::with_capacity(obs_ids.len());
        let mut stmt = self
            .read_conn
            .prepare_cached("SELECT title, content FROM observations WHERE id = ?1")?;
        for &obs_id in obs_ids {
            if let Ok((title, content)) =
                stmt.query_row(params![obs_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                out.push((resolve_row_id(&self.id_map, obs_id), title, content));
            }
        }
        Ok(out)
    }

    /// Production SQLite trigram FTS5 query floor delegating directly to
    /// `agy_memory_cli::engram::EngramReader::search_fts_with_options` (tiered AND -> Quorum-2 ->
    /// high-specificity identifier OR fallback + recency/pinned-weighted BM25). Falls back to
    /// per-token `LIKE` when any token has `< 3` Unicode chars.
    pub fn search_fts5_direct(
        &self,
        query: &str,
        engram_project: &str,
        limit: usize,
    ) -> Result<SearchOutcome> {
        let start = Instant::now();
        let tokens: Vec<&str> = query.split_whitespace().filter(|t| !t.is_empty()).collect();
        if tokens.is_empty() {
            return Ok(SearchOutcome {
                ids: Vec::new(),
                reply_tokens: 0,
                latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            });
        }

        let rows_out = if let Some((_, obs_ids)) = self.reader.search_fts_with_options(
            query,
            Some(engram_project),
            None,
            false,
            false,
            limit,
            0,
            true,
            false,
            Some(&self.ref_now_sql),
        )? {
            self.fetch_ranked_rows(&obs_ids)?
        } else {
            let is_global = engram_project.eq_ignore_ascii_case(GLOBAL_SCOPE);
            let mut sql_params: Vec<SqlValue> = Vec::new();
            let mut filters = vec!["o.deleted_at IS NULL".to_string()];
            if is_global {
                filters.push("(LOWER(o.project) = 'global' OR LOWER(o.scope) = 'personal')".to_string());
            } else {
                sql_params.push(SqlValue::Text(engram_project.to_lowercase()));
                filters.push(format!("LOWER(o.project) = ?{}", sql_params.len()));
            }
            for tok in &tokens {
                sql_params.push(SqlValue::Text(format!("%{}%", escape_like(tok))));
                let idx = sql_params.len();
                filters.push(format!(
                    "(o.title LIKE ?{idx} ESCAPE '\\' OR o.content LIKE ?{idx} ESCAPE '\\')"
                ));
            }
            sql_params.push(SqlValue::Integer(limit as i64));
            let limit_idx = sql_params.len();
            let sql = format!(
                "SELECT o.id, o.title, o.content \
                 FROM observations o \
                 WHERE {} \
                 ORDER BY o.updated_at DESC, o.id DESC \
                 LIMIT ?{limit_idx}",
                filters.join(" AND ")
            );
            let mut stmt = self.read_conn.prepare(&sql)?;
            let rows = stmt.query(params_from_iter(sql_params.iter()))?;
            self.collect_rows(rows)?
        };

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut rendered = String::new();
        let mut ids = Vec::with_capacity(rows_out.len());
        for (id, title, content) in rows_out {
            ids.push(id);
            rendered.push_str(&title);
            rendered.push('\n');
            rendered.push_str(&compact_snippet(&content, PREVIEW_SNIPPET_CHARS));
            rendered.push('\n');
        }
        let reply_tokens = if rendered.is_empty() {
            0
        } else {
            estimate_tokens(&rendered)
        };
        Ok(SearchOutcome {
            ids,
            reply_tokens,
            latency_ms: elapsed_ms,
        })
    }

    /// Cold-start `engram search` CLI invocation (measures process spawn + DB open + query).
    pub fn search_cli(
        &self,
        query: &str,
        engram_project: &str,
        limit: usize,
    ) -> Result<SearchOutcome> {
        let start = Instant::now();
        let out = engram_command(&self.engram_bin, &self.data_dir)
            .args([
                "search",
                query,
                "--project",
                engram_project,
                "--limit",
                &limit.to_string(),
            ])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("spawn {} search", self.engram_bin.display()))?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        if !out.status.success() {
            bail!(
                "engram search failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut ids = Vec::new();
        for line in stdout.lines() {
            // CLI format: `[1] #42 (decision) — Title`
            if let Some(hash_pos) = line.find('#')
                && line.trim_start().starts_with('[')
            {
                let digits: String = line[hash_pos + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(obs_id) = digits.parse::<i64>() {
                    ids.push(resolve_row_id(&self.id_map, obs_id));
                }
            }
        }
        let reply_tokens = if stdout.trim().is_empty() {
            0
        } else {
            estimate_tokens(&stdout)
        };
        Ok(SearchOutcome {
            ids,
            reply_tokens,
            latency_ms: elapsed_ms,
        })
    }

    pub fn spawn_warm_mcp(&self) -> Result<WarmEngramMcp> {
        WarmEngramMcp::spawn(&self.engram_bin, &self.data_dir, &self.id_map)
    }
}

/// Persistent `engram mcp --tools=agent` JSON-RPC stdio client for warm `mem_search` timing.
pub struct WarmEngramMcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    id_map: HashMap<i64, String>,
}

impl WarmEngramMcp {
    fn spawn(
        engram_bin: &Path,
        data_dir: &Path,
        id_map: &HashMap<i64, String>,
    ) -> Result<Self> {
        let mut child = engram_command(engram_bin, data_dir)
            .args(["mcp", "--tools=agent"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn {} mcp", engram_bin.display()))?;
        let stdin = child.stdin.take().context("take engram mcp stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("take engram mcp stdout")?);
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            id_map: id_map.clone(),
        };
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": client.alloc_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "memory-bench", "version": "0.1.0" }
            }
        });
        let _ = client.send_and_read(&init_req)?;
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        writeln!(client.stdin, "{notif}")?;
        client.stdin.flush()?;
        Ok(client)
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_and_read(&mut self, msg: &Value) -> Result<Value> {
        writeln!(self.stdin, "{msg}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line)?;
        if n == 0 {
            bail!("engram mcp closed stdout unexpectedly");
        }
        let val: Value = serde_json::from_str(line.trim())
            .with_context(|| format!("parse engram mcp json-rpc: {}", line.trim()))?;
        Ok(val)
    }

    pub fn mem_search(
        &mut self,
        query: &str,
        engram_project: &str,
        limit: usize,
    ) -> Result<SearchOutcome> {
        let id = self.alloc_id();
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "mem_search",
                "arguments": {
                    "query": query,
                    "project": engram_project,
                    "limit": limit
                }
            }
        });
        let start = Instant::now();
        let resp = self.send_and_read(&req)?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let text = resp
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let reply_tokens = if text.is_empty() {
            0
        } else {
            estimate_tokens(text)
        };
        let mut ids = Vec::new();
        if let Ok(payload) = serde_json::from_str::<Value>(text)
            && let Some(results) = payload.get("results").and_then(Value::as_array)
        {
            for item in results {
                if let Some(obs_id) = item.get("id").and_then(Value::as_i64) {
                    ids.push(resolve_row_id(&self.id_map, obs_id));
                }
            }
        }
        Ok(SearchOutcome {
            ids,
            reply_tokens,
            latency_ms: elapsed_ms,
        })
    }
}

impl Drop for WarmEngramMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
