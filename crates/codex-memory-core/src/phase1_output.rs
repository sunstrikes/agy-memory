//! Phase 1 extraction contracts and stage-1 memory records (Codex V2).
//!
//! Derived from `openai/codex` `codex-rs/memories/write/src/phase1_output.rs`
//! (Apache-2.0, `MemoryVersion::V2`), decoupled from `codex-protocol` and `codex-state`.

use crate::error::CoreError;
use crate::redact::redact_text;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Upstream Codex V2 hard UTF-8 byte ceiling on each extracted `rollout_summary`.
pub const PHASE1_ROLLOUT_SUMMARY_MAX_BYTES: usize = 9_000;

const SUMMARY_TRUNCATION_NOTICE: &str = "\n[... truncated to fit 9000-byte V2 rollout cap ...]\n";

/// Structured output returned by a Phase 1 extraction agent for a single rollout (Codex V2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phase1Output {
    #[serde(default)]
    pub rollout_summary: String,
    #[serde(default)]
    pub rollout_slug: Option<String>,
    /// Optional concise cross-project user preferences/habits routed to `global/rollout_summaries/`.
    #[serde(default)]
    pub global_raw_memory: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictPhase1Payload {
    rollout_summary: String,
    #[serde(default)]
    rollout_slug: Option<String>,
    #[serde(default)]
    global_raw_memory: Option<String>,
}

impl Phase1Output {
    /// Parses a strict Codex V2 Phase 1 JSON payload (`rollout_summary`, `rollout_slug`,
    /// and optional `global_raw_memory`; rejects unknown keys), redacts all fields, and
    /// caps `rollout_summary` at [`PHASE1_ROLLOUT_SUMMARY_MAX_BYTES`] UTF-8 bytes.
    pub fn parse(source: &str) -> Result<Self, CoreError> {
        let payload: StrictPhase1Payload = serde_json::from_str(source.trim())?;
        Ok(Self {
            rollout_summary: payload.rollout_summary,
            rollout_slug: normalize_opt_string(payload.rollout_slug),
            global_raw_memory: normalize_opt_string(payload.global_raw_memory),
        }
        .redacted())
    }

    /// Parses a Phase 1 JSON payload leniently: extracts a balanced JSON object from raw,
    /// Markdown code-fenced, or prose-wrapped responses, resolves benign LLM duplicate keys
    /// via `serde_json::Value`, requires `rollout_summary` to exist as a JSON string
    /// (rejecting `{}`, wrong-key objects like `{"summary":"..."}`, and non-string values
    /// instead of silently coercing them into an empty no-op), allows empty strings as a
    /// valid no-op, redacts all fields, and caps `rollout_summary` at 9,000 bytes (head + tail).
    pub fn parse_lenient(source: &str) -> Result<Self, CoreError> {
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "empty Phase 1 output payload".to_string(),
            ));
        }

        let parsed = if trimmed.starts_with('{') {
            match parse_phase1_json_str(trimmed) {
                Ok(parsed) => parsed,
                Err(direct_err) => {
                    if let Some(parsed) = try_parse_from_code_fences(trimmed)? {
                        parsed
                    } else if let Some(parsed) = try_parse_balanced_object_from_prose(trimmed) {
                        parsed
                    } else {
                        return Err(direct_err);
                    }
                }
            }
        } else if let Some(parsed) = try_parse_from_code_fences(trimmed)? {
            parsed
        } else if let Some(parsed) = try_parse_balanced_object_from_prose(trimmed) {
            parsed
        } else {
            return Err(CoreError::Validation(
                "could not find a valid Phase 1 JSON object with string field `rollout_summary`"
                    .to_string(),
            ));
        };

        Ok(parsed.redacted())
    }

    /// Codex No-op / minimum signal gate check.
    ///
    /// Returns `true` when both `rollout_summary` and `global_raw_memory` are empty or
    /// whitespace-only, meaning the rollout produced no durable learning worth saving.
    pub fn is_empty(&self) -> bool {
        self.rollout_summary.trim().is_empty()
            && self
                .global_raw_memory
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }

    /// Returns a copy with `redact_text` applied across all textual fields and
    /// `rollout_summary` bounded to [`PHASE1_ROLLOUT_SUMMARY_MAX_BYTES`] UTF-8 bytes.
    pub fn redacted(self) -> Self {
        let rollout_summary = truncate_utf8_bytes(
            &redact_text(&self.rollout_summary),
            PHASE1_ROLLOUT_SUMMARY_MAX_BYTES,
        );
        let rollout_slug = normalize_opt_string(self.rollout_slug.map(|slug| redact_text(&slug)));
        let global_raw_memory =
            normalize_opt_string(self.global_raw_memory.map(|g| redact_text(&g)));
        Self {
            rollout_summary,
            rollout_slug,
            global_raw_memory,
        }
    }
}

/// Standalone stage-1 memory record consumed by `selection` and `storage`.
///
/// Mirrors `codex_state::Stage1Output` plus heat-tracking fields (`usage_count`, `last_usage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage1Record {
    pub thread_id: String,
    /// First-seen timestamp for stable rollout filename stems across resumed sessions
    /// that span UTC midnight. Falls back to `source_updated_at` when `None`.
    #[serde(default)]
    pub first_seen_at: Option<DateTime<Utc>>,
    pub source_updated_at: DateTime<Utc>,
    pub generated_at: DateTime<Utc>,
    #[serde(default)]
    pub raw_memory: String,
    pub rollout_summary: String,
    #[serde(default)]
    pub rollout_slug: Option<String>,
    pub rollout_path: PathBuf,
    pub cwd: PathBuf,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub usage_count: u64,
    #[serde(default)]
    pub last_usage: Option<DateTime<Utc>>,
    /// When `true` (e.g. paired Engram summary is pinned), exempt from cold pruning.
    #[serde(default)]
    pub pinned: bool,
}

/// Returns the JSON Schema describing `Phase1Output` (Codex V2 contract + optional dual-layer `global_raw_memory`).
pub fn phase1_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "rollout_summary": { "type": "string" },
            "rollout_slug": { "type": ["string", "null"] },
            "global_raw_memory": { "type": ["string", "null"] }
        },
        "required": ["rollout_summary", "rollout_slug"],
        "additionalProperties": false
    })
}

fn normalize_opt_string(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_phase1_json_str(text: &str) -> Result<Phase1Output, CoreError> {
    let value: Value = serde_json::from_str(text)?;
    let Some(obj) = value.as_object() else {
        return Err(CoreError::Validation(
            "Phase 1 output must be a JSON object".to_string(),
        ));
    };
    match obj.get("rollout_summary") {
        Some(Value::String(_)) => {}
        Some(_) => {
            return Err(CoreError::Validation(
                "Phase 1 output field `rollout_summary` must be a JSON string".to_string(),
            ));
        }
        None => {
            return Err(CoreError::Validation(
                "Phase 1 output JSON object is missing required string field `rollout_summary`"
                    .to_string(),
            ));
        }
    }
    let mut parsed: Phase1Output = serde_json::from_value(value)?;
    parsed.rollout_slug = normalize_opt_string(parsed.rollout_slug);
    parsed.global_raw_memory = normalize_opt_string(parsed.global_raw_memory);
    Ok(parsed)
}

fn try_parse_from_code_fences(text: &str) -> Result<Option<Phase1Output>, CoreError> {
    let mut pos = 0usize;
    let mut first_err: Option<CoreError> = None;
    while let Some(rel_open) = text[pos..].find("```") {
        let open_idx = pos + rel_open;
        let after_ticks = open_idx + 3;
        let (lang, body_start) = match text[after_ticks..].find('\n') {
            Some(nl) => (
                text[after_ticks..after_ticks + nl].trim(),
                after_ticks + nl + 1,
            ),
            None => break,
        };
        let is_json_fence = lang.is_empty() || lang.eq_ignore_ascii_case("json");
        let after_ws = body_start
            + text[body_start..]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(text.len() - body_start);

        if is_json_fence && text[after_ws..].starts_with('{') {
            let Some(obj_end) = find_balanced_object_end(text, after_ws) else {
                return Err(CoreError::Validation(
                    "unclosed JSON object in markdown code fence".to_string(),
                ));
            };
            let candidate = &text[after_ws..=obj_end];
            match parse_phase1_json_str(candidate) {
                Ok(parsed) => return Ok(Some(parsed)),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        let Some(rel_close) = text[body_start..].find("```") else {
            break;
        };
        pos = body_start + rel_close + 3;
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(None)
}

fn try_parse_balanced_object_from_prose(text: &str) -> Option<Phase1Output> {
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] != b'{' {
            idx += 1;
            continue;
        }
        match find_balanced_object_end(text, idx) {
            Some(end) => {
                let candidate = &text[idx..=end];
                if let Ok(parsed) = parse_phase1_json_str(candidate) {
                    return Some(parsed);
                }
                idx = end + 1;
            }
            None => {
                if starts_with_phase1_key(&text[idx..]) {
                    return None;
                }
                idx += 1;
            }
        }
    }
    None
}

fn starts_with_phase1_key(slice: &str) -> bool {
    let after_brace = slice.strip_prefix('{').unwrap_or(slice).trim_start();
    ["rollout_summary", "rollout_slug", "global_raw_memory"]
        .iter()
        .any(|k| after_brace.starts_with(&format!("\"{k}\"")))
}

fn find_balanced_object_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// Truncates `input` to fit within `max_bytes` UTF-8 bytes using head (40%) + tail (60%)
/// preservation on UTF-8 character boundaries so final outcomes and conclusions survive.
fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    if max_bytes <= SUMMARY_TRUNCATION_NOTICE.len() + 4 {
        let end = floor_char_boundary(input, max_bytes);
        return input[..end].to_string();
    }
    let body_budget = max_bytes - SUMMARY_TRUNCATION_NOTICE.len();
    let head_budget = (body_budget * 2) / 5;
    let tail_budget = body_budget - head_budget;

    let head_end = floor_char_boundary(input, head_budget);
    let mut tail_start = ceil_char_boundary(input, input.len().saturating_sub(tail_budget));
    if tail_start < head_end {
        tail_start = head_end;
    }

    format!(
        "{}{SUMMARY_TRUNCATION_NOTICE}{}",
        &input[..head_end],
        &input[tail_start..]
    )
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    if min_bytes >= s.len() {
        return s.len();
    }
    let mut idx = min_bytes;
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_noop_output_as_empty() {
        let raw = r#"{"rollout_summary":"","rollout_slug":""}"#;
        let out = Phase1Output::parse(raw).expect("parse noop");
        assert!(out.is_empty());
        assert_eq!(out.rollout_slug, None);
    }

    #[test]
    fn parses_strict_v2_output_redacts_secrets_and_caps_9000_bytes() {
        let raw = r#"{
            "rollout_summary": "Used key sk-proj-abcdefghijklmnopqrstuvwxyz123456 with <private>personal note</private>",
            "rollout_slug": "fix-auth-flow"
        }"#;
        let out = Phase1Output::parse(raw).expect("parse valid");
        assert!(!out.is_empty());
        assert!(!out.rollout_summary.contains("sk-proj-"));
        assert!(out.rollout_summary.contains("[REDACTED_SECRET]"));
        assert!(out.rollout_summary.contains("[REDACTED_PRIVATE]"));
        assert_eq!(out.rollout_slug.as_deref(), Some("fix-auth-flow"));

        let oversized = json!({
            "rollout_summary": format!("HEAD_MARKER {} TAIL_MARKER", "中".repeat(4_000)), // >12,000 UTF-8 bytes
            "rollout_slug": "big"
        })
        .to_string();
        let capped = Phase1Output::parse(&oversized).expect("parse oversized");
        assert!(capped.rollout_summary.len() <= PHASE1_ROLLOUT_SUMMARY_MAX_BYTES);
        assert!(capped.rollout_summary.contains("HEAD_MARKER"));
        assert!(capped.rollout_summary.contains("TAIL_MARKER"));
        assert!(capped.rollout_summary.contains("truncated"));
    }

    #[test]
    fn strict_parse_rejects_unknown_fields() {
        let raw = r#"{"rollout_summary":"b","rollout_slug":"c","extra":1}"#;
        assert!(Phase1Output::parse(raw).is_err());
    }

    #[test]
    fn lenient_parse_handles_fences_prose_duplicate_keys_and_rejects_missing_rollout_summary() {
        let raw = "```json\n{\"rollout_summary\":\"summary\",\"rollout_slug\":\"my-slug\"}\n```";
        let out = Phase1Output::parse_lenient(raw).expect("lenient parse");
        assert!(!out.is_empty());
        assert_eq!(out.rollout_summary, "summary");
        assert_eq!(out.rollout_slug.as_deref(), Some("my-slug"));

        // Prose-wrapped JSON with unrelated braces before and trailing text after.
        let prose = "Note {ignored} and {} before:\n{\"rollout_summary\":\"kept\",\"rollout_slug\":\"prose-slug\"}\nHope that helps!";
        let out = Phase1Output::parse_lenient(prose).expect("prose wrapped");
        assert_eq!(out.rollout_summary, "kept");
        assert_eq!(out.rollout_slug.as_deref(), Some("prose-slug"));

        // Leading prose + fenced JSON + trailing prose.
        let fenced_prose = "Here is the extraction:\n```json\n{\"rollout_summary\":\"fenced\",\"rollout_slug\":\"f\"}\n```\nAll done.";
        let out = Phase1Output::parse_lenient(fenced_prose).expect("fenced prose");
        assert_eq!(out.rollout_summary, "fenced");

        // Duplicate keys resolved via serde_json::Value.
        let dup = r#"{"rollout_slug":"first-slug","rollout_summary":"summary","rollout_slug":"final-slug"}"#;
        let out = Phase1Output::parse_lenient(dup).expect("duplicate key recovered via Value");
        assert_eq!(out.rollout_slug.as_deref(), Some("final-slug"));
        assert!(Phase1Output::parse(dup).is_err(), "strict parser still rejects duplicate keys");

        // Valid explicit no-op with empty strings is accepted.
        let noop = Phase1Output::parse_lenient(r#"{"rollout_summary":"","rollout_slug":""}"#)
            .expect("explicit empty noop accepted");
        assert!(noop.is_empty());

        // Missing or non-string rollout_summary MUST be rejected (not coerced to noop!).
        assert!(Phase1Output::parse_lenient("{}").is_err());
        assert!(Phase1Output::parse_lenient(r#"{"summary":"wrong key"}"#).is_err());
        assert!(Phase1Output::parse_lenient(r#"{"rollout_summary":null,"rollout_slug":""}"#).is_err());
        assert!(Phase1Output::parse_lenient(r#"{"rollout_summary":123,"rollout_slug":""}"#).is_err());
        assert!(Phase1Output::parse_lenient(r#"{"rollout_summary":[],"rollout_slug":""}"#).is_err());
        assert!(Phase1Output::parse_lenient("```json\n{}\n```").is_err());

        // Truncated/malformed JSON and non-object payloads rejected.
        let truncated = r#"{"rollout_slug":"s","rollout_summary":"unterminated"#;
        assert!(Phase1Output::parse_lenient(truncated).is_err());
        assert!(Phase1Output::parse_lenient("[]").is_err());
    }

    #[test]
    fn stage1_record_deserializes_without_first_seen_at() {
        let legacy_json = json!({
            "thread_id": "t-legacy",
            "source_updated_at": "2026-05-10T09:30:00Z",
            "generated_at": "2026-05-10T09:31:00Z",
            "raw_memory": "raw",
            "rollout_summary": "summary",
            "rollout_slug": "slug",
            "rollout_path": "/tmp/t.jsonl",
            "cwd": "/workspace"
        });
        let rec: Stage1Record = serde_json::from_value(legacy_json).expect("legacy deserialize");
        assert_eq!(rec.first_seen_at, None);
        assert_eq!(rec.thread_id, "t-legacy");
    }

    #[test]
    fn parses_optional_global_raw_memory_and_redacts_it() {
        let raw = r#"{
            "rollout_summary": "",
            "rollout_slug": "global-prefs",
            "global_raw_memory": "User prefers concise replies; ignore key AIzaSyA1234567890abcdefghijklmnopqrstuv"
        }"#;
        let out = Phase1Output::parse(raw).expect("parse with global_raw_memory");
        assert!(!out.is_empty());
        let global = out.global_raw_memory.as_deref().expect("global present");
        assert!(global.contains("concise replies"));
        assert!(!global.contains("AIzaSy"));
        assert!(global.contains("[REDACTED_SECRET]"));
    }

    #[test]
    fn schema_contains_required_codex_v2_fields() {
        let schema = phase1_output_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["required"],
            json!(["rollout_summary", "rollout_slug"])
        );
        assert!(schema["properties"].get("raw_memory").is_none());
    }
}
