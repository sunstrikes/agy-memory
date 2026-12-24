//! Layer 2: `SessionStart` injection tokens, `MEMORY.md` byte caps, and real hook latency.
//!
//! Runs strictly inside a `tempfile::TempDir` via `Ctx::for_home(tmp.path())` (never reading
//! `~/.agy-memory/config.json` or `~/.engram/`) and resolves the real `repo_id` via
//! `agy_memory_cli::repo_id::resolve_repo` so both `global/` and `projects/<repo_id>/`
//! summaries are genuinely loaded by `agy_memory_cli::hooks::run_hook_on_input`.

use std::fs;
use std::time::Instant;

use agy_memory_cli::config::Ctx;
use agy_memory_cli::hooks::{HookKind, run_hook_on_input};
use agy_memory_cli::repo_id::resolve_repo;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use codex_memory_core::prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_GLOBAL_MEMORY_MAX_BYTES,
    DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS, DEFAULT_PROJECT_MEMORY_MAX_BYTES,
};
use codex_memory_core::redact::estimate_tokens;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::dataset::{BenchDataset, BenchRecord, GLOBAL_SCOPE, primary_project_scope};
use crate::engram_harness::compact_snippet;
use crate::eviction::{
    agy_selected_records_for_scope, codex_native_hot_records, dedup_selected_by_topic,
};
use crate::metrics::{LatencySummary, SessionStartMetrics};

/// Named output bundle for Layer 2 (replaces raw 3-tuple).
#[derive(Debug, Clone)]
pub struct SessionStartOutput {
    pub metrics: Vec<SessionStartMetrics>,
    pub codex_flat_md: String,
    pub agy_global_md: String,
    pub agy_proj_md: String,
    pub agy_proj_handbook: String,
    #[cfg(test)]
    pub agy_injected_text: String,
    pub primary_scope: String,
}

fn summary_line(content: &str) -> String {
    let single_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
    compact_snippet(&single_line, 200)
}

fn build_summary_markdown(title: &str, records: &[&BenchRecord]) -> String {
    let mut out = format!("v1\n\n## User Profile\n{title}\n\n## User preferences\n");
    for r in records.iter().filter(|r| r.obs_type == "preference") {
        out.push_str(&format!("- {}: {}\n", r.title, summary_line(&r.content)));
    }
    out.push_str("\n## General Tips\n");
    for r in records
        .iter()
        .filter(|r| r.obs_type == "config" || r.obs_type == "pattern")
        .take(24)
    {
        out.push_str(&format!("- {}: {}\n", r.title, summary_line(&r.content)));
    }
    out.push_str("\n## What's in Memory\n");
    for r in records
        .iter()
        .filter(|r| {
            matches!(
                r.obs_type.as_str(),
                "decision" | "architecture" | "bugfix" | "discovery"
            )
        })
        .take(32)
    {
        out.push_str(&format!("- [{}] {}: {}\n", r.scope, r.title, summary_line(&r.content)));
    }
    out
}

fn build_handbook_markdown(title: &str, records: &[&BenchRecord], max_bytes: Option<usize>) -> String {
    let mut out = format!("<!-- {title} -->\n\n");
    // Format using the production `# Task Group: <heading>` schema (1 task group per 4 entries,
    // citing `rollout_summaries/<slug>.md`) and honoring hard handbook byte caps when specified.
    for (idx, chunk) in records.chunks(4).enumerate() {
        let group_title = chunk
            .first()
            .map(|r| r.tag.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or("general");
        let mut section = format!("# Task Group: {group_title} #{}\n\n", idx + 1);
        for r in chunk {
            section.push_str(&format!(
                "- **{}** (`rollout_summaries/{}.md`): {}\n",
                r.title,
                r.slug,
                compact_snippet(&r.content, 480)
            ));
        }
        section.push('\n');
        if let Some(cap) = max_bytes
            && out.len() + section.len() > cap
        {
            break;
        }
        out.push_str(&section);
    }
    out
}

/// Extracts the actual injected system message from `agy_memory_cli::hooks::session_start`
/// (`{"injectSteps": [{"systemMessage": {"systemMessage": "<agy-memory-context>..."}}]}`).
pub fn extract_session_start_context(raw_hook_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw_hook_json).ok()?;
    v.pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn run_session_start_suite(
    dataset: &BenchDataset,
    now: DateTime<Utc>,
    warmup: usize,
    iters: usize,
) -> Result<SessionStartOutput> {
    let tmp = TempDir::new().context("create temp dir for session-start bench")?;
    let primary_scope = primary_project_scope(&dataset.records);

    // Strictly isolated context: never reads host `~/.agy-memory/config.json` or `~/.engram/`.
    let mut ctx = Ctx::for_home(tmp.path());
    ctx.auto_consolidate.enabled = false;
    ctx.auto_update.auto_enabled = false;
    ctx.now = now;

    // Resolve the REAL `repo_id` for `work_repo` so `hooks::session_start` loads `proj_md`.
    let work_repo = tmp.path().join("work/bench-repo");
    fs::create_dir_all(&work_repo)?;
    let resolved = resolve_repo(&work_repo);
    let global_dir = ctx.global_dir();
    let proj_dir = ctx.project_dir(&resolved.repo_id);
    fs::create_dir_all(&global_dir)?;
    fs::create_dir_all(&proj_dir)?;

    // Build `agy-memory` summaries from its REAL Phase 2 selection (no oracle `!r.superseded`).
    let agy_global_sel =
        dedup_selected_by_topic(&agy_selected_records_for_scope(dataset, GLOBAL_SCOPE, now));
    let agy_proj_sel =
        dedup_selected_by_topic(&agy_selected_records_for_scope(dataset, &primary_scope, now));
    let agy_global_md = build_summary_markdown("Global developer profile.", &agy_global_sel);
    let agy_proj_md = build_summary_markdown(
        &format!("Repository {primary_scope} handbook."),
        &agy_proj_sel,
    );
    let agy_global_handbook = build_handbook_markdown(
        "Global Memory",
        &agy_global_sel,
        Some(DEFAULT_GLOBAL_MEMORY_MAX_BYTES),
    );
    let agy_proj_handbook = build_handbook_markdown(
        "Project Memory",
        &agy_proj_sel,
        Some(DEFAULT_PROJECT_MEMORY_MAX_BYTES),
    );
    fs::write(global_dir.join("memory_summary.md"), &agy_global_md)?;
    fs::write(global_dir.join("MEMORY.md"), &agy_global_handbook)?;
    fs::write(proj_dir.join("memory_summary.md"), &agy_proj_md)?;
    fs::write(proj_dir.join("MEMORY.md"), &agy_proj_handbook)?;

    // Build `codex-native` flat single-layer summary (top-64 mixed across repos + global,
    // symmetrically topic-deduped to model Codex's Phase 2 consolidation without oracle labels).
    let codex_hot = dedup_selected_by_topic(&codex_native_hot_records(dataset, now));
    let codex_flat_md = build_summary_markdown("Flat Codex single-layer summary.", &codex_hot);
    let codex_handbook = build_handbook_markdown("Flat Codex Memory", &codex_hot, None);
    let codex_summary_path = tmp.path().join("codex_memory_summary.md");
    fs::write(&codex_summary_path, &codex_flat_md)?;

    // Benchmark `codex-native` flat file-read floor.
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
    let agy_injected_text = extract_session_start_context(&agy_out).ok_or_else(|| {
        anyhow::anyhow!("SessionStart hook did not emit injectSteps[0].systemMessage.systemMessage: {agy_out}")
    })?;
    if !agy_proj_sel.is_empty() && !agy_injected_text.contains("## Project memory summary") {
        bail!(
            "SessionStart benchmark failed to load project summary for resolved repo_id `{}`",
            resolved.repo_id
        );
    }

    let agy_tokens = estimate_tokens(&agy_injected_text);
    let agy_cap = DEFAULT_GLOBAL_MAX_TOKENS + DEFAULT_PROJECT_MAX_TOKENS;
    let agy_mem_bytes = agy_global_handbook.len() + agy_proj_handbook.len();
    let agy_mem_cap = DEFAULT_GLOBAL_MEMORY_MAX_BYTES + DEFAULT_PROJECT_MEMORY_MAX_BYTES;
    let agy_truncated = agy_injected_text.contains("[... truncated to fit budget ...]")
        || estimate_tokens(&agy_global_md) > DEFAULT_GLOBAL_MAX_TOKENS
        || agy_global_md.chars().count() > DEFAULT_GLOBAL_MAX_CHARS
        || estimate_tokens(&agy_proj_md) > DEFAULT_PROJECT_MAX_TOKENS
        || agy_proj_md.chars().count() > DEFAULT_PROJECT_MAX_CHARS;

    let metrics = vec![
        SessionStartMetrics {
            variant: "codex-v2".into(),
            injected_tokens: codex_tokens,
            budget_cap_tokens: None,
            budget_utilization: None,
            memory_md_bytes: codex_handbook.len(),
            memory_md_cap_bytes: None,
            truncated: false,
            latency: LatencySummary::from_ms(&codex_samples),
        },
        SessionStartMetrics {
            variant: "agy-memory".into(),
            injected_tokens: agy_tokens,
            budget_cap_tokens: Some(agy_cap),
            budget_utilization: Some(agy_tokens as f64 / agy_cap as f64),
            memory_md_bytes: agy_mem_bytes,
            memory_md_cap_bytes: Some(agy_mem_cap),
            truncated: agy_truncated,
            latency: LatencySummary::from_ms(&agy_samples),
        },
    ];

    Ok(SessionStartOutput {
        metrics,
        codex_flat_md,
        agy_global_md,
        agy_proj_md,
        agy_proj_handbook,
        #[cfg(test)]
        agy_injected_text,
        primary_scope,
    })
}
