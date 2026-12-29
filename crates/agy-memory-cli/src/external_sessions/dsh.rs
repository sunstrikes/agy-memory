//! DeepSeek Harness (`dsh` / `dsh-tui`) native session adapter.
//!
//! Layout: `~/.dsh/sessions/--<encoded-cwd>--/<session-id>/session.{v4.,}jsonl{.zstd,}`
//! (concatenated multi-frame Zstandard JSONL or plaintext JSONL), plus sibling `session.lock`.
//!
//! Aligned with `dsh-tui`'s `src/dsh-adapter/sessions/{header,frames,digest}.ts` and
//! `src/dsh-adapter/migrate/sessionize.ts`:
//! - Automatically skips subagent sessions (`origin == "subagent"`).
//! - Automatically detects and skips sessions migrated into DSH by `dsh-tui migrate`
//!   (`dsh-tui-migrate` system head or `provider: "migrated:<agentId>"`) so original
//!   Claude Code / Codex sessions are never extracted twice.
//! - Probes sibling `session.lock` with a non-blocking shared OS lock to detect live writers.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::Value;

use crate::external_sessions::zstd_util::{read_bounded_jsonl_lines, read_head_text, read_tail_text};
use crate::external_sessions::{
    DiscoveredExternalFile, ExternalSourceKind, MAX_EXTERNAL_ARTIFACT_BYTES,
    MAX_EXTERNAL_LINE_BYTES, ParsedExternalSession, QuickScanMeta,
    collect_path_hints_from_json_str, collect_path_hints_from_value, format_tool_call_summary,
    is_injected_text, make_external_conversation_id, millis_to_rfc3339, normalize_title,
    secs_f64_to_rfc3339, unwrap_user_text,
};
use crate::transcript::{
    ASSISTANT_MAX_CHARS, CHECKPOINT_MAX_CHARS, EvidenceTier, MAX_ROLLOUT_BYTES, ParsedTranscript,
    TOOL_ERROR_MAX_CHARS, TOOL_OUTPUT_MAX_CHARS, TOOL_OUTPUT_MAX_LINES, TranscriptEntry,
    USER_MAX_CHARS, bound_sanitized_row, extract_checkout_branch, extract_git_branch,
    is_consolidation_title, is_consolidation_user_prompt, sanitize_and_clip,
    sanitize_and_clip_tool,
};

const HEAD_RAW_BYTES: usize = 64 * 1024;
const HEAD_DECODED_BYTES: usize = 256 * 1024;
const TAIL_RAW_BYTES: usize = 128 * 1024;
const TAIL_DECODED_BYTES: usize = 256 * 1024;

/// Preference order when multiple session log files exist inside one DSH session directory.
const SESSION_FILENAMES: &[&str] = &[
    "session.v4.jsonl.zstd",
    "session.v4.jsonl",
    "session.jsonl.zstd",
    "session.jsonl",
];

/// Probe whether a sibling `session.lock` is actively held by an exclusive writer.
pub fn is_session_lock_held(session_file: &Path) -> bool {
    let Some(dir) = session_file.parent() else {
        return false;
    };
    let lock_path = dir.join("session.lock");
    if !fs::symlink_metadata(&lock_path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

pub fn discover_files(roots: &[PathBuf]) -> Vec<DiscoveredExternalFile> {
    discover_files_with_lock_cutoff(roots, None)
}

/// Like [`discover_files`], but skips probing sibling `session.lock` on files older than
/// `min_lock_probe_mtime` so historical scans avoid hundreds of redundant `open` + `flock` calls.
pub fn discover_files_with_lock_cutoff(
    roots: &[PathBuf],
    min_lock_probe_mtime: Option<f64>,
) -> Vec<DiscoveredExternalFile> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(workspaces) = fs::read_dir(root) else { continue };
        for ws_entry in workspaces.flatten() {
            let Ok(ws_ft) = ws_entry.file_type() else { continue };
            if !ws_ft.is_dir() {
                continue;
            }
            let ws_name = ws_entry.file_name();
            if ws_name.to_string_lossy().starts_with('.') {
                continue;
            }
            // Handle both `<root>/<encoded-cwd>/<session-id>/session.*` and direct `<root>/<session-id>/session.*`.
            if let Some(file) = pick_session_file_in_dir(&ws_entry.path(), min_lock_probe_mtime) {
                out.push(file);
                continue;
            }
            let Ok(sessions) = fs::read_dir(ws_entry.path()) else { continue };
            for sess_entry in sessions.flatten() {
                let Ok(s_ft) = sess_entry.file_type() else { continue };
                if !s_ft.is_dir() {
                    continue;
                }
                if let Some(file) = pick_session_file_in_dir(&sess_entry.path(), min_lock_probe_mtime) {
                    out.push(file);
                }
            }
        }
    }
    out
}

fn pick_session_file_in_dir(
    dir: &Path,
    min_lock_probe_mtime: Option<f64>,
) -> Option<DiscoveredExternalFile> {
    for &fname in SESSION_FILENAMES {
        let candidate = dir.join(fname);
        let Ok(meta) = fs::symlink_metadata(&candidate) else { continue };
        if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_EXTERNAL_ARTIFACT_BYTES {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let active_lock = if min_lock_probe_mtime.is_some_and(|cut| mtime < cut) {
            false
        } else {
            is_session_lock_held(&candidate)
        };
        return Some(DiscoveredExternalFile {
            source_kind: ExternalSourceKind::Dsh,
            path: candidate,
            mtime,
            size: meta.len(),
            active_lock,
        });
    }
    None
}

fn fallback_session_id_from_path(path: &Path) -> String {
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn extract_dsh_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(arr)) => {
            let mut parts = Vec::new();
            for block in arr {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            parts.push(t.trim().to_string());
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

fn is_human_source(source: Option<&Value>) -> bool {
    match source {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.get("kind").and_then(Value::as_str) == Some("user"),
        _ => false,
    }
}

fn is_migrated_marker(line: &Value) -> bool {
    let ltype = line.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(data) = line.get("data") else { return false };
    match ltype {
        "system/message" => {
            if let Some(msg) = data.get("message") {
                if msg.get("source").and_then(Value::as_str) == Some("dsh-tui-migrate") {
                    return true;
                }
                if msg
                    .get("source")
                    .and_then(|s| s.get("kind").or_else(|| s.get("name")).or_else(|| s.get("id")))
                    .and_then(Value::as_str)
                    == Some("dsh-tui-migrate")
                {
                    return true;
                }
            }
            false
        }
        "assistant/message" => data
            .get("message")
            .and_then(|m| m.get("source"))
            .and_then(|s| s.get("provider"))
            .and_then(Value::as_str)
            .is_some_and(|p| p.starts_with("migrated:")),
        "compaction/summary" => data
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|p| p.starts_with("migrated:")),
        _ => false,
    }
}

fn event_timestamp(line: &Value) -> Option<String> {
    if let Some(ms) = line.get("time").and_then(Value::as_i64) {
        return millis_to_rfc3339(ms);
    }
    if let Some(f) = line.get("time").and_then(Value::as_f64) {
        return millis_to_rfc3339(f as i64);
    }
    line.get("timestamp")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_title_from_event(line: &Value) -> Option<String> {
    if line.get("type").and_then(Value::as_str) != Some("session/title") {
        return None;
    }
    let title = line
        .get("data")
        .and_then(|d| d.get("title"))
        .and_then(Value::as_str)?;
    normalize_title(title)
}

fn extract_human_prompt_from_event(line: &Value) -> Option<String> {
    let ltype = line.get("type").and_then(Value::as_str)?;
    let data = line.get("data")?.as_object()?;
    if ltype == "user/message" {
        if !is_human_source(data.get("source")) {
            return None;
        }
        let text = extract_dsh_content_text(data.get("content"));
        let unwrapped = unwrap_user_text(&text);
        return (!unwrapped.is_empty() && !is_injected_text(&unwrapped)).then_some(unwrapped);
    }
    if ltype == "agent/inbox/spliced"
        && let Some(inserted) = data.get("inserted").and_then(Value::as_array)
    {
        for msg in inserted {
            let Some(m) = msg.as_object() else { continue };
            if m.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if !is_human_source(m.get("source")) {
                continue;
            }
            let text = extract_dsh_content_text(m.get("content"));
            let unwrapped = unwrap_user_text(&text);
            if !unwrapped.is_empty() && !is_injected_text(&unwrapped) {
                return Some(unwrapped);
            }
        }
    }
    None
}

struct DshHeader {
    id: Option<String>,
    cwd: Option<PathBuf>,
    created_at: Option<String>,
    is_subagent: bool,
}

fn parse_dsh_header(line: &Value) -> Option<DshHeader> {
    if line.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    // Both v3 (`{type:"session", id, cwd, ...}`) and nested `data` formats are tolerated.
    let obj = line
        .get("data")
        .and_then(Value::as_object)
        .or_else(|| line.as_object())?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let created_at = obj
        .get("createdAt")
        .and_then(Value::as_i64)
        .and_then(millis_to_rfc3339)
        .or_else(|| {
            obj.get("createdAt")
                .and_then(Value::as_f64)
                .and_then(|f| millis_to_rfc3339(f as i64))
        });
    let origin = obj.get("origin").and_then(Value::as_str).unwrap_or("");
    let is_subagent = origin == "subagent";
    Some(DshHeader { id, cwd, created_at, is_subagent })
}

pub fn quick_scan(path: &Path, mtime: f64, _size: u64) -> QuickScanMeta {
    let fallback_id = fallback_session_id_from_path(path);
    let Ok(head) = read_head_text(path, HEAD_RAW_BYTES, HEAD_DECODED_BYTES) else {
        return QuickScanMeta {
            source_kind: ExternalSourceKind::Dsh,
            source_id: fallback_id.clone(),
            conversation_id: make_external_conversation_id(ExternalSourceKind::Dsh, &fallback_id),
            cwd: None,
            git_branch: None,
            git_remote_url: None,
            title: None,
            created_at: secs_f64_to_rfc3339(mtime),
            skip_reason: Some("unreadable".to_string()),
        };
    };

    let mut source_id = fallback_id;
    let mut cwd: Option<PathBuf> = None;
    let mut created_at: Option<String> = None;
    let mut is_subagent = false;
    let mut is_migrated = false;
    let mut head_title: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut is_consolidation = false;

    for raw_line in head.text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(line) = serde_json::from_str::<Value>(trimmed) else { continue };
        if let Some(hdr) = parse_dsh_header(&line) {
            if let Some(id) = hdr.id {
                source_id = id;
            }
            if hdr.cwd.is_some() {
                cwd = hdr.cwd;
            }
            if hdr.created_at.is_some() {
                created_at = hdr.created_at;
            }
            is_subagent = hdr.is_subagent;
            continue;
        }
        if is_migrated_marker(&line) {
            is_migrated = true;
        }
        if let Some(t) = extract_title_from_event(&line) {
            head_title = Some(t);
        }
        if first_prompt.is_none()
            && let Some(p) = extract_human_prompt_from_event(&line)
        {
            if is_consolidation_user_prompt(&p) {
                is_consolidation = true;
            }
            first_prompt = Some(p);
        }
    }

    let mut tail_title: Option<String> = None;
    if !head.whole
        && !is_subagent
        && !is_migrated
        && let Ok(tail_text) = read_tail_text(path, TAIL_RAW_BYTES, TAIL_DECODED_BYTES)
    {
        for raw_line in tail_text.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(line) = serde_json::from_str::<Value>(trimmed) else { continue };
            if is_migrated_marker(&line) {
                is_migrated = true;
            }
            if let Some(t) = extract_title_from_event(&line) {
                tail_title = Some(t);
            }
        }
    }

    let title = tail_title
        .or(head_title)
        .or_else(|| first_prompt.as_deref().and_then(normalize_title));
    if title.as_deref().is_some_and(is_consolidation_title) {
        is_consolidation = true;
    }

    let has_prompt = first_prompt.is_some() || !head.whole;
    let skip_reason = if is_subagent {
        Some("subagent".to_string())
    } else if is_migrated {
        Some("migrated_copy".to_string())
    } else if !has_prompt {
        Some("no_prompt".to_string())
    } else if is_consolidation {
        Some("consolidation_session".to_string())
    } else {
        None
    };

    let conversation_id = make_external_conversation_id(ExternalSourceKind::Dsh, &source_id);
    QuickScanMeta {
        source_kind: ExternalSourceKind::Dsh,
        source_id,
        conversation_id,
        cwd,
        git_branch: None,
        git_remote_url: None,
        title,
        created_at: created_at.or_else(|| secs_f64_to_rfc3339(mtime)),
        skip_reason,
    }
}

pub fn parse_full(path: &Path) -> Result<ParsedExternalSession> {
    let fallback_id = fallback_session_id_from_path(path);
    let bounded = read_bounded_jsonl_lines(path, MAX_ROLLOUT_BYTES, MAX_EXTERNAL_LINE_BYTES)?;

    let mut transcript = ParsedTranscript {
        line_count: bounded.total_lines,
        bad_lines: bounded.oversized_lines,
        ..ParsedTranscript::default()
    };
    let mut source_id = fallback_id;
    let mut cwd: Option<PathBuf> = None;
    let mut is_subagent = false;
    let mut is_migrated_copy = false;
    let mut is_consolidation = false;
    let mut explicit_title: Option<String> = None;
    let mut first_prompt: Option<String> = None;
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut emitted_calls: HashSet<String> = HashSet::new();
    let mut step_index: i64 = 0;

    // Inspect head lines first when tail-truncated so header & migration markers are never missed.
    for raw_line in &bounded.head_lines {
        let Ok(line) = serde_json::from_str::<Value>(raw_line) else { continue };
        if let Some(hdr) = parse_dsh_header(&line) {
            if let Some(id) = hdr.id {
                source_id = id;
            }
            if hdr.cwd.is_some() {
                cwd = hdr.cwd;
            }
            if transcript.first_ts.is_none() {
                transcript.first_ts = hdr.created_at;
            }
            is_subagent = hdr.is_subagent;
        }
        if is_migrated_marker(&line) {
            is_migrated_copy = true;
        }
        if let Some(t) = extract_title_from_event(&line) {
            explicit_title = Some(t);
        }
    }

    for raw_line in &bounded.lines {
        let Ok(line) = serde_json::from_str::<Value>(raw_line) else {
            transcript.bad_lines += 1;
            continue;
        };
        let ltype = line.get("type").and_then(Value::as_str).unwrap_or("");
        if ltype == "session" {
            if let Some(hdr) = parse_dsh_header(&line) {
                if let Some(id) = hdr.id {
                    source_id = id;
                }
                if hdr.cwd.is_some() {
                    cwd = hdr.cwd;
                }
                if transcript.first_ts.is_none() {
                    transcript.first_ts = hdr.created_at;
                }
                is_subagent = hdr.is_subagent;
            }
            continue;
        }
        if is_migrated_marker(&line) {
            is_migrated_copy = true;
        }
        let created_at = event_timestamp(&line);
        if let Some(ts) = &created_at {
            if transcript.first_ts.is_none() {
                transcript.first_ts = Some(ts.clone());
            }
            transcript.last_ts = Some(ts.clone());
        }

        match ltype {
            "session/title" => {
                if let Some(t) = extract_title_from_event(&line) {
                    explicit_title = Some(t);
                }
            }
            "user/message" => {
                let Some(data) = line.get("data").and_then(Value::as_object) else {
                    continue;
                };
                if !is_human_source(data.get("source")) {
                    continue;
                }
                let raw_text = extract_dsh_content_text(data.get("content"));
                let unwrapped = unwrap_user_text(&raw_text);
                if unwrapped.is_empty() || is_injected_text(&unwrapped) {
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
            "agent/inbox/spliced" => {
                let Some(inserted) = line
                    .get("data")
                    .and_then(|d| d.get("inserted"))
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for msg in inserted {
                    let Some(m) = msg.as_object() else { continue };
                    if m.get("role").and_then(Value::as_str) != Some("user") {
                        continue;
                    }
                    let human = is_human_source(m.get("source"));
                    let raw_text = extract_dsh_content_text(m.get("content"));
                    let unwrapped = unwrap_user_text(&raw_text);
                    if unwrapped.is_empty() || is_injected_text(&unwrapped) {
                        continue;
                    }
                    if human {
                        if first_prompt.is_none() {
                            if is_consolidation_user_prompt(&unwrapped) {
                                is_consolidation = true;
                            }
                            first_prompt = Some(unwrapped.clone());
                        }
                        let text =
                            bound_sanitized_row(&sanitize_and_clip(&unwrapped, USER_MAX_CHARS));
                        if !text.is_empty() {
                            transcript.user_turns += 1;
                            step_index += 1;
                            transcript.entries.push(TranscriptEntry {
                                step_index,
                                tier: EvidenceTier::Human,
                                created_at: created_at.clone(),
                                text,
                            });
                        }
                    } else {
                        let text = bound_sanitized_row(&sanitize_and_clip(
                            &unwrapped,
                            CHECKPOINT_MAX_CHARS,
                        ));
                        if !text.is_empty() {
                            step_index += 1;
                            transcript.entries.push(TranscriptEntry {
                                step_index,
                                tier: EvidenceTier::OtherAgent,
                                created_at: created_at.clone(),
                                text,
                            });
                        }
                    }
                }
            }
            "assistant/message" => {
                let Some(content) = line
                    .get("data")
                    .and_then(|d| d.get("message"))
                    .and_then(|m| m.get("content"))
                else {
                    continue;
                };
                let mut texts = Vec::new();
                let mut tool_summaries = Vec::new();
                if let Some(s) = content.as_str() {
                    if !s.trim().is_empty() {
                        texts.push(s.trim().to_string());
                    }
                } else if let Some(arr) = content.as_array() {
                    for block in arr {
                        let Some(obj) = block.as_object() else { continue };
                        match obj.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = obj.get("text").and_then(Value::as_str)
                                    && !t.trim().is_empty()
                                {
                                    texts.push(t.trim().to_string());
                                }
                            }
                            Some("tool-call") => {
                                let cid = obj.get("id").and_then(Value::as_str).unwrap_or("");
                                let name = obj.get("name").and_then(Value::as_str).unwrap_or("tool");
                                let args_val = obj.get("arguments");
                                let args_str = args_val.and_then(Value::as_str);
                                if !cid.is_empty() {
                                    call_names.insert(cid.to_string(), name.to_string());
                                    emitted_calls.insert(cid.to_string());
                                }
                                if let Some(s) = args_str {
                                    collect_path_hints_from_json_str(s, &mut transcript.path_hints);
                                    if let Some(b) = extract_checkout_branch(s) {
                                        transcript.git_branch = Some(b);
                                    }
                                } else if let Some(v) = args_val {
                                    collect_path_hints_from_value(v, &mut transcript.path_hints);
                                    if let Some(cmd_str) = v.get("command").and_then(Value::as_str)
                                        && let Some(b) = extract_checkout_branch(cmd_str)
                                    {
                                        transcript.git_branch = Some(b);
                                    }
                                }
                                tool_summaries.push(format_tool_call_summary(name, args_val, args_str));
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
                    let text =
                        bound_sanitized_row(&format!("Tool calls: {}", tool_summaries.join("; ")));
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
            "tool/call" => {
                let Some(data) = line.get("data").and_then(Value::as_object) else {
                    continue;
                };
                let cid = data.get("callId").and_then(Value::as_str).unwrap_or("");
                let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
                let args_val = data.get("arguments");
                let args_str = args_val.and_then(Value::as_str);
                if !cid.is_empty() {
                    call_names.insert(cid.to_string(), name.to_string());
                    if emitted_calls.contains(cid) {
                        continue;
                    }
                    emitted_calls.insert(cid.to_string());
                }
                if let Some(s) = args_str {
                    collect_path_hints_from_json_str(s, &mut transcript.path_hints);
                    if let Some(b) = extract_checkout_branch(s) {
                        transcript.git_branch = Some(b);
                    }
                } else if let Some(v) = args_val {
                    collect_path_hints_from_value(v, &mut transcript.path_hints);
                    if let Some(cmd_str) = v.get("command").and_then(Value::as_str)
                        && let Some(b) = extract_checkout_branch(cmd_str)
                    {
                        transcript.git_branch = Some(b);
                    }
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
            "tool/result" => {
                let Some(msg) = line
                    .get("data")
                    .and_then(|d| d.get("message"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                let cid = msg.get("callId").and_then(Value::as_str).unwrap_or("");
                let is_err = msg.get("isError").and_then(Value::as_bool) == Some(true);
                let name = call_names.get(cid).map(String::as_str).unwrap_or("tool");
                let raw_out = extract_dsh_content_text(msg.get("content"));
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
            "compaction/summary" => {
                if let Some(data) = line.get("data") {
                    let raw_sum = extract_dsh_content_text(data.get("summary"));
                    if !raw_sum.is_empty() {
                        let text = bound_sanitized_row(&format!(
                            "[compacted summary] {}",
                            sanitize_and_clip(&raw_sum, CHECKPOINT_MAX_CHARS)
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
                }
            }
            _ => {}
        }
    }

    let title = explicit_title.or_else(|| first_prompt.as_deref().and_then(normalize_title));
    if title.as_deref().is_some_and(is_consolidation_title) {
        is_consolidation = true;
    }

    let conversation_id = make_external_conversation_id(ExternalSourceKind::Dsh, &source_id);
    Ok(ParsedExternalSession {
        source_kind: ExternalSourceKind::Dsh,
        source_id,
        conversation_id,
        cwd,
        git_remote_url: None,
        title,
        is_subagent,
        is_migrated_copy,
        is_consolidation,
        transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn frame(line: &str) -> Vec<u8> {
        let mut s = line.to_string();
        if !s.ends_with('\n') {
            s.push('\n');
        }
        zstd::stream::encode_all(s.as_bytes(), 1).unwrap()
    }

    #[test]
    fn dsh_adapter_decodes_multiframe_v4_skips_migrated_and_subagent_and_detects_lock() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("--repo--");

        // 1. Normal multi-frame v4 session
        let s1_dir = ws.join("s1-uuid");
        fs::create_dir_all(&s1_dir).unwrap();
        let s1_path = s1_dir.join("session.v4.jsonl.zstd");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&frame(
            r#"{"type":"session","version":4,"id":"s1-uuid","cwd":"/repo/app","createdAt":1798182508000}"#,
        ));
        bytes.extend_from_slice(&frame(
            r#"{"type":"user/message","time":1798182510000,"data":{"content":[{"type":"text","text":"Check Ray worker logs"}],"source":{"kind":"user"}}}"#,
        ));
        bytes.extend_from_slice(&frame(
            r#"{"type":"assistant/message","time":1798182515000,"data":{"message":{"content":[{"type":"text","text":"Inspecting logs"},{"type":"tool-call","id":"tc1","name":"shell","arguments":"{\"path\":\"/repo/app/main.py\"}"}]}}}"#,
        ));
        bytes.extend_from_slice(&frame(
            r#"{"type":"tool/result","time":1798182516000,"data":{"message":{"callId":"tc1","content":[{"type":"text","text":"On branch feat/ray-fix\nall good"}],"isError":false}}}"#,
        ));
        bytes.extend_from_slice(&frame(
            r#"{"type":"assistant/message","time":1798182520000,"data":{"message":{"content":[{"type":"text","text":"Ray worker issue resolved."}]}}}"#,
        ));
        bytes.extend_from_slice(&frame(
            r#"{"type":"session/title","time":1798182521000,"data":{"title":"Ray worker fix","source":{"kind":"user"}}}"#,
        ));
        fs::write(&s1_path, &bytes).unwrap();

        // 2. Migrated copy created by `dsh-tui migrate claude-code` (must be skipped!)
        let s2_dir = ws.join("s2-migrated");
        fs::create_dir_all(&s2_dir).unwrap();
        let s2_path = s2_dir.join("session.v4.jsonl.zstd");
        let mut mig = Vec::new();
        mig.extend_from_slice(&frame(
            r#"{"type":"session","version":4,"id":"s2-migrated","cwd":"/repo/app","createdAt":1798182508000}"#,
        ));
        mig.extend_from_slice(&frame(
            r#"{"type":"system/message","data":{"message":{"source":"dsh-tui-migrate"}}}"#,
        ));
        mig.extend_from_slice(&frame(
            r#"{"type":"user/message","data":{"content":[{"type":"text","text":"Imported prompt"}],"source":{"kind":"user"}}}"#,
        ));
        mig.extend_from_slice(&frame(
            r#"{"type":"assistant/message","data":{"message":{"content":[{"type":"text","text":"Imported reply"}],"source":{"provider":"migrated:claude-code","model":"claude"}}}}"#,
        ));
        fs::write(&s2_path, &mig).unwrap();

        // 3. Subagent session (must be skipped!)
        let s3_dir = ws.join("s3-sub");
        fs::create_dir_all(&s3_dir).unwrap();
        let s3_path = s3_dir.join("session.v4.jsonl.zstd");
        let mut sub = Vec::new();
        sub.extend_from_slice(&frame(
            r#"{"type":"session","version":4,"id":"s3-sub","cwd":"/repo/app","origin":"subagent","parentSession":"s1-uuid","createdAt":1798182508000}"#,
        ));
        sub.extend_from_slice(&frame(
            r#"{"type":"user/message","data":{"content":[{"type":"text","text":"Subagent task"}],"source":{"kind":"user"}}}"#,
        ));
        fs::write(&s3_path, &sub).unwrap();

        // Test live exclusive lock detection on s1's `session.lock`
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(s1_dir.join("session.lock"))
            .unwrap();
        lock_file.try_lock().unwrap();
        assert!(is_session_lock_held(&s1_path));
        lock_file.unlock().unwrap();
        drop(lock_file);
        assert!(!is_session_lock_held(&s1_path));

        let files = discover_files(&[tmp.path().to_path_buf()]);
        assert_eq!(files.len(), 3);

        let scan1 = quick_scan(&s1_path, 100.0, bytes.len() as u64);
        assert_eq!(scan1.skip_reason, None);
        assert_eq!(scan1.conversation_id, "dsh-s1-uuid");
        assert_eq!(scan1.title.as_deref(), Some("Ray worker fix"));
        assert_eq!(scan1.cwd.as_deref(), Some(Path::new("/repo/app")));

        let scan2 = quick_scan(&s2_path, 100.0, mig.len() as u64);
        assert_eq!(scan2.skip_reason.as_deref(), Some("migrated_copy"));

        let scan3 = quick_scan(&s3_path, 100.0, sub.len() as u64);
        assert_eq!(scan3.skip_reason.as_deref(), Some("subagent"));

        let parsed = parse_full(&s1_path).unwrap();
        assert!(!parsed.is_migrated_copy);
        assert!(!parsed.is_subagent);
        assert_eq!(parsed.transcript.user_turns, 1);
        assert_eq!(parsed.transcript.git_branch.as_deref(), Some("feat/ray-fix"));
        assert!(parsed.transcript.path_hints.contains(&PathBuf::from("/repo/app/main.py")));
        let rendered = crate::transcript::render_transcript(&parsed.transcript, 10_000);
        assert!(rendered.contains("Check Ray worker logs"));
        assert!(rendered.contains("Ray worker issue resolved."));
    }

    #[test]
    fn dsh_discover_ignores_symlinks_and_parses_object_tool_arguments() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("--repo--");
        let real_dir = ws.join("s-real");
        let link_dir = ws.join("s-link");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();

        let outside = tmp.path().join("outside-secret.jsonl");
        fs::write(
            &outside,
            r#"{"type":"session","version":4,"id":"leak","cwd":"/etc"}
{"type":"user/message","data":{"content":"secret","source":{"kind":"user"}}}
"#,
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, link_dir.join("session.v4.jsonl")).unwrap();

        let real_path = real_dir.join("session.v4.jsonl");
        fs::write(
            &real_path,
            r#"{"type":"session","version":4,"id":"s-real","cwd":"/repo/app","createdAt":1798182500000}
{"type":"user/message","data":{"content":"Check structured args","source":{"kind":"user"}}}
{"type":"tool/call","data":{"callId":"c1","name":"shell","arguments":{"file_path":"/repo/app/src/lib.rs","command":"git checkout -b feat/obj-args"}}}
{"type":"assistant/message","data":{"message":{"role":"assistant","content":[{"type":"text","text":"Checked structured args."}]}}}
"#,
        )
        .unwrap();

        let files = discover_files(&[tmp.path().to_path_buf()]);
        #[cfg(unix)]
        assert_eq!(files.len(), 1, "symlinked DSH session log must be ignored");
        assert_eq!(files[0].path, real_path);

        let parsed = parse_full(&real_path).unwrap();
        assert!(parsed.transcript.path_hints.contains(&PathBuf::from("/repo/app/src/lib.rs")));
        assert_eq!(parsed.transcript.git_branch.as_deref(), Some("feat/obj-args"));
    }
}
