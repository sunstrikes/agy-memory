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

    /// Parses a Phase 1 JSON payload leniently: strips optional Markdown code fences
    /// (` ```json ... ``` `), resolves benign LLM duplicate keys via `serde_json::Value`
    /// while still rejecting truncated/malformed JSON and non-object payloads, defaults
    /// missing optional fields, redacts all fields, and caps `rollout_summary` at 9,000 bytes.
    pub fn parse_lenient(source: &str) -> Result<Self, CoreError> {
        let stripped = strip_markdown_json_fence(source);
        let value: Value = serde_json::from_str(stripped)?;
        if !value.is_object() {
            return Err(CoreError::Validation(
                "Phase 1 output must be a JSON object".to_string(),
            ));
        }
        let mut parsed: Self = serde_json::from_value(value)?;
        parsed.rollout_slug = normalize_opt_string(parsed.rollout_slug);
        parsed.global_raw_memory = normalize_opt_string(parsed.global_raw_memory);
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

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    if max_bytes <= SUMMARY_TRUNCATION_NOTICE.len() + 4 {
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_string();
    }
    let body_budget = max_bytes - SUMMARY_TRUNCATION_NOTICE.len();
    let mut cut = body_budget;
    while cut > 0 && !input.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{SUMMARY_TRUNCATION_NOTICE}", &input[..cut])
}

fn strip_markdown_json_fence(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = match rest.find('\n') {
            Some(idx) => &rest[idx + 1..],
            None => rest,
        };
        if let Some(body) = after_lang.strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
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
            "rollout_summary": "中".repeat(4_000), // 12,000 UTF-8 bytes
            "rollout_slug": "big"
        })
        .to_string();
        let capped = Phase1Output::parse(&oversized).expect("parse oversized");
        assert!(capped.rollout_summary.len() <= PHASE1_ROLLOUT_SUMMARY_MAX_BYTES);
        assert!(capped.rollout_summary.contains("truncated"));
    }

    #[test]
    fn strict_parse_rejects_unknown_fields() {
        let raw = r#"{"rollout_summary":"b","rollout_slug":"c","extra":1}"#;
        assert!(Phase1Output::parse(raw).is_err());
    }

    #[test]
    fn lenient_parse_handles_markdown_fences_and_duplicate_keys() {
        let raw = "```json\n{\"rollout_summary\":\"summary\",\"rollout_slug\":\"my-slug\"}\n```";
        let out = Phase1Output::parse_lenient(raw).expect("lenient parse");
        assert!(!out.is_empty());
        assert_eq!(out.rollout_summary, "summary");
        assert_eq!(out.rollout_slug.as_deref(), Some("my-slug"));

        let dup = r#"{"rollout_slug":"first-slug","rollout_summary":"summary","rollout_slug":"final-slug"}"#;
        let out = Phase1Output::parse_lenient(dup).expect("duplicate key recovered via Value");
        assert_eq!(out.rollout_slug.as_deref(), Some("final-slug"));
        assert!(Phase1Output::parse(dup).is_err(), "strict parser still rejects duplicate keys");

        let truncated = r#"{"rollout_slug":"s","rollout_summary":"unterminated"#;
        assert!(Phase1Output::parse_lenient(truncated).is_err());
        assert!(Phase1Output::parse_lenient("[]").is_err());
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
