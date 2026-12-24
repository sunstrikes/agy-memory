//! Structured `MEMORY.md` patch engine and strict Phase 2 scoped output contract.
//!
//! Replaces brittle whole-file overwrites with deterministic, redacted, targeted
//! section upserts/removals and exact single-match block replacements.

use crate::error::CoreError;
use crate::redact::redact_text;
use crate::storage::extract_cited_rollout_filenames;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

const TASK_GROUP_PREFIX: &str = "# Task Group:";
const KNOWN_OUTPUT_KEYS: &[&str] = &[
    "memory_summary",
    "memory_patches",
    "memory_full_replacement",
    "no_changes",
    "superseded_topics",
];

/// A single structured patch operation applied sequentially to `MEMORY.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemoryPatchOp {
    /// Replaces a `# Task Group: <heading>` section (case-insensitive trimmed match)
    /// up to the next `# Task Group:` heading or EOF, or appends it if absent.
    UpsertGroup { heading: String, body: String },
    /// Removes a matching `# Task Group: <heading>` section; no-op if absent.
    RemoveGroup { heading: String },
    /// Performs an exact unique substring replacement; fails if empty, missing, or ambiguous.
    ReplaceBlock { target: String, replacement: String },
}

/// Structured Phase 2 output for a single memory scope (`global` or one project).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedPhase2Output {
    #[serde(default)]
    pub memory_summary: String,
    #[serde(default)]
    pub memory_patches: Vec<MemoryPatchOp>,
    #[serde(default)]
    pub memory_full_replacement: Option<String>,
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
        let memory_full_replacement = self.memory_full_replacement.and_then(|s| {
            let r = redact_text(&s);
            if r.trim().is_empty() { None } else { Some(r) }
        });
        let memory_patches = self
            .memory_patches
            .into_iter()
            .map(|op| match op {
                MemoryPatchOp::UpsertGroup { heading, body } => MemoryPatchOp::UpsertGroup {
                    heading: redact_text(&heading),
                    body: redact_text(&body),
                },
                MemoryPatchOp::RemoveGroup { heading } => MemoryPatchOp::RemoveGroup {
                    heading: redact_text(&heading),
                },
                MemoryPatchOp::ReplaceBlock {
                    target,
                    replacement,
                } => MemoryPatchOp::ReplaceBlock {
                    target: redact_text(&target),
                    replacement: redact_text(&replacement),
                },
            })
            .collect();

        let superseded_topics: Vec<String> = self
            .superseded_topics
            .into_iter()
            .map(|t| redact_text(&t).trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        Self {
            memory_summary,
            memory_patches,
            memory_full_replacement,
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
            "memory_patches": {
                "type": "array",
                "items": {
                    "anyOf": [
                        {
                            "type": "object",
                            "properties": {
                                "op": { "type": "string", "enum": ["upsert_group"] },
                                "heading": { "type": "string" },
                                "body": { "type": "string" }
                            },
                            "required": ["op", "heading", "body"],
                            "additionalProperties": false
                        },
                        {
                            "type": "object",
                            "properties": {
                                "op": { "type": "string", "enum": ["remove_group"] },
                                "heading": { "type": "string" }
                            },
                            "required": ["op", "heading"],
                            "additionalProperties": false
                        },
                        {
                            "type": "object",
                            "properties": {
                                "op": { "type": "string", "enum": ["replace_block"] },
                                "target": { "type": "string" },
                                "replacement": { "type": "string" }
                            },
                            "required": ["op", "target", "replacement"],
                            "additionalProperties": false
                        }
                    ]
                }
            },
            "memory_full_replacement": { "type": ["string", "null"] },
            "no_changes": { "type": "boolean" },
            "superseded_topics": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": [
            "memory_summary",
            "memory_patches",
            "memory_full_replacement",
            "no_changes",
            "superseded_topics"
        ],
        "additionalProperties": false
    })
}

/// One parsed `# Task Group: <heading>` section from `MEMORY.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryGroupSection<'a> {
    pub heading: &'a str,
    pub content: &'a str,
    pub bytes: usize,
}

/// Result of building a prompt-ready `MEMORY.md` view for Gateway Scoped Patch Phase 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectiveMemoryContext {
    pub rendered: String,
    /// True when only relevant task groups were expanded (untouched groups stay on disk).
    pub selective: bool,
    pub total_groups: usize,
    pub included_groups: usize,
}

/// Parses `MEMORY.md` into `(preamble, task_group_sections)`, ignoring headings inside fences.
pub fn parse_task_group_sections(doc: &str) -> (&str, Vec<MemoryGroupSection<'_>>) {
    let mut offset = 0usize;
    let mut fence_marker: Option<(char, usize)> = None;
    let mut starts: Vec<(usize, &str)> = Vec::new();

    for line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let line_no_nl = line.trim_end_matches('\n');

        if let Some((fc, flen)) = fence_marker {
            if is_closing_fence(line_no_nl, fc, flen) {
                fence_marker = None;
            }
            continue;
        }
        if let Some(marker) = opening_fence(line_no_nl) {
            fence_marker = Some(marker);
            continue;
        }
        if let Some(after) =
            strip_prefix_case_insensitive(line_no_nl.trim_start(), TASK_GROUP_PREFIX)
        {
            starts.push((line_start, after.trim()));
        }
    }

    if starts.is_empty() {
        return (doc, Vec::new());
    }
    let preamble = &doc[..starts[0].0];
    let mut sections = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let (start, heading) = starts[i];
        let end = starts.get(i + 1).map(|(s, _)| *s).unwrap_or(doc.len());
        let content = doc[start..end].trim_end_matches('\n');
        sections.push(MemoryGroupSection {
            heading,
            content,
            bytes: content.len(),
        });
    }
    (preamble, sections)
}

fn extract_diff_terms(diff_text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in diff_text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.') {
        let low = raw.trim_matches(|c: char| c == '.' || c == '-').to_lowercase();
        if low.chars().count() < 4 || low.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if matches!(
            low.as_str(),
            "markdown" | "rollout_summaries" | "projects" | "global" | "deleted" | "modified" | "added" | "this" | "that" | "with" | "from" | "when" | "have" | "been" | "will" | "into" | "only" | "must" | "should" | "using"
        ) {
            continue;
        }
        if seen.insert(low.clone()) {
            out.push(low);
            if out.len() >= 48 {
                break;
            }
        }
    }
    out
}

/// Builds a compact `MEMORY.md` context for Gateway Scoped Patch Phase 2:
/// - Falls back to the full `MEMORY.md` when small (`<= threshold_bytes`), oversized
///   (`> max_memory_bytes`, needing compaction), empty diff (reconciliation), or `< 3` groups.
/// - Otherwise emits a compact Task Group Index (TOC + byte sizes + cited rollouts) and expands
///   only diff-relevant task groups up to `max_context_bytes`, slashing Phase 2 input tokens while
///   `apply_memory_md_patches` preserves all untouched groups on disk verbatim.
pub fn build_selective_memory_context(
    memory_md: &str,
    diff_text: &str,
    max_memory_bytes: usize,
    threshold_bytes: usize,
    max_context_bytes: usize,
) -> SelectiveMemoryContext {
    let trimmed = memory_md.trim();
    if trimmed.is_empty() {
        return SelectiveMemoryContext {
            rendered: "### Existing `MEMORY.md`\n```markdown\n(missing)\n```\n".to_string(),
            selective: false,
            total_groups: 0,
            included_groups: 0,
        };
    }

    let (_, sections) = parse_task_group_sections(memory_md);
    let total_groups = sections.len();
    if memory_md.len() <= threshold_bytes
        || memory_md.len() > max_memory_bytes
        || diff_text.trim().is_empty()
        || total_groups < 3
    {
        return SelectiveMemoryContext {
            rendered: format!(
                "### Existing `MEMORY.md`\n```markdown\n{}\n```\n",
                memory_md.trim_end()
            ),
            selective: false,
            total_groups,
            included_groups: total_groups,
        };
    }

    let diff_lower = diff_text.to_lowercase();
    let diff_terms = extract_diff_terms(diff_text);
    let mut scored: Vec<(usize, usize)> = sections
        .iter()
        .enumerate()
        .map(|(idx, sec)| {
            let mut score = 0usize;
            for cited in extract_cited_rollout_filenames(sec.content) {
                if diff_lower.contains(&cited.to_lowercase()) {
                    score += 20;
                }
            }
            let head_low = sec.heading.to_lowercase();
            let body_low = sec.content.to_lowercase();
            for term in &diff_terms {
                if head_low.contains(term) {
                    score += 3;
                } else if body_low.contains(term) {
                    score += 1;
                }
            }
            (idx, score)
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut chosen_indices: Vec<usize> = Vec::new();
    let mut used_bytes = 0usize;
    for &(idx, score) in &scored {
        let sec = &sections[idx];
        let must_take_seed = chosen_indices.is_empty();
        // Require a real signal (cited rollout match +20, heading match +3, or >= 2 body terms)
        // before expanding additional groups so one accidental common word doesn't bloat context.
        if score < 2 && !must_take_seed {
            break;
        }
        if !must_take_seed && used_bytes + sec.bytes > max_context_bytes {
            continue;
        }
        chosen_indices.push(idx);
        used_bytes += sec.bytes;
        if used_bytes >= max_context_bytes {
            break;
        }
    }
    chosen_indices.sort_unstable();

    // If almost every group was selected anyway, just emit the full document cleanly.
    if chosen_indices.len() >= total_groups {
        return SelectiveMemoryContext {
            rendered: format!(
                "### Existing `MEMORY.md`\n```markdown\n{}\n```\n",
                memory_md.trim_end()
            ),
            selective: false,
            total_groups,
            included_groups: total_groups,
        };
    }

    let mut out = format!(
        "### Existing `MEMORY.md` (Selective Context: {}/{total_groups} task groups expanded; untouched groups stay preserved verbatim on disk — do NOT emit `memory_full_replacement`)\n\
         #### Task Group Index ({} / {max_memory_bytes} bytes)\n",
        chosen_indices.len(),
        memory_md.len(),
    );
    for (idx, sec) in sections.iter().enumerate() {
        let mut cited: Vec<String> = extract_cited_rollout_filenames(sec.content)
            .into_iter()
            .collect();
        cited.sort();
        let mark = if chosen_indices.contains(&idx) { "expanded" } else { "preserved" };
        if cited.is_empty() {
            out.push_str(&format!("- `# Task Group: {}` ({} bytes, {mark})\n", sec.heading, sec.bytes));
        } else {
            out.push_str(&format!(
                "- `# Task Group: {}` ({} bytes, {mark}, cites: {})\n",
                sec.heading,
                sec.bytes,
                cited.join(", ")
            ));
        }
    }
    out.push_str("\n#### Expanded Relevant Task Groups\n```markdown\n");
    for (pos, &idx) in chosen_indices.iter().enumerate() {
        if pos > 0 {
            out.push_str("\n\n");
        }
        out.push_str(sections[idx].content);
    }
    out.push_str("\n```\n");

    SelectiveMemoryContext {
        rendered: out,
        selective: true,
        total_groups,
        included_groups: chosen_indices.len(),
    }
}

/// Applies a sequence of [`MemoryPatchOp`] mutations to `existing` `MEMORY.md` content
/// with redaction enforced across existing input, patch payloads, and final output.
pub fn apply_memory_md_patches(existing: &str, ops: &[MemoryPatchOp]) -> Result<String, CoreError> {
    let mut doc = redact_text(&existing.replace("\r\n", "\n"));

    for op in ops {
        match op {
            MemoryPatchOp::UpsertGroup { heading, body } => {
                let norm_heading = normalize_group_heading(&redact_text(heading))?;
                let norm_body = redact_text(&body.replace("\r\n", "\n"))
                    .trim()
                    .to_string();
                let section = if norm_body.is_empty() {
                    format!("{TASK_GROUP_PREFIX} {norm_heading}\n")
                } else {
                    format!("{TASK_GROUP_PREFIX} {norm_heading}\n\n{norm_body}\n")
                };
                doc = upsert_section(&doc, &norm_heading, &section);
            }
            MemoryPatchOp::RemoveGroup { heading } => {
                let norm_heading = normalize_group_heading(&redact_text(heading))?;
                doc = remove_section(&doc, &norm_heading);
            }
            MemoryPatchOp::ReplaceBlock {
                target,
                replacement,
            } => {
                let norm_target = redact_text(&target.replace("\r\n", "\n"));
                let norm_replacement = redact_text(&replacement.replace("\r\n", "\n"));
                if norm_target.is_empty() {
                    return Err(CoreError::Validation(
                        "replace_block target must be non-empty".to_string(),
                    ));
                }
                let matches = doc.matches(&norm_target).count();
                if matches == 0 {
                    return Err(CoreError::Validation(
                        "replace_block target not found in MEMORY.md".to_string(),
                    ));
                }
                if matches > 1 {
                    return Err(CoreError::Validation(format!(
                        "replace_block target is ambiguous ({matches} matches) in MEMORY.md"
                    )));
                }
                doc = doc.replacen(&norm_target, &norm_replacement, 1);
            }
        }
    }

    Ok(redact_text(&doc))
}

fn normalize_group_heading(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    let stripped = strip_prefix_case_insensitive(trimmed, TASK_GROUP_PREFIX)
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        return Err(CoreError::Validation(
            "task group heading must be non-empty".to_string(),
        ));
    }
    Ok(stripped.to_string())
}

fn strip_prefix_case_insensitive<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if s.len() < prefix_len || !s.is_char_boundary(prefix_len) {
        return None;
    }
    if s[..prefix_len].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix_len..])
    } else {
        None
    }
}

/// Finds the byte span `[start, end)` of the `# Task Group: <norm_heading>` section
/// (case-insensitive trimmed heading match), ignoring headings inside fenced code blocks.
fn find_group_span(doc: &str, norm_heading: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    let mut fence_marker: Option<(char, usize)> = None;
    let mut matched_start: Option<usize> = None;

    for line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let line_no_nl = line.trim_end_matches('\n');

        if let Some((fc, flen)) = fence_marker {
            if is_closing_fence(line_no_nl, fc, flen) {
                fence_marker = None;
            }
            continue;
        }
        if let Some(marker) = opening_fence(line_no_nl) {
            fence_marker = Some(marker);
            continue;
        }

        if let Some(after_prefix) =
            strip_prefix_case_insensitive(line_no_nl.trim_start(), TASK_GROUP_PREFIX)
        {
            if matched_start.is_some() {
                return matched_start.map(|s| (s, line_start));
            }
            if after_prefix.trim().eq_ignore_ascii_case(norm_heading) {
                matched_start = Some(line_start);
            }
        }
    }

    matched_start.map(|s| (s, doc.len()))
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    if count >= 3 { Some((ch, count)) } else { None }
}

fn is_closing_fence(line: &str, ch: char, min_len: usize) -> bool {
    let trimmed = line.trim_start();
    let count = trimmed.chars().take_while(|c| *c == ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn upsert_section(doc: &str, norm_heading: &str, section: &str) -> String {
    let updated = if let Some((start, end)) = find_group_span(doc, norm_heading) {
        let prefix = doc[..start].trim_end_matches('\n');
        let suffix = doc[end..].trim_start_matches('\n');
        let mut out = String::new();
        if !prefix.is_empty() {
            out.push_str(prefix);
            out.push_str("\n\n");
        }
        out.push_str(section.trim_end_matches('\n'));
        out.push('\n');
        if !suffix.is_empty() {
            out.push('\n');
            out.push_str(suffix);
        }
        out
    } else {
        let trimmed = doc.trim_end_matches('\n');
        if trimmed.trim().is_empty() {
            section.to_string()
        } else {
            format!("{trimmed}\n\n{section}")
        }
    };
    normalize_blank_lines(&updated)
}

fn remove_section(doc: &str, norm_heading: &str) -> String {
    let Some((start, end)) = find_group_span(doc, norm_heading) else {
        return doc.to_string();
    };
    let prefix = doc[..start].trim_end_matches('\n');
    let suffix = doc[end..].trim_start_matches('\n');
    let combined = match (prefix.is_empty(), suffix.is_empty()) {
        (true, true) => String::new(),
        (true, false) => suffix.to_string(),
        (false, true) => format!("{prefix}\n"),
        (false, false) => format!("{prefix}\n\n{suffix}"),
    };
    normalize_blank_lines(&combined)
}

fn normalize_blank_lines(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for line in text.trim_start_matches('\n').lines() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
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
                // Stop if this looks like a truncated ScopedPhase2Output payload so we never
                // accidentally match an inner object inside it.
                if starts_with_known_json_key(&text[idx..]) {
                    return None;
                }
                // Otherwise skip an unclosed `{` in leading prose (e.g. "Note: avoid {broken").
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
    fn upsert_group_replaces_case_insensitively_and_appends_new() {
        let initial = "\
# Task Group: Auth Flow

- old detail

# Task Group: Build

- cargo test
";
        let ops = vec![
            MemoryPatchOp::UpsertGroup {
                heading: "  # Task Group: auth flow  ".to_string(),
                body: "- new detail\n\n\n- extra".to_string(),
            },
            MemoryPatchOp::UpsertGroup {
                heading: "Release".to_string(),
                body: "- tag v1".to_string(),
            },
        ];

        let out = apply_memory_md_patches(initial, &ops).unwrap();
        assert!(!out.contains("old detail"));
        assert!(out.contains("# Task Group: auth flow\n\n- new detail\n\n- extra\n"));
        assert!(out.contains("# Task Group: Build\n\n- cargo test\n"));
        assert!(out.contains("# Task Group: Release\n\n- tag v1\n"));
        assert!(!out.contains("\n\n\n"));
    }

    #[test]
    fn upsert_ignores_task_group_inside_code_fence() {
        let initial = "\
# Task Group: Demo

```md
# Task Group: Fake
not a real section
```
- tail line

# Task Group: Next

- keep
";
        let out = apply_memory_md_patches(
            initial,
            &[MemoryPatchOp::UpsertGroup {
                heading: "Demo".to_string(),
                body: "- replaced".to_string(),
            }],
        )
        .unwrap();
        assert!(!out.contains("not a real section"));
        assert!(!out.contains("tail line"));
        assert!(out.contains("# Task Group: Demo\n\n- replaced\n"));
        assert!(out.contains("# Task Group: Next\n\n- keep\n"));
    }

    #[test]
    fn remove_group_is_tolerant_when_absent_and_cleans_blanks() {
        let initial = "# Task Group: One\n\n- a\n\n# Task Group: Two\n\n- b\n";
        let out = apply_memory_md_patches(
            initial,
            &[
                MemoryPatchOp::RemoveGroup {
                    heading: "Missing".to_string(),
                },
                MemoryPatchOp::RemoveGroup {
                    heading: "one".to_string(),
                },
            ],
        )
        .unwrap();
        assert_eq!(out, "# Task Group: Two\n\n- b\n");

        let empty = apply_memory_md_patches(
            &out,
            &[MemoryPatchOp::RemoveGroup {
                heading: "Two".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(empty, "");
    }

    #[test]
    fn replace_block_requires_exact_unique_match() {
        let doc = "# Task Group: A\n- alpha\n- beta\n- alpha\n";
        assert!(
            apply_memory_md_patches(
                doc,
                &[MemoryPatchOp::ReplaceBlock {
                    target: "".to_string(),
                    replacement: "x".to_string(),
                }]
            )
            .is_err()
        );
        assert!(
            apply_memory_md_patches(
                doc,
                &[MemoryPatchOp::ReplaceBlock {
                    target: "missing".to_string(),
                    replacement: "x".to_string(),
                }]
            )
            .is_err()
        );
        assert!(
            apply_memory_md_patches(
                doc,
                &[MemoryPatchOp::ReplaceBlock {
                    target: "- alpha".to_string(),
                    replacement: "- gamma".to_string(),
                }]
            )
            .is_err()
        );

        let ok = apply_memory_md_patches(
            doc,
            &[MemoryPatchOp::ReplaceBlock {
                target: "- beta".to_string(),
                replacement: "- delta key=sk-proj-abcdefghijklmnopqrstuvwxyz123456".to_string(),
            }],
        )
        .unwrap();
        assert!(ok.contains("- delta key=[REDACTED_SECRET]"));
        assert!(!ok.contains("sk-proj-"));
    }

    #[test]
    fn parse_lenient_skips_braces_in_prose_and_handles_fences() {
        let prose = r#"Here is the output (ignoring {placeholder} and {unclosed):
{"memory_summary":"v1\nkey=sk-proj-abcdefghijklmnopqrstuvwxyz123456","memory_patches":[{"op":"upsert_group","heading":"H","body":"ok {nested} <private>secret</private>"}],"memory_full_replacement":null,"no_changes":false}
Done {trailing}."#;
        let parsed = ScopedPhase2Output::parse_lenient(prose).unwrap();
        assert!(!parsed.no_changes);
        assert!(parsed.memory_summary.contains("[REDACTED_SECRET]"));
        assert!(!parsed.memory_summary.contains("sk-proj-"));
        assert_eq!(parsed.memory_patches.len(), 1);
        match &parsed.memory_patches[0] {
            MemoryPatchOp::UpsertGroup { heading, body } => {
                assert_eq!(heading, "H");
                assert_eq!(body, "ok {nested} [REDACTED_PRIVATE]");
            }
            other => panic!("unexpected op: {other:?}"),
        }

        let fenced = "Intro text with {foo}.\n```json\n{\"memory_summary\":\"v1\",\"memory_patches\":[{\"op\":\"remove_group\",\"heading\":\"Old\"}],\"memory_full_replacement\":\"  \",\"no_changes\":false}\n```\nOutro {bar}.";
        let parsed2 = ScopedPhase2Output::parse_lenient(fenced).unwrap();
        assert_eq!(parsed2.memory_full_replacement, None);
        assert_eq!(
            parsed2.memory_patches,
            vec![MemoryPatchOp::RemoveGroup {
                heading: "Old".to_string()
            }]
        );
    }

    #[test]
    fn parse_lenient_rejects_malformed_and_truncated_json() {
        assert!(ScopedPhase2Output::parse_lenient("   ").is_err());
        assert!(ScopedPhase2Output::parse_lenient("{bad json}").is_err());
        assert!(
            ScopedPhase2Output::parse_lenient(
                r#"{"memory_summary":"v1","memory_patches":[{"op":"remove_group","heading":"x"}]"#
            )
            .is_err()
        );
        assert!(
            ScopedPhase2Output::parse_lenient(
                "```json\n{\"memory_summary\": 123, \"no_changes\": false}\n```"
            )
            .is_err()
        );
        assert!(ScopedPhase2Output::parse_lenient("plain prose {not json}").is_err());
        assert!(ScopedPhase2Output::parse_lenient(r#"{"unrelated": true}"#).is_err());
        assert!(
            ScopedPhase2Output::parse_lenient(
                r#"{"memory_summary":"v1","extra":{"no_changes":false}"#
            )
            .is_err()
        );
        assert!(
            ScopedPhase2Output::parse_lenient("```json\n{\"memory_summary\":\"v1\"\n```").is_err()
        );
    }

    #[test]
    fn parse_lenient_handles_nested_fences_and_leading_or_trailing_prose_braces() {
        let nested_fence = "Intro.\n```json\n{\"memory_summary\":\"v1\",\"memory_patches\":[{\"op\":\"upsert_group\",\"heading\":\"Cmd\",\"body\":\"Run:\\n```bash\\ncargo test\\n```\"}],\"memory_full_replacement\":null,\"no_changes\":false}\n```\nTrailing {note}.";
        let parsed = ScopedPhase2Output::parse_lenient(nested_fence).unwrap();
        assert_eq!(parsed.memory_patches.len(), 1);
        match &parsed.memory_patches[0] {
            MemoryPatchOp::UpsertGroup { body, .. } => {
                assert!(body.contains("```bash\ncargo test\n```"), "{body}");
            }
            other => panic!("unexpected op: {other:?}"),
        }

        let leading_brace =
            "{placeholder} then {\"memory_summary\":\"v1\",\"memory_patches\":[],\"memory_full_replacement\":null,\"no_changes\":true}";
        assert!(ScopedPhase2Output::parse_lenient(leading_brace).unwrap().no_changes);

        let trailing_prose = "{\"memory_summary\":\"v1\",\"memory_patches\":[],\"memory_full_replacement\":null,\"no_changes\":true}\nDone!";
        assert!(ScopedPhase2Output::parse_lenient(trailing_prose).unwrap().no_changes);
    }

    #[test]
    fn schema_is_strict_openai_responses_compatible() {
        let schema = scoped_phase2_output_schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(
            schema["required"],
            json!([
                "memory_summary",
                "memory_patches",
                "memory_full_replacement",
                "no_changes",
                "superseded_topics"
            ])
        );
        let variants = schema["properties"]["memory_patches"]["items"]["anyOf"]
            .as_array()
            .expect("anyOf array");
        assert_eq!(variants.len(), 3);
        for v in variants {
            assert_eq!(v["additionalProperties"], json!(false));
            let props = v["properties"].as_object().unwrap();
            let req = v["required"].as_array().unwrap();
            assert_eq!(props.len(), req.len());
        }
    }

    #[test]
    fn selective_memory_context_expands_only_diff_relevant_groups_and_shrinks_prompt() {
        let mut doc = String::new();
        for i in 0..8 {
            let topic = if i == 3 { "CUDA Driver Upgrade" } else { "Unrelated Module" };
            let detail = if i == 3 {
                "Notes on CUDA driver 570 and rollout_summaries/2026-12-23_cuda-ab12.md. "
            } else {
                "Stable legacy notes on networking and telemetry buffers. "
            };
            doc.push_str(&format!(
                "# Task Group: {topic} #{i}\n\n{}\n\n",
                detail.repeat(18)
            ));
        }
        assert!(doc.len() > 4096);
        let diff = "+ A `projects/demo/rollout_summaries/2026-12-23_cuda-ab12.md`\nUpgraded CUDA driver 570\n";
        let ctx = build_selective_memory_context(&doc, diff, 32 * 1024, 4096, 4096);
        assert!(ctx.selective);
        assert_eq!(ctx.total_groups, 8);
        assert!(ctx.included_groups < ctx.total_groups);
        assert!(ctx.rendered.contains("CUDA Driver Upgrade #3"));
        assert!(ctx.rendered.contains("preserved"));
        assert!(ctx.rendered.len() < doc.len() / 2, "expected >50% shrink: {} vs {}", ctx.rendered.len(), doc.len());

        // Oversized handbook (> max_memory_bytes) falls back to full content for compaction.
        let full_compact = build_selective_memory_context(&doc, diff, 1024, 4096, 4096);
        assert!(!full_compact.selective);
        assert_eq!(full_compact.included_groups, 8);
    }
}
