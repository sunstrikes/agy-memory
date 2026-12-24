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
use codex_memory_core::storage::truncate_memory_summary;
use serde_json::{Value, json};

use crate::config::{BACKEND_GATEWAY, Ctx, IN_FLIGHT_RUN_WINDOW_MINUTES};
use crate::engram::{CONSOLIDATED_TOPIC_PREFIX, EngramReader};
use crate::repo_id::resolve_repo;
use crate::sessions::{count_backlog, count_backlog_global};
use crate::state_db::{StateDb, now_rfc3339, parse_utc_timestamp};
use crate::transcript::uri_to_path;

/// Backlog size from which SessionStart triggers auto-consolidation by default.
pub const BACKLOG_HINT_THRESHOLD: usize = 5;
pub const BACKLOG_WINDOW_DAYS: i64 = 7;
const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;
const HOOK_DB_TIMEOUT_MS: u64 = 500;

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

fn read_summary(path: &Path, max_tokens: usize, max_chars: usize) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let text = truncate_memory_summary(&redact_text(&raw), max_tokens, max_chars);
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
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

    let meta_key = StateDb::auto_trigger_meta_key(repo_id);
    let (last_consolidated_at, in_flight, last_auto_trigger_at) =
        match StateDb::open_readonly_with_timeout(
            &ctx.state_db_path(),
            std::time::Duration::from_millis(HOOK_DB_TIMEOUT_MS),
        ) {
            Ok(Some(db)) => {
                let last_run = db.last_finished_run(repo_id).ok().flatten().and_then(|r| r.finished_at);
                let in_flight = db
                    .has_active_workspace_lease(ctx.now, chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES))
                    .unwrap_or(false);
                let last_trigger = db.get_meta(&meta_key).ok().flatten();
                (last_run, in_flight, last_trigger)
            }
            Ok(None) => (None, false, None),
            Err(err) => {
                eprintln!("agy-memory hook: cannot read state.db for auto-consolidate: {err:#}");
                (None, false, None)
            }
        };

    let cfg = &ctx.auto_consolidate;
    // Cap durations to ~100 years so extreme env overrides can never overflow chrono::Duration.
    const MAX_HOURS_CAP: u64 = 100 * 365 * 24;
    const MAX_MINUTES_CAP: u64 = MAX_HOURS_CAP * 60;
    let cooldown = chrono::Duration::minutes(cfg.cooldown_minutes.min(MAX_MINUTES_CAP) as i64);
    let in_cooldown = last_auto_trigger_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .is_some_and(|ts| ctx.now.signed_duration_since(ts) < cooldown);

    let min_sessions = cfg.min_sessions.max(1);
    let max_age = chrono::Duration::hours(cfg.max_hours.min(MAX_HOURS_CAP) as i64);

    let threshold_reason = if !cfg.enabled || unconsolidated_count == 0 {
        None
    } else if unconsolidated_count >= min_sessions {
        Some(format!("backlog >= {min_sessions}"))
    } else {
        match last_consolidated_at.as_deref().and_then(parse_utc_timestamp) {
            None => Some(format!(">{}h since last run (never consolidated)", cfg.max_hours)),
            Some(last) if ctx.now.signed_duration_since(last) >= max_age => {
                Some(format!(">{}h since last run", cfg.max_hours))
            }
            Some(_) => None,
        }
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

    let cwd = payload_cwd(input);
    let repo = cwd.as_deref().map(resolve_repo);
    let repo_id = repo.as_ref().map(|r| r.repo_id.clone());
    let engram_project = repo.as_ref().map(|r| r.engram_project.clone());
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
    } else if is_gateway {
        count_backlog_global(ctx, current, BACKLOG_WINDOW_DAYS)
    } else {
        count_backlog(ctx, repo_id.as_deref(), current, BACKLOG_WINDOW_DAYS)
    };
    let auto_eval = evaluate_auto_consolidate(ctx, eval_scope, backlog, false);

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
                && let Err(err) = db.record_usage("file:global/memory_summary.md", "file", Some("global"), ctx.now)
            {
                eprintln!("agy-memory hook: failed to record global summary injection: {err:#}");
            }
            if project.is_some()
                && let Some(id) = repo_id.as_deref()
            {
                let key = format!("file:projects/{id}/memory_summary.md");
                if let Err(err) = db.record_usage(&key, "file", Some(id), ctx.now) {
                    eprintln!("agy-memory hook: failed to record project summary injection: {err:#}");
                }
            }
            if auto_eval.due {
                let meta_key = StateDb::auto_trigger_meta_key(eval_scope);
                if let Err(err) = db.set_meta(&meta_key, &now_rfc3339(ctx.now)) {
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

pub fn pre_tool_use(input: &Value) -> Value {
    match input.get("toolCall").and_then(engram_read_tool_of) {
        Some(_) => json!({ "decision": "allow" }),
        None => json!({}),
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

/// `file:<rel>` usage event for a path inside the memory root.
fn file_event(ctx: &Ctx, raw: &str) -> Option<UsageEvent> {
    let raw = raw.trim().trim_matches(['"', '\'']);
    let raw = raw.strip_prefix("file://").unwrap_or(raw);
    if raw.is_empty() || raw.contains('*') {
        return None;
    }
    let path = lexical(&ctx.expand(raw));
    let root = lexical(&ctx.memory_root);
    let rel = path.strip_prefix(&root).ok()?;
    let rel_str = rel.to_string_lossy().trim_matches('/').to_string();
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

fn split_command_segments(command: &str) -> Vec<&str> {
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
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b';' | b'\n' => {
                segments.push(&command[start..i]);
                i += 1;
                start = i;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                segments.push(&command[start..i]);
                i += 2;
                start = i;
            }
            b'|' => {
                segments.push(&command[start..i]);
                i += if bytes.get(i + 1) == Some(&b'|') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < command.len() {
        segments.push(&command[start..]);
    }
    segments
}

fn segment_is_content_reader(segment: &str) -> bool {
    for raw in segment.split_whitespace() {
        let tok = raw.trim_matches(['"', '\'', '(', ')']);
        if tok.is_empty() {
            continue;
        }
        // Skip leading shell environment assignments (`FOO=bar`).
        if let Some((name, _)) = tok.split_once('=')
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let base = tok.rsplit('/').next().unwrap_or(tok);
        return CONTENT_READ_COMMANDS.contains(&base);
    }
    false
}

/// Memory-root paths referenced by content-reading shell command segments.
fn command_paths(ctx: &Ctx, command: &str) -> Vec<String> {
    let root = ctx.memory_root.to_string_lossy().to_string();
    let root_name = ctx.memory_root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut prefixes = vec![root.clone()];
    if ctx.memory_root.parent() == Some(ctx.home.as_path()) {
        for home_alias in ["~", "$HOME", "${HOME}"] {
            prefixes.push(format!("{home_alias}/{root_name}"));
        }
    }
    let mut out = Vec::new();
    for seg in split_command_segments(command) {
        if !segment_is_content_reader(seg) {
            continue;
        }
        for token in seg.split(|c: char| c.is_whitespace() || "\"'`;|&()<>=,".contains(c)) {
            if prefixes.iter().any(|p| token == p || token.starts_with(&format!("{p}/"))) {
                out.push(token.to_string());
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
    match name.as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "read_resource" => {
            if let Some(path) = arg_str(args.as_ref(), &["Path", "AbsolutePath", "path", "file_path", "TargetFile", "File"]) {
                events.extend(file_event(ctx, &path));
            }
        }
        "run_command" => {
            if let Some(cmd) = arg_str(args.as_ref(), &["CommandLine", "command", "Command"]) {
                for token in command_paths(ctx, &cmd) {
                    events.extend(file_event(ctx, &token));
                }
            }
        }
        n if n == "mcp_agy-fast_fast_read_slices" || n.ends_with("fast_read_slices") => {
            if let Some(slices) = decode_json_array_arg(args.as_ref(), "slices") {
                for slice in slices {
                    if let Some(path) = arg_str(Some(&slice), &["path", "Path"]) {
                        events.extend(file_event(ctx, &path));
                    }
                }
            }
        }
        n if n == "mcp_agy-fast_fast_batch_search" || n.ends_with("fast_batch_search") => {
            if let Some(queries) = decode_json_array_arg(args.as_ref(), "queries") {
                for q in queries {
                    if let Some(path) = arg_str(Some(&q), &["path", "Path", "cwd", "Cwd"]) {
                        events.extend(file_event(ctx, &path));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(tool) = engram_read_tool_of(tool_call) {
        // For call_mcp_tool the real arguments are nested under `Arguments`.
        let inner = args
            .as_ref()
            .and_then(|a| a.get("Arguments").or_else(|| a.get("arguments")))
            .map(|v| match v {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                other => other.clone(),
            })
            .or_else(|| args.clone());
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
    let db = StateDb::open_with_timeout(&ctx.state_db_path(), std::time::Duration::from_millis(500))?;
    let engram_reader = events
        .iter()
        .any(|e| e.kind == "engram" && e.item_key.starts_with("engram:") && e.item_key[7..].chars().all(|c| c.is_ascii_digit()))
        .then(|| EngramReader::open(&ctx.engram_db_path()).ok().flatten())
        .flatten();
    for ev in &events {
        db.record_usage(&ev.item_key, ev.kind, ev.repo_id.as_deref(), ctx.now)?;
        // Multi-signal heat attribution: when a consolidated Engram observation is recalled,
        // credit its paired `topic:<topic_key>` so active rollout summaries avoid 30-day expiry.
        if ev.kind == "engram"
            && let Some(id_str) = ev.item_key.strip_prefix("engram:")
            && let Ok(obs_id) = id_str.parse::<i64>()
            && let Some(reader) = engram_reader.as_ref()
            && let Ok(Some(tk)) = reader.topic_key_for_id(obs_id)
            && let Some(rest) = tk.strip_prefix(CONSOLIDATED_TOPIC_PREFIX)
        {
            let scope = rest.split('/').next().filter(|s| !s.is_empty());
            let _ = db.record_usage(&format!("topic:{tk}"), "topic", scope, ctx.now);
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

    #[test]
    fn session_start_injects_truncated_summaries() {
        let tmp = TempDir::new().unwrap();
        let c = ctx(&tmp);
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let repo = resolve_repo(&work);
        fs::create_dir_all(c.global_dir()).unwrap();
        fs::create_dir_all(c.project_dir(&repo.repo_id)).unwrap();
        let long_global = format!("v1\n{}", "- global preference line that is long enough\n".repeat(400));
        fs::write(c.global_dir().join("memory_summary.md"), &long_global).unwrap();
        fs::write(
            c.project_dir(&repo.repo_id).join("memory_summary.md"),
            "v1\n- project fact ghp_abcdefghijklmnopqrstuvwxyz0123456789AB\n",
        )
        .unwrap();
        let input = json!({"cwd": work.display().to_string(), "conversationId": "cur"}).to_string();
        let out = run_hook_on_input(HookKind::SessionStart, &input, &c);
        let v: Value = serde_json::from_str(&out).unwrap();
        let msg = v["injectSteps"][0]["systemMessage"]["systemMessage"].as_str().unwrap();
        assert!(msg.starts_with("<agy-memory-context>"));
        assert!(msg.ends_with("</agy-memory-context>"));
        assert!(msg.contains(&repo.repo_id));
        assert!(msg.contains("## Global memory summary\nv1"));
        assert!(msg.contains("## Project memory summary\nv1"));
        assert!(msg.contains("- project fact"));
        assert!(!msg.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789AB"));
        assert!(msg.len() < DEFAULT_GLOBAL_MAX_CHARS + DEFAULT_PROJECT_MAX_CHARS + 1500, "len {}", msg.len());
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
        later.now = c.now + chrono::Duration::seconds(600);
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
        later.now = c.now + chrono::Duration::seconds(600);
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
        later.now = c.now + chrono::Duration::seconds(600);
        let repo = resolve_repo(Path::new(ws));

        // 1) Subagent (rootConversationId != conversationId) never receives memory summaries,
        //    never triggers auto-consolidation, and never writes usage/cooldown DB rows.
        fs::create_dir_all(later.global_dir()).unwrap();
        fs::create_dir_all(later.project_dir(&repo.repo_id)).unwrap();
        fs::write(later.global_dir().join("memory_summary.md"), "v1\n- Global pref\n").unwrap();
        fs::write(later.project_dir(&repo.repo_id).join("memory_summary.md"), "v1\n- Repo fact\n").unwrap();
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
        fs::write(c.global_dir().join("memory_summary.md"), "v1\n- Global pref\n").unwrap();
        fs::write(c.project_dir(&repo.repo_id).join("memory_summary.md"), "v1\n- Repo fact\n").unwrap();
        seed_sessions(&c, 6, &work.display().to_string());
        let mut later = c.clone();
        later.now = c.now + chrono::Duration::seconds(600);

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
        later.now = c.now + chrono::Duration::seconds(600);
        fs::create_dir_all(later.global_dir()).unwrap();
        fs::write(later.global_dir().join("memory_summary.md"), "v1\n- Global pref\n").unwrap();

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
}
