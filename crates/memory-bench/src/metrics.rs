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
    pub selected_count: usize,
    pub pruned_count: usize,
    pub inactive_pruned: usize,
    pub overflow_pruned: usize,
    /// Future-needed memories retained inside the hot `selected` set.
    pub hot_retention_recall: f64,
    /// Future-needed memories reachable via hot `selected` OR cold archive (Engram).
    pub total_recoverable_recall: f64,
    /// Fraction of hot-evicted records that are genuinely stale/unused/superseded.
    pub eviction_precision: f64,
    /// Fraction of pinned/durable rules still surviving in hot `selected`.
    pub pinned_survival_rate: f64,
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
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub mrr: f64,
    pub contamination_at_5: f64,
    pub abstention_acc: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecallMetrics {
    pub variant: String,
    pub backend: String,
    pub db_rows: usize,
    pub queries_positive: usize,
    pub queries_negative: usize,
    pub hit_at_1: f64,
    pub hit_at_5: f64,
    pub mrr: f64,
    /// Fraction of positive queries whose top-5 contains at least one superseded/stale ID (StaleBench).
    pub contamination_at_5: f64,
    /// Fraction of negative/out-of-scope queries that correctly returned zero active hits.
    pub abstention_acc: f64,
    pub reply_tokens_p50: f64,
    pub reply_tokens_p95: f64,
    pub latency: LatencySummary,
    pub by_category: Vec<CategoryBreakdown>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryEval {
    pub category: String,
    pub is_negative: bool,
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

pub fn aggregate_recall(
    variant: &str,
    backend: &str,
    db_rows: usize,
    evals: &[QueryEval],
) -> RecallMetrics {
    let pos: Vec<&QueryEval> = evals.iter().filter(|e| !e.is_negative).collect();
    let neg: Vec<&QueryEval> = evals.iter().filter(|e| e.is_negative).collect();
    let pos_n = pos.len();
    let neg_n = neg.len();

    let hit1 = safe_ratio(pos.iter().filter(|e| e.hit_at(1)).count(), pos_n);
    let hit5 = safe_ratio(pos.iter().filter(|e| e.hit_at(5)).count(), pos_n);
    let mrr = if pos_n == 0 {
        0.0
    } else {
        pos.iter().map(|e| e.reciprocal_rank()).sum::<f64>() / pos_n as f64
    };
    let contam5 = safe_ratio(pos.iter().filter(|e| e.contaminated_top5).count(), pos_n);
    let abst = safe_ratio(neg.iter().filter(|e| !e.returned_any).count(), neg_n);

    let tokens: Vec<f64> = evals.iter().map(|e| e.reply_tokens as f64).collect();
    let lats: Vec<f64> = evals.iter().map(|e| e.latency_ms).collect();

    let mut categories: Vec<String> = evals.iter().map(|e| e.category.clone()).collect();
    categories.sort();
    categories.dedup();
    let by_category = categories
        .into_iter()
        .map(|cat| {
            let sub: Vec<&QueryEval> = evals.iter().filter(|e| e.category == cat).collect();
            let sub_pos: Vec<&&QueryEval> = sub.iter().filter(|e| !e.is_negative).collect();
            let sub_neg: Vec<&&QueryEval> = sub.iter().filter(|e| e.is_negative).collect();
            let sub_mrr = if sub_pos.is_empty() {
                0.0
            } else {
                sub_pos.iter().map(|e| e.reciprocal_rank()).sum::<f64>() / sub_pos.len() as f64
            };
            CategoryBreakdown {
                category: cat,
                count: sub.len(),
                hit_at_1: safe_ratio(sub_pos.iter().filter(|e| e.hit_at(1)).count(), sub_pos.len()),
                hit_at_5: safe_ratio(sub_pos.iter().filter(|e| e.hit_at(5)).count(), sub_pos.len()),
                mrr: sub_mrr,
                contamination_at_5: safe_ratio(
                    sub_pos.iter().filter(|e| e.contaminated_top5).count(),
                    sub_pos.len(),
                ),
                abstention_acc: safe_ratio(
                    sub_neg.iter().filter(|e| !e.returned_any).count(),
                    sub_neg.len(),
                ),
            }
        })
        .collect();

    RecallMetrics {
        variant: variant.to_string(),
        backend: backend.to_string(),
        db_rows,
        queries_positive: pos_n,
        queries_negative: neg_n,
        hit_at_1: hit1,
        hit_at_5: hit5,
        mrr,
        contamination_at_5: contam5,
        abstention_acc: abst,
        reply_tokens_p50: percentile(&tokens, 50.0),
        reply_tokens_p95: percentile(&tokens, 95.0),
        latency: LatencySummary::from_ms(&lats),
        by_category,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStartMetrics {
    pub variant: String,
    pub injected_tokens: usize,
    pub budget_cap_tokens: Option<usize>,
    pub budget_utilization: Option<f64>,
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
    fn percentile_and_aggregation_behave_accurately() {
        let vals = vec![10.0, 20.0, 30.0, 40.0, 100.0];
        assert_eq!(percentile(&vals, 50.0), 30.0);
        assert_eq!(percentile(&vals, 95.0), 100.0);

        let evals = vec![
            QueryEval {
                category: "decision".into(),
                is_negative: false,
                rank: Some(1),
                contaminated_top5: false,
                returned_any: true,
                reply_tokens: 120,
                latency_ms: 1.0,
            },
            QueryEval {
                category: "updated_conflict".into(),
                is_negative: false,
                rank: Some(2),
                contaminated_top5: true,
                returned_any: true,
                reply_tokens: 200,
                latency_ms: 3.0,
            },
            QueryEval {
                category: "negative_abstention".into(),
                is_negative: true,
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
        assert!((m.contamination_at_5 - 0.5).abs() < 1e-9);
        assert!((m.abstention_acc - 1.0).abs() < 1e-9);
    }

    #[test]
    fn amortization_handles_non_positive_deltas() {
        assert_eq!(amortization_sessions(1200, 1000, 800, 900), Some(2.0));
        assert_eq!(amortization_sessions(900, 1000, 800, 900), None);
        assert_eq!(amortization_sessions(1200, 1000, 950, 900), None);
    }
}
