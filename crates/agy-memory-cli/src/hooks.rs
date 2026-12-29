//! Antigravity lifecycle hooks: `agy-memory hook session-start|pre-tool-use|post-tool-use`.
//!
//! Contract (host `hooks.md`): JSON on stdin (camelCase), JSON on stdout,
//! parsed strictly with protojson. Every handler here is total: any error or
//! panic degrades to `{}` on stdout, diagnostics go to stderr only, and the
//! process always exits 0 so a hook can never block a conversation.

use std::collections::BTreeSet;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use codex_memory_core::prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS,
};
use codex_memory_core::redact::redact_text;
use codex_memory_core::storage::{
    REQUIRED_SUMMARY_HEADINGS, truncate_memory_summary, validate_memory_summary,
};
use codex_memory_core::workspace::{ChangeStatus, compute_workspace_diff};
use serde_json::{Value, json};

use crate::config::{BACKEND_GATEWAY, Ctx, IN_FLIGHT_RUN_WINDOW_MINUTES};
use crate::engram::{CONSOLIDATED_TOPIC_PREFIX, EngramReader, EngramWatermark};
use crate::repo_id::{normalize_engram_project, resolve_repo};
use crate::sessions::{
    count_backlog_with_index, load_index_with_timeout, load_session_rows_with_timeout,
};
use crate::state_db::{StateDb, now_rfc3339, parse_utc_timestamp};
use crate::transcript::uri_to_path;

/// Backlog size from which SessionStart triggers auto-consolidation by default.
pub const BACKLOG_HINT_THRESHOLD: usize = 5;
pub const BACKLOG_WINDOW_DAYS: i64 = 7;
const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;
const HOOK_DB_TIMEOUT_MS: u64 = 500;
const HOOK_SUMMARY_RETRY_DELAYS_MS: &[u64] = &[50];

/// Read-only Engram MCP tools that PreToolUse auto-approves.
pub const ENGRAM_READ_TOOLS: &[&str] = &[
    "mem_search",
    "mem_context",
    "mem_timeline",
    "mem_get_observation",
    "mem_stats",
    "mem_current_project",
    "mem_list_projects",
    "mem_search_prompts",
];

/// Read-only Codex V2 local memory MCP tools that PreToolUse auto-approves.
pub const MEMORY_READ_TOOLS: &[&str] = &["memory_list", "memory_read", "memory_search"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    SessionStart,
    PreToolUse,
    PostToolUse,
}

/// Run a hook end-to-end on raw stdin text; always returns a JSON string.
pub fn run_hook_on_input(kind: HookKind, raw: &str, ctx: &Ctx) -> String {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<Value> {
        let input: Value = if raw.trim().is_empty() { json!({}) } else { serde_json::from_str(raw)? };
        if !input.is_object() {
            return Ok(json!({}));
        }
        match kind {
            HookKind::SessionStart => session_start(&input, ctx),
            HookKind::PreToolUse => Ok(pre_tool_use(&input)),
            HookKind::PostToolUse => post_tool_use(&input, ctx),
        }
    }));
    let value = match result {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            eprintln!("agy-memory hook: {err:#}");
            json!({})
        }
        Err(_) => {
            eprintln!("agy-memory hook: internal panic; returning {{}}");
            json!({})
        }
    };
    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
}

/// Entry point used by `main`: read stdin, run, print exactly one JSON line.
pub fn run_hook_stdio(kind: HookKind) {
    let mut raw = String::new();
    let _ = std::io::stdin().take(MAX_STDIN_BYTES).read_to_string(&mut raw);
    let out = catch_unwind(|| run_hook_on_input(kind, &raw, &Ctx::from_env())).unwrap_or_else(|_| "{}".to_string());
    println!("{out}");
}

// ------------------------------------------------------------ SessionStart

/// Working directory from the hook payload: `cwd`, else first `workspacePaths`.
pub fn payload_cwd(input: &Value) -> Option<PathBuf> {
    if let Some(cwd) = input.get("cwd").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        return uri_to_path(cwd).or_else(|| Some(PathBuf::from(cwd)));
    }
    input
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().filter_map(Value::as_str).find_map(uri_to_path))
}

/// Returns `true` when `raw` matches the Codex V2 `memory_summary.md` structure:
/// line 1 is exact `v1` and all 4 required Markdown headings are present.
pub fn is_valid_v2_summary_structure(raw: &str) -> bool {
    validate_memory_summary(raw).is_ok()
        && REQUIRED_SUMMARY_HEADINGS
            .iter()
            .all(|heading| raw.lines().any(|line| line.trim() == *heading))
}

fn read_summary(path: &Path, max_tokens: usize, max_chars: usize) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    if !is_valid_v2_summary_structure(&raw) {
        eprintln!(
            "agy-memory hook: skipping invalid/non-v1 memory_summary.md at {}",
            path.display()
        );
        return None;
    }
    let text = truncate_memory_summary(&redact_text(&raw), max_tokens, max_chars);
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn dir_contains_md(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .is_some_and(|it| it.flatten().any(|e| e.path().extension().is_some_and(|x| x == "md")))
}

fn is_actionable_hook_diff_path(path: &str, status: ChangeStatus) -> bool {
    if status == ChangeStatus::Deleted
        && (path.ends_with("/raw_memories.md") || path.ends_with("/MEMORY.md"))
    {
        return false;
    }
    if path.starts_with("global/") || path.starts_with("projects/") {
        return true;
    }
    let parts: Vec<&str> = path.split('/').collect();
    matches!(
        parts.as_slice(),
        ["extensions", "ad_hoc", "notes", name] if name.ends_with(".md")
    ) || matches!(
        parts.as_slice(),
        ["extensions", _, "instructions.md"]
    ) || matches!(
        parts.as_slice(),
        ["extensions", _, "resources", name] if name.ends_with(".md")
    )
}

fn has_pending_extension_files(root: &Path) -> bool {
    if dir_contains_md(&root.join("extensions/ad_hoc/notes")) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(root.join("extensions")) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && dir_contains_md(&entry.path().join("resources"))
        {
            return true;
        }
    }
    false
}

fn check_workspace_dirty_or_orphan(
    ctx: &Ctx,
    eval_scope: Option<&str>,
    db: Option<&StateDb>,
) -> Option<String> {
    let root = &ctx.memory_root;
    if !root.is_dir() {
        return None;
    }
    if root.join(".git").exists() {
        if let Ok(diff) = compute_workspace_diff(root)
            && diff
                .changes
                .iter()
                .any(|c| is_actionable_hook_diff_path(&c.path, c.status))
        {
            return Some("workspace has pending uncommitted changes".to_string());
        }
    } else if has_pending_extension_files(root) {
        return Some("workspace has pending extension notes/resources".to_string());
    }

    let mut check_scopes = BTreeSet::from(["global".to_string()]);
    match eval_scope {
        Some(r) if !r.trim().is_empty() => {
            check_scopes.insert(r.to_string());
        }
        _ => {
            if let Ok(entries) = std::fs::read_dir(root.join("projects")) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !name.is_empty() && !name.starts_with('.') {
                            check_scopes.insert(name);
                        }
                    }
                }
            }
            if let Some(d) = db
                && let Ok(scopes) = d.list_all_stage1_scopes()
            {
                for s in scopes {
                    if !s.trim().is_empty() {
                        check_scopes.insert(s);
                    }
                }
            }
        }
    }

    for scope in check_scopes {
        let dir = if scope == "global" {
            ctx.global_dir()
        } else {
            ctx.project_dir(&scope)
        };
        let has_rollouts = dir_contains_md(&dir.join("rollout_summaries"));
        let has_stage1 = db.is_some_and(|d| d.stage1_for_scope(&scope).is_ok_and(|v| !v.is_empty()));
        if !has_rollouts && !has_stage1 {
            continue;
        }
        let sum_valid = std::fs::read_to_string(dir.join("memory_summary.md"))
            .is_ok_and(|s| is_valid_v2_summary_structure(&s));
        if !sum_valid {
            return Some(format!("scope `{scope}` missing or invalid memory_summary.md"));
        }
    }
    None
}

fn derived_engram_aliases(repo_id: &str) -> Vec<String> {
    let mut aliases = vec![repo_id.to_lowercase(), normalize_engram_project(repo_id)];
    if let Some((slug, _)) = repo_id.rsplit_once("__")
        && !slug.is_empty()
    {
        for cand in [slug.to_string(), slug.replace('-', "_")] {
            if !aliases.contains(&cand) {
                aliases.push(cand);
            }
        }
    }
    aliases
}

fn check_pending_engram(
    ctx: &Ctx,
    eval_scope: Option<&str>,
    current_repo: Option<(&str, &[String])>,
    db: Option<&StateDb>,
) -> Option<String> {
    let db_path = ctx.engram_db_path();
    if !db_path.is_file() {
        return None;
    }
    let Ok(Some(reader)) = EngramReader::open_with_timeout(&db_path, HOOK_DB_TIMEOUT_MS) else {
        return None;
    };

    let global_wm = db
        .and_then(|d| d.get_engram_watermark("global").ok())
        .unwrap_or_default();
    if reader
        .has_pending_for_scope(&global_wm, Some(&[]), true)
        .unwrap_or(false)
    {
        return Some("pending Engram observations".to_string());
    }

    let mut targets: Vec<(String, Vec<String>)> = Vec::new();
    match eval_scope {
        Some(r) if !r.trim().is_empty() => {
            let aliases = match current_repo {
                Some((cur_id, cur_aliases)) if cur_id == r => cur_aliases.to_vec(),
                _ => derived_engram_aliases(r),
            };
            targets.push((r.to_string(), aliases));
        }
        _ => {
            let mut seen = BTreeSet::new();
            if let Some((cur_id, cur_aliases)) = current_repo
                && seen.insert(cur_id.to_string())
            {
                targets.push((cur_id.to_string(), cur_aliases.to_vec()));
            }
            if let Some(d) = db
                && let Ok(known) = d.list_known_repo_ids()
            {
                for rid in known {
                    if seen.insert(rid.clone()) {
                        let aliases = derived_engram_aliases(&rid);
                        targets.push((rid, aliases));
                    }
                }
            }
            if let Ok(entries) = std::fs::read_dir(ctx.memory_root.join("projects")) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !name.is_empty() && !name.starts_with('.') && seen.insert(name.clone()) {
                            let aliases = derived_engram_aliases(&name);
                            targets.push((name, aliases));
                        }
                    }
                }
            }
            if targets.is_empty() {
                let any_wm = db
                    .and_then(|d| d.last_finished_run(None).ok().flatten())
                    .map(|r| EngramWatermark {
                        max_id: r.engram_watermark_id,
                        max_updated_at: r.engram_watermark_at,
                    })
                    .unwrap_or(global_wm);
                if reader.has_pending_since(&any_wm).unwrap_or(false) {
                    return Some("pending Engram observations".to_string());
                }
                return None;
            }
        }
    }

    for (rid, aliases) in targets {
        let wm = db
            .and_then(|d| d.get_engram_watermark(&rid).ok())
            .unwrap_or_default();
        if reader
            .has_pending_for_scope(&wm, Some(&aliases), false)
            .unwrap_or(false)
        {
            return Some("pending Engram observations".to_string());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoConsolidateEval {
    pub due: bool,
    pub reason: Option<String>,
    pub unconsolidated_count: usize,
    pub last_consolidated_at: Option<String>,
    pub last_auto_trigger_at: Option<String>,
    pub in_flight: bool,
    pub in_cooldown: bool,
}

/// Anti-recursion guard: returns `true` when `rootConversationId` is present/non-empty
/// and differs from `conversationId`, indicating a subagent session.
pub fn is_subagent_session(input: &Value) -> bool {
    let Some(root) = input
        .get("rootConversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let current = input
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    current != Some(root)
}

/// Evaluate whether automatic threshold-triggered consolidation is due without
/// mutating `state.db`. Shared between `SessionStart` and `agy-memory status`.
pub fn evaluate_auto_consolidate(
    ctx: &Ctx,
    repo_id: Option<&str>,
    unconsolidated_count: usize,
    is_subagent: bool,
) -> AutoConsolidateEval {
    evaluate_auto_consolidate_for_repo(ctx, repo_id, None, unconsolidated_count, is_subagent)
}

/// Like [`evaluate_auto_consolidate`], also accepting the current workspace's resolved
/// `(repo_id, engram_aliases)` for accurate pending-Engram detection across gateway/native modes.
pub fn evaluate_auto_consolidate_for_repo(
    ctx: &Ctx,
    repo_id: Option<&str>,
    current_repo: Option<(&str, &[String])>,
    unconsolidated_count: usize,
    is_subagent: bool,
) -> AutoConsolidateEval {
    if is_subagent {
        return AutoConsolidateEval {
            due: false,
            reason: None,
            unconsolidated_count,
            last_consolidated_at: None,
            last_auto_trigger_at: None,
            in_flight: false,
            in_cooldown: false,
        };
    }

    let now = ctx.current_time();
    let meta_key = StateDb::auto_trigger_meta_key(repo_id);
    let db_opt = match StateDb::open_readonly_with_timeout(
        &ctx.state_db_path(),
        std::time::Duration::from_millis(HOOK_DB_TIMEOUT_MS),
    ) {
        Ok(opt) => opt,
        Err(err) => {
            eprintln!("agy-memory hook: cannot read state.db for auto-consolidate: {err:#}");
            None
        }
    };
    let (last_consolidated_at, in_flight, last_auto_trigger_at) = match db_opt.as_ref() {
        Some(db) => {
            let last_run = db.last_finished_run(repo_id).ok().flatten().and_then(|r| r.finished_at);
            let in_flight = db
                .has_active_workspace_lease(now, chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES))
                .unwrap_or(false);
            let last_trigger = db.get_meta(&meta_key).ok().flatten();
            (last_run, in_flight, last_trigger)
        }
        None => (None, false, None),
    };

    let cfg = &ctx.auto_consolidate;
    // Cap durations to ~100 years so extreme env overrides can never overflow chrono::Duration.
    const MAX_HOURS_CAP: u64 = 100 * 365 * 24;
    const MAX_MINUTES_CAP: u64 = MAX_HOURS_CAP * 60;
    let cooldown = chrono::Duration::minutes(cfg.cooldown_minutes.min(MAX_MINUTES_CAP) as i64);
    let in_cooldown = last_auto_trigger_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .is_some_and(|ts| now.signed_duration_since(ts) < cooldown);

    let min_sessions = cfg.min_sessions.max(1);
    let max_age = chrono::Duration::hours(cfg.max_hours.min(MAX_HOURS_CAP) as i64);

    let threshold_reason = if !cfg.enabled {
        None
    } else if unconsolidated_count >= min_sessions {
        Some(format!("backlog >= {min_sessions}"))
    } else if unconsolidated_count > 0 {
        match last_consolidated_at.as_deref().and_then(parse_utc_timestamp) {
            None => Some(format!(">{}h since last run (never consolidated)", cfg.max_hours)),
            Some(last) if now.signed_duration_since(last) >= max_age => {
                Some(format!(">{}h since last run", cfg.max_hours))
            }
            Some(_) => check_workspace_dirty_or_orphan(ctx, repo_id, db_opt.as_ref())
                .or_else(|| check_pending_engram(ctx, repo_id, current_repo, db_opt.as_ref())),
        }
    } else {
        check_workspace_dirty_or_orphan(ctx, repo_id, db_opt.as_ref())
            .or_else(|| check_pending_engram(ctx, repo_id, current_repo, db_opt.as_ref()))
    };

    let due = threshold_reason.is_some() && !in_flight && !in_cooldown;
    let reason = if due { threshold_reason } else { None };
    AutoConsolidateEval {
        due,
        reason,
        unconsolidated_count,
        last_consolidated_at,
        last_auto_trigger_at,
        in_flight,
        in_cooldown,
    }
}

pub fn session_start(input: &Value, ctx: &Ctx) -> Result<Value> {
    // Codex parity (`use_memories = false`, `generate_memories = false` for child workers):
    // subagent sessions must never receive `<agy-memory-context>` injections, trigger
    // auto-consolidation, or inflate summary usage counts.
    if is_subagent_session(input) {
        return Ok(json!({}));
    }

    let now = ctx.current_time();
    let cwd = payload_cwd(input);
    let repo = cwd.as_deref().map(resolve_repo);
    let repo_id = repo.as_ref().map(|r| r.repo_id.clone());
    let engram_project = repo.as_ref().map(|r| r.engram_project.clone());
    let repo_aliases: Option<Vec<String>> = repo.as_ref().map(|r| r.engram_aliases());
    let current = input
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let global_path = ctx.global_dir().join("memory_summary.md");
    let global = read_summary(&global_path, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_GLOBAL_MAX_CHARS);
    let project_dir = repo_id.as_deref().map(|id| ctx.project_dir(id));
    let project = project_dir
        .as_ref()
        .and_then(|d| read_summary(&d.join("memory_summary.md"), DEFAULT_PROJECT_MAX_TOKENS, DEFAULT_PROJECT_MAX_CHARS));
    let is_gateway = ctx.phase1.backend == BACKEND_GATEWAY;
    let eval_scope = (!is_gateway).then_some(repo_id.as_deref()).flatten();
    let backlog = if !ctx.auto_consolidate.enabled {
        0
    } else {
        let rows = load_session_rows_with_timeout(
            ctx,
            std::time::Duration::from_millis(HOOK_DB_TIMEOUT_MS),
        );
        let index = load_index_with_timeout(ctx, HOOK_DB_TIMEOUT_MS, HOOK_SUMMARY_RETRY_DELAYS_MS);
        count_backlog_with_index(ctx, &rows, &index, eval_scope, current, BACKLOG_WINDOW_DAYS)
    };
    let current_repo_ref = repo_id
        .as_deref()
        .zip(repo_aliases.as_deref());
    let auto_eval = evaluate_auto_consolidate_for_repo(ctx, eval_scope, current_repo_ref, backlog, false);

    // Fire-and-forget background update check for root sessions (never awaited, never slows hook).
    if ctx.auto_update.auto_enabled && crate::updater::is_background_check_due(ctx) {
        spawn_background_update();
    }

    if global.is_none() && project.is_none() && !auto_eval.due {
        return Ok(json!({}));
    }

    match StateDb::open_with_timeout(&ctx.state_db_path(), std::time::Duration::from_millis(HOOK_DB_TIMEOUT_MS)) {
        Ok(db) => {
            if global.is_some()
                && let Err(err) = db.record_usage("file:global/memory_summary.md", "file", Some("global"), now)
            {
                eprintln!("agy-memory hook: failed to record global summary injection: {err:#}");
            }
            if project.is_some()
                && let Some(id) = repo_id.as_deref()
            {
                let key = format!("file:projects/{id}/memory_summary.md");
                if let Err(err) = db.record_usage(&key, "file", Some(id), now) {
                    eprintln!("agy-memory hook: failed to record project summary injection: {err:#}");
                }
            }
            if auto_eval.due {
                let meta_key = StateDb::auto_trigger_meta_key(eval_scope);
                if let Err(err) = db.set_meta(&meta_key, &now_rfc3339(now)) {
                    eprintln!("agy-memory hook: failed to record auto-trigger cooldown: {err:#}");
                }
            }
        }
        Err(err) => {
            eprintln!("agy-memory hook: failed to open state.db in session-start: {err:#}");
        }
    }

    // In gateway mode, run headless consolidation directly in the background with zero LLM subagent cost.
    if auto_eval.due && is_gateway {
        spawn_background_auto_consolidate(cwd.as_deref(), current);
    }

    if global.is_none() && project.is_none() && (!auto_eval.due || is_gateway) {
        return Ok(json!({}));
    }

    let mut msg = String::from("<agy-memory-context>\n");
    if let (Some(id), Some(project)) = (&repo_id, &engram_project) {
        msg.push_str(&format!("Repo ID: {id} | Engram project: {project}\n"));
    }
    if global.is_some() || project.is_some() {
        msg.push_str(&format!(
            "Rollout drill-down: {}",
            ctx.global_dir().join("rollout_summaries").display()
        ));
        if let Some(dir) = &project_dir {
            msg.push_str(&format!(", {}", dir.join("rollout_summaries").display()));
        }
        msg.push_str("; cold history: Engram mem_search -> mem_timeline -> mem_get_observation.\n");
        msg.push_str(
            "Memory read_path_v2: drill into cited rollouts with memory_list/memory_read/memory_search \
             (never edit generated memory_summary.md directly); save explicit remember/forget/correct requests \
             via memory_add_note; verify changeable code/file/command claims against the live workspace.\n",
        );
    }
    if let Some(text) = &global {
        msg.push_str("\n## Global memory summary\n");
        msg.push_str(text);
        msg.push('\n');
    }
    if let Some(text) = &project {
        msg.push_str("\n## Project memory summary\n");
        msg.push_str(text);
        msg.push('\n');
    }
    if auto_eval.due && !is_gateway {
        let reason = auto_eval.reason.as_deref().unwrap_or("threshold met");
        let cwd_display = cwd
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let conv_display = current.unwrap_or("unknown");
        let auto_model = &ctx.auto_consolidate.model;
        msg.push_str(&format!(
            "\n<auto-consolidate-due>\n\
             Reason: {reason} ({backlog} unconsolidated session(s) in last {BACKLOG_WINDOW_DAYS} days)\n\
             Workspace: {cwd_display}\n\
             Conversation ID: {conv_display}\n\
             Model: {auto_model}\n\
             Action: Follow the `Background consolidation` rule — launch one background \
             `invoke_subagent(TypeName=\"self\", Role=\"Memory Consolidator\", Model=\"{auto_model}\")` \
             to run `consolidate-memory` in background auto mode for this workspace \
             (passing `--current-conversation {conv_display}`) without blocking the user's prompt.\n\
             </auto-consolidate-due>\n"
        ));
    }
    msg.push_str("</agy-memory-context>");
    Ok(json!({ "injectSteps": [ { "systemMessage": { "systemMessage": msg } } ] }))
}

fn spawn_background_auto_consolidate(cwd: Option<&Path>, current_conv: Option<&str>) {
    #[cfg(test)]
    {
        let _ = (cwd, current_conv);
    }
    #[cfg(not(test))]
    {
        let Ok(exe) = std::env::current_exe() else { return };
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["consolidate", "auto"]);
        if let Some(dir) = cwd {
            cmd.arg("--cwd").arg(dir);
        }
        if let Some(conv) = current_conv {
            cmd.args(["--current-conversation", conv]);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = cmd.spawn();
    }
}

fn spawn_background_update() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["update", "--background"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _ = cmd.spawn();
}

// -------------------------------------------------------------- PreToolUse

/// Decode tool-call argument values that may arrive JSON-encoded.
fn arg_str(args: Option<&Value>, keys: &[&str]) -> Option<String> {
    let args = args?.as_object()?;
    keys.iter().find_map(|k| {
        let v = args.get(*k)?;
        match v {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(Value::String(inner)) => Some(inner),
                _ => Some(s.clone()),
            },
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    })
}

fn tool_args(tool_call: &Value) -> Option<Value> {
    match tool_call.get("args")? {
        Value::String(s) => serde_json::from_str(s).ok(),
        other => Some(other.clone()),
    }
}

/// Map a tool name (bare, `engram/…`, `engram_…`, `mcp_engram_…`,
/// `mcp_agy-memory_engram_…`) to a read-only Engram tool.
pub fn match_engram_read_tool(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    for tool in ENGRAM_READ_TOOLS {
        if lower == *tool {
            return Some(tool);
        }
        if let Some(prefix) = lower.strip_suffix(tool)
            && prefix.contains("engram") && prefix.ends_with(['_', '/', '.', ':', '-']) {
                return Some(tool);
            }
    }
    None
}

/// Identify an Engram read tool, handling both direct MCP tool names and
/// lazy `call_mcp_tool {ServerName, ToolName}` calls.
pub fn engram_read_tool_of(tool_call: &Value) -> Option<&'static str> {
    let name = tool_call.get("name").and_then(Value::as_str)?;
    if name.trim().eq_ignore_ascii_case("call_mcp_tool") {
        let args = tool_args(tool_call);
        let server = arg_str(args.as_ref(), &["ServerName", "serverName", "server_name", "server"])?;
        if !server.to_ascii_lowercase().contains("engram") {
            return None;
        }
        let tool = arg_str(args.as_ref(), &["ToolName", "toolName", "tool_name", "tool"])?;
        let lower = tool.trim().to_ascii_lowercase();
        return ENGRAM_READ_TOOLS.iter().copied().find(|t| lower == *t).or_else(|| match_engram_read_tool(&lower));
    }
    match_engram_read_tool(name)
}

/// Map a tool name (bare, `mcp_agy-memory_memory-ui_memory_*`,
/// `memory-ui/memory_*`, etc.) to a read-only local memory tool.
pub fn match_memory_read_tool(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    for tool in MEMORY_READ_TOOLS {
        if lower == *tool {
            return Some(tool);
        }
        if let Some(prefix) = lower.strip_suffix(tool)
            && prefix.ends_with(['_', '/', '.', ':', '-'])
            && (prefix.contains("agy-memory")
                || prefix.contains("agy_memory")
                || prefix.contains("memory-ui")
                || prefix.contains("memory_ui"))
        {
            return Some(tool);
        }
    }
    None
}

/// Identify a read-only local memory tool (`memory_list`, `memory_read`, `memory_search`),
/// handling both direct MCP tool names and lazy `call_mcp_tool {ServerName, ToolName}` calls.
pub fn memory_read_tool_of(tool_call: &Value) -> Option<&'static str> {
    let name = tool_call.get("name").and_then(Value::as_str)?;
    if name.trim().eq_ignore_ascii_case("call_mcp_tool") {
        let args = tool_args(tool_call);
        let server = arg_str(args.as_ref(), &["ServerName", "serverName", "server_name", "server"])?;
        let srv_low = server.to_ascii_lowercase();
        if !(srv_low.contains("agy-memory")
            || srv_low.contains("agy_memory")
            || srv_low.contains("memory-ui")
            || srv_low.contains("memory_ui"))
        {
            return None;
        }
        let tool = arg_str(args.as_ref(), &["ToolName", "toolName", "tool_name", "tool"])?;
        let lower = tool.trim().to_ascii_lowercase();
        return MEMORY_READ_TOOLS
            .iter()
            .copied()
            .find(|t| lower == *t)
            .or_else(|| match_memory_read_tool(&lower));
    }
    match_memory_read_tool(name)
}

pub fn pre_tool_use(input: &Value) -> Value {
    let allowed = input
        .get("toolCall")
        .is_some_and(|tc| engram_read_tool_of(tc).is_some() || memory_read_tool_of(tc).is_some());
    if allowed {
        json!({ "decision": "allow" })
    } else {
        json!({})
    }
}

// ------------------------------------------------------------- PostToolUse

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UsageEvent {
    pub item_key: String,
    pub kind: &'static str,
    pub repo_id: Option<String>,
}

/// Lexically normalize (`.`/`..`) without touching the filesystem.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn normalize_slashes(raw: &str) -> String {
    raw.replace('\\', "/")
}

fn resolve_path_with_cwd(ctx: &Ctx, raw: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let cleaned = normalize_slashes(raw.trim().trim_matches(['"', '\'']));
    let cleaned = cleaned.strip_prefix("file://").unwrap_or(&cleaned).trim();
    if cleaned.is_empty() || cleaned.contains('*') {
        return None;
    }
    let expanded = ctx.expand(cleaned);
    let abs = if expanded.is_absolute() {
        expanded
    } else if let Some(base) = cwd {
        base.join(expanded)
    } else {
        expanded
    };
    Some(lexical(&abs))
}

/// `file:<rel>` usage event for a path inside the memory root, resolving relative paths against `cwd`.
fn file_event_with_cwd(ctx: &Ctx, raw: &str, cwd: Option<&Path>) -> Option<UsageEvent> {
    let path = resolve_path_with_cwd(ctx, raw, cwd)?;
    let root = lexical(Path::new(&normalize_slashes(&ctx.memory_root.to_string_lossy())));
    let rel = path.strip_prefix(&root).ok()?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .filter(|c| !c.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if rel_str.is_empty() {
        return None;
    }
    let first = rel.components().next()?.as_os_str().to_string_lossy().to_string();
    if first.starts_with('.')
        || first.starts_with("state.db")
        || first.starts_with("config.json")
        || first.starts_with("update-state.json")
        || first == "phase2_workspace_diff.md"
    {
        return None;
    }
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    // Ignore directory-only paths that carry no specific file read signal.
    let is_known_dir = matches!(
        parts.iter().map(String::as_str).collect::<Vec<_>>().as_slice(),
        ["global"]
            | ["projects"]
            | ["global", "rollout_summaries"]
            | ["projects", _]
            | ["projects", _, "rollout_summaries"]
            | ["extensions"]
            | ["extensions", "ad_hoc"]
            | ["extensions", "ad_hoc", "notes"]
    );
    if is_known_dir || path.is_dir() {
        return None;
    }
    let repo_id = match first.as_str() {
        "projects" => parts.get(1).cloned(),
        "global" => Some("global".to_string()),
        _ => None,
    };
    Some(UsageEvent { item_key: format!("file:{rel_str}"), kind: "file", repo_id })
}

const CONTENT_READ_COMMANDS: &[&str] = &["cat", "sed", "head", "tail", "rg", "grep", "awk", "bat"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentSep {
    None,
    Sequence, // `;`, `&&`, `\n` (preserves `cd`)
    BranchOrPipe, // `|`, `||` (does not carry `cd`)
}

fn split_command_segments_with_sep(command: &str) -> Vec<(&str, SegmentSep)> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let bytes = command.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < bytes.len() => {
                i += 2;
            }
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b';' | b'\n' => {
                segments.push((&command[start..i], SegmentSep::Sequence));
                i += 1;
                start = i;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                segments.push((&command[start..i], SegmentSep::Sequence));
                i += 2;
                start = i;
            }
            b'|' => {
                let is_or = bytes.get(i + 1) == Some(&b'|');
                segments.push((&command[start..i], SegmentSep::BranchOrPipe));
                i += if is_or { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < command.len() {
        segments.push((&command[start..], SegmentSep::None));
    }
    segments
}

/// Shell-aware argument tokenizer preserving quoted paths (including spaces) and backslash escapes.
fn tokenize_shell_segment(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push(ch);
                    }
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                        in_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '(' | ')' => {}
                c => {
                    cur.push(c);
                    in_token = true;
                }
            },
            _ => unreachable!(),
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn first_command_index(tokens: &[String]) -> Option<usize> {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.is_empty() {
            continue;
        }
        if let Some((name, _)) = tok.split_once('=')
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        return Some(idx);
    }
    None
}

/// Extract memory-root usage events from content-reading shell command segments,
/// tracking `cd <dir>` across `&&`/`;`/`\n` chains and preserving quoted paths with spaces.
fn command_file_events(ctx: &Ctx, command: &str, initial_cwd: Option<&Path>) -> Vec<UsageEvent> {
    let mut out = Vec::new();
    let mut cur_cwd: Option<PathBuf> = initial_cwd.map(|p| lexical(Path::new(&normalize_slashes(&p.to_string_lossy()))));

    for (seg, sep) in split_command_segments_with_sep(command) {
        let tokens = tokenize_shell_segment(seg);
        let Some(cmd_idx) = first_command_index(&tokens) else {
            continue;
        };
        let cmd = tokens[cmd_idx].rsplit('/').next().unwrap_or(&tokens[cmd_idx]);
        let args = &tokens[cmd_idx + 1..];

        if cmd == "cd" {
            let target = args.iter().find(|t| !t.starts_with('-') || t.as_str() == "-");
            let next_dir = match target.map(String::as_str) {
                None => Some(lexical(&ctx.home)),
                Some("-") => cur_cwd.clone(),
                Some(raw) => resolve_path_with_cwd(ctx, raw, cur_cwd.as_deref()),
            };
            if sep == SegmentSep::Sequence {
                cur_cwd = next_dir;
            }
            continue;
        }

        if CONTENT_READ_COMMANDS.contains(&cmd) {
            for arg in args {
                if arg.is_empty() || arg.starts_with('-') {
                    continue;
                }
                if let Some(ev) = file_event_with_cwd(ctx, arg, cur_cwd.as_deref()) {
                    out.push(ev);
                }
            }
        }
    }
    out
}

fn decode_json_array_arg(args: Option<&Value>, key: &str) -> Option<Vec<Value>> {
    let v = args?.get(key)?;
    match v {
        Value::Array(arr) => Some(arr.clone()),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s).ok(),
        _ => None,
    }
}

fn unwrap_mcp_inner_args(args: Option<&Value>) -> Option<Value> {
    args.and_then(|a| a.get("Arguments").or_else(|| a.get("arguments")))
        .map(|v| match v {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        })
        .or_else(|| args.cloned())
}

/// Strip a trailing `:start-end` / `:line` range suffix from a `fast_read_slices` `lineRanges` spec
/// without breaking Windows drive prefixes (`C:/...`).
fn strip_line_range_spec(spec: &str) -> &str {
    let trimmed = spec.trim();
    if let Some((left, right)) = trimmed.rsplit_once(':')
        && !left.is_empty()
        && !right.is_empty()
        && right
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b','))
    {
        return left;
    }
    trimmed
}

fn collect_fast_read_slices_events(
    ctx: &Ctx,
    inner: Option<&Value>,
    base_cwd: Option<&Path>,
    events: &mut BTreeSet<UsageEvent>,
) {
    let eff_cwd = arg_str(inner, &["cwd", "Cwd"])
        .and_then(|s| resolve_path_with_cwd(ctx, &s, base_cwd))
        .or_else(|| base_cwd.map(Path::to_path_buf));
    let cwd_ref = eff_cwd.as_deref();

    if let Some(slices) = decode_json_array_arg(inner, "slices") {
        for slice in slices {
            let slice_cwd = arg_str(Some(&slice), &["cwd", "Cwd"])
                .and_then(|s| resolve_path_with_cwd(ctx, &s, cwd_ref))
                .or_else(|| eff_cwd.clone());
            if let Some(path) = arg_str(Some(&slice), &["path", "Path", "file", "File"]) {
                events.extend(file_event_with_cwd(ctx, &path, slice_cwd.as_deref()));
            }
        }
    }
    for key in ["lineRanges", "line_ranges"] {
        if let Some(ranges) = decode_json_array_arg(inner, key) {
            for item in ranges {
                if let Some(raw) = item.as_str() {
                    let path = strip_line_range_spec(raw);
                    events.extend(file_event_with_cwd(ctx, path, cwd_ref));
                } else if let Some(path) = arg_str(Some(&item), &["path", "Path"]) {
                    events.extend(file_event_with_cwd(ctx, &path, cwd_ref));
                }
            }
        }
    }
    if let Some(symbols) = decode_json_array_arg(inner, "symbols") {
        for item in symbols {
            if let Some(raw) = item.as_str() {
                let path = raw.split_once("::").map(|(p, _)| p).unwrap_or(raw);
                events.extend(file_event_with_cwd(ctx, path, cwd_ref));
            } else if let Some(path) = arg_str(Some(&item), &["path", "Path"]) {
                events.extend(file_event_with_cwd(ctx, &path, cwd_ref));
            }
        }
    }
    if let Some(outlines) = decode_json_array_arg(inner, "outlines") {
        for item in outlines {
            if let Some(raw) = item.as_str() {
                events.extend(file_event_with_cwd(ctx, raw, cwd_ref));
            } else if let Some(path) = arg_str(Some(&item), &["path", "Path"]) {
                events.extend(file_event_with_cwd(ctx, &path, cwd_ref));
            }
        }
    }
}

fn collect_fast_batch_search_events(
    ctx: &Ctx,
    inner: Option<&Value>,
    base_cwd: Option<&Path>,
    events: &mut BTreeSet<UsageEvent>,
) {
    let eff_cwd = arg_str(inner, &["cwd", "Cwd"])
        .and_then(|s| resolve_path_with_cwd(ctx, &s, base_cwd))
        .or_else(|| base_cwd.map(Path::to_path_buf));
    let cwd_ref = eff_cwd.as_deref();
    if let Some(queries) = decode_json_array_arg(inner, "queries") {
        for q in queries {
            if let Some(path) = arg_str(Some(&q), &["path", "Path", "cwd", "Cwd"]) {
                events.extend(file_event_with_cwd(ctx, &path, cwd_ref));
            }
        }
    }
}

pub fn usage_events(input: &Value, ctx: &Ctx) -> Vec<UsageEvent> {
    if is_subagent_session(input) {
        return Vec::new();
    }
    let mut events = BTreeSet::new();
    if input.get("error").and_then(Value::as_str).is_some_and(|e| !e.trim().is_empty()) {
        return Vec::new();
    }
    let Some(tool_call) = input.get("toolCall") else { return Vec::new() };
    let name = tool_call.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let args = tool_args(tool_call);
    let base_cwd = payload_cwd(input);

    match name.as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "read_resource" => {
            if let Some(path) = arg_str(args.as_ref(), &["Path", "AbsolutePath", "path", "file_path", "TargetFile", "File"]) {
                events.extend(file_event_with_cwd(ctx, &path, base_cwd.as_deref()));
            }
        }
        "run_command" => {
            if let Some(cmd) = arg_str(args.as_ref(), &["CommandLine", "command", "Command"]) {
                events.extend(command_file_events(ctx, &cmd, base_cwd.as_deref()));
            }
        }
        "call_mcp_tool" => {
            let mcp_tool = arg_str(args.as_ref(), &["ToolName", "toolName", "tool_name", "tool"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            let inner = unwrap_mcp_inner_args(args.as_ref());
            if mcp_tool == "fast_read_slices" || mcp_tool.ends_with("fast_read_slices") {
                collect_fast_read_slices_events(ctx, inner.as_ref(), base_cwd.as_deref(), &mut events);
            } else if mcp_tool == "fast_batch_search" || mcp_tool.ends_with("fast_batch_search") {
                collect_fast_batch_search_events(ctx, inner.as_ref(), base_cwd.as_deref(), &mut events);
            }
        }
        n if n == "mcp_agy-fast_fast_read_slices" || n.ends_with("fast_read_slices") => {
            collect_fast_read_slices_events(ctx, args.as_ref(), base_cwd.as_deref(), &mut events);
        }
        n if n == "mcp_agy-fast_fast_batch_search" || n.ends_with("fast_batch_search") => {
            collect_fast_batch_search_events(ctx, args.as_ref(), base_cwd.as_deref(), &mut events);
        }
        _ => {}
    }

    if memory_read_tool_of(tool_call) == Some("memory_read") {
        let inner = if name == "call_mcp_tool" {
            unwrap_mcp_inner_args(args.as_ref())
        } else {
            args.clone()
        };
        if let Some(path) = arg_str(inner.as_ref(), &["path", "Path"]) {
            events.extend(file_event_with_cwd(ctx, &path, Some(&ctx.memory_root)));
        }
    }

    if let Some(tool) = engram_read_tool_of(tool_call) {
        let inner = if name == "call_mcp_tool" {
            unwrap_mcp_inner_args(args.as_ref())
        } else {
            args.clone()
        };
        let project = arg_str(inner.as_ref(), &["project", "Project"]).filter(|p| !p.is_empty());
        let id = arg_str(inner.as_ref(), &["id", "observation_id", "observationId", "obs_id"]);
        let item_key = match (tool, id) {
            ("mem_get_observation" | "mem_timeline", Some(id)) => format!("engram:{id}"),
            _ => format!("engram:{tool}:{}", project.clone().unwrap_or_else(|| "all".into())),
        };
        events.insert(UsageEvent { item_key, kind: "engram", repo_id: project });
    }
    events.into_iter().collect()
}

pub fn post_tool_use(input: &Value, ctx: &Ctx) -> Result<Value> {
    if is_subagent_session(input) {
        return Ok(json!({}));
    }
    let events = usage_events(input, ctx);
    if events.is_empty() {
        return Ok(json!({}));
    }
    let now = ctx.current_time();
    let db = StateDb::open_with_timeout(&ctx.state_db_path(), std::time::Duration::from_millis(500))?;
    let engram_reader = events
        .iter()
        .any(|e| e.kind == "engram" && e.item_key.starts_with("engram:") && e.item_key[7..].chars().all(|c| c.is_ascii_digit()))
        .then(|| EngramReader::open(&ctx.engram_db_path()).ok().flatten())
        .flatten();
    for ev in &events {
        db.record_usage(&ev.item_key, ev.kind, ev.repo_id.as_deref(), now)?;
        // Multi-signal heat attribution: when a consolidated Engram observation is recalled,
        // credit its paired `topic:<topic_key>` (canonical lowercase) so active rollout
        // summaries avoid 30-day expiry.
        if ev.kind == "engram"
            && let Some(id_str) = ev.item_key.strip_prefix("engram:")
            && let Ok(obs_id) = id_str.parse::<i64>()
            && let Some(reader) = engram_reader.as_ref()
            && let Ok(Some(tk)) = reader.topic_key_for_id(obs_id)
        {
            let tk_lower = tk.trim().to_ascii_lowercase();
            if let Some(rest) = tk_lower.strip_prefix(CONSOLIDATED_TOPIC_PREFIX) {
                let scope = rest.split('/').next().filter(|s| !s.is_empty());
                let _ = db.record_usage(&format!("topic:{tk_lower}"), "topic", scope, now);
            }
        }
    }
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn ctx(tmp: &TempDir) -> Ctx {
        Ctx::for_home(tmp.path())
    }

    #[test]
    fn malformed_input_yields_empty_object() {
        let tmp = TempDir::new().unwrap();
        for kind in [HookKind::SessionStart, HookKind::PreToolUse, HookKind::PostToolUse] {
            for raw in ["not json", "[1,2]", "", "null", "{\"toolCall\": 5}"] {
                let out = run_hook_on_input(kind, raw, &ctx(&tmp));
                assert_eq!(out, "{}", "{kind:?} {raw}");
            }
        }
    }

    #[test]
    fn pre_tool_use_allowlist() {
        let allow = [
            json!({"name": "mem_search"}),
            json!({"name": "engram/mem_context"}),
            json!({"name": "engram_mem_timeline"}),
            json!({"name": "mcp_engram_mem_get_observation"}),
            json!({"name": "mcp_agy-memory_engram_mem_stats"}),
            json!({"name": "MEM_LIST_PROJECTS"}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "agy-memory_engram", "ToolName": "mem_search", "Arguments": {"query": "x"}}}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "\"engram\"", "ToolName": "\"mem_current_project\""}}),
        ];
        for tc in allow {
            assert_eq!(pre_tool_use(&json!({"toolCall": tc})), json!({"decision": "allow"}), "{tc}");
        }
        let deny = [
            json!({"name": "mem_save"}),
            json!({"name": "mem_delete"}),
            json!({"name": "mcp_engram_mem_update"}),
            json!({"name": "run_command", "args": {"CommandLine": "mem_search"}}),
            json!({"name": "other_mem_search"}),
            json!({"name": "mem_search_extra"}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "github", "ToolName": "mem_search"}}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "engram", "ToolName": "mem_save"}}),
            json!({}),
        ];
        for tc in deny {
            assert_eq!(pre_tool_use(&json!({"toolCall": tc})), json!({}), "{tc}");
        }
        assert_eq!(pre_tool_use(&json!({})), json!({}));
    }

    #[test]
    fn post_tool_use_records_memory_reads() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let home = tmp.path().display().to_string();
        let payloads = [
            json!({"toolCall": {"name": "read_file", "args": {"Path": format!("{home}/.agy-memory/projects/p__12345678/memory_summary.md")}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/projects/p__12345678/memory_summary.md"}}}),
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "cat ~/.agy-memory/global/memory_summary.md && head -5 \"$HOME/.agy-memory/projects/p__12345678/rollout_summaries/a.md\""}}}),
            json!({"toolCall": {"name": "mcp_engram_mem_get_observation", "args": {"id": 42}}}),
            json!({"toolCall": {"name": "call_mcp_tool", "args": {"ServerName": "engram", "ToolName": "mem_search", "Arguments": {"query": "q", "project": "p__12345678"}}}}),
        ];
        for p in &payloads {
            assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p.to_string(), &c), "{}");
        }
        let db = StateDb::open(&c.state_db_path()).unwrap();
        let usage = db.all_usage().unwrap();
        let mem = &usage["file:projects/p__12345678/memory_summary.md"];
        assert_eq!(mem.usage_count, 2);
        assert_eq!(mem.repo_id.as_deref(), Some("p__12345678"));
        assert_eq!(usage["file:global/memory_summary.md"].repo_id.as_deref(), Some("global"));
        assert_eq!(usage["file:projects/p__12345678/rollout_summaries/a.md"].usage_count, 1);
        assert_eq!(usage["engram:42"].kind.as_deref(), Some("engram"));
        assert_eq!(usage["engram:mem_search:p__12345678"].usage_count, 1);
        assert_eq!(usage.len(), 5);
    }

    #[test]
    fn post_tool_use_ignores_unrelated_and_failed_calls() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let ignored = [
            json!({"toolCall": {"name": "read_file", "args": {"Path": "/etc/passwd"}}}),
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "ls ~/.agy-memory"}}}),
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "sqlite3 ~/.agy-memory/state.db .tables"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/.staging/x/manifest.json"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/config.json"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/update-state.json"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/phase2_workspace_diff.md"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/global"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/projects/p__12345678/rollout_summaries"}}}),
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "rm ~/.agy-memory/global/memory_summary.md && stat ~/.agy-memory/projects/p__12345678/memory_summary.md"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/global/memory_summary.md"}}, "conversationId": "sub-1", "rootConversationId": "root-1"}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/../.ssh/id_rsa"}}}),
            json!({"toolCall": {"name": "mem_save", "args": {"title": "x"}}}),
            json!({"toolCall": {"name": "read_file", "args": {"Path": "~/.agy-memory/global/memory_summary.md"}}, "error": "not found"}),
        ];
        for p in &ignored {
            assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p.to_string(), &c), "{}");
        }
        assert!(!c.state_db_path().exists(), "no DB should be created for unrelated tools");
    }

    #[test]
    fn session_start_empty_memory_returns_empty_object() {
        let tmp = TempDir::new().unwrap();
        let out = run_hook_on_input(HookKind::SessionStart, &json!({"cwd": "/nonexistent/x"}).to_string(), &ctx(&tmp));
        assert_eq!(out, "{}");
    }

    fn valid_v2_summary(body: &str) -> String {
        format!(
            "v1\n\n## User Profile\nDev\n\n## User preferences\n- Concise\n\n## General Tips\n- Verify\n\n## What's in Memory\n{body}\n"
        )
    }

    #[test]
    fn session_start_injects_truncated_summaries() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let repo = resolve_repo(&work);
        fs::create_dir_all(c.global_dir()).unwrap();
        fs::create_dir_all(c.project_dir(&repo.repo_id)).unwrap();
        let long_global = valid_v2_summary(&"- global preference line that is long enough\n".repeat(400));
        fs::write(c.global_dir().join("memory_summary.md"), &long_global).unwrap();
        fs::write(
            c.project_dir(&repo.repo_id).join("memory_summary.md"),
            valid_v2_summary("- project fact ghp_abcdefghijklmnopqrstuvwxyz0123456789AB"),
        )
        .unwrap();
        let input = json!({"cwd": work.display().to_string(), "conversationId": "cur"}).to_string();
        let out = run_hook_on_input(HookKind::SessionStart, &input, &c);
        let v: Value = serde_json::from_str(&out).unwrap();
        let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg.starts_with("<agy-memory-context>"));
        assert!(msg.ends_with("</agy-memory-context>"));
        assert!(msg.contains(&repo.repo_id));
        assert!(msg.contains("memory_list/memory_read/memory_search"));
        assert!(msg.contains("memory_add_note"));
        assert!(msg.contains("## Global memory summary\nv1"));
        assert!(msg.contains("## Project memory summary\nv1"));
        assert!(msg.contains("- project fact"));
        assert!(!msg.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789AB"));
        assert!(msg.len() < DEFAULT_GLOBAL_MAX_CHARS + DEFAULT_PROJECT_MAX_CHARS + 1800, "len {}", msg.len());
        assert!(!msg.contains("not yet consolidated"));
        assert!(!msg.contains("<auto-consolidate-due>"));
        assert_eq!(v.as_object().unwrap().len(), 1);
    }

    fn seed_sessions(c: &Ctx, count: usize, ws: &str) {
        let brain = &c.brain_dirs[0];
        let app_dir = brain.parent().unwrap();
        fs::create_dir_all(app_dir).unwrap();
        let conn = rusqlite::Connection::open(app_dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '',
                workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false);",
        )
        .unwrap();
        let uris = json!([format!("file://{ws}")]).to_string();
        for i in 0..count {
            let cid = format!("conv-{i}");
            let dir = brain.join(format!("{cid}/.system_generated/logs"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("transcript.jsonl"), "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n").unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, ?3, '', 'IDLE', 0)",
                rusqlite::params![cid, cid, uris],
            )
            .unwrap();
        }
    }

    #[test]
    fn post_tool_use_handles_agy_fast_tools() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let p1 = json!({
            "toolCall": {
                "name": "mcp_agy-fast_fast_read_slices",
                "args": {
                    "slices": [
                        {"path": "~/.agy-memory/global/MEMORY.md", "lineRanges": ["1-20"]},
                        {"path": "~/.agy-memory/projects/p__12345678/rollout_summaries", "symbols": ["foo"]}
                    ]
                }
            }
        });
        let p2 = json!({
            "toolCall": {
                "name": "mcp_agy-fast_fast_batch_search",
                "args": {
                    "queries": [
                        {"query": "sqlite", "path": "~/.agy-memory/projects/p__12345678/MEMORY.md"},
                        {"query": "pref", "cwd": "~/.agy-memory/global"}
                    ]
                }
            }
        });
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p1.to_string(), &c), "{}");
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p2.to_string(), &c), "{}");
        let db = StateDb::open(&c.state_db_path()).unwrap();
        let usage = db.all_usage().unwrap();
        assert_eq!(usage.len(), 2, "{usage:?}");
        assert_eq!(usage["file:global/MEMORY.md"].usage_count, 1);
        assert_eq!(usage["file:projects/p__12345678/MEMORY.md"].usage_count, 1);
    }

    #[test]
    fn session_start_auto_consolidate_backlog_threshold_and_cooldown() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        seed_sessions(&c, 6, "/nonexistent/ws");
        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(660);
        // Even with a recent consolidation (< 24h), backlog >= 5 triggers.
        let repo = resolve_repo(Path::new("/nonexistent/ws"));
        let db = StateDb::open(&later.state_db_path()).unwrap();
        db.finish_run("recent-run", &repo.repo_id, 2, 0, None, None, None, later.now - chrono::Duration::hours(1))
            .unwrap();
        drop(db);

        // conv-0 is the current conversation, leaving exactly 5.
        let input = json!({"workspacePaths": ["file:///nonexistent/ws"], "conversationId": "conv-0"}).to_string();
        let v: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &input, &later)).unwrap();
        let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg.contains("<auto-consolidate-due>"), "{msg}");
        assert!(msg.contains("backlog >= 5"), "{msg}");
        assert!(msg.contains("5 unconsolidated"), "{msg}");
        assert!(msg.contains("/nonexistent/ws"), "{msg}");
        assert!(msg.contains("conv-0"), "{msg}");
        assert!(msg.contains("Memory Consolidator"), "{msg}");
        assert!(msg.contains("Gemini Helium (Low)"), "{msg}");

        // Immediate second trigger on same repo is suppressed by cooldown.
        let out2 = run_hook_on_input(HookKind::SessionStart, &input, &later);
        assert_eq!(out2, "{}");

        // Different repo with no attributed sessions is NOT due (unassociated/other-repo excluded).
        let other_input = json!({"cwd": "/nonexistent/other-ws", "conversationId": "conv-0"}).to_string();
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &other_input, &later), "{}");

        // After cooldown (60 min) elapses, original repo triggers again.
        let mut after_cd = later.clone();
        after_cd.now = later.now + chrono::Duration::minutes(60);
        let v_again: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &input, &after_cd)).unwrap();
        assert!(v_again["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("<auto-consolidate-due>"));

        // Fresh sessions (< 120 s) do not count (backlog == 0 never triggers).
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &input, &c), "{}");
    }

    #[test]
    fn session_start_auto_consolidate_time_threshold_and_never_run() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let ws = "/nonexistent/time-ws";
        seed_sessions(&c, 2, ws); // conv-0 (current) + conv-1 (1 unconsolidated)
        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(660);
        let repo = resolve_repo(Path::new(ws));
        let input = json!({"cwd": ws, "conversationId": "conv-0"}).to_string();

        // 1 unconsolidated + never consolidated -> triggers.
        let v: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &input, &later)).unwrap();
        let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg.contains("<auto-consolidate-due>"), "{msg}");
        assert!(msg.contains(">24h since last run"), "{msg}");

        // Record a recent finished run (< 24h) and advance past cooldown -> must NOT trigger.
        let mut after_recent = later.clone();
        after_recent.now = later.now + chrono::Duration::hours(2);
        let db = StateDb::open(&after_recent.state_db_path()).unwrap();
        db.finish_run("r1", &repo.repo_id, 1, 0, None, None, None, after_recent.now - chrono::Duration::hours(2))
            .unwrap();
        drop(db);
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &input, &after_recent), "{}");

        // Advance to > 24h after finished run -> triggers with `>24h since last run`.
        let mut stale = after_recent.clone();
        stale.now = after_recent.now + chrono::Duration::hours(23);
        let v_stale: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &input, &stale)).unwrap();
        let msg_stale = v_stale["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg_stale.contains("<auto-consolidate-due>"), "{msg_stale}");
        assert!(msg_stale.contains(">24h since last run"), "{msg_stale}");
    }

    #[test]
    fn session_start_anti_recursion_disabled_and_in_flight_guards() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let ws = "/nonexistent/guard-ws";
        seed_sessions(&c, 6, ws);
        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(660);
        let repo = resolve_repo(Path::new(ws));

        // 1) Subagent (rootConversationId != conversationId) never receives memory summaries,
        //    never triggers auto-consolidation, and never writes usage/cooldown DB rows.
        fs::create_dir_all(later.global_dir()).unwrap();
        fs::create_dir_all(later.project_dir(&repo.repo_id)).unwrap();
        fs::write(later.global_dir().join("memory_summary.md"), valid_v2_summary("- Global pref")).unwrap();
        fs::write(later.project_dir(&repo.repo_id).join("memory_summary.md"), valid_v2_summary("- Repo fact")).unwrap();
        let subagent_in = json!({
            "cwd": ws,
            "conversationId": "sub-1",
            "rootConversationId": "conv-0"
        })
        .to_string();
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &subagent_in, &later), "{}");
        assert!(!later.state_db_path().exists(), "subagent must not touch usage/cooldown DB");
        fs::remove_file(later.global_dir().join("memory_summary.md")).unwrap();
        fs::remove_file(later.project_dir(&repo.repo_id).join("memory_summary.md")).unwrap();

        // 2) Disabled via config never triggers and never writes cooldown.
        let mut disabled = later.clone();
        disabled.auto_consolidate.enabled = false;
        let root_in = json!({
            "cwd": ws,
            "conversationId": "conv-0",
            "rootConversationId": "conv-0"
        })
        .to_string();
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &root_in, &disabled), "{}");
        assert!(!disabled.state_db_path().exists(), "disabled auto-consolidate must not write cooldown");

        // 3) In-flight consolidation_runs row (< 30 min) suppresses trigger without writing cooldown.
        let db = StateDb::open(&later.state_db_path()).unwrap();
        db.start_run("inflight-1", &repo.repo_id, Path::new("/tmp/s"), later.now - chrono::Duration::minutes(10))
            .unwrap();
        drop(db);
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &root_in, &later), "{}");
        let db = StateDb::open(&later.state_db_path()).unwrap();
        assert_eq!(db.get_meta(&StateDb::auto_trigger_meta_key(Some(&repo.repo_id))).unwrap(), None);
        drop(db);

        // 4) Once the in-flight run ages past 30 min, root session (rootConversationId == conversationId) triggers.
        let mut after_stale = later.clone();
        after_stale.now = later.now + chrono::Duration::minutes(25);
        let v: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &root_in, &after_stale)).unwrap();
        assert!(v["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("<auto-consolidate-due>"));
    }

    #[test]
    fn payload_cwd_resolution() {
        assert_eq!(payload_cwd(&json!({"cwd": "/a"})), Some(PathBuf::from("/a")));
        assert_eq!(payload_cwd(&json!({"cwd": "", "workspacePaths": ["file:///b"]})), Some(PathBuf::from("/b")));
        assert_eq!(payload_cwd(&json!({"workspacePaths": ["/c"]})), Some(PathBuf::from("/c")));
        assert_eq!(payload_cwd(&json!({})), None);
    }

    #[test]
    fn session_start_counts_summary_injections_and_emits_dynamic_auto_model() {
        let tmp = TempDir::new().unwrap();
        let mut c = ctx(&tmp);
        c.auto_consolidate.model = "Gemini Hydrogen (Medium)".to_string();
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let repo = resolve_repo(&work);
        fs::create_dir_all(c.global_dir()).unwrap();
        fs::create_dir_all(c.project_dir(&repo.repo_id)).unwrap();
        fs::write(c.global_dir().join("memory_summary.md"), valid_v2_summary("- Global pref")).unwrap();
        fs::write(c.project_dir(&repo.repo_id).join("memory_summary.md"), valid_v2_summary("- Repo fact")).unwrap();
        seed_sessions(&c, 6, &work.display().to_string());
        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(660);

        let input = json!({"cwd": work.display().to_string(), "conversationId": "conv-0"}).to_string();
        let out1 = run_hook_on_input(HookKind::SessionStart, &input, &later);
        let v1: Value = serde_json::from_str(&out1).unwrap();
        let msg1 = v1["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg1.contains("Model: Gemini Hydrogen (Medium)"), "{msg1}");
        assert!(msg1.contains("Model=\"Gemini Hydrogen (Medium)\""), "{msg1}");

        // Second SessionStart increments summary injection counts again even when auto-consolidate is in cooldown.
        let _ = run_hook_on_input(HookKind::SessionStart, &input, &later);
        let db = StateDb::open_readonly(&later.state_db_path()).unwrap().unwrap();
        let g = db.usage("file:global/memory_summary.md").unwrap().unwrap();
        assert_eq!(g.usage_count, 2);
        let p_key = format!("file:projects/{}/memory_summary.md", repo.repo_id);
        let p = db.usage(&p_key).unwrap().unwrap();
        assert_eq!(p.usage_count, 2);
    }

    #[test]
    fn session_start_gateway_mode_uses_global_backlog_cooldown_and_omits_auto_tag() {
        let tmp = TempDir::new().unwrap();
        let mut c = ctx(&tmp);
        c.phase1.backend = BACKEND_GATEWAY.to_string();
        c.auto_consolidate.min_sessions = 3;
        // Seed 3 sessions in repo-a and 1 current session in repo-b.
        seed_sessions(&c, 3, "/nonexistent/repo-a");
        let app_dir = c.brain_dirs[0].parent().unwrap();
        let conn = rusqlite::Connection::open(app_dir.join("conversation_summaries.db")).unwrap();
        let cur_dir = c.brain_dirs[0].join("cur-b/.system_generated/logs");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::write(cur_dir.join("transcript.jsonl"), "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n").unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('cur-b', 'cur-b', '[\"file:///nonexistent/repo-b\"]', '', 'IDLE', 0)",
            [],
        )
        .unwrap();
        drop(conn);

        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(660);
        fs::create_dir_all(later.global_dir()).unwrap();
        fs::write(later.global_dir().join("memory_summary.md"), valid_v2_summary("- Global pref")).unwrap();

        let input = json!({"cwd": "/nonexistent/repo-b", "conversationId": "cur-b"}).to_string();
        let v: Value = serde_json::from_str(&run_hook_on_input(HookKind::SessionStart, &input, &later)).unwrap();
        let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg.contains("## Global memory summary"), "{msg}");
        assert!(!msg.contains("<auto-consolidate-due>"), "gateway mode must not inject subagent trigger: {msg}");

        let db = StateDb::open_readonly(&later.state_db_path()).unwrap().unwrap();
        assert!(
            db.get_meta(&StateDb::auto_trigger_meta_key(None)).unwrap().is_some(),
            "gateway mode must record global cooldown key"
        );
        let repo_b = resolve_repo(Path::new("/nonexistent/repo-b"));
        assert!(
            db.get_meta(&StateDb::auto_trigger_meta_key(Some(&repo_b.repo_id))).unwrap().is_none(),
            "gateway mode should not record repo-scoped cooldown key"
        );
    }

    #[test]
    fn session_start_skips_corrupt_or_non_v1_summary_and_triggers_on_dirty_or_engram() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(c.global_dir()).unwrap();
        // Corrupt / missing headings summary must be skipped cleanly.
        fs::write(c.global_dir().join("memory_summary.md"), "# Not v1\njust text\n").unwrap();
        let input = json!({"cwd": work.display().to_string(), "conversationId": "cur"}).to_string();
        assert_eq!(run_hook_on_input(HookKind::SessionStart, &input, &c), "{}");

        // Adding an ad-hoc note triggers auto-consolidate even with 0 unconsolidated sessions.
        let note_dir = c.memory_root.join("extensions/ad_hoc/notes");
        fs::create_dir_all(&note_dir).unwrap();
        fs::write(note_dir.join("2026-12-25T00-00-00-pref.md"), "Always run clippy\n").unwrap();
        let eval_note = evaluate_auto_consolidate(&c, None, 0, false);
        assert!(eval_note.due, "pending ad-hoc note must make auto-consolidate due: {eval_note:?}");
        fs::remove_dir_all(c.memory_root.join("extensions")).unwrap();

        // Pending Engram observation triggers auto-consolidate even with 0 unconsolidated sessions.
        fs::create_dir_all(&c.engram_data_dir).unwrap();
        let econn = rusqlite::Connection::open(c.engram_db_path()).unwrap();
        econn
            .execute_batch(
                "CREATE TABLE observations (id INTEGER PRIMARY KEY, content TEXT, project TEXT, scope TEXT, updated_at TEXT);
                 INSERT INTO observations VALUES (1, 'global pref', 'global', 'personal', '2026-12-25 00:00:00');",
            )
            .unwrap();
        drop(econn);
        let eval_eng = evaluate_auto_consolidate(&c, None, 0, false);
        assert!(eval_eng.due, "pending Engram obs must make auto-consolidate due: {eval_eng:?}");
    }

    #[test]
    fn pre_tool_use_allows_memory_read_tools_and_blocks_writes() {
        for tc in [
            json!({"name": "memory_list"}),
            json!({"name": "memory_read"}),
            json!({"name": "memory_search"}),
            json!({"name": "mcp_agy-memory_memory-ui_memory_read"}),
            json!({"name": "mcp_agy-memory_memory-ui_memory_list"}),
            json!({"name": "mcp_agy-memory_memory-ui_memory_search"}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "agy-memory_memory-ui", "ToolName": "memory_read"}}),
        ] {
            assert_eq!(pre_tool_use(&json!({"toolCall": tc})), json!({"decision": "allow"}), "{tc}");
        }
        for tc in [
            json!({"name": "memory_add_note"}),
            json!({"name": "mcp_agy-memory_memory-ui_memory_add_note"}),
            json!({"name": "write_memory_summary"}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "agy-memory_memory-ui", "ToolName": "memory_add_note"}}),
            json!({"name": "call_mcp_tool", "args": {"ServerName": "other", "ToolName": "memory_read"}}),
        ] {
            assert_eq!(pre_tool_use(&json!({"toolCall": tc})), json!({}), "{tc}");
        }
    }

    #[test]
    fn post_tool_use_fixes_windows_relative_cd_quotes_and_lazy_fast_read_slices() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let mem_root = c.memory_root.display().to_string();

        // 1) Relative read_file against payload cwd + Windows backslash normalization.
        let p_rel = json!({
            "cwd": mem_root,
            "toolCall": {"name": "read_file", "args": {"Path": "projects\\p__12345678\\rollout_summaries\\r1.md"}}
        });
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p_rel.to_string(), &c), "{}");

        // 2) Shell `cd <dir> && cat` + quoted path with spaces.
        let p_cmd = json!({
            "cwd": tmp.path().display().to_string(),
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": "cd ~/.agy-memory/global && cat \"rollout_summaries/my rollout.md\""
                }
            }
        });
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p_cmd.to_string(), &c), "{}");

        // 3) Lazy call_mcp_tool wrapping fast_read_slices with lineRanges, symbols, outlines, and cwd.
        let p_fast = json!({
            "toolCall": {
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "agy-fast",
                    "ToolName": "fast_read_slices",
                    "Arguments": {
                        "cwd": "~/.agy-memory",
                        "lineRanges": ["global/memory_summary.md:1-20"],
                        "symbols": ["projects/p__12345678/rollout_summaries/r2.md::Heading"],
                        "outlines": ["projects/p__12345678/memory_summary.md"]
                    }
                }
            }
        });
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p_fast.to_string(), &c), "{}");

        // 4) MCP memory_read records file heat too.
        let p_mem_read = json!({
            "toolCall": {
                "name": "mcp_agy-memory_memory-ui_memory_read",
                "args": {"path": "global/rollout_summaries/r3.md"}
            }
        });
        assert_eq!(run_hook_on_input(HookKind::PostToolUse, &p_mem_read.to_string(), &c), "{}");

        let db = StateDb::open_readonly(&c.state_db_path()).unwrap().unwrap();
        let usage = db.all_usage().unwrap();
        assert_eq!(usage["file:projects/p__12345678/rollout_summaries/r1.md"].usage_count, 1);
        assert_eq!(usage["file:global/rollout_summaries/my rollout.md"].usage_count, 1);
        assert_eq!(usage["file:global/memory_summary.md"].usage_count, 1);
        assert_eq!(usage["file:projects/p__12345678/rollout_summaries/r2.md"].usage_count, 1);
        assert_eq!(usage["file:projects/p__12345678/memory_summary.md"].usage_count, 1);
        assert_eq!(usage["file:global/rollout_summaries/r3.md"].usage_count, 1);
    }

    #[test]
    fn post_tool_use_normalizes_engram_topic_heat_to_lowercase() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        fs::create_dir_all(&c.engram_data_dir).unwrap();
        let conn = rusqlite::Connection::open(c.engram_db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE observations (id INTEGER PRIMARY KEY, content TEXT, topic_key TEXT, deleted_at TEXT);
             INSERT INTO observations VALUES
              (1, 'engram 3.9 lowercased', 'consolidated/demo-repo__682b7cf6/2026-12-25_foo-wmdc', NULL),
              (2, 'legacy mixed-case', 'consolidated/demo-repo__682b7cf6/2026-12-25_foo-wmdC', NULL);",
        )
        .unwrap();
        drop(conn);

        for obs_id in [1, 2] {
            let payload = json!({
                "toolCall": {
                    "name": "mcp_engram_mem_get_observation",
                    "args": {"id": obs_id}
                }
            });
            assert_eq!(run_hook_on_input(HookKind::PostToolUse, &payload.to_string(), &c), "{}");
        }

        let db = StateDb::open_readonly(&c.state_db_path()).unwrap().unwrap();
        let usage = db.all_usage().unwrap();
        let canonical = "topic:consolidated/demo-repo__682b7cf6/2026-12-25_foo-wmdc";
        assert_eq!(usage[canonical].usage_count, 2, "both recalls must coalesce under canonical lowercase key: {usage:?}");
        assert_eq!(usage[canonical].repo_id.as_deref(), Some("demo-repo__682b7cf6"));
    }
}
