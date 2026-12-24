//! Strict Codex V2 Phase 2 scoped output contract (`memory_summary.md` only).
//!
//! Aligns with `openai/codex` `MemoryVersion::V2`: Phase 2 consolidates rollout summaries
//! directly into each scope's `memory_summary.md` without maintaining a separate `MEMORY.md`.

use crate::error::CoreError;
use crate::redact::redact_text;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const KNOWN_OUTPUT_KEYS: &[&str] = &[
    "memory_summary",
    "no_changes",
    "superseded_topics",
];

/// Structured Codex V2 Phase 2 output for a single memory scope (`global` or one project).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedPhase2Output {
    #[serde(default)]
    pub memory_summary: String,
    #[serde(default)]
    pub no_changes: bool,
    /// Optional obsolete Engram `topic_key`s implicitly invalidated by new evidence in this scope.
    #[serde(default)]
    pub superseded_topics: Vec<String>,
}

impl ScopedPhase2Output {
    /// Parses a `ScopedPhase2Output` JSON payload leniently:
    /// - Handles raw JSON, Markdown code fences, and balanced JSON objects embedded in prose
    ///   without being fooled by braces in leading or trailing prose.
    /// - Rejects malformed JSON instead of silently swallowing syntax errors.
    /// - Applies `redact_text` across all textual fields.
    pub fn parse_lenient(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "empty scoped phase2 output payload".to_string(),
            ));
        }

        let parsed: Self = if trimmed.starts_with('{') {
            match parse_scoped_json_str(trimmed) {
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
                "could not find a valid ScopedPhase2Output JSON object".to_string(),
            ));
        };

        Ok(parsed.redacted())
    }

    /// Returns a copy with `redact_text` applied across all textual fields.
    pub fn redacted(self) -> Self {
        let memory_summary = redact_text(&self.memory_summary);
        let superseded_topics: Vec<String> = self
            .superseded_topics
            .into_iter()
            .map(|t| redact_text(&t).trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        Self {
            memory_summary,
            no_changes: self.no_changes,
            superseded_topics,
        }
    }
}

/// Returns the strict OpenAI Responses-compatible JSON Schema for [`ScopedPhase2Output`].
/// Every object sets `additionalProperties: false` and marks every property as required.
pub fn scoped_phase2_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "memory_summary": { "type": "string" },
            "no_changes": { "type": "boolean" },
            "superseded_topics": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": [
            "memory_summary",
            "no_changes",
            "superseded_topics"
        ],
        "additionalProperties": false
    })
}

fn parse_scoped_json_str(text: &str) -> Result<ScopedPhase2Output, CoreError> {
    let value: Value = serde_json::from_str(text)?;
    let Some(obj) = value.as_object() else {
        return Err(CoreError::Validation(
            "scoped phase2 output must be a JSON object".to_string(),
        ));
    };
    if !KNOWN_OUTPUT_KEYS.iter().any(|k| obj.contains_key(*k)) {
        return Err(CoreError::Validation(
            "JSON object contains no ScopedPhase2Output fields".to_string(),
        ));
    }
    Ok(serde_json::from_value(value)?)
}

fn try_parse_from_code_fences(text: &str) -> Result<Option<ScopedPhase2Output>, CoreError> {
    let mut pos = 0usize;
    while let Some(rel_open) = text[pos..].find("```") {
        let open_idx = pos + rel_open;
        let after_ticks = open_idx + 3;
        let (lang, body_start) = match text[after_ticks..].find('\n') {
            Some(nl) => (text[after_ticks..after_ticks + nl].trim(), after_ticks + nl + 1),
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
            return Ok(Some(parse_scoped_json_str(candidate)?));
        }

        let Some(rel_close) = text[body_start..].find("```") else {
            break;
        };
        pos = body_start + rel_close + 3;
    }
    Ok(None)
}

fn starts_with_known_json_key(slice: &str) -> bool {
    let after_brace = slice.strip_prefix('{').unwrap_or(slice).trim_start();
    KNOWN_OUTPUT_KEYS
        .iter()
        .any(|k| after_brace.starts_with(&format!("\"{k}\"")))
}

fn try_parse_balanced_object_from_prose(text: &str) -> Option<ScopedPhase2Output> {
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
                if let Ok(value) = serde_json::from_str::<Value>(candidate)
                    && let Some(obj) = value.as_object()
                    && KNOWN_OUTPUT_KEYS.iter().any(|k| obj.contains_key(*k))
                    && let Ok(parsed) = serde_json::from_value::<ScopedPhase2Output>(value)
                {
                    return Some(parsed);
                }
                idx = end + 1;
            }
            None => {
                if starts_with_known_json_key(&text[idx..]) {
                    return None;
                }
                idx += 1;
            }
        }
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raw_fenced_and_prose_wrapped_v2_output_and_redacts() {
        let raw = r#"Here is the update (note {braces} in prose):
```json
{
  "memory_summary": "v1\n\n## User Profile\nDev using sk-proj-abcdefghijklmnopqrstuvwxyz123456\n\n## User preferences\n- Brief\n\n## General Tips\n- Use rg\n\n## What's in Memory\n- rollout_summaries/2026-12-24_demo-a1b2.md — demo; thread_id=t1",
  "no_changes": false,
  "superseded_topics": ["legacy/old-workaround", "  "]
}
```
Done."#;
        let out = ScopedPhase2Output::parse_lenient(raw).expect("parse fenced");
        assert!(!out.no_changes);
        assert!(out.memory_summary.contains("[REDACTED_SECRET]"));
        assert!(!out.memory_summary.contains("sk-proj-"));
        assert_eq!(out.superseded_topics, vec!["legacy/old-workaround"]);

        // Direct prose object with unclosed brace earlier in text
        let prose = "Note: avoid {broken prose then {\"memory_summary\":\"v1\",\"no_changes\":true,\"superseded_topics\":[]}";
        let out2 = ScopedPhase2Output::parse_lenient(prose).expect("parse prose");
        assert!(out2.no_changes);
        assert_eq!(out2.memory_summary, "v1");

        // Truncated known JSON fails closed
        let truncated = "{\"memory_summary\":\"v1\",\"no_changes\":false";
        assert!(ScopedPhase2Output::parse_lenient(truncated).is_err());
    }

    #[test]
    fn schema_has_only_codex_v2_fields() {
        let schema = scoped_phase2_output_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["required"],
            json!(["memory_summary", "no_changes", "superseded_topics"])
        );
        assert!(schema["properties"].get("memory_patches").is_none());
        assert!(schema["properties"].get("memory_full_replacement").is_none());
    }
}
