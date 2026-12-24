//! Metric primitives for eviction, retrieval, staleness contamination, tokens, and latency.

use serde::{Deserialize, Serialize};

/// Nearest-rank percentile over a slice of non-negative values (`p` in `0.0..=100.0`).
pub fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let clamped = p.clamp(0.0, 100.0);
    let rank = ((clamped / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

pub fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

pub fn safe_ratio(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

pub fn opt_ratio(num: usize, den: usize) -> Option<f64> {
    (den > 0).then(|| num as f64 / den as f64)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LatencySummary {
    pub samples: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub mean_ms: f64,
}

impl LatencySummary {
    pub fn from_ms(samples: &[f64]) -> Self {
        Self {
            samples: samples.len(),
            p50_ms: percentile(samples, 50.0),
            p95_ms: percentile(samples, 95.0),
            p99_ms: percentile(samples, 99.0),
            mean_ms: mean(samples),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvictionMetrics {
    pub variant: String,
    pub policy_desc: String,
    pub total_records: usize,
    /// Total hot slot budget across all active pools (`64` flat vs `scopes * 64` dual-layer).
    pub max_hot_slots: usize,
    pub selected_count: usize,
    pub pruned_count: usize,
    pub inactive_pruned: usize,
    pub overflow_pruned: usize,
    /// Future-needed memories retained inside the hot `selected` set.
    pub hot_retention_recall: f64,
    /// Future-needed memories retained in hot `selected` OR surviving in the deduplicated cold archive.
    pub total_recoverable_recall: f64,
    /// Fraction of hot-evicted records that are genuinely stale/unused/superseded.
    pub eviction_precision: f64,
    /// Fraction of pinned/durable rules still surviving in hot `selected`.
    pub pinned_survival_rate: f64,
    /// Fraction of handbook-cited entries still surviving in hot `selected`.
    pub cited_survival_rate: Option<f64>,
    /// Fraction of cross-repo global preferences still surviving in hot `selected`.
    pub global_pref_survival_rate: f64,
    /// Fraction of superseded records still occupying active `selected` slots.
    pub stale_contamination_rate: f64,
    /// Estimated tokens of the hot `raw_memories` working set.
    pub active_pool_tokens: usize,
    /// Estimated tokens of the cold archive retained outside the hot pool.
    pub cold_archive_tokens: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CategoryBreakdown {
    pub category: String,
    pub count: usize,
    pub queries_positive: usize,
    pub queries_with_stale: usize,
    pub queries_negative: usize,
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub mrr: f64,
    /// Fraction of queries *with non-empty `stale_ids`* whose top-5 contains a stale ID (`None` if 0).
    pub contamination_at_5: Option<f64>,
    /// Fraction of negative queries returning zero hits (`None` if 0 negative queries).
    pub abstention_acc: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecallMetrics {
    pub variant: String,
    pub backend: String,
    pub db_rows: usize,
    pub queries_positive: usize,
    pub queries_with_stale: usize,
    pub queries_negative: usize,
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub mrr: f64,
    /// Fraction of positive queries *that have `stale_ids`* whose top-5 contains at least one stale ID.
    pub contamination_at_5: Option<f64>,
    /// Fraction of negative/out-of-scope queries that correctly returned zero active hits (`None` if 0).
    pub abstention_acc: Option<f64>,
    pub reply_tokens_p50: f64,
    pub reply_tokens_p95: f64,
    pub latency: LatencySummary,
    pub by_category: Vec<CategoryBreakdown>,
    pub by_language: Vec<CategoryBreakdown>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryEval {
    pub category: String,
    pub language: String,
    pub is_negative: bool,
    pub has_stale_candidates: bool,
    pub rank: Option<usize>,
    pub contaminated_top5: bool,
    pub returned_any: bool,
    pub reply_tokens: usize,
    pub latency_ms: f64,
}

impl QueryEval {
    pub fn hit_at(&self, k: usize) -> bool {
        self.rank.is_some_and(|r| r >= 1 && r <= k)
    }

    pub fn reciprocal_rank(&self) -> f64 {
        match self.rank {
            Some(r) if r >= 1 => 1.0 / r as f64,
            _ => 0.0,
        }
    }
}

struct SliceStats {
    queries_positive: usize,
    queries_with_stale: usize,
    queries_negative: usize,
    hit_at_1: f64,
    hit_at_5: f64,
    mrr: f64,
    contamination_at_5: Option<f64>,
    abstention_acc: Option<f64>,
}

fn summarize_slice(evals: &[&QueryEval]) -> SliceStats {
    let pos: Vec<&&QueryEval> = evals.iter().filter(|e| !e.is_negative).collect();
    let stale_pos: Vec<&&&QueryEval> = pos.iter().filter(|e| e.has_stale_candidates).collect();
    let neg: Vec<&&QueryEval> = evals.iter().filter(|e| e.is_negative).collect();
    let pos_n = pos.len();
    let stale_n = stale_pos.len();
    let neg_n = neg.len();

    let mrr = if pos_n == 0 {
        0.0
    } else {
        pos.iter().map(|e| e.reciprocal_rank()).sum::<f64>() / pos_n as f64
    };

    SliceStats {
        queries_positive: pos_n,
        queries_with_stale: stale_n,
        queries_negative: neg_n,
        hit_at_1: safe_ratio(pos.iter().filter(|e| e.hit_at(1)).count(), pos_n),
        hit_at_5: safe_ratio(pos.iter().filter(|e| e.hit_at(5)).count(), pos_n),
        mrr,
        contamination_at_5: opt_ratio(
            stale_pos.iter().filter(|e| e.contaminated_top5).count(),
            stale_n,
        ),
        abstention_acc: opt_ratio(neg.iter().filter(|e| !e.returned_any).count(), neg_n),
    }
}

fn group_breakdowns<F>(evals: &[QueryEval], key_fn: F) -> Vec<CategoryBreakdown>
where
    F: Fn(&QueryEval) -> &str,
{
    let mut keys: Vec<String> = evals.iter().map(|e| key_fn(e).to_string()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|k| {
            let sub: Vec<&QueryEval> = evals.iter().filter(|e| key_fn(e) == k).collect();
            let st = summarize_slice(&sub);
            CategoryBreakdown {
                category: k,
                count: sub.len(),
                queries_positive: st.queries_positive,
                queries_with_stale: st.queries_with_stale,
                queries_negative: st.queries_negative,
                hit_at_1: st.hit_at_1,
                hit_at_5: st.hit_at_5,
                mrr: st.mrr,
                contamination_at_5: st.contamination_at_5,
                abstention_acc: st.abstention_acc,
            }
        })
        .collect()
}

pub fn aggregate_recall(
    variant: &str,
    backend: &str,
    db_rows: usize,
    evals: &[QueryEval],
) -> RecallMetrics {
    let refs: Vec<&QueryEval> = evals.iter().collect();
    let st = summarize_slice(&refs);
    let tokens: Vec<f64> = evals.iter().map(|e| e.reply_tokens as f64).collect();
    let lats: Vec<f64> = evals.iter().map(|e| e.latency_ms).collect();

    RecallMetrics {
        variant: variant.to_string(),
        backend: backend.to_string(),
        db_rows,
        queries_positive: st.queries_positive,
        queries_with_stale: st.queries_with_stale,
        queries_negative: st.queries_negative,
        hit_at_1: st.hit_at_1,
        hit_at_5: st.hit_at_5,
        mrr: st.mrr,
        contamination_at_5: st.contamination_at_5,
        abstention_acc: st.abstention_acc,
        reply_tokens_p50: percentile(&tokens, 50.0),
        reply_tokens_p95: percentile(&tokens, 95.0),
        latency: LatencySummary::from_ms(&lats),
        by_category: group_breakdowns(evals, |e| e.category.as_str()),
        by_language: group_breakdowns(evals, |e| e.language.as_str()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStartMetrics {
    pub variant: String,
    pub injected_tokens: usize,
    pub budget_cap_tokens: Option<usize>,
    pub budget_utilization: Option<f64>,
    pub memory_md_bytes: usize,
    pub memory_md_cap_bytes: Option<usize>,
    pub truncated: bool,
    pub latency: LatencySummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenLedger {
    pub variant: String,
    /// `estimated_offline` (heuristic `estimate_tokens` without external tokenizer or live LLM).
    pub mode: String,
    pub phase1_prompt_tokens: usize,
    pub phase2_prompt_tokens: usize,
    pub consolidation_total_tokens: usize,
    pub session_start_tokens: usize,
    pub recall_reply_tokens_p50: f64,
    pub recall_reply_tokens_p95: f64,
    /// Sessions required for per-session injection savings to offset extra consolidation tokens.
    pub amortization_sessions_vs_codex: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub benchmark_version: String,
    pub dataset_name: String,
    pub generated_at: String,
    pub reference_now: String,
    pub baseline_note: String,
    pub token_mode: String,
    pub eviction: Vec<EvictionMetrics>,
    pub session_start: Vec<SessionStartMetrics>,
    pub recall: Vec<RecallMetrics>,
    pub scale_latency: Vec<ScaleLatencyRow>,
    pub token_ledger: Vec<TokenLedger>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScaleLatencyRow {
    pub variant: String,
    pub backend: String,
    pub db_rows: usize,
    pub query_count: usize,
    pub hit_at_5: f64,
    pub mrr: f64,
    pub reply_tokens_p50: f64,
    pub latency: LatencySummary,
}

/// Computes break-even sessions when comparing `candidate` against `baseline`.
/// Returns `Some(n)` when candidate spends more on consolidation but saves on every SessionStart.
pub fn amortization_sessions(
    candidate_consolidation: usize,
    baseline_consolidation: usize,
    candidate_session_start: usize,
    baseline_session_start: usize,
) -> Option<f64> {
    let extra_consol = candidate_consolidation as f64 - baseline_consolidation as f64;
    let saved_per_session = baseline_session_start as f64 - candidate_session_start as f64;
    if extra_consol <= 0.0 || saved_per_session <= 0.0 {
        return None;
    }
    Some(extra_consol / saved_per_session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_and_aggregation_use_stale_denominator_and_opt_abstention() {
        let vals = vec![10.0, 20.0, 30.0, 40.0, 100.0];
        assert_eq!(percentile(&vals, 50.0), 30.0);
        assert_eq!(percentile(&vals, 95.0), 100.0);

        let evals = vec![
            QueryEval {
                category: "decision".into(),
                language: "en".into(),
                is_negative: false,
                has_stale_candidates: false,
                rank: Some(1),
                contaminated_top5: false,
                returned_any: true,
                reply_tokens: 120,
                latency_ms: 1.0,
            },
            QueryEval {
                category: "updated_conflict".into(),
                language: "zh".into(),
                is_negative: false,
                has_stale_candidates: true,
                rank: Some(2),
                contaminated_top5: true,
                returned_any: true,
                reply_tokens: 200,
                latency_ms: 3.0,
            },
            QueryEval {
                category: "negative_abstention".into(),
                language: "en".into(),
                is_negative: true,
                has_stale_candidates: false,
                rank: None,
                contaminated_top5: false,
                returned_any: false,
                reply_tokens: 10,
                latency_ms: 0.5,
            },
        ];
        let m = aggregate_recall("v", "b", 10, &evals);
        assert!((m.hit_at_1 - 0.5).abs() < 1e-9);
        assert!((m.hit_at_5 - 1.0).abs() < 1e-9);
        assert!((m.mrr - 0.75).abs() < 1e-9);
        // Only 1 query has stale_ids and it was contaminated => 100%, not diluted by `decision`!
        assert_eq!(m.queries_with_stale, 1);
        assert!((m.contamination_at_5.unwrap() - 1.0).abs() < 1e-9);
        assert!((m.abstention_acc.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(m.by_language.len(), 2);

        // No negative / stale queries => None (rendered as `n/a`), never misleading `0.0%`.
        let only_dec = aggregate_recall("v", "b", 10, &evals[..1]);
        assert_eq!(only_dec.contamination_at_5, None);
        assert_eq!(only_dec.abstention_acc, None);
    }

    #[test]
    fn amortization_handles_non_positive_deltas() {
        assert_eq!(amortization_sessions(1200, 1000, 800, 900), Some(2.0));
        assert_eq!(amortization_sessions(900, 1000, 800, 900), None);
        assert_eq!(amortization_sessions(1200, 1000, 950, 900), None);
    }
}
