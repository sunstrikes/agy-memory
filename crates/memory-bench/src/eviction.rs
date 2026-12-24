//! Layer 1: Deterministic eviction & selection replay comparing `codex-v2`
//! (`openai/codex@52baeae2` flat 30d/64cap) against pre-`78c660d` `agy-memory-uncited`
//! and current `main` (`01004a6`) `agy-memory` (slim dual-layer + `CitedSelectionPolicy`
//! 90d/365d handbook-cited retention + pin exemption + Engram cold archive).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use codex_memory_core::phase1_output::Stage1Record;
use codex_memory_core::redact::estimate_tokens;
use codex_memory_core::selection::{
    CitedSelectionPolicy, DEFAULT_CITED_GLOBAL_MAX_UNUSED_DAYS,
    DEFAULT_CITED_PROJECT_MAX_UNUSED_DAYS, DEFAULT_GLOBAL_MAX_UNUSED_DAYS, DEFAULT_MAX_SELECTED,
    DEFAULT_MAX_UNUSED_DAYS, PruneReason, SelectionPolicy, SelectionResult,
    select_phase2_memories, select_phase2_memories_with_citations,
};

use crate::dataset::{BenchDataset, BenchRecord, GLOBAL_SCOPE};
use crate::metrics::{EvictionMetrics, opt_ratio, safe_ratio};

#[derive(Clone, Copy)]
struct EvictionSpec {
    name: &'static str,
    desc: &'static str,
    dual_layer: bool,
    project_days: u32,
    global_days: u32,
    cited_project_days: Option<u32>,
    cited_global_days: Option<u32>,
    max_selected: usize,
    honor_pinned: bool,
    cold_archive: bool,
}

pub fn run_eviction_suite(dataset: &BenchDataset, now: DateTime<Utc>) -> Vec<EvictionMetrics> {
    let specs = [
        EvictionSpec {
            name: "codex-v2",
            desc: "openai/codex@52baeae2 v2 flat single-layer 30d/64, no pin, no citation boost, no cold archive",
            dual_layer: false,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_MAX_UNUSED_DAYS,
            cited_project_days: None,
            cited_global_days: None,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: false,
            cold_archive: false,
        },
        EvictionSpec {
            name: "agy-memory-uncited",
            desc: "ablation (pre-78c660d): dual-layer 30d/180d cap=64/scope, pin exempt + Engram archive",
            dual_layer: true,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            cited_project_days: None,
            cited_global_days: None,
            max_selected: DEFAULT_MAX_SELECTED,
            honor_pinned: true,
            cold_archive: true,
        },
        EvictionSpec {
            name: "agy-memory",
            desc: "main (01004a6): slim dual-layer 30d(90d cited)/180d(365d cited) cap=64/scope, pin exempt + Engram archive",
            dual_layer: true,
            project_days: DEFAULT_MAX_UNUSED_DAYS,
            global_days: DEFAULT_GLOBAL_MAX_UNUSED_DAYS,
            cited_project_days: Some(DEFAULT_CITED_PROJECT_MAX_UNUSED_DAYS),
            cited_global_days: Some(DEFAULT_CITED_GLOBAL_MAX_UNUSED_DAYS),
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

fn tally_selection(
    res: SelectionResult,
    selected_ids: &mut HashSet<String>,
    pruned_ids: &mut HashSet<String>,
    inactive_pruned: &mut usize,
    overflow_pruned: &mut usize,
) {
    for s in res.selected {
        selected_ids.insert(s.thread_id);
    }
    for p in res.pruned {
        match p.reason {
            PruneReason::InactiveOverLimit => *inactive_pruned += 1,
            PruneReason::ExceededCapacity => *overflow_pruned += 1,
        }
        pruned_ids.insert(p.record.thread_id);
    }
}

/// Deterministically simulates Engram's scoped topic-key upsert archive: retains the newest
/// record per `(engram_project, engram_scope, topic_key)`.
fn simulate_cold_archive_ids(records: &[BenchRecord]) -> HashSet<String> {
    let mut best: HashMap<(&str, &str, &str), &BenchRecord> = HashMap::new();
    for r in records {
        if r.topic_key.trim().is_empty() {
            continue;
        }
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
    best.into_values().map(|r| r.id.clone()).collect()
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

    let cited_all: HashSet<String> = records
        .iter()
        .filter(|r| r.cited_in_handbook)
        .map(|r| r.id.clone())
        .collect();

    let max_hot_slots = if spec.dual_layer {
        let mut scopes: Vec<&str> = records.iter().map(|r| r.scope.as_str()).collect();
        scopes.sort();
        scopes.dedup();
        let scope_count = scopes.len().max(1);
        for scope in scopes {
            let group: Vec<Stage1Record> = records
                .iter()
                .filter(|r| r.scope == scope)
                .map(to_stage1)
                .collect();
            let (days, cited_days) = if scope == GLOBAL_SCOPE {
                (spec.global_days, spec.cited_global_days)
            } else {
                (spec.project_days, spec.cited_project_days)
            };
            let res = if cited_days.is_some() {
                select_phase2_memories_with_citations(
                    &group,
                    &cited_all,
                    now,
                    CitedSelectionPolicy {
                        max_selected: spec.max_selected,
                        max_unused_days: days,
                        cited_max_unused_days: cited_days,
                    },
                )
            } else {
                select_phase2_memories(
                    &group,
                    now,
                    SelectionPolicy {
                        max_selected: spec.max_selected,
                        max_unused_days: days,
                    },
                )
            };
            tally_selection(
                res,
                &mut selected_ids,
                &mut pruned_ids,
                &mut inactive_pruned,
                &mut overflow_pruned,
            );
        }
        scope_count * spec.max_selected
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
        tally_selection(
            res,
            &mut selected_ids,
            &mut pruned_ids,
            &mut inactive_pruned,
            &mut overflow_pruned,
        );
        spec.max_selected
    };

    let cold_archive_ids = if spec.cold_archive {
        simulate_cold_archive_ids(records)
    } else {
        HashSet::new()
    };

    let needed: Vec<&BenchRecord> = records.iter().filter(|r| r.needed_in_future).collect();
    let hot_needed = needed.iter().filter(|r| selected_ids.contains(&r.id)).count();
    let recoverable_needed = needed
        .iter()
        .filter(|r| selected_ids.contains(&r.id) || cold_archive_ids.contains(&r.id))
        .count();

    let evicted_truly_stale = pruned_ids
        .iter()
        .filter(|id| {
            by_id
                .get(id.as_str())
                .is_some_and(|r| !r.needed_in_future || r.superseded)
        })
        .count();

    let pinned_all: Vec<&BenchRecord> = records.iter().filter(|r| r.pinned).collect();
    let pinned_kept = pinned_all
        .iter()
        .filter(|r| selected_ids.contains(&r.id))
        .count();

    let cited_kept = cited_all
        .iter()
        .filter(|id| selected_ids.contains(*id))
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
    let cold_archive_tokens: usize = cold_archive_ids
        .iter()
        .filter(|id| !selected_ids.contains(*id))
        .filter_map(|id| by_id.get(id.as_str()))
        .map(|r| estimate_tokens(&format!("### {}\n{}", r.title, r.content)))
        .sum();

    EvictionMetrics {
        variant: spec.name.to_string(),
        policy_desc: spec.desc.to_string(),
        total_records: records.len(),
        max_hot_slots,
        selected_count: selected_ids.len(),
        pruned_count: pruned_ids.len(),
        inactive_pruned,
        overflow_pruned,
        hot_retention_recall: safe_ratio(hot_needed, needed.len()),
        total_recoverable_recall: safe_ratio(recoverable_needed, needed.len()),
        eviction_precision: safe_ratio(evicted_truly_stale, pruned_ids.len()),
        pinned_survival_rate: safe_ratio(pinned_kept, pinned_all.len()),
        cited_survival_rate: opt_ratio(cited_kept, cited_all.len()),
        global_pref_survival_rate: safe_ratio(global_kept, global_prefs.len()),
        stale_contamination_rate: safe_ratio(stale_in_selected, selected_ids.len()),
        active_pool_tokens,
        cold_archive_tokens,
    }
}

/// Returns the hot `selected` records for `codex-v2` (flat 30d/64, no pin, no citation boost).
pub fn codex_native_hot_records(dataset: &BenchDataset, now: DateTime<Utc>) -> Vec<&BenchRecord> {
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

/// Returns the hot `selected` records for current `main` (`01004a6`) `agy-memory` within a
/// single `scope` using `select_phase2_memories_with_citations` (30d/90d-cited project,
/// 180d/365d-cited global, cap=64, pin exempt), matching `consolidate.rs:1649`.
pub fn agy_selected_records_for_scope<'a>(
    dataset: &'a BenchDataset,
    scope: &str,
    now: DateTime<Utc>,
) -> Vec<&'a BenchRecord> {
    let group: Vec<Stage1Record> = dataset
        .records
        .iter()
        .filter(|r| r.scope == scope)
        .map(|r| r.to_stage1(now))
        .collect();
    let cited_ids: HashSet<String> = dataset
        .records
        .iter()
        .filter(|r| r.scope == scope && r.cited_in_handbook)
        .map(|r| r.id.clone())
        .collect();
    let policy = if scope == GLOBAL_SCOPE {
        CitedSelectionPolicy::for_global()
    } else {
        CitedSelectionPolicy::default()
    };
    let sel = select_phase2_memories_with_citations(&group, &cited_ids, now, policy);
    let ids: HashSet<String> = sel.selected.into_iter().map(|s| s.thread_id).collect();
    dataset
        .records
        .iter()
        .filter(|r| r.scope == scope && ids.contains(&r.id))
        .collect()
}

/// Deduplicates a selected working set by `(engram_project, engram_scope, topic_key)` keeping the
/// newest record, modeling Phase 2 consolidation replacing older versions on the same topic without
/// peeking at oracle ground-truth `superseded` flags.
pub fn dedup_selected_by_topic<'a>(records: &[&'a BenchRecord]) -> Vec<&'a BenchRecord> {
    let mut best: HashMap<(&str, &str, &str), &'a BenchRecord> = HashMap::new();
    for &r in records {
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
    let mut kept: Vec<&'a BenchRecord> = best.into_values().collect();
    kept.sort_by(|a, b| a.age_days.cmp(&b.age_days).then_with(|| a.id.cmp(&b.id)));
    kept
}
