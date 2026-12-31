//! Claude Code session adapter (`~/.claude/projects/<encoded-cwd>/<uuid>.jsonl`).
//!
//! Aligned with `dsh-tui`'s `src/dsh-adapter/migrate/adapters/claude-code*.ts`, with
//! improved hyphenated-directory resolution (never guessing a non-existent unmunged path
//! over real `record.cwd` or `path_hints`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::Value;

use crate::external_sessions::zstd_util::{read_bounded_jsonl_lines, read_head_text, read_tail_text};
use crate::external_sessions::{
    DiscoveredExternalFile, ExternalSourceKind, MAX_EXTERNAL_ARTIFACT_BYTES,
    MAX_EXTERNAL_LINE_BYTES, ParsedExternalSession, QuickScanMeta, collect_path_hints_from_value,
    format_tool_call_summary, is_injected_text, make_external_conversation_id, normalize_title,
    secs_f64_to_rfc3339, strip_system_reminders, unwrap_user_text,
};
use crate::transcript::{
    ASSISTANT_MAX_CHARS, CHECKPOINT_MAX_CHARS, EvidenceTier, MAX_ROLLOUT_BYTES, ParsedTranscript,
    TOOL_ERROR_MAX_CHARS, TOOL_OUTPUT_MAX_CHARS, TOOL_OUTPUT_MAX_LINES, TranscriptEntry,
    USER_MAX_CHARS, bound_sanitized_row, extract_checkout_branch, extract_git_branch,
    is_consolidation_title, is_consolidation_user_prompt, is_valid_branch_name, sanitize_and_clip,
    sanitize_and_clip_tool,
};

const SUBAGENT_DIR: &str = "subagents";
const MAX_WALK_DEPTH: usize = 3;
const HEAD_WINDOWS: [usize; 2] = [32 * 1024, 256 * 1024];
const TITLE_TAIL_BYTES: usize = 64 * 1024;

pub fn discover_files(roots: &[PathBuf]) -> Vec<DiscoveredExternalFile> {
    let mut out = Vec::new();
    for root in roots {
        walk_dir(root, 0, &mut out);
    }
    out
}

fn walk_dir(dir: &Path, depth: usize, out: &mut Vec<DiscoveredExternalFile>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() {
            if name_str == SUBAGENT_DIR || name_str.starts_with('.') {
                continue;
            }
            walk_dir(&path, depth + 1, out);
        } else if ft.is_file() && name_str.ends_with(".jsonl") {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() == 0 || meta.len() > MAX_EXTERNAL_ARTIFACT_BYTES {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            out.push(DiscoveredExternalFile {
                source_kind: ExternalSourceKind::ClaudeCode,
                path,
                mtime,
                size: meta.len(),
                active_lock: false,
            });
        }
    }
}

fn file_stem_of(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.strip_suffix(".jsonl").unwrap_or(s))
        .unwrap_or("unknown")
        .to_string()
}

/// Only accept an unmunged parent directory name if that exact path exists on disk.
/// (Claude Code replaces `/` with `-`, which is lossy for hyphenated directories like `feed-model`;
/// real `record.cwd` inside the JSONL is always authoritative.)
fn existing_unmunged_parent_cwd(path: &Path) -> Option<PathBuf> {
    let dir_name = path.parent()?.file_name()?.to_str()?;
    if !dir_name.starts_with('-') {
        return None;
    }
    let candidate = PathBuf::from(format!(
        "/{}",
        dir_name
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    ));
    candidate.is_dir().then_some(candidate)
}

fn extract_content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for block in arr {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            parts.push(t.to_string());
                        }
                    }
                    Some("image") => parts.push("[image]".to_string()),
                    _ => {}
                }
            }
            parts.join("\n\n")
        }
        _ => String::new(),
    }
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut parts = Vec::new();
            for block in arr {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    Some("image") => parts.push("[image]".to_string()),
                    _ => {}
                }
            }
            parts.join("\n")
        }
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn is_tool_result_line(content: &Value) -> bool {
    content.as_array().is_some_and(|arr| {
        arr.iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

fn is_command_echo(text: &str) -> bool {
    text.starts_with("<command-name>") || text.starts_with("<command-message>")
}

fn tag_body<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(&close).unwrap_or(rest.len());
    let body = rest[..end].trim();
    (!body.is_empty()).then_some(body)
}

fn command_prompt(text: &str) -> String {
    let name = tag_body(text, "command-name").unwrap_or("");
    let args = tag_body(text, "command-args").unwrap_or("");
    let joined = format!("{name} {args}").trim().to_string();
    if joined.is_empty() {
        text.to_string()
    } else {
        joined
    }
}

fn tail_custom_title(tail: &str) -> Option<String> {
    let mut title = None;
    for line in tail.lines() {
        if !line.contains("custom-title") {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
        if rec.get("type").and_then(Value::as_str) == Some("custom-title")
            && let Some(t) = rec.get("customTitle").and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            title = normalize_title(t);
        }
    }
    title
}

struct HeadScanOutcome {
    mismatched_session_id: bool,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    created_at: Option<String>,
    renamed_title: Option<String>,
    legacy_title: Option<String>,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    saw_human_prompt: bool,
    is_consolidation: bool,
}

fn inspect_claude_head(raw: &str, file_stem: &str) -> HeadScanOutcome {
    let mut out = HeadScanOutcome {
        mismatched_session_id: false,
        cwd: None,
        git_branch: None,
        created_at: None,
        renamed_title: None,
        legacy_title: None,
        ai_title: None,
        first_prompt: None,
        saw_human_prompt: false,
        is_consolidation: false,
    };
    let mut owner_seen = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else { continue };
        if !owner_seen
            && let Some(sid) = rec.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            owner_seen = true;
            if sid != file_stem {
                out.mismatched_session_id = true;
                return out;
            }
        }
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        match rtype {
            "custom-title" => {
                if let Some(t) = rec.get("customTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    out.renamed_title = normalize_title(t);
                }
            }
            "summary" => {
                if let Some(t) = rec.get("summary").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    out.legacy_title = normalize_title(t);
                }
            }
            "ai-title" => {
                if out.ai_title.is_none()
                    && let Some(t) = rec.get("aiTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    out.ai_title = normalize_title(t);
                }
            }
            "user" | "assistant" => {
                if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(cwd) = rec.get("cwd").and_then(Value::as_str)
                    && !cwd.trim().is_empty()
                {
                    out.cwd = Some(PathBuf::from(cwd.trim()));
                }
                if let Some(branch) = rec.get("gitBranch").and_then(Value::as_str)
                    && is_valid_branch_name(branch)
                {
                    out.git_branch = Some(branch.to_string());
                }
                if out.created_at.is_none()
                    && let Some(ts) = rec.get("timestamp").and_then(Value::as_str)
                    && !ts.trim().is_empty()
                {
                    out.created_at = Some(ts.trim().to_string());
                }
                if rtype == "user"
                    && let Some(msg) = rec.get("message")
                    && let Some(content) = msg.get("content")
                {
                    if is_tool_result_line(content)
                        || rec.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
                        || rec.get("isMeta").and_then(Value::as_bool) == Some(true)
                    {
                        continue;
                    }
                    let raw_text = extract_content_text(content);
                    let cleaned = strip_system_reminders(&raw_text);
                    if cleaned.is_empty() {
                        continue;
                    }
                    if is_command_echo(&cleaned) {
                        let cmd = command_prompt(&cleaned);
                        if is_consolidation_user_prompt(&cmd) {
                            out.is_consolidation = true;
                        }
                        continue;
                    }
                    if is_injected_text(&cleaned) {
                        continue;
                    }
                    out.saw_human_prompt = true;
                    if out.first_prompt.is_none() {
                        if is_consolidation_user_prompt(&cleaned) {
                            out.is_consolidation = true;
                        }
                        out.first_prompt = Some(cleaned);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub fn quick_scan(path: &Path, mtime: f64, size: u64, _home: &Path) -> QuickScanMeta {
    let source_id = file_stem_of(path);
    let conversation_id = make_external_conversation_id(ExternalSourceKind::ClaudeCode, &source_id);

    let mut outcome: Option<(HeadScanOutcome, bool)> = None;
    for window in HEAD_WINDOWS {
        let Ok(chunk) = read_head_text(path, window, window) else {
            return QuickScanMeta {
                source_kind: ExternalSourceKind::ClaudeCode,
                source_id,
                conversation_id,
                cwd: None,
                git_branch: None,
                git_remote_url: None,
                title: None,
                created_at: secs_f64_to_rfc3339(mtime),
                skip_reason: Some("unreadable".to_string()),
            };
        };
        let inspected = inspect_claude_head(&chunk.text, &source_id);
        let ready = inspected.mismatched_session_id || inspected.saw_human_prompt || chunk.whole;
        outcome = Some((inspected, chunk.whole));
        if ready {
            break;
        }
    }

    let (inspected, whole) = outcome.expect("HEAD_WINDOWS non-empty");
    if inspected.mismatched_session_id {
        return QuickScanMeta {
            source_kind: ExternalSourceKind::ClaudeCode,
            source_id,
            conversation_id,
            cwd: None,
            git_branch: None,
            git_remote_url: None,
            title: None,
            created_at: secs_f64_to_rfc3339(mtime),
            skip_reason: Some("mismatched_session_id".to_string()),
        };
    }

    let tail_title = if !whole && size > HEAD_WINDOWS[0] as u64 {
        read_tail_text(path, TITLE_TAIL_BYTES, TITLE_TAIL_BYTES)
            .ok()
            .and_then(|t| tail_custom_title(&t))
    } else {
        None
    };

    let explicit_title = tail_title
        .or(inspected.renamed_title)
        .or(inspected.legacy_title)
        .or(inspected.ai_title);
    let title = explicit_title.clone().or_else(|| {
        inspected
            .first_prompt
            .as_deref()
            .and_then(|p| normalize_title(&unwrap_user_text(p)))
    });

    let skip_reason = if !inspected.saw_human_prompt {
        Some("no_prompt".to_string())
    } else if inspected.is_consolidation
        || title.as_deref().is_some_and(is_consolidation_title)
    {
        Some("consolidation_session".to_string())
    } else {
        None
    };

    let cwd = inspected.cwd.or_else(|| existing_unmunged_parent_cwd(path));
    QuickScanMeta {
        source_kind: ExternalSourceKind::ClaudeCode,
        source_id,
        conversation_id,
        cwd,
        git_branch: inspected.git_branch,
        git_remote_url: None,
        title,
        created_at: inspected.created_at.or_else(|| secs_f64_to_rfc3339(mtime)),
        skip_reason,
    }
}

pub fn parse_full(path: &Path) -> Result<ParsedExternalSession> {
    let source_id = file_stem_of(path);
    let conversation_id = make_external_conversation_id(ExternalSourceKind::ClaudeCode, &source_id);
    let bounded = read_bounded_jsonl_lines(path, MAX_ROLLOUT_BYTES, MAX_EXTERNAL_LINE_BYTES)?;

    let mut transcript = ParsedTranscript {
        line_count: bounded.total_lines,
        bad_lines: bounded.oversized_lines,
        ..ParsedTranscript::default()
    };
    let mut cwd: Option<PathBuf> = None;
    let mut renamed_title: Option<String> = None;
    let mut legacy_title: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut owner_seen = false;
    let mut mismatched_owner = false;
    let mut is_consolidation = false;
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut last_tool_sig: Option<(String, String)> = None;
    let mut step_index: i64 = 0;

    // Extract head metadata first when file was tail-truncated.
    for line in &bounded.head_lines {
        let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
        if !owner_seen
            && let Some(sid) = rec.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            owner_seen = true;
            if sid != source_id {
                mismatched_owner = true;
            }
        }
        if cwd.is_none()
            && let Some(c) = rec.get("cwd").and_then(Value::as_str)
            && !c.trim().is_empty()
        {
            cwd = Some(PathBuf::from(c.trim()));
        }
        if transcript.first_ts.is_none()
            && let Some(ts) = rec.get("timestamp").and_then(Value::as_str)
            && !ts.trim().is_empty()
        {
            transcript.first_ts = Some(ts.trim().to_string());
        }
        if transcript.git_branch.is_none()
            && let Some(b) = rec.get("gitBranch").and_then(Value::as_str)
            && is_valid_branch_name(b)
        {
            transcript.git_branch = Some(b.to_string());
        }
    }

    for line in &bounded.lines {
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            transcript.bad_lines += 1;
            continue;
        };
        if !owner_seen
            && let Some(sid) = rec.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            owner_seen = true;
            if sid != source_id {
                mismatched_owner = true;
            }
        }
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        match rtype {
            "custom-title" => {
                if let Some(t) = rec.get("customTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    renamed_title = normalize_title(t);
                }
                continue;
            }
            "summary" => {
                if let Some(t) = rec.get("summary").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    legacy_title = normalize_title(t);
                }
                continue;
            }
            "ai-title" => {
                if ai_title.is_none()
                    && let Some(t) = rec.get("aiTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    ai_title = normalize_title(t);
                }
                continue;
            }
            "user" | "assistant" => {}
            _ => continue,
        }
        if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(msg) = rec.get("message") else { continue };
        if let Some(c) = rec.get("cwd").and_then(Value::as_str)
            && !c.trim().is_empty()
        {
            cwd = Some(PathBuf::from(c.trim()));
        }
        if let Some(b) = rec.get("gitBranch").and_then(Value::as_str)
            && is_valid_branch_name(b)
        {
            transcript.git_branch = Some(b.to_string());
        }
        let created_at = rec
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ts) = &created_at {
            if transcript.first_ts.is_none() {
                transcript.first_ts = Some(ts.clone());
            }
            transcript.last_ts = Some(ts.clone());
        }

        if rtype == "user" {
            let Some(content) = msg.get("content") else { continue };
            if is_tool_result_line(content) {
                last_tool_sig = None;
                if let Some(arr) = content.as_array() {
                    for block in arr {
                        let Some(obj) = block.as_object() else { continue };
                        if obj.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        let call_id = obj
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let is_err = obj.get("is_error").and_then(Value::as_bool) == Some(true);
                        let raw_out = extract_tool_result_text(obj.get("content"));
                        if let Some(b) = extract_git_branch(&raw_out) {
                            transcript.git_branch = Some(b);
                        }
                        let tool_name = tool_names
                            .get(call_id)
                            .map(String::as_str)
                            .unwrap_or("tool");
                        let clipped = if is_err {
                            sanitize_and_clip(&raw_out, TOOL_ERROR_MAX_CHARS)
                        } else {
                            sanitize_and_clip_tool(&raw_out, TOOL_OUTPUT_MAX_LINES, TOOL_OUTPUT_MAX_CHARS)
                        };
                        let text = bound_sanitized_row(&format!("[{tool_name}] {clipped}"));
                        if !text.is_empty() {
                            step_index += 1;
                            transcript.entries.push(TranscriptEntry {
                                step_index,
                                tier: if is_err {
                                    EvidenceTier::ToolError
                                } else {
                                    EvidenceTier::Tool
                                },
                                created_at: created_at.clone(),
                                text,
                            });
                        }
                    }
                }
                continue;
            }

            if rec.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
                let raw_text = extract_content_text(content);
                let cleaned = strip_system_reminders(&raw_text);
                if !cleaned.is_empty() {
                    let text = bound_sanitized_row(&format!(
                        "[compacted summary] {}",
                        sanitize_and_clip(&cleaned, CHECKPOINT_MAX_CHARS)
                    ));
                    if !text.is_empty() {
                        step_index += 1;
                        transcript.entries.push(TranscriptEntry {
                            step_index,
                            tier: EvidenceTier::Commentary,
                            created_at,
                            text,
                        });
                    }
                }
                continue;
            }

            let raw_text = extract_content_text(content);
            let cleaned = strip_system_reminders(&raw_text);
            if rec.get("isMeta").and_then(Value::as_bool) == Some(true) {
                if !cleaned.is_empty() && !is_injected_text(&raw_text) {
                    let text = bound_sanitized_row(&sanitize_and_clip(&cleaned, CHECKPOINT_MAX_CHARS));
                    if !text.is_empty() {
                        step_index += 1;
                        transcript.entries.push(TranscriptEntry {
                            step_index,
                            tier: EvidenceTier::Commentary,
                            created_at,
                            text,
                        });
                    }
                }
                continue;
            }

            if cleaned.is_empty() {
                continue;
            }
            if is_command_echo(&cleaned) {
                let cmd = command_prompt(&cleaned);
                if is_consolidation_user_prompt(&cmd) {
                    is_consolidation = true;
                }
                continue;
            }
            if is_injected_text(&cleaned) {
                continue;
            }
            let unwrapped = unwrap_user_text(&cleaned);
            if unwrapped.is_empty() {
                continue;
            }
            if first_prompt.is_none() {
                if is_consolidation_user_prompt(&unwrapped) {
                    is_consolidation = true;
                }
                first_prompt = Some(unwrapped.clone());
            }
            let text = bound_sanitized_row(&sanitize_and_clip(&unwrapped, USER_MAX_CHARS));
            if !text.is_empty() {
                transcript.user_turns += 1;
                step_index += 1;
                transcript.entries.push(TranscriptEntry {
                    step_index,
                    tier: EvidenceTier::Human,
                    created_at,
                    text,
                });
            }
            continue;
        }

        // Assistant turn
        let Some(content) = msg.get("content") else { continue };
        let mut texts: Vec<String> = Vec::new();
        let mut tool_summaries: Vec<String> = Vec::new();
        if let Some(s) = content.as_str() {
            if !s.trim().is_empty() {
                texts.push(s.to_string());
            }
        } else if let Some(arr) = content.as_array() {
            for block in arr {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            texts.push(t.to_string());
                        }
                    }
                    Some("tool_use") => {
                        let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = obj.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = obj.get("input");
                        let sig = (
                            id.to_string(),
                            input.map(Value::to_string).unwrap_or_default(),
                        );
                        if !id.is_empty() && last_tool_sig.as_ref() == Some(&sig) {
                            continue;
                        }
                        if !id.is_empty() {
                            tool_names.insert(id.to_string(), name.to_string());
                            last_tool_sig = Some(sig);
                        }
                        if let Some(inp) = input {
                            collect_path_hints_from_value(inp, &mut transcript.path_hints);
                            if let Some(cmd) = inp.get("command").and_then(Value::as_str)
                                && let Some(b) = extract_checkout_branch(cmd)
                            {
                                transcript.git_branch = Some(b);
                            }
                        }
                        tool_summaries.push(format_tool_call_summary(name, input, None));
                    }
                    _ => {}
                }
            }
        }

        if !texts.is_empty() {
            let joined = texts.join("\n\n");
            let text = bound_sanitized_row(&sanitize_and_clip(&joined, ASSISTANT_MAX_CHARS));
            if !text.is_empty() {
                step_index += 1;
                transcript.entries.push(TranscriptEntry {
                    step_index,
                    tier: if tool_summaries.is_empty() {
                        EvidenceTier::Final
                    } else {
                        EvidenceTier::Commentary
                    },
                    created_at: created_at.clone(),
                    text,
                });
            }
        }
        if !tool_summaries.is_empty() {
            let text = bound_sanitized_row(&format!("Tool calls: {}", tool_summaries.join("; ")));
            if !text.is_empty() {
                step_index += 1;
                transcript.entries.push(TranscriptEntry {
                    step_index,
                    tier: EvidenceTier::Commentary,
                    created_at,
                    text,
                });
            }
        }
    }

    if mismatched_owner {
        transcript.user_turns = 0;
        transcript.entries.clear();
    }

    let title = renamed_title
        .or(legacy_title)
        .or(ai_title)
        .or_else(|| first_prompt.as_deref().and_then(normalize_title));
    if title.as_deref().is_some_and(is_consolidation_title) {
        is_consolidation = true;
    }

    let cwd = cwd.or_else(|| existing_unmunged_parent_cwd(path));
    Ok(ParsedExternalSession {
        source_kind: ExternalSourceKind::ClaudeCode,
        source_id,
        conversation_id,
        cwd,
        git_remote_url: None,
        title,
        is_subagent: mismatched_owner,
        is_migrated_copy: false,
        is_consolidation,
        transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn claude_adapter_discovers_scans_parses_and_filters_sidechains_and_injections() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("-root-code-demo");
        let sub = proj.join("subagents");
        fs::create_dir_all(&sub).unwrap();

        let id = "11111111-2222-3333-4444-555555555555";
        let main_path = proj.join(format!("{id}.jsonl"));
        let mut f = fs::File::create(&main_path).unwrap();
        writeln!(
            f,
            r#"{{"type":"user","sessionId":"{id}","cwd":"/tmp/demo","gitBranch":"feat/import","timestamp":"2026-12-20T10:00:00Z","message":{{"role":"user","content":"<system-reminder>ignore me</system-reminder>Please fix Cargo.toml"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","sessionId":"{id}","isSidechain":true,"timestamp":"2026-12-20T10:00:01Z","message":{{"role":"user","content":"sidechain noise"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","sessionId":"{id}","timestamp":"2026-12-20T10:00:05Z","message":{{"role":"assistant","content":[{{"type":"text","text":"Checking Cargo.toml"}},{{"type":"tool_use","id":"tu1","name":"Read","input":{{"file_path":"/repo/Cargo.toml"}}}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","sessionId":"{id}","timestamp":"2026-12-20T10:00:06Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu1","content":"api_key=sk-proj-abcdefghijklmnopqrstuvwxyz1234567890","is_error":false}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","sessionId":"{id}","timestamp":"2026-12-20T10:00:10Z","message":{{"role":"assistant","content":[{{"type":"text","text":"Fixed Cargo.toml successfully."}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"custom-title","customTitle":"Fix Cargo build"}}"#
        )
        .unwrap();
        drop(f);

        // Subagent file inside subagents/ must never be discovered.
        fs::write(
            sub.join("sub.jsonl"),
            r#"{"type":"user","sessionId":"sub","message":{"role":"user","content":"hi"}}"#,
        )
        .unwrap();

        let files = discover_files(&[tmp.path().to_path_buf()]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, main_path);

        let scanned = quick_scan(&main_path, files[0].mtime, files[0].size, tmp.path());
        assert_eq!(scanned.skip_reason, None);
        assert_eq!(scanned.title.as_deref(), Some("Fix Cargo build"));
        assert_eq!(scanned.git_branch.as_deref(), Some("feat/import"));
        assert_eq!(scanned.cwd.as_deref(), Some(Path::new("/tmp/demo")));
        assert_eq!(scanned.conversation_id, format!("claude-{id}"));

        let parsed = parse_full(&main_path).unwrap();
        assert_eq!(parsed.transcript.user_turns, 1);
        assert_eq!(parsed.transcript.git_branch.as_deref(), Some("feat/import"));
        assert!(parsed.transcript.path_hints.contains(&PathBuf::from("/repo/Cargo.toml")));
        let rendered = crate::transcript::render_transcript(&parsed.transcript, 10_000);
        assert!(rendered.contains("Please fix Cargo.toml"));
        assert!(!rendered.contains("ignore me"));
        assert!(!rendered.contains("sidechain noise"));
        assert!(!rendered.contains("sk-proj-"));
        assert!(rendered.contains("Fixed Cargo.toml successfully."));
    }
}
