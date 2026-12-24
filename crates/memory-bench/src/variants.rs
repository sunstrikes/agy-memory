//! Benchmark runners for all three comparison layers:
//! 1. Eviction / Selection replay (`codex-native` flat 30d/64 vs `agy-memory` dual-layer + pin + cold archive).
//! 2. `SessionStart` injection tokens + real hook latency.
//! 3. Recall accuracy, `Contamination@5`, abstention, reply tokens, and scale latency sweep.
//! 4. Offline Consolidation/Injection/Recall Token Ledger & amortization estimate.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Instant;

use agy_memory_cli::config::Ctx;
use agy_memory_cli::hooks::{HookKind, run_hook_on_input};
use anyhow::Result;
use chrono::DateTime;
use chrono::Utc;
use codex_memory_core::phase1_output::Stage1Record;
use codex_memory_core::prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_PROJECT_MAX_CHARS,
    DEFAULT_PROJECT_MAX_TOKENS, Phase1InputParams, Phase2ConsolidationParams, TokenBudgets,
    render_phase1_input, render_phase1_system, render_phase2_consolidation,
};
use codex_memory_core::redact::estimate_tokens;
use codex_memory_core::selection::{
    DEFAULT_GLOBAL_MAX_UNUSED_DAYS, DEFAULT_MAX_SELECTED, DEFAULT_MAX_UNUSED_DAYS, PruneReason,
    SelectionPolicy, select_phase2_memories,
};
use codex_memory_core::storage::truncate_memory_summary;
use serde_json::json;
use tempfile::TempDir;

use crate::dataset::{
    BENCH_REPO_A, BenchDataset, BenchQuery, BenchRecord, GLOBAL_SCOPE,
};
use crate::engram_harness::IsolatedEngramDb;
use crate::metrics::{
    EvictionMetrics, LatencySummary, QueryEval, RecallMetrics, ScaleLatencyRow,
    SessionStartMetrics, TokenLedger, aggregate_recall, amortization_sessions, safe_ratio,
};

#[derive(Clone, Copy)]
struct EvictionSpec {
    name: &'static str,
    desc: &'static str,
    dual_layer: bool,
    project_days: u32,
    global_days: u32,
    max_selected: usize,
    honor_pinned: bool,
    cold_archive: bool,
}

pub fn run_eviction_suite(dataset: &BenchDataset, now: DateTime<Utc>) -> Vec<EvictionMetrics> {
    let specs = [
        EvictionSpec {
            name: "codex-native",
            desc: "flat single-layer 30d/64, no pin, no cold archive",
            dual_layer: false,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_MAX_UNUSED_DAYS,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: false,
            cold_archive: false,
        },
        EvictionSpec {
            name: "codex-flat-60d",
            desc: "flat single-layer 60d/64, no pin, no cold archive",
            dual_layer: false,
            project_days: 60,
            global_days: 60,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: false,
            cold_archive: false,
        },
        EvictionSpec {
            name: "codex-flat-96cap",
            desc: "flat single-layer 30d/96, no pin, no cold archive",
            dual_layer: false,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_MAX_UNUSED_DAYS,
            max_selected: 96,
            honor_pinned: false,
            cold_archive: false,
        },
        EvictionSpec {
            name: "agy-memory",
            desc: "dual-layer 30d/180d cap=64, pin exempt + Engram cold archive",
            dual_layer: true,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: true,
            cold_archive: true,
        },
        EvictionSpec {
            name: "agy-memory-90d",
            desc: "dual-layer 90d/180d cap=64, pin exempt + Engram cold archive",
            dual_layer: true,
            project_days: 90,
            global_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: true,
            cold_archive: true,
        },
        EvictionSpec {
            name: "agy-memory-14d",
            desc: "dual-layer 14d/180d cap=64, pin exempt + Engram cold archive",
            dual_layer: true,
            project_days: 14,
            global_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: true,
            cold_archive: true,
        },
    ];

    let by_id: HashMap<&str, &BenchRecord> =
        dataset.records.iter().map(|r| (r.id.as_str(), r)).collect();
    specs
        .iter()
        .map(|s| eval_eviction_spec(*s, &dataset.records, &by_id, now))
        .collect()
}

fn eval_eviction_spec(
    spec: EvictionSpec,
    records: &[BenchRecord],
    by_id: &HashMap<&str, &BenchRecord>,
    now: DateTime<Utc>,
) -> EvictionMetrics {
    let mut selected_ids: HashSet<String> = HashSet::new();
    let mut pruned_ids: HashSet<String> = HashSet::new();
    let mut inactive_pruned = 0usize;
    let mut overflow_pruned = 0usize;

    let to_stage1 = |r: &BenchRecord| -> Stage1Record {
        let mut s = r.to_stage1(now);
        if !spec.honor_pinned {
            s.pinned = false;
        }
        s
    };

    if spec.dual_layer {
        let mut scopes: Vec<&str> = records.iter().map(|r| r.scope.as_str()).collect();
        scopes.sort();
        scopes.dedup();
        for scope in scopes {
            let group: Vec<Stage1Record> = records
                .iter()
                .filter(|r| r.scope == scope)
                .map(to_stage1)
                .collect();
            let days = if scope == GLOBAL_SCOPE {
                spec.global_days
            } else {
                spec.project_days
            };
            let res = select_phase2_memories(
                &group,
                now,
                SelectionPolicy {
                    max_selected: spec.max_selected,
                    max_unused_days: days,
                },
            );
            for s in res.selected {
                selected_ids.insert(s.thread_id);
            }
            for p in res.pruned {
                match p.reason {
                    PruneReason::InactiveOverLimit => inactive_pruned += 1,
                    PruneReason::ExceededCapacity => overflow_pruned += 1,
                }
                pruned_ids.insert(p.record.thread_id);
            }
        }
    } else {
        let pool: Vec<Stage1Record> = records.iter().map(to_stage1).collect();
        let res = select_phase2_memories(
            &pool,
            now,
            SelectionPolicy {
                max_selected: spec.max_selected,
                max_unused_days: spec.project_days,
            },
        );
        for s in res.selected {
            selected_ids.insert(s.thread_id);
        }
        for p in res.pruned {
            match p.reason {
                PruneReason::InactiveOverLimit => inactive_pruned += 1,
                PruneReason::ExceededCapacity => overflow_pruned += 1,
            }
            pruned_ids.insert(p.record.thread_id);
        }
    }

    let needed: Vec<&BenchRecord> = records.iter().filter(|r| r.needed_in_future).collect();
    let hot_needed = needed.iter().filter(|r| selected_ids.contains(&r.id)).count();
    let recoverable_needed = if spec.cold_archive {
        needed.len()
    } else {
        hot_needed
    };

    let evicted_truly_stale = pruned_ids
        .iter()
        .filter(|id| by_id.get(id.as_str()).is_some_and(|r| !r.needed_in_future || r.superseded))
        .count();

    let pinned_all: Vec<&BenchRecord> = records.iter().filter(|r| r.pinned).collect();
    let pinned_kept = pinned_all
        .iter()
        .filter(|r| selected_ids.contains(&r.id))
        .count();

    let global_prefs: Vec<&BenchRecord> = records.iter().filter(|r| r.is_global_pref).collect();
    let global_kept = global_prefs
        .iter()
        .filter(|r| selected_ids.contains(&r.id))
        .count();

    let stale_in_selected = selected_ids
        .iter()
        .filter(|id| by_id.get(id.as_str()).is_some_and(|r| r.superseded))
        .count();

    let active_pool_tokens: usize = selected_ids
        .iter()
        .filter_map(|id| by_id.get(id.as_str()))
        .map(|r| estimate_tokens(&format!("### {}\n{}", r.title, r.content)))
        .sum();
    let cold_archive_tokens: usize = if spec.cold_archive {
        pruned_ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .map(|r| estimate_tokens(&format!("### {}\n{}", r.title, r.content)))
            .sum()
    } else {
        0
    };

    EvictionMetrics {
        variant: spec.name.to_string(),
        policy_desc: spec.desc.to_string(),
        total_records: records.len(),
        selected_count: selected_ids.len(),
        pruned_count: pruned_ids.len(),
        inactive_pruned,
        overflow_pruned,
        hot_retention_recall: safe_ratio(hot_needed, needed.len()),
        total_recoverable_recall: safe_ratio(recoverable_needed, needed.len()),
        eviction_precision: safe_ratio(evicted_truly_stale, pruned_ids.len()),
        pinned_survival_rate: safe_ratio(pinned_kept, pinned_all.len()),
        global_pref_survival_rate: safe_ratio(global_kept, global_prefs.len()),
        stale_contamination_rate: safe_ratio(stale_in_selected, selected_ids.len()),
        active_pool_tokens,
        cold_archive_tokens,
    }
}

/// Returns the hot `selected` records for `codex-native` (flat 30d/64, no pin).
fn codex_native_hot_records(dataset: &BenchDataset, now: DateTime<Utc>) -> Vec<&BenchRecord> {
    let pool: Vec<Stage1Record> = dataset
        .records
        .iter()
        .map(|r| {
            let mut s = r.to_stage1(now);
            s.pinned = false;
            s
        })
        .collect();
    let sel = select_phase2_memories(
        &pool,
        now,
        SelectionPolicy {
            max_selected: DEFAULT_MAX_SELECTED,
            max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
        },
    );
    let ids: HashSet<String> = sel.selected.into_iter().map(|s| s.thread_id).collect();
    dataset
        .records
        .iter()
        .filter(|r| ids.contains(&r.id))
        .collect()
}

fn build_summary_markdown(title: &str, records: &[&BenchRecord]) -> String {
    let mut out = format!("v1\n\n## User Profile\n{title}\n\n## User preferences\n");
    for r in records.iter().filter(|r| r.obs_type == "preference") {
        out.push_str(&format!("- {}: {}\n", r.title, r.content));
    }
    out.push_str("\n## General Tips\n");
    for r in records
        .iter()
        .filter(|r| r.obs_type == "config" || r.obs_type == "pattern")
        .take(24)
    {
        out.push_str(&format!("- {}: {}\n", r.title, r.content));
    }
    out.push_str("\n## What's in Memory\n");
    for r in records
        .iter()
        .filter(|r| r.obs_type == "decision" || r.obs_type == "architecture" || r.obs_type == "bugfix")
        .take(32)
    {
        out.push_str(&format!("- [{}] {}: {}\n", r.scope, r.title, r.content));
    }
    out
}

pub fn run_session_start_suite(
    dataset: &BenchDataset,
    now: DateTime<Utc>,
    warmup: usize,
    iters: usize,
) -> Result<(Vec<SessionStartMetrics>, String, String)> {
    let tmp = TempDir::new()?;
    let memory_root = tmp.path().join("agy-memory");
    let global_dir = memory_root.join("global");
    let proj_dir = memory_root.join("projects").join(BENCH_REPO_A);
    let work_repo = tmp.path().join("work/feed-model");
    fs::create_dir_all(&global_dir)?;
    fs::create_dir_all(&proj_dir)?;
    fs::create_dir_all(&work_repo)?;

    // Global & project summaries for `agy-memory`.
    let global_recs: Vec<&BenchRecord> = dataset
        .records
        .iter()
        .filter(|r| r.scope == GLOBAL_SCOPE && !r.superseded)
        .collect();
    let proj_recs: Vec<&BenchRecord> = dataset
        .records
        .iter()
        .filter(|r| r.scope == BENCH_REPO_A && !r.superseded)
        .collect();
    let global_md = build_summary_markdown("Global developer profile.", &global_recs);
    let proj_md = build_summary_markdown("Repository feed-model handbook.", &proj_recs);
    fs::write(global_dir.join("memory_summary.md"), &global_md)?;
    fs::write(proj_dir.join("memory_summary.md"), &proj_md)?;

    // Flat single-layer summary for `codex-native` (top-64 mixed across repos + global, no per-repo split).
    let codex_hot = codex_native_hot_records(dataset, now);
    let codex_flat_md = build_summary_markdown("Flat Codex single-layer summary.", &codex_hot);
    let codex_summary_path = tmp.path().join("codex_memory_summary.md");
    fs::write(&codex_summary_path, &codex_flat_md)?;

    // Benchmark `codex-native` summary read (no state.db, no repo isolation, no dual-layer cap).
    let mut codex_samples = Vec::with_capacity(iters);
    let mut codex_last = String::new();
    for i in 0..(warmup + iters) {
        let t0 = Instant::now();
        let text = fs::read_to_string(&codex_summary_path)?;
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            codex_samples.push(dt);
        }
        codex_last = text;
    }
    let codex_tokens = estimate_tokens(&codex_last);

    // Benchmark real `agy_memory_cli::hooks::session_start` on isolated `Ctx`.
    let mut ctx = Ctx::from_env();
    ctx.memory_root = memory_root;
    ctx.engram_data_dir = tmp.path().join("engram-empty");
    ctx.auto_consolidate.enabled = false;
    ctx.auto_update.auto_enabled = false;
    ctx.now = now;
    let payload = json!({
        "cwd": work_repo.display().to_string(),
        "conversationId": "bench-root-session"
    })
    .to_string();
    let mut agy_samples = Vec::with_capacity(iters);
    let mut agy_out = String::new();
    for i in 0..(warmup + iters) {
        let t0 = Instant::now();
        let out = run_hook_on_input(HookKind::SessionStart, &payload, &ctx);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            agy_samples.push(dt);
        }
        agy_out = out;
    }
    let agy_injected_text = serde_json::from_str::<serde_json::Value>(&agy_out)
        .ok()
        .and_then(|v| {
            v.get("additionalContext")
                .or_else(|| v.pointer("/hookSpecificOutput/additionalContext"))
                .or_else(|| v.get("message"))
                .and_then(|x| x.as_str())
                .map(str::to_string)
        })
        .unwrap_or(agy_out);
    let agy_tokens = estimate_tokens(&agy_injected_text);
    let agy_cap = DEFAULT_GLOBAL_MAX_TOKENS + DEFAULT_PROJECT_MAX_TOKENS;
    let agy_truncated = agy_injected_text.contains("[... truncated to fit budget ...]")
        || estimate_tokens(&global_md) > DEFAULT_GLOBAL_MAX_TOKENS
        || global_md.chars().count() > DEFAULT_GLOBAL_MAX_CHARS
        || estimate_tokens(&proj_md) > DEFAULT_PROJECT_MAX_TOKENS
        || proj_md.chars().count() > DEFAULT_PROJECT_MAX_CHARS;

    let metrics = vec![
        SessionStartMetrics {
            variant: "codex-native".into(),
            injected_tokens: codex_tokens,
            budget_cap_tokens: None,
            budget_utilization: None,
            truncated: false,
            latency: LatencySummary::from_ms(&codex_samples),
        },
        SessionStartMetrics {
            variant: "agy-memory".into(),
            injected_tokens: agy_tokens,
            budget_cap_tokens: Some(agy_cap),
            budget_utilization: Some(agy_tokens as f64 / agy_cap as f64),
            truncated: agy_truncated,
            latency: LatencySummary::from_ms(&agy_samples),
        },
    ];

    Ok((metrics, codex_flat_md, proj_md))
}

/// Simple case-insensitive lexical scanner modeling Codex's grep/read over surviving Markdown files.
fn lexical_scan<'a>(corpus: &'a [(&'a str, String)], query: &str, limit: usize) -> (Vec<String>, usize, f64) {
    let t0 = Instant::now();
    let q_lower = query.to_ascii_lowercase();
    let terms: Vec<&str> = q_lower.split_whitespace().filter(|s| !s.is_empty()).collect();
    let mut scored: Vec<(usize, usize, &'a str, &'a str)> = Vec::new();
    for (idx, (id, blob)) in corpus.iter().enumerate() {
        let mut score = 0usize;
        if blob.contains(&q_lower) {
            score += 10;
        }
        for term in &terms {
            if blob.contains(term) {
                score += 2;
            }
        }
        if score > 0 {
            scored.push((score, idx, *id, blob.as_str()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut ids = Vec::with_capacity(scored.len());
    let mut reply = String::new();
    for (_, _, id, blob) in scored {
        ids.push(id.to_string());
        reply.push_str(blob);
        reply.push('\n');
    }
    let tokens = if reply.is_empty() {
        0
    } else {
        estimate_tokens(&reply)
    };
    (ids, tokens, elapsed_ms)
}

fn score_query(q: &BenchQuery, ids: &[String], reply_tokens: usize, latency_ms: f64) -> QueryEval {
    let gold: HashSet<&str> = q.gold_ids.iter().map(String::as_str).collect();
    let stale: HashSet<&str> = q.stale_ids.iter().map(String::as_str).collect();
    let rank = ids
        .iter()
        .position(|id| gold.contains(id.as_str()))
        .map(|i| i + 1);
    let contaminated_top5 = ids
        .iter()
        .take(5)
        .any(|id| stale.contains(id.as_str()));
    QueryEval {
        category: q.category.clone(),
        is_negative: q.is_negative,
        rank,
        contaminated_top5,
        returned_any: !ids.is_empty(),
        reply_tokens,
        latency_ms,
    }
}

pub struct RecallSuiteConfig<'a> {
    pub engram_bin: &'a Path,
    pub engram_project: &'a str,
    pub scales: &'a [usize],
    pub queries_per_scale: usize,
    pub include_cli: bool,
    pub include_mcp: bool,
}

pub fn run_recall_and_scale_suite(
    dataset: &BenchDataset,
    queries: &[BenchQuery],
    now: DateTime<Utc>,
    cfg: &RecallSuiteConfig<'_>,
) -> Result<(Vec<RecallMetrics>, Vec<ScaleLatencyRow>)> {
    let limit = 5usize;
    let mut recall_rows = Vec::new();
    let mut scale_rows = Vec::new();

    // 1. Codex native replica: flat hot 30d/64 Markdown corpus (no Engram, no project filter).
    let codex_hot = codex_native_hot_records(dataset, now);
    let codex_corpus: Vec<(&str, String)> = codex_hot
        .iter()
        .map(|r| (r.id.as_str(), format!("{} {}", r.title, r.content).to_ascii_lowercase()))
        .collect();
    let codex_evals: Vec<QueryEval> = queries
        .iter()
        .map(|q| {
            let (ids, toks, ms) = lexical_scan(&codex_corpus, &q.query, limit);
            score_query(q, &ids, toks, ms)
        })
        .collect();
    recall_rows.push(aggregate_recall(
        "codex-native",
        "hot-markdown-scan",
        codex_corpus.len(),
        &codex_evals,
    ));

    // 2. Control: unbounded lexical scan over ALL records (no 30d/64 pruning, no topic upsert).
    let all_corpus: Vec<(&str, String)> = dataset
        .records
        .iter()
        .map(|r| (r.id.as_str(), format!("{} {}", r.title, r.content).to_ascii_lowercase()))
        .collect();
    let all_evals: Vec<QueryEval> = queries
        .iter()
        .map(|q| {
            let (ids, toks, ms) = lexical_scan(&all_corpus, &q.query, limit);
            score_query(q, &ids, toks, ms)
        })
        .collect();
    recall_rows.push(aggregate_recall(
        "codex-unbounded-grep",
        "all-markdown-scan",
        all_corpus.len(),
        &all_evals,
    ));

    // 3. Ablation: `agy-memory-no-upsert` (Engram FTS5 without `topic_key` dedup -> exposes Contamination@5).
    let db_no_upsert = IsolatedEngramDb::build(cfg.engram_bin, &dataset.records, now, false, 0)?;
    let no_upsert_evals: Vec<QueryEval> = queries
        .iter()
        .map(|q| -> Result<QueryEval> {
            let (ids, toks, ms) =
                db_no_upsert.search_fts5_direct(&q.query, cfg.engram_project, limit)?;
            Ok(score_query(q, &ids, toks, ms))
        })
        .collect::<Result<Vec<_>>>()?;
    recall_rows.push(aggregate_recall(
        "agy-memory-no-upsert",
        "engram-fts5-direct",
        db_no_upsert.total_rows,
        &no_upsert_evals,
    ));

    // 4. Production `agy-memory`: Engram FTS5 with `topic_key` upsert + project/personal scope filter.
    let db_upsert = IsolatedEngramDb::build(cfg.engram_bin, &dataset.records, now, true, 0)?;
    let fts_evals: Vec<QueryEval> = queries
        .iter()
        .map(|q| -> Result<QueryEval> {
            let (ids, toks, ms) =
                db_upsert.search_fts5_direct(&q.query, cfg.engram_project, limit)?;
            Ok(score_query(q, &ids, toks, ms))
        })
        .collect::<Result<Vec<_>>>()?;
    recall_rows.push(aggregate_recall(
        "agy-memory",
        "engram-fts5-direct",
        db_upsert.total_rows,
        &fts_evals,
    ));

    if cfg.include_mcp {
        let mut mcp = db_upsert.spawn_warm_mcp()?;
        // Warm up once before timing queries.
        let _ = mcp.mem_search("MemoryWorkspaceLock", cfg.engram_project, limit)?;
        let mcp_evals: Vec<QueryEval> = queries
            .iter()
            .map(|q| -> Result<QueryEval> {
                let (ids, toks, ms) = mcp.mem_search(&q.query, cfg.engram_project, limit)?;
                Ok(score_query(q, &ids, toks, ms))
            })
            .collect::<Result<Vec<_>>>()?;
        recall_rows.push(aggregate_recall(
            "agy-memory",
            "engram-mcp-warm",
            db_upsert.total_rows,
            &mcp_evals,
        ));
    }

    if cfg.include_cli {
        let cli_evals: Vec<QueryEval> = queries
            .iter()
            .map(|q| -> Result<QueryEval> {
                let (ids, toks, ms) =
                    db_upsert.search_cli(&q.query, cfg.engram_project, limit)?;
                Ok(score_query(q, &ids, toks, ms))
            })
            .collect::<Result<Vec<_>>>()?;
        recall_rows.push(aggregate_recall(
            "agy-memory",
            "engram-cli-cold",
            db_upsert.total_rows,
            &cli_evals,
        ));
    }

    // 5. Scale latency sweep across DB sizes (default 1k, 10k).
    let query_cycle: Vec<&BenchQuery> = queries.iter().collect();
    if !query_cycle.is_empty() {
        for &rows in cfg.scales {
            let db = IsolatedEngramDb::build(cfg.engram_bin, &dataset.records, now, true, rows)?;
            let n = cfg.queries_per_scale.max(1);

            // Warmup FTS5 page cache lightly.
            for i in 0..5 {
                let q = query_cycle[i % query_cycle.len()];
                let _ = db.search_fts5_direct(&q.query, cfg.engram_project, limit)?;
            }
            let mut fts_lat = Vec::with_capacity(n);
            let mut fts_toks = Vec::with_capacity(n);
            for i in 0..n {
                let q = query_cycle[i % query_cycle.len()];
                let (_, toks, ms) = db.search_fts5_direct(&q.query, cfg.engram_project, limit)?;
                fts_lat.push(ms);
                fts_toks.push(toks as f64);
            }
            scale_rows.push(ScaleLatencyRow {
                variant: "agy-memory".into(),
                backend: "engram-fts5-direct".into(),
                db_rows: db.total_rows,
                query_count: n,
                reply_tokens_p50: crate::metrics::percentile(&fts_toks, 50.0),
                latency: LatencySummary::from_ms(&fts_lat),
            });

            if cfg.include_mcp {
                let mut mcp = db.spawn_warm_mcp()?;
                for i in 0..5 {
                    let q = query_cycle[i % query_cycle.len()];
                    let _ = mcp.mem_search(&q.query, cfg.engram_project, limit)?;
                }
                let mut mcp_lat = Vec::with_capacity(n);
                let mut mcp_toks = Vec::with_capacity(n);
                for i in 0..n {
                    let q = query_cycle[i % query_cycle.len()];
                    let (_, toks, ms) = mcp.mem_search(&q.query, cfg.engram_project, limit)?;
                    mcp_lat.push(ms);
                    mcp_toks.push(toks as f64);
                }
                scale_rows.push(ScaleLatencyRow {
                    variant: "agy-memory".into(),
                    backend: "engram-mcp-warm".into(),
                    db_rows: db.total_rows,
                    query_count: n,
                    reply_tokens_p50: crate::metrics::percentile(&mcp_toks, 50.0),
                    latency: LatencySummary::from_ms(&mcp_lat),
                });
            }

            if cfg.include_cli {
                let cli_n = n.min(20);
                let mut cli_lat = Vec::with_capacity(cli_n);
                let mut cli_toks = Vec::with_capacity(cli_n);
                for i in 0..cli_n {
                    let q = query_cycle[i % query_cycle.len()];
                    let (_, toks, ms) = db.search_cli(&q.query, cfg.engram_project, limit)?;
                    cli_lat.push(ms);
                    cli_toks.push(toks as f64);
                }
                scale_rows.push(ScaleLatencyRow {
                    variant: "agy-memory".into(),
                    backend: "engram-cli-cold".into(),
                    db_rows: db.total_rows,
                    query_count: cli_n,
                    reply_tokens_p50: crate::metrics::percentile(&cli_toks, 50.0),
                    latency: LatencySummary::from_ms(&cli_lat),
                });
            }

            // Control: unbounded linear lexical scan over `rows` synthetic markdown entries.
            let mut big_corpus: Vec<(String, String)> = dataset
                .records
                .iter()
                .map(|r| (r.id.clone(), format!("{} {}", r.title, r.content).to_ascii_lowercase()))
                .collect();
            while big_corpus.len() < rows {
                let i = big_corpus.len();
                big_corpus.push((
                    format!("filler-{i}"),
                    format!(
                        "historical checkpoint log #{i} completed synthetic epoch {i} gradient export without changing hyperparameters"
                    ),
                ));
            }
            let borrowed: Vec<(&str, String)> = big_corpus
                .iter()
                .map(|(id, s)| (id.as_str(), s.clone()))
                .collect();
            let scan_n = n.min(60);
            let mut scan_lat = Vec::with_capacity(scan_n);
            let mut scan_toks = Vec::with_capacity(scan_n);
            for i in 0..scan_n {
                let q = query_cycle[i % query_cycle.len()];
                let (_, toks, ms) = lexical_scan(&borrowed, &q.query, limit);
                scan_lat.push(ms);
                scan_toks.push(toks as f64);
            }
            scale_rows.push(ScaleLatencyRow {
                variant: "codex-unbounded-grep".into(),
                backend: "all-markdown-scan".into(),
                db_rows: borrowed.len(),
                query_count: scan_n,
                reply_tokens_p50: crate::metrics::percentile(&scan_toks, 50.0),
                latency: LatencySummary::from_ms(&scan_lat),
            });
        }
    }

    Ok((recall_rows, scale_rows))
}

/// Offline token ledger using `codex-memory-core`'s actual prompt renderers and `estimate_tokens`.
pub fn run_token_ledger_suite(
    dataset: &BenchDataset,
    now: DateTime<Utc>,
    session_start: &[SessionStartMetrics],
    recall: &[RecallMetrics],
    codex_flat_md: &str,
    agy_proj_md: &str,
) -> Vec<TokenLedger> {
    let sys_prompt = render_phase1_system();
    let sample_batch: Vec<&BenchRecord> = dataset
        .records
        .iter()
        .filter(|r| r.scope == BENCH_REPO_A && !r.tag.starts_with("noise"))
        .take(5)
        .collect();
    let mut p1_codex = 0usize;
    let mut p1_agy = 0usize;
    for r in &sample_batch {
        let content = format!("User: task on {}\nAssistant: {}\n", r.title, r.content);
        let codex_in = render_phase1_input(&Phase1InputParams {
            rollout_path: Path::new("/bench/rollout.jsonl"),
            rollout_cwd: Path::new("/bench/feed-model"),
            repo_id: "default",
            rollout_git_branch: Some("main"),
            rollout_contents: &content,
            engram_observations: None,
            max_input_chars: Some(24_000),
        });
        let engram_ev = format!("[{}] {}", r.topic_key, r.content);
        let agy_in = render_phase1_input(&Phase1InputParams {
            rollout_path: Path::new("/bench/rollout.jsonl"),
            rollout_cwd: Path::new("/bench/feed-model"),
            repo_id: BENCH_REPO_A,
            rollout_git_branch: Some("main"),
            rollout_contents: &content,
            engram_observations: Some(&engram_ev),
            max_input_chars: Some(24_000),
        });
        p1_codex += estimate_tokens(&sys_prompt) + estimate_tokens(&codex_in);
        p1_agy += estimate_tokens(&sys_prompt) + estimate_tokens(&agy_in);
    }

    // Phase 2 comparison:
    // - `codex-native`: flat mixed-repo inventory (all active top-64 records across repos + full flat summary).
    // - `agy-memory`: dual-layer diff-first prompt scoped to `repo_a` with budget caps.
    let codex_hot = codex_native_hot_records(dataset, now);
    let codex_inv: String = codex_hot
        .iter()
        .map(|r| format!("- {}.md: {} ({})\n", r.slug, r.title, r.content))
        .collect();
    let codex_p2 = render_phase2_consolidation(&Phase2ConsolidationParams {
        memory_root: Path::new("/bench/codex-memories"),
        repo_id: "flat-default",
        diff_filename: "phase2_workspace_diff.md",
        budgets: TokenBudgets::default(),
        max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
        pruning_candidates: &[],
        workspace_inventory: Some(&format!("{codex_inv}\nCurrent summary:\n{codex_flat_md}")),
    });
    let agy_inv: String = dataset
        .records
        .iter()
        .filter(|r| r.scope == BENCH_REPO_A && r.age_days <= 30)
        .take(20)
        .map(|r| format!("- projects/{BENCH_REPO_A}/rollout_summaries/{}.md\n", r.slug))
        .collect();
    let agy_p2 = render_phase2_consolidation(&Phase2ConsolidationParams {
        memory_root: Path::new("/bench/agy-memory"),
        repo_id: BENCH_REPO_A,
        diff_filename: "phase2_workspace_diff.md",
        budgets: TokenBudgets::default(),
        max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
        pruning_candidates: &[],
        workspace_inventory: Some(&format!("{agy_inv}\nCurrent project summary:\n{}", truncate_memory_summary(agy_proj_md, DEFAULT_PROJECT_MAX_TOKENS, DEFAULT_PROJECT_MAX_CHARS))),
    });
    let p2_codex = estimate_tokens(&codex_p2);
    let p2_agy = estimate_tokens(&agy_p2);

    let ss_codex = session_start
        .iter()
        .find(|s| s.variant == "codex-native")
        .map(|s| s.injected_tokens)
        .unwrap_or(0);
    let ss_agy = session_start
        .iter()
        .find(|s| s.variant == "agy-memory")
        .map(|s| s.injected_tokens)
        .unwrap_or(0);

    let q_codex = recall.iter().find(|r| r.variant == "codex-native");
    let q_agy = recall
        .iter()
        .find(|r| r.variant == "agy-memory" && r.backend == "engram-mcp-warm")
        .or_else(|| recall.iter().find(|r| r.variant == "agy-memory"));

    let consol_codex = p1_codex + p2_codex;
    let consol_agy = p1_agy + p2_agy;

    vec![
        TokenLedger {
            variant: "codex-native".into(),
            mode: "estimated_offline".into(),
            phase1_prompt_tokens: p1_codex,
            phase2_prompt_tokens: p2_codex,
            consolidation_total_tokens: consol_codex,
            session_start_tokens: ss_codex,
            recall_reply_tokens_p50: q_codex.map(|r| r.reply_tokens_p50).unwrap_or(0.0),
            recall_reply_tokens_p95: q_codex.map(|r| r.reply_tokens_p95).unwrap_or(0.0),
            amortization_sessions_vs_codex: None,
        },
        TokenLedger {
            variant: "agy-memory".into(),
            mode: "estimated_offline".into(),
            phase1_prompt_tokens: p1_agy,
            phase2_prompt_tokens: p2_agy,
            consolidation_total_tokens: consol_agy,
            session_start_tokens: ss_agy,
            recall_reply_tokens_p50: q_agy.map(|r| r.reply_tokens_p50).unwrap_or(0.0),
            recall_reply_tokens_p95: q_agy.map(|r| r.reply_tokens_p95).unwrap_or(0.0),
            amortization_sessions_vs_codex: amortization_sessions(
                consol_agy,
                consol_codex,
                ss_agy,
                ss_codex,
            ),
        },
    ]
}
