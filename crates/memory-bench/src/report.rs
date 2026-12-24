//! Markdown, JSON, and JSONL report formatters.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;

use crate::metrics::{BenchmarkReport, CategoryBreakdown};

fn fmt_opt_pct(val: Option<f64>, decimals: usize) -> String {
    match val {
        Some(v) => format!("{:.prec$}%", v * 100.0, prec = decimals),
        None => "n/a".into(),
    }
}

fn fmt_category_cell(c: Option<&CategoryBreakdown>) -> String {
    let Some(c) = c else {
        return "n/a".into();
    };
    if c.queries_positive == 0 && c.queries_negative > 0 {
        return format!("abst {}", fmt_opt_pct(c.abstention_acc, 0));
    }
    let mut parts = vec![format!("H@5 {:.0}%", c.hit_at_5 * 100.0)];
    if let Some(contam) = c.contamination_at_5 {
        parts.push(format!("C@5 {:.0}%", contam * 100.0));
    }
    if let Some(abst) = c.abstention_acc {
        parts.push(format!("abst {:.0}%", abst * 100.0));
    }
    parts.join(" / ")
}

fn ordered_categories(report: &BenchmarkReport) -> Vec<String> {
    let preferred = [
        "global_pref",
        "decision",
        "updated_conflict",
        "implicit_invalidation",
        "cold_archived",
        "negative_abstention",
    ];
    let mut all: Vec<String> = report
        .recall
        .iter()
        .flat_map(|r| r.by_category.iter().map(|c| c.category.clone()))
        .collect();
    all.sort();
    all.dedup();

    let mut ordered = Vec::with_capacity(all.len());
    for p in preferred {
        if let Some(pos) = all.iter().position(|c| c == p) {
            ordered.push(all.remove(pos));
        }
    }
    ordered.extend(all);
    ordered
}

fn ordered_languages(report: &BenchmarkReport) -> Vec<String> {
    let mut langs: Vec<String> = report
        .recall
        .iter()
        .flat_map(|r| r.by_language.iter().map(|c| c.category.clone()))
        .collect();
    langs.sort();
    langs.dedup();
    langs
}

pub fn render_markdown(report: &BenchmarkReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# agy-memory (main) vs codex-v2 Benchmark");
    let _ = writeln!(out, "- dataset: `{}`", report.dataset_name);
    let _ = writeln!(out, "- generated_at: `{}`", report.generated_at);
    let _ = writeln!(out, "- reference_now: `{}`", report.reference_now);
    let _ = writeln!(out, "- token_mode: `{}`", report.token_mode);
    let _ = writeln!(out, "- baseline_note: {}\n", report.baseline_note);

    if !report.eviction.is_empty() {
        let _ = writeln!(out, "## 1. Eviction & Selection Replay (Layer 1 — deterministic)");
        let _ = writeln!(
            out,
            "| variant | sel/slots | pruned | hot_recall | total_recall | evict_prec | pin_surv | cited_surv | global_surv | stale_in_sel | hot_tok | cold_tok |"
        );
        let _ = writeln!(
            out,
            "| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        for e in &report.eviction {
            let _ = writeln!(
                out,
                "| `{}` | {}/{} | {} | {:.1}% | {:.1}% | {:.1}% | {:.1}% | {} | {:.1}% | {:.1}% | {} | {} |",
                e.variant,
                e.selected_count,
                e.max_hot_slots,
                e.pruned_count,
                e.hot_retention_recall * 100.0,
                e.total_recoverable_recall * 100.0,
                e.eviction_precision * 100.0,
                e.pinned_survival_rate * 100.0,
                fmt_opt_pct(e.cited_survival_rate, 1),
                e.global_pref_survival_rate * 100.0,
                e.stale_contamination_rate * 100.0,
                e.active_pool_tokens,
                e.cold_archive_tokens,
            );
        }
    }

    let _ = writeln!(out, "\n## 2. SessionStart Injection Tokens & Latency");
    let _ = writeln!(
        out,
        "| variant | injected_tok | cap_tok | util | mem_bytes | mem_cap | truncated | p50_ms | p95_ms | p99_ms |"
    );
    let _ = writeln!(
        out,
        "| :--- | ---: | ---: | ---: | ---: | ---: | :---: | ---: | ---: | ---: |"
    );
    for s in &report.session_start {
        let cap = s
            .budget_cap_tokens
            .map(|c| c.to_string())
            .unwrap_or_else(|| "none".into());
        let util = s
            .budget_utilization
            .map(|u| format!("{:.1}%", u * 100.0))
            .unwrap_or_else(|| "n/a".into());
        let mem_cap = s
            .memory_md_cap_bytes
            .map(|c| c.to_string())
            .unwrap_or_else(|| "none".into());
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {:.3} | {:.3} | {:.3} |",
            s.variant,
            s.injected_tokens,
            cap,
            util,
            s.memory_md_bytes,
            mem_cap,
            if s.truncated { "yes" } else { "no" },
            s.latency.p50_ms,
            s.latency.p95_ms,
            s.latency.p99_ms,
        );
    }

    let _ = writeln!(out, "\n## 3. Recall, Contamination@5, Tokens & Latency");
    let _ = writeln!(
        out,
        "| variant | backend | rows | hit@1 | hit@5 | mrr | contam@5 | abst | q_tok_p50 | q_tok_p95 | p50_ms | p95_ms |"
    );
    let _ = writeln!(
        out,
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for r in &report.recall {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {:.1}% | {:.1}% | {:.3} | {} | {} | {:.0} | {:.0} | {:.3} | {:.3} |",
            r.variant,
            r.backend,
            r.db_rows,
            r.hit_at_1 * 100.0,
            r.hit_at_5 * 100.0,
            r.mrr,
            fmt_opt_pct(r.contamination_at_5, 1),
            fmt_opt_pct(r.abstention_acc, 1),
            r.reply_tokens_p50,
            r.reply_tokens_p95,
            r.latency.p50_ms,
            r.latency.p95_ms,
        );
    }

    let categories = ordered_categories(report);
    if !categories.is_empty() {
        let _ = writeln!(out, "\n### Per-Category Breakdown (Hit@5 / Contam@5 / Abstention)");
        let mut header = String::from("| variant | backend |");
        let mut sep = String::from("| :--- | :--- |");
        for cat in &categories {
            let _ = write!(header, " {cat} |");
            sep.push_str(" :--- |");
        }
        let _ = writeln!(out, "{header}");
        let _ = writeln!(out, "{sep}");
        for r in &report.recall {
            let mut row = format!("| `{}` | `{}` |", r.variant, r.backend);
            for cat in &categories {
                let c = r.by_category.iter().find(|x| x.category == *cat);
                let _ = write!(row, " {} |", fmt_category_cell(c));
            }
            let _ = writeln!(out, "{row}");
        }
    }

    let langs = ordered_languages(report);
    if langs.len() >= 2 {
        let _ = writeln!(out, "\n### Per-Language Breakdown (Hit@5 / Contam@5 / Abstention)");
        let mut header = String::from("| variant | backend |");
        let mut sep = String::from("| :--- | :--- |");
        for lang in &langs {
            let _ = write!(header, " {lang} |");
            sep.push_str(" :--- |");
        }
        let _ = writeln!(out, "{header}");
        let _ = writeln!(out, "{sep}");
        for r in &report.recall {
            let mut row = format!("| `{}` | `{}` |", r.variant, r.backend);
            for lang in &langs {
                let c = r.by_language.iter().find(|x| x.category == *lang);
                let _ = write!(row, " {} |", fmt_category_cell(c));
            }
            let _ = writeln!(out, "{row}");
        }
    }

    if !report.scale_latency.is_empty() {
        let _ = writeln!(out, "\n## 4. Recall Latency & Stability Scale Sweep");
        let _ = writeln!(
            out,
            "| variant | backend | db_rows | queries | hit@5 | mrr | q_tok_p50 | p50_ms | p95_ms | p99_ms |"
        );
        let _ = writeln!(
            out,
            "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        for s in &report.scale_latency {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | {} | {:.1}% | {:.3} | {:.0} | {:.3} | {:.3} | {:.3} |",
                s.variant,
                s.backend,
                s.db_rows,
                s.query_count,
                s.hit_at_5 * 100.0,
                s.mrr,
                s.reply_tokens_p50,
                s.latency.p50_ms,
                s.latency.p95_ms,
                s.latency.p99_ms,
            );
        }
    }

    let _ = writeln!(out, "\n## 5. Token Consumption Ledger (`estimated_offline`)");
    let _ = writeln!(
        out,
        "| variant | phase1_tok | phase2_tok | consol_total | session_start_tok | q_tok_p50 | q_tok_p95 | amort_sessions |"
    );
    let _ = writeln!(
        out,
        "| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for t in &report.token_ledger {
        let amort = t
            .amortization_sessions_vs_codex
            .map(|n| format!("{n:.1}"))
            .unwrap_or_else(|| "n/a".into());
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {:.0} | {:.0} | {} |",
            t.variant,
            t.phase1_prompt_tokens,
            t.phase2_prompt_tokens,
            t.consolidation_total_tokens,
            t.session_start_tokens,
            t.recall_reply_tokens_p50,
            t.recall_reply_tokens_p95,
            amort,
        );
    }

    out
}

pub fn write_json(path: &Path, report: &BenchmarkReport) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(report)?;
    fs::write(path, content).with_context(|| format!("write JSON report {}", path.display()))
}

/// Appends one compact JSONL line per recall variant so runs can be tracked over time.
pub fn append_jsonl(path: &Path, report: &BenchmarkReport) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open JSONL report {}", path.display()))?;
    for r in &report.recall {
        let ss = report.session_start.iter().find(|s| s.variant == r.variant);
        let tl = report.token_ledger.iter().find(|t| t.variant == r.variant);
        let line = json!({
            "generated_at": report.generated_at,
            "dataset": report.dataset_name,
            "variant": r.variant,
            "backend": r.backend,
            "db_rows": r.db_rows,
            "hit@1": r.hit_at_1,
            "hit@5": r.hit_at_5,
            "mrr": r.mrr,
            "contam@5": r.contamination_at_5,
            "queries_with_stale": r.queries_with_stale,
            "abstention_acc": r.abstention_acc,
            "ss_tok": ss.map(|x| x.injected_tokens),
            "q_tok_p50": r.reply_tokens_p50,
            "q_tok_p95": r.reply_tokens_p95,
            "consol_tok": tl.map(|x| x.consolidation_total_tokens),
            "ss_ms_p95": ss.map(|x| x.latency.p95_ms),
            "recall_ms_p50": r.latency.p50_ms,
            "recall_ms_p95": r.latency.p95_ms,
        });
        writeln!(f, "{line}")?;
    }
    Ok(())
}
