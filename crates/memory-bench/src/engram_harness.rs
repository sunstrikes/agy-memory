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

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use codex_memory_core::redact::estimate_tokens;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::dataset::BenchRecord;

pub const DEFAULT_ENGRAM_BIN: &str = "/usr/local/bin/engram";

pub struct IsolatedEngramDb {
    _tmp: TempDir,
    pub data_dir: PathBuf,
    pub engram_bin: PathBuf,
    pub total_rows: usize,
    pub id_map: HashMap<i64, String>,
    read_conn: Connection,
}

impl IsolatedEngramDb {
    /// Creates an isolated temp Engram database initialized by `engram save`, then
    /// bulk-inserts `records` (optionally deduplicating by `topic_key`, matching
    /// `agy-memory`'s real upsert flow) plus synthetic filler rows up to `target_rows`.
    pub fn build(
        engram_bin: &Path,
        records: &[BenchRecord],
        now: DateTime<Utc>,
        upsert_by_topic: bool,
        target_rows: usize,
    ) -> Result<Self> {
        let tmp = TempDir::new().context("create temp dir for isolated engram db")?;
        let data_dir = tmp.path().join("engram-data");
        std::fs::create_dir_all(&data_dir)?;
        let db_path = data_dir.join("engram.db");

        // Bootstrap the exact production schema and triggers via the real `engram` binary.
        let init_out = Command::new(engram_bin)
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
            .env("ENGRAM_DATA_DIR", &data_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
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
            // Keep the newest record per `topic_key`, matching Engram's topic upsert semantics.
            let mut best: HashMap<&str, &BenchRecord> = HashMap::new();
            for r in records {
                best.entry(r.topic_key.as_str())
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
                let filler_n = target_rows - existing;
                for i in 0..filler_n {
                    let (proj, title, content) = match i % 4 {
                        0 => (
                            "other-service",
                            format!("Background telemetry sweep #{i}"),
                            format!(
                                "Routine metric scrape adjustment batch {i} for auxiliary collector pipeline; latency steady at {} ms.",
                                10 + (i % 40)
                            ),
                        ),
                        1 => (
                            "feed-model",
                            format!("Historical training checkpoint log #{i}"),
                            format!(
                                "Completed synthetic epoch {i} gradient checkpoint export and verified shard checksum without changing hyperparameters."
                            ),
                        ),
                        2 => (
                            "edge-infer",
                            format!("Device thermal throttling sample #{i}"),
                            format!(
                                "Recorded SoC temperature trace #{i} on lab board; fan curve kept ambient delta within nominal range."
                            ),
                        ),
                        _ => (
                            "docs-site",
                            format!("Documentation copyedit note #{i}"),
                            format!(
                                "Fixed minor typo and table alignment in internal handbook revision #{i}; no behavior change."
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

        Ok(Self {
            _tmp: tmp,
            data_dir,
            engram_bin: engram_bin.to_path_buf(),
            total_rows,
            id_map,
            read_conn,
        })
    }

    /// Pure SQLite trigram FTS5 query floor (scoped to `project` + `personal`/`global` scope).
    pub fn search_fts5_direct(
        &self,
        query: &str,
        engram_project: &str,
        limit: usize,
    ) -> Result<(Vec<String>, usize, f64)> {
        let start = Instant::now();
        let mut rows_out: Vec<(String, String, String)> = Vec::new();
        if query.chars().count() < 3 {
            // SQLite trigram FTS5 requires >= 3 characters per token; fall back to LIKE for short CJK/ASCII terms.
            let like = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
            let mut stmt = self.read_conn.prepare_cached(
                "SELECT id, title, content
                 FROM observations
                 WHERE deleted_at IS NULL
                   AND (project = ?2 OR scope = 'personal' OR project = 'global')
                   AND (title LIKE ?1 ESCAPE '\\' OR content LIKE ?1 ESCAPE '\\')
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![like, engram_project, limit as i64])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let title: String = row.get(1)?;
                let content: String = row.get(2)?;
                let mapped = self
                    .id_map
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("filler-{id}"));
                rows_out.push((mapped, title, content));
            }
        } else {
            let escaped = format!("\"{}\"", query.replace('"', "\"\""));
            let mut stmt = self.read_conn.prepare_cached(
                "SELECT o.id, o.title, o.content
                 FROM observations_fts f
                 JOIN observations o ON o.id = f.rowid
                 WHERE observations_fts MATCH ?1
                   AND o.deleted_at IS NULL
                   AND (o.project = ?2 OR o.scope = 'personal' OR o.project = 'global')
                 ORDER BY bm25(observations_fts)
                 LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![escaped, engram_project, limit as i64])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let title: String = row.get(1)?;
                let content: String = row.get(2)?;
                let mapped = self
                    .id_map
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("filler-{id}"));
                rows_out.push((mapped, title, content));
            }
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut rendered = String::new();
        let mut ids = Vec::with_capacity(rows_out.len());
        for (id, title, content) in rows_out {
            ids.push(id);
            rendered.push_str(&title);
            rendered.push('\n');
            rendered.push_str(&content);
            rendered.push('\n');
        }
        let tokens = if rendered.is_empty() {
            0
        } else {
            estimate_tokens(&rendered)
        };
        Ok((ids, tokens, elapsed_ms))
    }

    /// Cold-start `engram search` CLI invocation (measures process spawn + DB open + query).
    pub fn search_cli(
        &self,
        query: &str,
        engram_project: &str,
        limit: usize,
    ) -> Result<(Vec<String>, usize, f64)> {
        let start = Instant::now();
        let out = Command::new(&self.engram_bin)
            .args([
                "search",
                query,
                "--project",
                engram_project,
                "--limit",
                &limit.to_string(),
            ])
            .env("ENGRAM_DATA_DIR", &self.data_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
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
                    ids.push(
                        self.id_map
                            .get(&obs_id)
                            .cloned()
                            .unwrap_or_else(|| format!("filler-{obs_id}")),
                    );
                }
            }
        }
        let tokens = if stdout.trim().is_empty() {
            0
        } else {
            estimate_tokens(&stdout)
        };
        Ok((ids, tokens, elapsed_ms))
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
        let mut child = Command::new(engram_bin)
            .args(["mcp", "--tools=agent"])
            .env("ENGRAM_DATA_DIR", data_dir)
            .env("ENGRAM_NO_UPDATE_CHECK", "1")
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
    ) -> Result<(Vec<String>, usize, f64)> {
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
        let tokens = if text.is_empty() {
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
                    ids.push(
                        self.id_map
                            .get(&obs_id)
                            .cloned()
                            .unwrap_or_else(|| format!("filler-{obs_id}")),
                    );
                }
            }
        }
        Ok((ids, tokens, elapsed_ms))
    }
}

impl Drop for WarmEngramMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
