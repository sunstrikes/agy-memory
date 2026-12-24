//! Layer 3 & Layer 4: Recall accuracy, `Contamination@5`, abstention, reply tokens,
//! and Engram scale latency/quality sweep (`1k`, `10k`, ...).

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use chrono::{DateTime, Utc};
use codex_memory_core::redact::estimate_tokens;

use crate::dataset::{BenchDataset, BenchQuery, BenchRecord, query_engram_project};
use crate::engram_harness::{
    IsolatedEngramDb, PREVIEW_SNIPPET_CHARS, SearchOutcome, compact_snippet,
};
use crate::eviction::codex_native_hot_records;
use crate::metrics::{
    LatencySummary, QueryEval, RecallMetrics, ScaleLatencyRow, aggregate_recall, percentile,
};

struct LexicalEntry<'a> {
    id: &'a str,
    age_days: i64,
    title: &'a str,
    content: &'a str,
    blob_lower: String,
}

impl<'a> LexicalEntry<'a> {
    fn from_record(r: &'a BenchRecord) -> Self {
        Self {
            id: r.id.as_str(),
            age_days: r.age_days,
            title: r.title.as_str(),
            content: r.content.as_str(),
            blob_lower: format!("{} {}", r.title, r.content).to_ascii_lowercase(),
        }
    }
}

/// Case-insensitive lexical scanner modeling Codex's grep/read over surviving Markdown files.
/// Tie-breaks by `age_days ASC` (newest wins ties) rather than insertion order, and measures
/// compact preview reply tokens comparable to Engram's search snippets.
fn lexical_scan(corpus: &[LexicalEntry<'_>], query: &str, limit: usize) -> SearchOutcome {
    let t0 = Instant::now();
    let q_lower = query.to_ascii_lowercase();
    let terms: Vec<&str> = q_lower.split_whitespace().filter(|s| !s.is_empty()).collect();
    let mut scored: Vec<(usize, i64, &str, &LexicalEntry<'_>)> = Vec::new();
    for entry in corpus {
        let mut score = 0usize;
        if entry.blob_lower.contains(&q_lower) {
            score += 10;
        }
        for term in &terms {
            if entry.blob_lower.contains(term) {
                score += 2;
            }
        }
        if score > 0 {
            scored.push((score, entry.age_days, entry.id, entry));
        }
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    scored.truncate(limit);
    let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut ids = Vec::with_capacity(scored.len());
    let mut reply = String::new();
    for (_, _, id, entry) in scored {
        ids.push(id.to_string());
        reply.push_str(entry.title);
        reply.push('\n');
        reply.push_str(&compact_snippet(entry.content, PREVIEW_SNIPPET_CHARS));
        reply.push('\n');
    }
    let reply_tokens = if reply.is_empty() {
        0
    } else {
        estimate_tokens(&reply)
    };
    SearchOutcome {
        ids,
        reply_tokens,
        latency_ms,
    }
}

fn score_query(q: &BenchQuery, out: &SearchOutcome) -> QueryEval {
    let gold: HashSet<&str> = q.gold_ids.iter().map(String::as_str).collect();
    let stale: HashSet<&str> = q.stale_ids.iter().map(String::as_str).collect();
    let rank = out
        .ids
        .iter()
        .position(|id| gold.contains(id.as_str()))
        .map(|i| i + 1);
    let contaminated_top5 = out.ids.iter().take(5).any(|id| stale.contains(id.as_str()));
    QueryEval {
        category: q.category.clone(),
        language: q.language.clone(),
        is_negative: q.is_negative,
        has_stale_candidates: !q.stale_ids.is_empty(),
        rank,
        contaminated_top5,
        returned_any: !out.ids.is_empty(),
        reply_tokens: out.reply_tokens,
        latency_ms: out.latency_ms,
    }
}

fn eval_recall_backend<F>(
    variant: &str,
    backend: &str,
    db_rows: usize,
    queries: &[BenchQuery],
    mut run_query: F,
) -> Result<RecallMetrics>
where
    F: FnMut(&BenchQuery) -> Result<SearchOutcome>,
{
    let evals: Vec<QueryEval> = queries
        .iter()
        .map(|q| Ok(score_query(q, &run_query(q)?)))
        .collect::<Result<Vec<_>>>()?;
    Ok(aggregate_recall(variant, backend, db_rows, &evals))
}

fn eval_scale_backend<F>(
    variant: &str,
    backend: &str,
    db_rows: usize,
    queries: &[BenchQuery],
    sample_count: usize,
    warmup: usize,
    mut run_query: F,
) -> Result<ScaleLatencyRow>
where
    F: FnMut(&BenchQuery) -> Result<SearchOutcome>,
{
    let len = queries.len();
    for i in 0..warmup {
        let _ = run_query(&queries[i % len])?;
    }
    let n = sample_count.max(1);
    let mut lats = Vec::with_capacity(n);
    let mut toks = Vec::with_capacity(n);
    let mut evals = Vec::with_capacity(n);
    for i in 0..n {
        // When `n < len`, stride evenly across all categories rather than truncating tail categories.
        let idx = if n < len {
            (i * len) / n
        } else {
            i % len
        };
        let q = &queries[idx];
        let out = run_query(q)?;
        lats.push(out.latency_ms);
        toks.push(out.reply_tokens as f64);
        evals.push(score_query(q, &out));
    }
    let agg = aggregate_recall(variant, backend, db_rows, &evals);
    Ok(ScaleLatencyRow {
        variant: variant.to_string(),
        backend: backend.to_string(),
        db_rows,
        query_count: n,
        hit_at_5: agg.hit_at_5,
        mrr: agg.mrr,
        reply_tokens_p50: percentile(&toks, 50.0),
        latency: LatencySummary::from_ms(&lats),
    })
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
    let codex_corpus: Vec<LexicalEntry<'_>> = codex_hot
        .iter()
        .map(|r| LexicalEntry::from_record(r))
        .collect();
    recall_rows.push(eval_recall_backend(
        "codex-v2",
        "hot-markdown-scan",
        codex_corpus.len(),
        queries,
        |q| Ok(lexical_scan(&codex_corpus, &q.query, limit)),
    )?);

    // 2. Control: unbounded lexical scan over ALL records (no 30d/64 pruning, no topic upsert).
    let all_corpus: Vec<LexicalEntry<'_>> = dataset
        .records
        .iter()
        .map(LexicalEntry::from_record)
        .collect();
    recall_rows.push(eval_recall_backend(
        "codex-v2-unbounded-grep",
        "all-markdown-scan",
        all_corpus.len(),
        queries,
        |q| Ok(lexical_scan(&all_corpus, &q.query, limit)),
    )?);

    // 3. Ablation: `agy-memory-no-upsert` (Engram FTS5 without `topic_key` dedup).
    let db_no_upsert = IsolatedEngramDb::build(
        cfg.engram_bin,
        &dataset.records,
        now,
        false,
        0,
        cfg.engram_project,
    )?;
    recall_rows.push(eval_recall_backend(
        "agy-memory-no-upsert",
        "engram-fts5-direct",
        db_no_upsert.total_rows,
        queries,
        |q| {
            let proj = query_engram_project(q, cfg.engram_project);
            db_no_upsert.search_fts5_direct(&q.query, proj, limit)
        },
    )?);

    // 4. Production `agy-memory`: Engram FTS5 with scoped `topic_key` upsert + project filter.
    let db_upsert = IsolatedEngramDb::build(
        cfg.engram_bin,
        &dataset.records,
        now,
        true,
        0,
        cfg.engram_project,
    )?;
    recall_rows.push(eval_recall_backend(
        "agy-memory",
        "engram-fts5-direct",
        db_upsert.total_rows,
        queries,
        |q| {
            let proj = query_engram_project(q, cfg.engram_project);
            db_upsert.search_fts5_direct(&q.query, proj, limit)
        },
    )?);

    if cfg.include_mcp {
        let mut mcp = db_upsert.spawn_warm_mcp()?;
        if let Some(first_q) = queries.first() {
            let proj = query_engram_project(first_q, cfg.engram_project);
            let _ = mcp.mem_search(&first_q.query, proj, limit)?;
        }
        recall_rows.push(eval_recall_backend(
            "agy-memory",
            "engram-mcp-warm",
            db_upsert.total_rows,
            queries,
            |q| {
                let proj = query_engram_project(q, cfg.engram_project);
                mcp.mem_search(&q.query, proj, limit)
            },
        )?);
    }

    if cfg.include_cli {
        recall_rows.push(eval_recall_backend(
            "agy-memory",
            "engram-cli-cold",
            db_upsert.total_rows,
            queries,
            |q| {
                let proj = query_engram_project(q, cfg.engram_project);
                db_upsert.search_cli(&q.query, proj, limit)
            },
        )?);
    }

    // 5. Scale latency & recall-stability sweep across DB sizes (Engram backends only;
    //    never compare in-memory linear Vec scans as if they were 10k disk files).
    if !queries.is_empty() {
        for &rows in cfg.scales {
            let db = IsolatedEngramDb::build(
                cfg.engram_bin,
                &dataset.records,
                now,
                true,
                rows,
                cfg.engram_project,
            )?;
            let n = cfg.queries_per_scale.max(1);

            scale_rows.push(eval_scale_backend(
                "agy-memory",
                "engram-fts5-direct",
                db.total_rows,
                queries,
                n,
                5,
                |q| {
                    let proj = query_engram_project(q, cfg.engram_project);
                    db.search_fts5_direct(&q.query, proj, limit)
                },
            )?);

            if cfg.include_mcp {
                let mut mcp = db.spawn_warm_mcp()?;
                scale_rows.push(eval_scale_backend(
                    "agy-memory",
                    "engram-mcp-warm",
                    db.total_rows,
                    queries,
                    n,
                    5,
                    |q| {
                        let proj = query_engram_project(q, cfg.engram_project);
                        mcp.mem_search(&q.query, proj, limit)
                    },
                )?);
            }

            if cfg.include_cli {
                // Cover all queries (up to `n`, capped at 36) with strided sampling so every
                // category including `cold_archived` and `negative_abstention` is exercised.
                let cli_n = n.min(queries.len().clamp(20, 36));
                scale_rows.push(eval_scale_backend(
                    "agy-memory",
                    "engram-cli-cold",
                    db.total_rows,
                    queries,
                    cli_n,
                    0,
                    |q| {
                        let proj = query_engram_project(q, cfg.engram_project);
                        db.search_cli(&q.query, proj, limit)
                    },
                )?);
            }
        }
    }

    Ok((recall_rows, scale_rows))
}
