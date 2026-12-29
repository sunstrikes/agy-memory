//! OpenAI Codex CLI session adapter (`~/.codex/sessions/**/rollout-*.jsonl[.zst]`,
//! plus optional `~/.codex/archived_sessions/`).
//!
//! Aligned with `dsh-tui`'s `src/dsh-adapter/migrate/adapters/codex*.ts`, extended with:
//! - Native Zstandard `.jsonl.zst` decoding (for older compressed Codex rollouts).
//! - Extraction of `session_meta.payload.git.branch` and `session_meta.payload.git.repository_url`
//!   so deleted worktrees still recover their exact remote-based `repo_id`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::Value;

use crate::external_sessions::zstd_util::{read_bounded_jsonl_lines, read_head_text};
use crate::external_sessions::{
    DiscoveredExternalFile, ExternalSourceKind, MAX_EXTERNAL_ARTIFACT_BYTES,
    MAX_EXTERNAL_LINE_BYTES, ParsedExternalSession, QuickScanMeta,
    collect_path_hints_from_json_str, collect_path_hints_from_value, format_tool_call_summary,
    is_injected_text, make_external_conversation_id, normalize_title, sanitize_git_remote_url,
    secs_f64_to_rfc3339, unwrap_user_text,
};
use crate::transcript::{
    ASSISTANT_MAX_CHARS, CHECKPOINT_MAX_CHARS, EvidenceTier, MAX_ROLLOUT_BYTES, ParsedTranscript,
    TOOL_ERROR_MAX_CHARS, TOOL_OUTPUT_MAX_CHARS, TOOL_OUTPUT_MAX_LINES, TranscriptEntry,
    USER_MAX_CHARS, bound_sanitized_row, extract_checkout_branch, extract_git_branch,
    is_consolidation_title, is_consolidation_user_prompt, is_valid_branch_name, sanitize_and_clip,
    sanitize_and_clip_tool,
};

const MAX_WALK_DEPTH: usize = 5;
const HEAD_WINDOWS: [usize; 2] = [64 * 1024, 256 * 1024];

const CODEX_FRAME_PREFIXES: &[&str] = &[
    "<image name=",
    "</image>",
    "<turn_aborted>",
    "<user_shell_command>",
];

fn is_rollout_filename(name: &str) -> bool {
    name.starts_with("rollout-") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
}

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
            if name_str.starts_with('.') {
                continue;
            }
            walk_dir(&path, depth + 1, out);
        } else if ft.is_file() && is_rollout_filename(&name_str) {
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
                source_kind: ExternalSourceKind::Codex,
                path,
                mtime,
                size: meta.len(),
                active_lock: false,
            });
        }
    }
}

fn strip_rollout_ext(name: &str) -> &str {
    name.strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))
        .unwrap_or(name)
}

fn is_uuid_shape(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Extract stable rollout UUID from `rollout-<timestamp>-<uuid>.jsonl[.zst]`.
pub fn source_id_of(path: &Path) -> String {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown");
    let stem = strip_rollout_ext(fname);
    if stem.len() > 37 && stem.as_bytes()[stem.len() - 37] == b'-' {
        let candidate = &stem[stem.len() - 36..];
        if is_uuid_shape(candidate) {
            return candidate.to_ascii_lowercase();
        }
    }
    stem.to_string()
}

fn is_codex_frame(text: &str) -> bool {
    let head = text.trim_start();
    CODEX_FRAME_PREFIXES.iter().any(|p| head.starts_with(p))
}

fn extract_blocks_text(content: Option<&Value>, want_type: &str) -> String {
    let Some(arr) = content.and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let Some(obj) = block.as_object() else { continue };
        if obj.get("type").and_then(Value::as_str) == Some(want_type)
            && let Some(t) = obj.get("text").and_then(Value::as_str)
            && !t.is_empty()
        {
            parts.push(t.to_string());
        }
    }
    parts.join("\n\n")
}

fn extract_codex_user_prompt(content: Option<&Value>) -> String {
    let Some(arr) = content.and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let Some(obj) = block.as_object() else { continue };
        match obj.get("type").and_then(Value::as_str) {
            Some("input_image") => parts.push("[image]".to_string()),
            Some("input_text") => {
                if let Some(t) = obj.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                    && !is_codex_frame(t)
                    && !is_injected_text(t)
                {
                    parts.push(t.to_string());
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n").trim().to_string()
}

fn extract_codex_tool_output(output: Option<&Value>) -> (String, bool) {
    match output {
        Some(Value::Array(arr)) => {
            let mut parts = Vec::new();
            for block in arr {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("input_text") | Some("output_text") | Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    Some("input_image") | Some("image") => parts.push("[image]".to_string()),
                    _ => {}
                }
            }
            (parts.join("\n"), false)
        }
        Some(Value::Object(map)) => {
            let is_err = map
                .get("metadata")
                .and_then(|m| m.get("exit_code"))
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || map.get("is_error").and_then(Value::as_bool) == Some(true);
            let text = map
                .get("output")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| Value::Object(map.clone()).to_string());
            (text, is_err)
        }
        Some(Value::String(s)) => {
            if s.starts_with('{')
                && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s)
            {
                let is_err = map
                    .get("metadata")
                    .and_then(|m| m.get("exit_code"))
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 0)
                    || map.get("is_error").and_then(Value::as_bool) == Some(true);
                if let Some(out) = map.get("output").and_then(Value::as_str) {
                    return (out.to_string(), is_err);
                }
            }
            let is_err = s.lines().any(|l| {
                l.strip_prefix("Process exited with code ")
                    .and_then(|rest| rest.trim().parse::<i64>().ok())
                    .is_some_and(|code| code != 0)
            });
            (s.clone(), is_err)
        }
        _ => (String::new(), false),
    }
}

fn is_codex_subagent_meta(payload: &Value) -> bool {
    if payload.get("thread_source").and_then(Value::as_str) == Some("subagent") {
        return true;
    }
    if let Some(source) = payload.get("source") {
        if source.as_str() == Some("subagent") {
            return true;
        }
        if source.as_object().is_some_and(|m| m.contains_key("subagent")) {
            return true;
        }
    }
    false
}

struct CodexMetaFields {
    saw_meta: bool,
    cwd: Option<PathBuf>,
    git_branch: Option<String>,
    git_remote_url: Option<String>,
    created_at: Option<String>,
    subagent: bool,
}

fn apply_session_meta(meta: &mut CodexMetaFields, payload: &Value, record_ts: Option<&str>) {
    if meta.saw_meta {
        return;
    }
    meta.saw_meta = true;
    if let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
        && !cwd.trim().is_empty()
    {
        meta.cwd = Some(PathBuf::from(cwd.trim()));
    }
    if let Some(git) = payload.get("git").and_then(Value::as_object) {
        if let Some(branch) = git.get("branch").and_then(Value::as_str)
            && is_valid_branch_name(branch)
        {
            meta.git_branch = Some(branch.to_string());
        }
        if let Some(url) = git.get("repository_url").and_then(Value::as_str)
            && let Some(clean) = sanitize_git_remote_url(url)
        {
            meta.git_remote_url = Some(clean);
        }
    }
    meta.created_at = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| record_ts.map(str::to_string));
    meta.subagent = is_codex_subagent_meta(payload);
}

struct CodexHeadOutcome {
    meta: CodexMetaFields,
    first_prompt: Option<String>,
    saw_prompt: bool,
    is_consolidation: bool,
}

fn inspect_codex_head(raw: &str) -> CodexHeadOutcome {
    let mut out = CodexHeadOutcome {
        meta: CodexMetaFields {
            saw_meta: false,
            cwd: None,
            git_branch: None,
            git_remote_url: None,
            created_at: None,
            subagent: false,
        },
        first_prompt: None,
        saw_prompt: false,
        is_consolidation: false,
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else { continue };
        let Some(payload) = rec.get("payload") else { continue };
        let record_ts = rec
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match rec.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                apply_session_meta(&mut out.meta, payload, record_ts);
                if out.meta.subagent {
                    return out;
                }
            }
            Some("response_item") => {
                if out.meta.created_at.is_none()
                    && let Some(ts) = record_ts
                {
                    out.meta.created_at = Some(ts.to_string());
                }
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && payload.get("role").and_then(Value::as_str) == Some("user")
                {
                    let prompt = extract_codex_user_prompt(payload.get("content"));
                    if !prompt.is_empty() {
                        out.saw_prompt = true;
                        if out.first_prompt.is_none() {
                            let unwrapped = unwrap_user_text(&prompt);
                            if is_consolidation_user_prompt(&unwrapped) {
                                out.is_consolidation = true;
                            }
                            out.first_prompt = Some(unwrapped);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub fn quick_scan(path: &Path, mtime: f64, _size: u64) -> QuickScanMeta {
    let source_id = source_id_of(path);
    let conversation_id = make_external_conversation_id(ExternalSourceKind::Codex, &source_id);

    let mut result: Option<CodexHeadOutcome> = None;
    for window in HEAD_WINDOWS {
        let Ok(chunk) = read_head_text(path, window, window) else {
            return QuickScanMeta {
                source_kind: ExternalSourceKind::Codex,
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
        let inspected = inspect_codex_head(&chunk.text);
        let ready = inspected.meta.subagent || inspected.saw_prompt || chunk.whole;
        result = Some(inspected);
        if ready {
            break;
        }
    }
    let inspected = result.expect("HEAD_WINDOWS non-empty");
    let title = inspected.first_prompt.as_deref().and_then(normalize_title);
    let skip_reason = if inspected.meta.subagent {
        Some("subagent".to_string())
    } else if !inspected.saw_prompt {
        Some("no_prompt".to_string())
    } else if inspected.is_consolidation || title.as_deref().is_some_and(is_consolidation_title) {
        Some("consolidation_session".to_string())
    } else {
        None
    };

    QuickScanMeta {
        source_kind: ExternalSourceKind::Codex,
        source_id,
        conversation_id,
        cwd: inspected.meta.cwd,
        git_branch: inspected.meta.git_branch,
        git_remote_url: inspected.meta.git_remote_url,
        title,
        created_at: inspected
            .meta
            .created_at
            .or_else(|| secs_f64_to_rfc3339(mtime)),
        skip_reason,
    }
}

pub fn parse_full(path: &Path) -> Result<ParsedExternalSession> {
    let source_id = source_id_of(path);
    let conversation_id = make_external_conversation_id(ExternalSourceKind::Codex, &source_id);
    let bounded = read_bounded_jsonl_lines(path, MAX_ROLLOUT_BYTES, MAX_EXTERNAL_LINE_BYTES)?;

    let mut transcript = ParsedTranscript {
        line_count: bounded.total_lines,
        bad_lines: bounded.oversized_lines,
        ..ParsedTranscript::default()
    };
    let mut meta = CodexMetaFields {
        saw_meta: false,
        cwd: None,
        git_branch: None,
        git_remote_url: None,
        created_at: None,
        subagent: false,
    };
    let mut first_prompt: Option<String> = None;
    let mut is_consolidation = false;
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut step_index: i64 = 0;

    // Pull `session_meta` from captured head lines when file was tail-truncated.
    for line in &bounded.head_lines {
        let Ok(rec) = serde_json::from_str::<Value>(line) else { continue };
        let Some(payload) = rec.get("payload") else { continue };
        let record_ts = rec
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if rec.get("type").and_then(Value::as_str) == Some("session_meta") {
            apply_session_meta(&mut meta, payload, record_ts);
        }
    }

    for line in &bounded.lines {
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            transcript.bad_lines += 1;
            continue;
        };
        let Some(payload) = rec.get("payload") else { continue };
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

        match rec.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                apply_session_meta(&mut meta, payload, created_at.as_deref());
                continue;
            }
            Some("compacted") => {
                if let Some(msg) = payload.get("message").and_then(Value::as_str)
                    && !msg.trim().is_empty()
                {
                    let text = bound_sanitized_row(&format!(
                        "[compacted summary] {}",
                        sanitize_and_clip(msg, CHECKPOINT_MAX_CHARS)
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
            Some("response_item") => {}
            _ => continue,
        }

        match payload.get("type").and_then(Value::as_str) {
            Some("message") => match payload.get("role").and_then(Value::as_str) {
                Some("user") => {
                    let prompt = extract_codex_user_prompt(payload.get("content"));
                    let unwrapped = unwrap_user_text(&prompt);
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
                }
                Some("assistant") => {
                    let raw_text = extract_blocks_text(payload.get("content"), "output_text");
                    let text = bound_sanitized_row(&sanitize_and_clip(&raw_text, ASSISTANT_MAX_CHARS));
                    if !text.is_empty() {
                        step_index += 1;
                        transcript.entries.push(TranscriptEntry {
                            step_index,
                            tier: EvidenceTier::Final,
                            created_at,
                            text,
                        });
                    }
                }
                _ => {}
            },
            Some("agent_message") => {
                let raw_text = extract_blocks_text(payload.get("content"), "input_text");
                let text = bound_sanitized_row(&sanitize_and_clip(&raw_text, CHECKPOINT_MAX_CHARS));
                if !text.is_empty() {
                    step_index += 1;
                    transcript.entries.push(TranscriptEntry {
                        step_index,
                        tier: EvidenceTier::OtherAgent,
                        created_at,
                        text,
                    });
                }
            }
            Some("function_call") | Some("custom_tool_call") => {
                let call_id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                if !call_id.is_empty() {
                    call_names.insert(call_id.to_string(), name.to_string());
                }
                let args_val = payload.get("arguments");
                let args_str = args_val
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("input").and_then(Value::as_str));
                if let Some(s) = args_str {
                    collect_path_hints_from_json_str(s, &mut transcript.path_hints);
                    if let Some(b) = extract_checkout_branch(s) {
                        transcript.git_branch = Some(b);
                    }
                } else if let Some(v) = args_val {
                    collect_path_hints_from_value(v, &mut transcript.path_hints);
                }
                let summary = format_tool_call_summary(name, args_val, args_str);
                let text = bound_sanitized_row(&format!("Tool calls: {summary}"));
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
            Some("function_call_output") | Some("custom_tool_call_output") => {
                let call_id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = call_names.get(call_id).map(String::as_str).unwrap_or("tool");
                let (raw_out, is_err) = extract_codex_tool_output(payload.get("output"));
                if let Some(b) = extract_git_branch(&raw_out) {
                    transcript.git_branch = Some(b);
                }
                let clipped = if is_err {
                    sanitize_and_clip(&raw_out, TOOL_ERROR_MAX_CHARS)
                } else {
                    sanitize_and_clip_tool(&raw_out, TOOL_OUTPUT_MAX_LINES, TOOL_OUTPUT_MAX_CHARS)
                };
                let text = bound_sanitized_row(&format!("[{name}] {clipped}"));
                if !text.is_empty() {
                    step_index += 1;
                    transcript.entries.push(TranscriptEntry {
                        step_index,
                        tier: if is_err {
                            EvidenceTier::ToolError
                        } else {
                            EvidenceTier::Tool
                        },
                        created_at,
                        text,
                    });
                }
            }
            _ => {}
        }
    }

    if transcript.first_ts.is_none() {
        transcript.first_ts = meta.created_at.clone();
    }
    if transcript.git_branch.is_none() {
        transcript.git_branch = meta.git_branch.clone();
    }

    let title = first_prompt.as_deref().and_then(normalize_title);
    if title.as_deref().is_some_and(is_consolidation_title) {
        is_consolidation = true;
    }

    Ok(ParsedExternalSession {
        source_kind: ExternalSourceKind::Codex,
        source_id,
        conversation_id,
        cwd: meta.cwd,
        git_remote_url: meta.git_remote_url,
        title,
        is_subagent: meta.subagent,
        is_migrated_copy: false,
        is_consolidation,
        transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn codex_adapter_reads_plain_and_zst_recovers_git_meta_and_skips_subagents() {
        let tmp = TempDir::new().unwrap();
        let day_dir = tmp.path().join("2026/12/28");
        fs::create_dir_all(&day_dir).unwrap();

        let id_plain = "01a2bb4f-8c27-7db2-a362-8dafc667f9ba";
        let plain_path = day_dir.join(format!("rollout-2026-12-28T14-21-22-{id_plain}.jsonl"));
        let plain_body = concat!(
            r#"{"timestamp":"2026-12-28T14:21:22Z","type":"session_meta","payload":{"cwd":"/deleted/worktree","timestamp":"2026-12-28T14:21:22Z","git":{"branch":"feat/codex-import","repository_url":"https://github.com/org/demo.git"}}}"#, "\n",
            r#"{"timestamp":"2026-12-28T14:21:23Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>skip</environment_context>"},{"type":"input_text","text":"Optimize sparse kernel throughput"}]}}"#, "\n",
            r#"{"timestamp":"2026-12-28T14:21:25Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell","arguments":"{\"command\":\"cargo test\",\"path\":\"/repo/src/lib.rs\"}"}}"#, "\n",
            r#"{"timestamp":"2026-12-28T14:21:26Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"{\"output\":\"tests failed\",\"metadata\":{\"exit_code\":1}}"}}"#, "\n",
            r#"{"timestamp":"2026-12-28T14:21:30Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixed sparse kernel alignment."}]}}"#, "\n"
        );
        fs::write(&plain_path, plain_body).unwrap();

        let id_zst = "01a11abc-f5d4-7f71-9461-0f36e553c2d0";
        let zst_path = day_dir.join(format!("rollout-2026-10-08T16-59-23-{id_zst}.jsonl.zst"));
        let zst_body = concat!(
            r#"{"timestamp":"2026-10-08T16:59:23Z","type":"session_meta","payload":{"cwd":"/repo","timestamp":"2026-10-08T16:59:23Z","git":{"branch":"main"}}}"#, "\n",
            r#"{"timestamp":"2026-10-08T16:59:25Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Debug zstd rollout"}]}}"#, "\n",
            r#"{"timestamp":"2026-10-08T16:59:30Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Resolved zstd framing."}]}}"#, "\n"
        );
        fs::write(&zst_path, zstd::stream::encode_all(zst_body.as_bytes(), 1).unwrap()).unwrap();

        let id_sub = "01a11abc-0000-7000-8000-000000000001";
        let sub_path = day_dir.join(format!("rollout-2026-12-28T15-00-00-{id_sub}.jsonl"));
        fs::write(
            &sub_path,
            r#"{"timestamp":"2026-12-28T15:00:00Z","type":"session_meta","payload":{"cwd":"/repo","thread_source":"subagent"}}
{"timestamp":"2026-12-28T15:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"subagent task"}]}}
"#,
        )
        .unwrap();

        let files = discover_files(&[tmp.path().to_path_buf()]);
        assert_eq!(files.len(), 3);

        let scan_plain = quick_scan(&plain_path, 100.0, plain_body.len() as u64);
        assert_eq!(scan_plain.skip_reason, None);
        assert_eq!(scan_plain.conversation_id, format!("codex-{id_plain}"));
        assert_eq!(scan_plain.git_branch.as_deref(), Some("feat/codex-import"));
        assert_eq!(
            scan_plain.git_remote_url.as_deref(),
            Some("github.com/org/demo")
        );

        let scan_zst = quick_scan(&zst_path, 100.0, 200);
        assert_eq!(scan_zst.skip_reason, None);
        assert_eq!(scan_zst.title.as_deref(), Some("Debug zstd rollout"));

        let scan_sub = quick_scan(&sub_path, 100.0, 200);
        assert_eq!(scan_sub.skip_reason.as_deref(), Some("subagent"));

        let parsed = parse_full(&plain_path).unwrap();
        assert_eq!(parsed.transcript.user_turns, 1);
        assert!(parsed.transcript.entries.iter().any(|e| e.tier == EvidenceTier::ToolError));
        let rendered = crate::transcript::render_transcript(&parsed.transcript, 10_000);
        assert!(rendered.contains("Optimize sparse kernel throughput"));
        assert!(!rendered.contains("<environment_context>"));
        assert!(rendered.contains("Fixed sparse kernel alignment."));
    }
}
