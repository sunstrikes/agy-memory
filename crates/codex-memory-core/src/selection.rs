//! Codex-style Phase 2 memory selection and cold-memory pruning policy.
//!
//! Mirrors the selection rules documented in `openai/codex` `codex-rs/memories/README.md`:
//! - Filters out memories whose `last_usage` (falling back to `generated_at` when never used)
//!   is older than `max_unused_days` (default 30 days).
//! - Ranks eligible memories by `usage_count` desc, then effective activity timestamp
//!   (`last_usage.unwrap_or(generated_at)`) desc, then `source_updated_at` desc, then
//!   `thread_id` asc as a deterministic tie-breaker.
//! - Retains at most `max_selected` records; expired or overflow entries are returned in
//!   `pruned` so Phase 2 can demote them from Markdown handbooks (never from Engram DB).

use crate::phase1_output::Stage1Record;
use crate::storage::{extract_cited_rollout_filenames, rollout_summary_file_stem};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const DEFAULT_MAX_UNUSED_DAYS: u32 = 30;
pub const DEFAULT_GLOBAL_MAX_UNUSED_DAYS: u32 = 180;
pub const DEFAULT_CITED_PROJECT_MAX_UNUSED_DAYS: u32 = 90;
pub const DEFAULT_CITED_GLOBAL_MAX_UNUSED_DAYS: u32 = 365;
pub const DEFAULT_MAX_SELECTED: usize = 64;

/// Tunable limits for Phase 2 input selection (legacy Wave 1 compatible shape).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionPolicy {
    pub max_selected: usize,
    pub max_unused_days: u32,
}

impl Default for SelectionPolicy {
    fn default() -> Self {
        Self {
            max_selected: DEFAULT_MAX_SELECTED,
            max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
        }
    }
}

/// Extended Phase 2 selection policy with separate inactivity windows for handbook-cited records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitedSelectionPolicy {
    pub max_selected: usize,
    pub max_unused_days: u32,
    pub cited_max_unused_days: Option<u32>,
}

impl Default for CitedSelectionPolicy {
    fn default() -> Self {
        Self {
            max_selected: DEFAULT_MAX_SELECTED,
            max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
            cited_max_unused_days: Some(DEFAULT_CITED_PROJECT_MAX_UNUSED_DAYS),
        }
    }
}

impl CitedSelectionPolicy {
    /// Returns the default global-scope policy (180d uncited, 365d handbook-cited).
    pub fn for_global() -> Self {
        Self {
            max_selected: DEFAULT_MAX_SELECTED,
            max_unused_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            cited_max_unused_days: Some(DEFAULT_CITED_GLOBAL_MAX_UNUSED_DAYS),
        }
    }
}

/// Maps `rollout_summaries/<file>.md` citations and Codex V2 `thread_id=<id>` pointers
/// inside `memory_summary.md` to matching `thread_id`s.
pub fn cited_thread_ids_from_summary(
    records: &[Stage1Record],
    summary_md: &str,
) -> HashSet<String> {
    let cited_files = extract_cited_rollout_filenames(summary_md);
    records
        .iter()
        .filter(|r| {
            cited_files.contains(&format!("{}.md", rollout_summary_file_stem(r)))
                || (!r.thread_id.is_empty()
                    && summary_md.contains(&format!("thread_id={}", r.thread_id)))
        })
        .map(|r| r.thread_id.clone())
        .collect()
}

/// Why a stage-1 record was excluded from the active Phase 2 selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PruneReason {
    /// `last_usage` (or `generated_at` when never used) is older than `max_unused_days`.
    InactiveOverLimit,
    /// Eligible by recency, but ranked below `max_selected`.
    ExceededCapacity,
}

/// A stage-1 record dropped from the active Phase 2 working set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedRecord {
    pub record: Stage1Record,
    pub reason: PruneReason,
}

/// Partitioned Phase 2 selection output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionResult {
    /// Active records ranked by usage heat then recency.
    pub selected: Vec<Stage1Record>,
    /// Records dropped due to staleness or capacity cap.
    pub pruned: Vec<PrunedRecord>,
}

impl SelectionResult {
    /// Returns the thread IDs of records pruned specifically for exceeding `max_unused_days`.
    pub fn inactive_pruned_thread_ids(&self) -> Vec<String> {
        self.pruned
            .iter()
            .filter(|p| p.reason == PruneReason::InactiveOverLimit)
            .map(|p| p.record.thread_id.clone())
            .collect()
    }
}

/// Selects and ranks Stage 1 records for Phase 2 consolidation without citation boosts.
pub fn select_phase2_memories(
    records: &[Stage1Record],
    now: DateTime<Utc>,
    policy: SelectionPolicy,
) -> SelectionResult {
    select_phase2_memories_with_citations(
        records,
        &HashSet::new(),
        now,
        CitedSelectionPolicy {
            max_selected: policy.max_selected,
            max_unused_days: policy.max_unused_days,
            cited_max_unused_days: None,
        },
    )
}

/// Selects and ranks Stage 1 records for Phase 2 consolidation with handbook-cited retention.
///
/// Cited records (whose `thread_id` is in `cited_thread_ids`) use `policy.cited_max_unused_days`
/// (when `Some`) for their inactivity cutoff. Sort order before `max_selected` cap:
/// `pinned DESC -> usage_count DESC -> effective_activity DESC -> cited DESC -> source_updated_at DESC -> thread_id ASC`
/// so old handbook-cited entries extend retention without ever black-holing fresh sessions.
pub fn select_phase2_memories_with_citations(
    records: &[Stage1Record],
    cited_thread_ids: &HashSet<String>,
    now: DateTime<Utc>,
    policy: CitedSelectionPolicy,
) -> SelectionResult {
    let mut eligible = Vec::new();
    let mut pruned = Vec::new();

    for record in records {
        let is_cited = cited_thread_ids.contains(&record.thread_id);
        let unused_days = if is_cited {
            policy.cited_max_unused_days.unwrap_or(policy.max_unused_days)
        } else {
            policy.max_unused_days
        };
        let cutoff = now - Duration::days(i64::from(unused_days));
        let effective_activity = effective_activity_at(record);
        if !record.pinned && effective_activity < cutoff {
            pruned.push(PrunedRecord {
                record: record.clone(),
                reason: PruneReason::InactiveOverLimit,
            });
        } else {
            eligible.push((is_cited, record.clone()));
        }
    }

    eligible.sort_by(|(a_cited, a), (b_cited, b)| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.usage_count.cmp(&a.usage_count))
            .then_with(|| effective_activity_at(b).cmp(&effective_activity_at(a)))
            .then_with(|| b_cited.cmp(a_cited))
            .then_with(|| b.source_updated_at.cmp(&a.source_updated_at))
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });

    let mut selected = Vec::with_capacity(eligible.len().min(policy.max_selected));
    for (idx, (_, record)) in eligible.into_iter().enumerate() {
        if idx < policy.max_selected {
            selected.push(record);
        } else {
            pruned.push(PrunedRecord {
                record,
                reason: PruneReason::ExceededCapacity,
            });
        }
    }

    SelectionResult { selected, pruned }
}

fn effective_activity_at(record: &Stage1Record) -> DateTime<Utc> {
    record.last_usage.unwrap_or(record.generated_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::PathBuf;

    fn make_record(
        id: &str,
        generated_days_ago: i64,
        usage_count: u64,
        last_usage_days_ago: Option<i64>,
        now: DateTime<Utc>,
    ) -> Stage1Record {
        let generated_at = now - Duration::days(generated_days_ago);
        Stage1Record {
            thread_id: id.to_string(),
            first_seen_at: None,
            source_updated_at: generated_at,
            generated_at,
            raw_memory: format!("raw {id}"),
            rollout_summary: format!("summary {id}"),
            rollout_slug: Some(id.to_string()),
            rollout_path: PathBuf::from(format!("/tmp/{id}.jsonl")),
            cwd: PathBuf::from("/workspace"),
            git_branch: None,
            usage_count,
            last_usage: last_usage_days_ago.map(|d| now - Duration::days(d)),
            pinned: false,
        }
    }

    #[test]
    fn pinned_records_exempt_from_staleness_and_capacity_pruning() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let mut pinned_old = make_record("pinned-old", 90, 0, None, now);
        pinned_old.pinned = true;
        let records = vec![
            pinned_old,
            make_record("unpinned-hot", 2, 10, Some(1), now),
            make_record("unpinned-stale", 90, 0, None, now),
        ];

        let policy = SelectionPolicy {
            max_selected: 1,
            max_unused_days: DEFAULT_MAX_UNUSED_DAYS,
        };
        let res = select_phase2_memories(&records, now, policy);
        assert_eq!(res.selected.len(), 1);
        assert_eq!(res.selected[0].thread_id, "pinned-old");
        assert!(
            res.pruned
                .iter()
                .any(|p| p.record.thread_id == "unpinned-stale" && p.reason == PruneReason::InactiveOverLimit)
        );
        assert!(
            res.pruned
                .iter()
                .any(|p| p.record.thread_id == "unpinned-hot" && p.reason == PruneReason::ExceededCapacity)
        );
    }

    #[test]
    fn global_policy_retains_entries_up_to_180_days() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let records = vec![
            make_record("mid-age", 100, 0, None, now),
            make_record("too-old", 200, 0, None, now),
        ];
        let policy = SelectionPolicy {
            max_selected: DEFAULT_MAX_SELECTED,
            max_unused_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
        };
        let res = select_phase2_memories(&records, now, policy);
        assert_eq!(res.selected.len(), 1);
        assert_eq!(res.selected[0].thread_id, "mid-age");
        assert_eq!(res.inactive_pruned_thread_ids(), vec!["too-old"]);
    }

    #[test]
    fn filters_stale_entries_and_preserves_fresh_never_used() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let records = vec![
            // Never used, generated 5 days ago -> MUST stay (fallback to generated_at).
            make_record("fresh-never-used", 5, 0, None, now),
            // Never used, generated 35 days ago -> MUST prune (InactiveOverLimit).
            make_record("old-never-used", 35, 0, None, now),
            // Generated 60 days ago, but used 2 days ago -> MUST stay (hot!).
            make_record("old-but-hot", 60, 7, Some(2), now),
            // Generated 40 days ago, last used 31 days ago -> MUST prune.
            make_record("used-too-long-ago", 40, 10, Some(31), now),
            // Exact boundary: 30 days ago -> MUST stay (> 30 is pruned).
            make_record("boundary-30d", 30, 1, Some(30), now),
        ];

        let res = select_phase2_memories(&records, now, SelectionPolicy::default());
        let selected_ids: Vec<&str> = res.selected.iter().map(|r| r.thread_id.as_str()).collect();
        assert_eq!(
            selected_ids,
            vec!["old-but-hot", "boundary-30d", "fresh-never-used"]
        );

        let mut pruned_ids: Vec<&str> = res
            .pruned
            .iter()
            .map(|p| p.record.thread_id.as_str())
            .collect();
        pruned_ids.sort_unstable();
        assert_eq!(pruned_ids, vec!["old-never-used", "used-too-long-ago"]);
        assert!(
            res.pruned
                .iter()
                .all(|p| p.reason == PruneReason::InactiveOverLimit)
        );
    }

    #[test]
    fn ranks_by_usage_desc_then_activity_desc_and_applies_capacity_limit() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let records = vec![
            make_record("b-count2-older", 10, 2, Some(8), now),
            make_record("a-count2-newer", 10, 2, Some(1), now),
            make_record("c-count5", 20, 5, Some(15), now),
            make_record("d-count0-newest", 1, 0, None, now),
        ];

        let policy = SelectionPolicy {
            max_selected: 3,
            max_unused_days: 30,
        };
        let res = select_phase2_memories(&records, now, policy);
        let selected_ids: Vec<&str> = res.selected.iter().map(|r| r.thread_id.as_str()).collect();
        assert_eq!(selected_ids, vec!["c-count5", "a-count2-newer", "b-count2-older"]);
        assert_eq!(res.pruned.len(), 1);
        assert_eq!(res.pruned[0].record.thread_id, "d-count0-newest");
        assert_eq!(res.pruned[0].reason, PruneReason::ExceededCapacity);
    }

    #[test]
    fn cited_records_extend_retention_without_outranking_hotter_or_newer_sessions() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let mut pinned_old = make_record("pinned", 500, 0, None, now);
        pinned_old.pinned = true;
        let records = vec![
            pinned_old,
            make_record("cited-80d", 80, 0, None, now),
            make_record("cited-95d", 95, 0, None, now),
            make_record("uncited-hot", 1, 50, Some(1), now),
            make_record("cited-tie", 5, 0, None, now),
            make_record("uncited-tie", 5, 0, None, now),
            make_record("uncited-40d", 40, 0, None, now),
        ];
        let cited = HashSet::from([
            "cited-80d".to_string(),
            "cited-95d".to_string(),
            "cited-tie".to_string(),
        ]);

        let res = select_phase2_memories_with_citations(
            &records,
            &cited,
            now,
            CitedSelectionPolicy::default(),
        );
        let selected_ids: Vec<&str> = res.selected.iter().map(|r| r.thread_id.as_str()).collect();
        // Order: pinned -> usage_count -> effective_activity -> cited -> source_updated_at -> thread_id
        assert_eq!(
            selected_ids,
            vec!["pinned", "uncited-hot", "cited-tie", "uncited-tie", "cited-80d"]
        );
        let mut pruned_ids = res.inactive_pruned_thread_ids();
        pruned_ids.sort_unstable();
        assert_eq!(pruned_ids, vec!["cited-95d", "uncited-40d"]);

        // Global cited window retains up to 365 days.
        let global_res = select_phase2_memories_with_citations(
            &records,
            &cited,
            now,
            CitedSelectionPolicy::for_global(),
        );
        assert!(global_res.selected.iter().any(|r| r.thread_id == "cited-95d"));
    }

    #[test]
    fn sixty_four_old_cited_entries_never_black_hole_brand_new_session() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let mut records = Vec::with_capacity(DEFAULT_MAX_SELECTED + 1);
        let mut cited = HashSet::new();
        for i in 0..DEFAULT_MAX_SELECTED {
            let id = format!("old-cited-{i:02}");
            cited.insert(id.clone());
            // 40..=80 days old, usage_count = 0, eligible only because cited (90d window).
            records.push(make_record(&id, 40 + (i as i64 % 40), 0, None, now));
        }
        records.push(make_record("brand-new-session", 0, 0, None, now));

        let res = select_phase2_memories_with_citations(
            &records,
            &cited,
            now,
            CitedSelectionPolicy::default(),
        );
        assert_eq!(res.selected.len(), DEFAULT_MAX_SELECTED);
        assert_eq!(res.selected[0].thread_id, "brand-new-session");
        assert_eq!(res.pruned.len(), 1);
        assert_eq!(res.pruned[0].reason, PruneReason::ExceededCapacity);
        assert!(res.pruned[0].record.thread_id.starts_with("old-cited-"));
    }

    #[test]
    fn cited_thread_ids_from_summary_matches_rollout_stems_and_thread_ids() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let rec_a = make_record("conv-alpha", 1, 0, None, now);
        let rec_b = make_record("conv-beta", 1, 0, None, now);
        let stem_a = rollout_summary_file_stem(&rec_a);
        let md = format!(
            "- rollout_summaries/{stem_a}.md — alpha summary\n- older item (thread_id=conv-beta)\n"
        );
        let cited = cited_thread_ids_from_summary(&[rec_a, rec_b], &md);
        assert_eq!(
            cited,
            HashSet::from(["conv-alpha".to_string(), "conv-beta".to_string()])
        );
    }
}
