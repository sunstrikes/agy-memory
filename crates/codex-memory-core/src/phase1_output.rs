//! Phase 1 extraction contracts and stage-1 memory records.
//!
//! Derived from `openai/codex` `codex-rs/memories/write/src/phase1_output.rs`
//! (Apache-2.0), decoupled from `codex-protocol` and `codex-state`.

use crate::error::CoreError;
use crate::redact::redact_text;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Structured output returned by a Phase 1 extraction agent for a single rollout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phase1Output {
    #[serde(default)]
    pub raw_memory: String,
    #[serde(default)]
    pub rollout_summary: String,
    #[serde(default)]
    pub rollout_slug: Option<String>,
    /// Optional cross-project user preferences/habits routed to `global/raw_memories.md`.
    #[serde(default)]
    pub global_raw_memory: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictPhase1Payload {
    raw_memory: String,
    rollout_summary: String,
    #[serde(default)]
    rollout_slug: Option<String>,
    #[serde(default)]
    global_raw_memory: Option<String>,
}

impl Phase1Output {
    /// Parses a strict Codex Phase 1 JSON payload (`raw_memory`, `rollout_summary`,
    /// `rollout_slug`, and optional `global_raw_memory`; rejects unknown keys) and
    /// redacts all string fields.
    pub fn parse(source: &str) -> Result<Self, CoreError> {
        let payload: StrictPhase1Payload = serde_json::from_str(source.trim())?;
        Ok(Self {
            raw_memory: payload.raw_memory,
            rollout_summary: payload.rollout_summary,
            rollout_slug: normalize_opt_string(payload.rollout_slug),
            global_raw_memory: normalize_opt_string(payload.global_raw_memory),
        }
        .redacted())
    }

    /// Parses a Phase 1 JSON payload leniently: strips optional Markdown code fences
    /// (` ```json ... ``` `), resolves benign LLM duplicate keys via `serde_json::Value`
    /// while still rejecting truncated/malformed JSON and non-object payloads, defaults
    /// missing optional fields, and redacts all fields.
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
    /// Returns `true` when `raw_memory`, `rollout_summary`, and `global_raw_memory` are all
    /// empty or whitespace-only, meaning the rollout produced no durable learning worth saving.
    pub fn is_empty(&self) -> bool {
        self.raw_memory.trim().is_empty()
            && self.rollout_summary.trim().is_empty()
            && self
                .global_raw_memory
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }

    /// Returns a copy with `redact_text` applied across all textual fields.
    pub fn redacted(self) -> Self {
        let raw_memory = redact_text(&self.raw_memory);
        let rollout_summary = redact_text(&self.rollout_summary);
        let rollout_slug = normalize_opt_string(self.rollout_slug.map(|slug| redact_text(&slug)));
        let global_raw_memory =
            normalize_opt_string(self.global_raw_memory.map(|g| redact_text(&g)));
        Self {
            raw_memory,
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

/// Returns the JSON Schema describing `Phase1Output` (Codex V1 contract + optional dual-layer `global_raw_memory`).
pub fn phase1_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "rollout_summary": { "type": "string" },
            "rollout_slug": { "type": ["string", "null"] },
            "raw_memory": { "type": "string" },
            "global_raw_memory": { "type": ["string", "null"] }
        },
        "required": ["rollout_summary", "rollout_slug", "raw_memory"],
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

fn strip_markdown_json_fence(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop optional language tag on the opening fence line (e.g. ```json).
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
        let raw = r#"{"rollout_summary":"","rollout_slug":"","raw_memory":""}"#;
        let out = Phase1Output::parse(raw).expect("parse noop");
        assert!(out.is_empty());
        assert_eq!(out.rollout_slug, None);
    }

    #[test]
    fn parses_strict_output_and_redacts_secrets() {
        let raw = r#"{
            "raw_memory": "Used key sk-proj-abcdefghijklmnopqrstuvwxyz123456 in test",
            "rollout_summary": "Summary with <private>personal note</private>",
            "rollout_slug": "fix-auth-flow"
        }"#;
        let out = Phase1Output::parse(raw).expect("parse valid");
        assert!(!out.is_empty());
        assert!(!out.raw_memory.contains("sk-proj-"));
        assert!(out.raw_memory.contains("[REDACTED_SECRET]"));
        assert!(out.rollout_summary.contains("[REDACTED_PRIVATE]"));
        assert_eq!(out.rollout_slug.as_deref(), Some("fix-auth-flow"));
    }

    #[test]
    fn strict_parse_rejects_unknown_fields() {
        let raw = r#"{"raw_memory":"a","rollout_summary":"b","rollout_slug":"c","extra":1}"#;
        assert!(Phase1Output::parse(raw).is_err());
    }

    #[test]
    fn lenient_parse_handles_markdown_fences() {
        let raw = "```json\n{\"raw_memory\":\"fact\",\"rollout_summary\":\"summary\",\"rollout_slug\":\"my-slug\"}\n```";
        let out = Phase1Output::parse_lenient(raw).expect("lenient parse");
        assert!(!out.is_empty());
        assert_eq!(out.raw_memory, "fact");
        assert_eq!(out.rollout_slug.as_deref(), Some("my-slug"));
    }

    #[test]
    fn lenient_parse_recovers_duplicate_key_and_rejects_truncated_json() {
        let dup = r#"{"rollout_slug":"first-slug","raw_memory":"fact","rollout_summary":"summary","rollout_slug":"final-slug"}"#;
        let out = Phase1Output::parse_lenient(dup).expect("duplicate key recovered via Value");
        assert_eq!(out.rollout_slug.as_deref(), Some("final-slug"));
        assert_eq!(out.raw_memory, "fact");
        assert!(Phase1Output::parse(dup).is_err(), "strict parser still rejects duplicate keys");

        let truncated = r#"{"rollout_slug":"s","raw_memory":"fact","rollout_summary":"unterminated"#;
        assert!(Phase1Output::parse_lenient(truncated).is_err());
        assert!(Phase1Output::parse_lenient("[]").is_err());
    }

    #[test]
    fn parses_optional_global_raw_memory_and_redacts_it() {
        let raw = r#"{
            "raw_memory": "",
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
    fn schema_contains_required_codex_fields() {
        let schema = phase1_output_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["required"],
            json!(["rollout_summary", "rollout_slug", "raw_memory"])
        );
    }
}
