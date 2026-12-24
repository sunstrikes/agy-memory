//! `memory-bench`: Isolated benchmark comparing `agy-memory` against a local replica
//! of `codex-native` (`openai/codex@52baeae2` flat 30d/64 Markdown memory rules).

mod dataset;
mod engram_harness;
mod eviction;
mod metrics;
mod recall;
mod report;
mod session_start;
mod token_ledger;

use std::path::PathBuf;

use anyhow::Result;
use chrono::Utc;
use clap::Parser;

use crate::dataset::{
    BENCH_ENGRAM_PROJECT_A, BenchDataset, build_default_dataset, load_queries_jsonl,
    load_records_jsonl, reference_now,
};
use crate::engram_harness::DEFAULT_ENGRAM_BIN;
use crate::eviction::run_eviction_suite;
use crate::metrics::BenchmarkReport;
use crate::recall::{RecallSuiteConfig, run_recall_and_scale_suite};
use crate::session_start::run_session_start_suite;
use crate::token_ledger::run_token_ledger_suite;

#[derive(Parser, Debug)]
#[command(
    name = "memory-bench",
    version,
    about = "Isolated benchmark comparing agy-memory vs codex-native memory semantics"
)]
struct Args {
    /// Path to the `engram` binary used for isolated FTS5 / MCP benchmarks.
    #[arg(long, default_value = DEFAULT_ENGRAM_BIN)]
    engram_bin: PathBuf,
    /// Comma-separated DB row counts for the recall latency scale sweep.
    #[arg(long, default_value = "1000,10000")]
    scales: String,
    /// Queries executed per scale bucket.
    #[arg(long, default_value_t = 120)]
    queries_per_scale: usize,
    /// Warmup runs for `SessionStart` latency timing.
    #[arg(long, default_value_t = 5)]
    session_start_warmup: usize,
    /// Measured runs for `SessionStart` latency timing.
    #[arg(long, default_value_t = 60)]
    session_start_iters: usize,
    /// Also benchmark cold-start `engram search` CLI invocations.
    #[arg(long)]
    include_engram_cli: bool,
    /// Skip the warm `engram mcp --tools=agent` stdio benchmark.
    #[arg(long)]
    skip_mcp: bool,
    /// Optional custom JSONL records file overriding the built-in synthetic memory corpus.
    #[arg(long)]
    records_jsonl: Option<PathBuf>,
    /// Optional custom JSONL query file overriding the built-in golden query set.
    #[arg(long)]
    dataset: Option<PathBuf>,
    /// Logical dataset label recorded in Markdown/JSON/JSONL reports.
    #[arg(long, default_value = "builtin")]
    dataset_name: String,
    /// Engram project filter used for recall queries (`feed-model` for builtin).
    #[arg(long, default_value = BENCH_ENGRAM_PROJECT_A)]
    engram_project: String,
    /// Skip Layer 1 eviction replay (useful for external QA datasets without future-use labels).
    #[arg(long)]
    skip_eviction: bool,
    /// Write full structured report JSON to this path.
    #[arg(long)]
    out_json: Option<PathBuf>,
    /// Append summary rows to a JSONL history file for regression tracking.
    #[arg(long)]
    out_jsonl: Option<PathBuf>,
}

fn parse_scales(spec: &str) -> Vec<usize> {
    spec.split(',')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .collect()
}

fn main() -> Result<()> {
    let args = Args::parse();
    let base = build_default_dataset();
    let dataset = match &args.records_jsonl {
        Some(path) => BenchDataset {
            records: load_records_jsonl(path)?,
            queries: Vec::new(),
        },
        None => base.clone(),
    };
    let queries = match &args.dataset {
        Some(path) => load_queries_jsonl(path)?,
        None => base.queries,
    };
    let scales = parse_scales(&args.scales);
    let now = reference_now();

    let eviction = if args.skip_eviction {
        Vec::new()
    } else {
        run_eviction_suite(&dataset, now)
    };
    let ss_out = run_session_start_suite(
        &dataset,
        now,
        args.session_start_warmup,
        args.session_start_iters,
    )?;
    let (recall, scale_latency) = run_recall_and_scale_suite(
        &dataset,
        &queries,
        now,
        &RecallSuiteConfig {
            engram_bin: &args.engram_bin,
            engram_project: &args.engram_project,
            scales: &scales,
            queries_per_scale: args.queries_per_scale,
            include_cli: args.include_engram_cli,
            include_mcp: !args.skip_mcp,
        },
    )?;
    let token_ledger = run_token_ledger_suite(&dataset, now, &ss_out, &recall);

    let report = BenchmarkReport {
        benchmark_version: "v2".into(),
        dataset_name: args.dataset_name,
        generated_at: Utc::now().to_rfc3339(),
        reference_now: now.to_rfc3339(),
        baseline_note: "codex-v2 replicates openai/codex@52baeae2 Memory v2 (flat single-layer 30d/64cap Markdown rules, 3153B/939B/3128B v2 prompt templates, file-read SessionStart floor, no pin/citation exemption, no Engram cold archive). agy-memory reflects current main (01004a6): slim dual-layer (no raw_memories.md), CitedSelectionPolicy (90d/365d cited), isolated Ctx::for_home SessionStart hook, Gateway Scoped Patch Phase 2, and scoped Engram v3.9.0 FTS5/MCP; implicit_invalidation pairs intentionally use distinct topic_keys.".into(),
        token_mode: "estimated_offline (codex_memory_core::redact::estimate_tokens; zero live LLM calls)".into(),
        eviction,
        session_start: ss_out.metrics,
        recall,
        scale_latency,
        token_ledger,
    };

    print!("{}", report::render_markdown(&report));
    if let Some(p) = &args.out_json {
        report::write_json(p, &report)?;
    }
    if let Some(p) = &args.out_jsonl {
        report::append_jsonl(p, &report)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn default_dataset_is_consistent_and_implicit_invalidation_uses_distinct_topics() {
        let ds = build_default_dataset();
        assert!(ds.records.len() >= 120);
        assert_eq!(ds.queries.len(), 34);
        let ids: HashSet<&str> = ds.records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids.len(), ds.records.len(), "duplicate record IDs");
        for q in &ds.queries {
            for g in &q.gold_ids {
                assert!(ids.contains(g.as_str()), "missing gold id {g}");
            }
            for s in &q.stale_ids {
                assert!(ids.contains(s.as_str()), "missing stale id {s}");
            }
        }
        // Implicit invalidation pairs must NOT share an oracle topic_key.
        for q in ds
            .queries
            .iter()
            .filter(|q| q.category == "implicit_invalidation")
        {
            let gold_topics: HashSet<&str> = ds
                .records
                .iter()
                .filter(|r| q.gold_ids.contains(&r.id))
                .map(|r| r.topic_key.as_str())
                .collect();
            let stale_topics: HashSet<&str> = ds
                .records
                .iter()
                .filter(|r| q.stale_ids.contains(&r.id))
                .map(|r| r.topic_key.as_str())
                .collect();
            assert!(
                gold_topics.is_disjoint(&stale_topics),
                "implicit_invalidation query {} shares oracle topic_key: {:?}",
                q.id,
                gold_topics.intersection(&stale_topics).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn eviction_suite_evaluates_pin_global_and_cited_retention() {
        let ds = build_default_dataset();
        let ev = run_eviction_suite(&ds, reference_now());
        let codex = ev.iter().find(|e| e.variant == "codex-v2").unwrap();
        let uncited = ev.iter().find(|e| e.variant == "agy-memory-uncited").unwrap();
        let agy = ev.iter().find(|e| e.variant == "agy-memory").unwrap();
        assert_eq!(codex.max_hot_slots, 64);
        assert!(agy.max_hot_slots > codex.max_hot_slots);
        assert!(agy.pinned_survival_rate >= codex.pinned_survival_rate);
        assert!(agy.global_pref_survival_rate > codex.global_pref_survival_rate);
        assert!(agy.total_recoverable_recall > codex.total_recoverable_recall);
        // Production `agy-memory` (main 01004a6) uses CitedSelectionPolicy and outperforms uncited ablation.
        assert!(agy.hot_retention_recall > uncited.hot_retention_recall);
        assert!(agy.cited_survival_rate.unwrap() > uncited.cited_survival_rate.unwrap());
    }

    #[test]
    fn session_start_loads_both_global_and_project_summaries_and_unwraps_inject_steps() {
        let ds = build_default_dataset();
        let ss = run_session_start_suite(&ds, reference_now(), 1, 3).unwrap();
        assert!(
            ss.agy_injected_text.contains("## Global memory summary"),
            "missing global summary in SessionStart output"
        );
        assert!(
            ss.agy_injected_text.contains("## Project memory summary"),
            "missing project summary in SessionStart output"
        );
        assert!(
            !ss.agy_injected_text.contains("\"injectSteps\""),
            "injected text must be unwrapped systemMessage, not raw JSON envelope"
        );
    }

    #[test]
    fn token_ledger_works_on_external_dataset_scopes() {
        let mut ds = build_default_dataset();
        for r in &mut ds.records {
            if r.scope != dataset::GLOBAL_SCOPE {
                r.scope = "locomo__ext00001".into();
                r.engram_project = "locomo".into();
            }
        }
        let ss = run_session_start_suite(&ds, reference_now(), 0, 1).unwrap();
        assert_eq!(ss.primary_scope, "locomo__ext00001");
        let ledger = run_token_ledger_suite(&ds, reference_now(), &ss, &[]);
        let agy = ledger.iter().find(|t| t.variant == "agy-memory").unwrap();
        assert!(agy.phase1_prompt_tokens > 0);
        assert!(agy.phase2_prompt_tokens > 0);
    }

    #[test]
    fn report_renders_dynamic_external_categories_and_na_when_absent() {
        let evals = vec![metrics::QueryEval {
            category: "single_hop".into(),
            language: "en".into(),
            is_negative: false,
            has_stale_candidates: false,
            rank: Some(1),
            contaminated_top5: false,
            returned_any: true,
            reply_tokens: 40,
            latency_ms: 0.5,
        }];
        let rep = BenchmarkReport {
            benchmark_version: "v2".into(),
            dataset_name: "locomo".into(),
            recall: vec![metrics::aggregate_recall("agy-memory", "engram-fts5-direct", 10, &evals)],
            ..Default::default()
        };
        let md = report::render_markdown(&rep);
        assert!(md.contains("| single_hop |"), "missing dynamic external category column:\n{md}");
        assert!(md.contains("| n/a | n/a |"), "missing n/a for absent contam@5 / abstention:\n{md}");
    }

    #[test]
    fn parse_scales_skips_empty_and_zero() {
        assert_eq!(parse_scales("1000, 0, , 10000"), vec![1000, 10000]);
    }

    #[test]
    fn jsonl_loaders_round_trip_external_fixture() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ds = build_default_dataset();
        let rec_path = tmp.path().join("records.jsonl");
        let q_path = tmp.path().join("queries.jsonl");
        let rec_lines: Vec<String> = ds
            .records
            .iter()
            .take(3)
            .map(|r| serde_json::to_string(r).unwrap())
            .collect();
        let q_lines: Vec<String> = ds
            .queries
            .iter()
            .take(2)
            .map(|q| serde_json::to_string(q).unwrap())
            .collect();
        std::fs::write(&rec_path, rec_lines.join("\n")).unwrap();
        std::fs::write(&q_path, q_lines.join("\n")).unwrap();
        assert_eq!(load_records_jsonl(&rec_path).unwrap().len(), 3);
        assert_eq!(load_queries_jsonl(&q_path).unwrap().len(), 2);
    }
}
