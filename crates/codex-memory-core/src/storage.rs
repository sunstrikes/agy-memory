//! Dual-layer filesystem layout, rollout summary sync, raw memory rendering,
//! and budget-safe `memory_summary.md` truncation.
//!
//! Derived from `openai/codex` `codex-rs/memories/write/src/storage.rs` and `lib.rs`
//! (Apache-2.0), adapted for `~/.agy-memory/{global,projects/<repo_id>}/`.

use crate::error::CoreError;
use crate::phase1_output::Stage1Record;
use crate::redact::estimate_tokens;
use crate::workspace::{
    WORKSPACE_DIFF_FILENAME, ensure_default_gitignore, remove_memory_symlinks,
};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const ROLLOUT_SUMMARIES_SUBDIR: &str = "rollout_summaries";
const RAW_MEMORIES_FILENAME: &str = "raw_memories.md";
const MEMORY_HANDBOOK_FILENAME: &str = "MEMORY.md";
const MEMORY_SUMMARY_FILENAME: &str = "memory_summary.md";
const STATE_DB_FILENAME: &str = "state.db";
const STAGING_SUBDIR: &str = ".staging";
const ROLLOUT_SLUG_MAX_LEN: usize = 60;
const SHORT_HASH_ALPHABET: &[u8; 62] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const TRUNCATION_NOTICE: &str = "\n[... truncated to fit budget ...]\n";
const GLOBAL_SIGNAL_TRUNCATION_NOTICE: &str = "\n[... truncated ...]\n";

/// Hard UTF-8 byte ceiling for concise cross-project `global/rollout_summaries/*.md` files
/// attached to a project-scoped session.
pub const DEFAULT_GLOBAL_SIGNAL_MAX_BYTES: usize = 2_048;
/// Larger UTF-8 byte ceiling for standalone global sessions (`source_repo_id == None`, e.g.
/// host/SSH/tooling diagnostics with no project workspace).
pub const DEFAULT_GLOBAL_STANDALONE_ROLLOUT_MAX_BYTES: usize = 4_096;

static CITED_ROLLOUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"rollout_summaries/([^\s/\\`'"()\[\]{}<>,:;#!?。，、（）【】；：！？「」『』《》“”‘’]+)"#)
        .expect("valid cited rollout filename regex")
});

/// Required level-2 headings for strict `memory_summary.md` validation (mirrors Codex V2).
pub const REQUIRED_SUMMARY_HEADINGS: &[&str] = &[
    "## User Profile",
    "## User preferences",
    "## General Tips",
    "## What's in Memory",
];

/// Logical memory layer inside `~/.agy-memory/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MemoryScope {
    Global,
    Project(String),
}

/// Path builder and directory-layout helper for an `agy-memory` root (`~/.agy-memory/`).
#[derive(Debug, Clone)]
pub struct MemoryPaths {
    root: PathBuf,
}

impl MemoryPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_db(&self) -> PathBuf {
        self.root.join(STATE_DB_FILENAME)
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root.join(STAGING_SUBDIR)
    }

    pub fn phase2_diff_file(&self) -> PathBuf {
        self.root.join(WORKSPACE_DIFF_FILENAME)
    }

    pub fn global_dir(&self) -> PathBuf {
        self.root.join("global")
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.root.join("projects")
    }

    pub fn project_dir(&self, repo_id: &str) -> PathBuf {
        self.projects_dir().join(sanitize_repo_segment(repo_id))
    }

    pub fn scope_dir(&self, scope: &MemoryScope) -> PathBuf {
        match scope {
            MemoryScope::Global => self.global_dir(),
            MemoryScope::Project(repo_id) => self.project_dir(repo_id),
        }
    }

    pub fn memory_summary_file(&self, scope: &MemoryScope) -> PathBuf {
        self.scope_dir(scope).join(MEMORY_SUMMARY_FILENAME)
    }

    pub fn memory_handbook_file(&self, scope: &MemoryScope) -> PathBuf {
        self.scope_dir(scope).join(MEMORY_HANDBOOK_FILENAME)
    }

    pub fn raw_memories_file(&self, scope: &MemoryScope) -> PathBuf {
        self.scope_dir(scope).join(RAW_MEMORIES_FILENAME)
    }

    pub fn rollout_summaries_dir(&self, scope: &MemoryScope) -> PathBuf {
        self.scope_dir(scope).join(ROLLOUT_SUMMARIES_SUBDIR)
    }

    /// Ensures the top-level `~/.agy-memory/` directory structure and default `.gitignore`
    /// exist, rejecting a symlinked root and scrubbing stray symlinks inside the tree.
    pub fn ensure_root_layout(&self) -> Result<(), CoreError> {
        fs::create_dir_all(&self.root).map_err(|e| CoreError::io(&self.root, e))?;
        let meta = fs::symlink_metadata(&self.root).map_err(|e| CoreError::io(&self.root, e))?;
        if meta.file_type().is_symlink() {
            return Err(CoreError::InvalidPath(format!(
                "memory root cannot be a symbolic link: {}",
                self.root.display()
            )));
        }

        remove_memory_symlinks(&self.root)?;
        self.ensure_scope_layout(&MemoryScope::Global)?;
        let projects_dir = self.projects_dir();
        fs::create_dir_all(&projects_dir).map_err(|e| CoreError::io(&projects_dir, e))?;

        ensure_default_gitignore(&self.root)?;

        Ok(())
    }

    /// Ensures a specific scope directory (`global/` or `projects/<repo_id>/`) and its
    /// `rollout_summaries/` subdirectory exist.
    pub fn ensure_scope_layout(&self, scope: &MemoryScope) -> Result<(), CoreError> {
        let summaries = self.rollout_summaries_dir(scope);
        fs::create_dir_all(&summaries).map_err(|e| CoreError::io(&summaries, e))?;
        Ok(())
    }
}

/// Computes a deterministic, filesystem-safe rollout summary filename stem (without `.md`).
///
/// Format:
/// - `<YYYY-MM-DD>_<slug>-<hash4>` when `rollout_slug` produces a non-empty sanitized slug
/// - `<YYYY-MM-DD>_<hash4>` otherwise
///
/// The 4-char base62 hash derived from `thread_id` prevents same-day slug collisions while
/// keeping names readable and matching the `<YYYY-MM-DD>_<slug>.md` layout in the design spec.
pub fn rollout_summary_file_stem(record: &Stage1Record) -> String {
    let date_prefix = record.source_updated_at.format("%Y-%m-%d").to_string();
    let short_hash = short_thread_hash(&record.thread_id);

    let Some(raw_slug) = record.rollout_slug.as_deref() else {
        return format!("{date_prefix}_{short_hash}");
    };

    let slug = sanitize_slug(raw_slug);
    if slug.is_empty() {
        format!("{date_prefix}_{short_hash}")
    } else {
        format!("{date_prefix}_{slug}-{short_hash}")
    }
}

/// Renders `raw_memories.md` in stable ascending `thread_id` order to eliminate
/// usage-rank diff churn (mirroring Codex `storage.rs`).
pub fn render_raw_memories(records: &[Stage1Record], max_records: usize) -> String {
    let retained_count = records.len().min(max_records);
    let mut ordered: Vec<&Stage1Record> = records[..retained_count].iter().collect();
    ordered.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));

    let mut body = String::from("# Raw Memories\n\n");
    if ordered.is_empty() {
        body.push_str("No raw memories yet.\n");
        return body;
    }

    body.push_str("Merged stage-1 raw memories (stable ascending thread-id order):\n\n");
    for memory in ordered {
        let _ = writeln!(body, "## Thread `{}`", memory.thread_id);
        let _ = writeln!(body, "updated_at: {}", memory.source_updated_at.to_rfc3339());
        let _ = writeln!(body, "cwd: {}", memory.cwd.display());
        let _ = writeln!(body, "rollout_path: {}", memory.rollout_path.display());
        let summary_file = format!("{}.md", rollout_summary_file_stem(memory));
        let _ = writeln!(body, "rollout_summary_file: {summary_file}");
        let _ = writeln!(body);
        body.push_str(memory.raw_memory.trim());
        body.push_str("\n\n");
    }

    body
}

/// Rebuilds `<scope_root>/raw_memories.md` from the supplied stage-1 records.
pub fn rebuild_raw_memories_file(
    scope_root: &Path,
    records: &[Stage1Record],
    max_records: usize,
) -> Result<PathBuf, CoreError> {
    fs::create_dir_all(scope_root).map_err(|e| CoreError::io(scope_root, e))?;
    let path = scope_root.join(RAW_MEMORIES_FILENAME);
    let body = render_raw_memories(records, max_records);
    fs::write(&path, body).map_err(|e| CoreError::io(&path, e))?;
    Ok(path)
}

/// Deletes legacy `<scope_root>/raw_memories.md` if present; returns `Ok(true)` if removed.
pub fn remove_obsolete_raw_memories(scope_root: &Path) -> Result<bool, CoreError> {
    let path = scope_root.join(RAW_MEMORIES_FILENAME);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::io(&path, err)),
    }
}

/// Renders a compact cross-project global signal rollout (`<= 2048` UTF-8 bytes for
/// repo-attached cross-project signals, or `<= 4096` UTF-8 bytes for standalone global
/// sessions with `source_repo_id == None`) using ONLY `record.raw_memory` (never copies
/// a project session's full `rollout_summary`).
pub fn render_global_signal_rollout(
    record: &Stage1Record,
    source_repo_id: Option<&str>,
) -> String {
    let normalized_repo = source_repo_id.map(str::trim).filter(|s| !s.is_empty());
    let repo_label = normalized_repo.unwrap_or("none");
    let max_bytes = if normalized_repo.is_some() {
        DEFAULT_GLOBAL_SIGNAL_MAX_BYTES
    } else {
        DEFAULT_GLOBAL_STANDALONE_ROLLOUT_MAX_BYTES
    };

    let mut header = String::new();
    let _ = writeln!(header, "thread_id: {}", record.thread_id);
    let _ = writeln!(header, "updated_at: {}", record.source_updated_at.to_rfc3339());
    let _ = writeln!(header, "source_repo_id: {repo_label}");
    let _ = writeln!(header, "cwd: {}", record.cwd.display());
    let _ = writeln!(header);

    if header.len() >= max_bytes {
        let cut = prev_utf8_boundary(&header, max_bytes.saturating_sub(1));
        let mut out = header[..cut].to_string();
        if out.len() < max_bytes {
            out.push('\n');
        }
        return out;
    }

    let body = record.raw_memory.trim();
    if body.is_empty() {
        return header;
    }

    if header.len() + body.len() < max_bytes {
        return format!("{header}{body}\n");
    }

    let available = max_bytes - header.len();
    if available > GLOBAL_SIGNAL_TRUNCATION_NOTICE.len() + 4 {
        let body_budget = available - GLOBAL_SIGNAL_TRUNCATION_NOTICE.len();
        let cut = prev_utf8_boundary(body, body_budget);
        format!("{header}{}{GLOBAL_SIGNAL_TRUNCATION_NOTICE}", &body[..cut])
    } else {
        let body_budget = available.saturating_sub(1);
        let cut = prev_utf8_boundary(body, body_budget);
        format!("{header}{}\n", &body[..cut])
    }
}

/// Extracts `<filename>.md` entries referenced via `rollout_summaries/<filename>.md`
/// inside `MEMORY.md`, stripping trailing Markdown/prose punctuation.
pub fn extract_cited_rollout_filenames(memory_md: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for caps in CITED_ROLLOUT_RE.captures_iter(memory_md) {
        let raw = &caps[1];
        let trimmed = raw.trim_end_matches(['.', '*']);
        if trimmed.len() <= 3
            || !trimmed.ends_with(".md")
            || trimmed.starts_with('.')
            || trimmed.contains("..")
            || trimmed.contains('*')
            || trimmed.contains('?')
        {
            continue;
        }
        out.insert(trimmed.to_string());
    }
    out
}

/// Strictly validates a `MEMORY.md` handbook: must be non-empty and `content.len() <= max_bytes`.
pub fn validate_memory_handbook_strict(content: &str, max_bytes: usize) -> Result<(), CoreError> {
    if content.trim().is_empty() {
        return Err(CoreError::Validation(
            "MEMORY.md must be non-empty".to_string(),
        ));
    }
    if content.len() > max_bytes {
        return Err(CoreError::Validation(format!(
            "MEMORY.md exceeds byte cap: {} bytes (max {max_bytes} bytes)",
            content.len()
        )));
    }
    Ok(())
}

fn prev_utf8_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Writes canonical rollout summary files under `<scope_root>/rollout_summaries/` for the
/// retained records and prunes any stale `.md` files not in the retained set.
pub fn sync_rollout_summaries(
    scope_root: &Path,
    records: &[Stage1Record],
    max_records: usize,
) -> Result<Vec<PathBuf>, CoreError> {
    let summaries_dir = scope_root.join(ROLLOUT_SUMMARIES_SUBDIR);
    fs::create_dir_all(&summaries_dir).map_err(|e| CoreError::io(&summaries_dir, e))?;

    let retained = &records[..records.len().min(max_records)];
    let keep: HashSet<String> = retained.iter().map(rollout_summary_file_stem).collect();

    prune_stale_rollout_summaries(&summaries_dir, &keep)?;

    let mut written = Vec::with_capacity(retained.len());
    for memory in retained {
        let stem = rollout_summary_file_stem(memory);
        let path = summaries_dir.join(format!("{stem}.md"));
        let body = render_rollout_summary(memory);
        fs::write(&path, body).map_err(|e| CoreError::io(&path, e))?;
        written.push(path);
    }
    written.sort();
    Ok(written)
}

/// Truncates a `memory_summary.md` string to fit strictly within both `max_tokens` and
/// `max_chars` while always preserving the leading `v1` schema header line.
pub fn truncate_memory_summary(summary: &str, max_tokens: usize, max_chars: usize) -> String {
    if summary.chars().count() <= max_chars && estimate_tokens(summary) <= max_tokens {
        return summary.to_string();
    }

    let normalized = summary.replace("\r\n", "\n");
    let (has_v1_header, body) = match normalized.split_once('\n') {
        Some(("v1", rest)) => (true, rest),
        None if normalized == "v1" => (true, ""),
        _ => (false, normalized.as_str()),
    };

    let prefix = if has_v1_header { "v1\n" } else { "" };
    let notice = TRUNCATION_NOTICE;
    let prefix_chars = prefix.chars().count();
    let notice_chars = notice.chars().count();

    if max_chars <= prefix_chars || max_tokens == 0 {
        return if has_v1_header {
            "v1".chars().take(max_chars).collect()
        } else {
            String::new()
        };
    }

    // Reserve space for the notice when there is room; otherwise do hard char truncation.
    let use_notice = max_chars > prefix_chars + notice_chars + 8
        && estimate_tokens(&format!("{prefix}{notice}")) < max_tokens;
    let suffix = if use_notice { notice } else { "" };

    // First try line-aligned accumulation for clean Markdown truncation.
    let mut best = String::from(prefix);
    for line in body.split_inclusive('\n') {
        let mut candidate = best.clone();
        candidate.push_str(line);
        let with_suffix = format!("{candidate}{suffix}");
        if with_suffix.chars().count() <= max_chars && estimate_tokens(&with_suffix) <= max_tokens {
            best = candidate;
        } else {
            // If even the first body line didn't fit whole, fall back to char-level fitting
            // for remaining space on the current line.
            let remaining_chars = max_chars.saturating_sub(best.chars().count() + suffix.chars().count());
            if remaining_chars > 0 {
                let mut partial = String::new();
                for ch in line.chars().take(remaining_chars) {
                    partial.push(ch);
                    let probe = format!("{best}{partial}{suffix}");
                    if probe.chars().count() > max_chars || estimate_tokens(&probe) > max_tokens {
                        partial.pop();
                        break;
                    }
                }
                best.push_str(&partial);
            }
            break;
        }
    }

    let trimmed = best.trim_end_matches('\n');
    let mut final_out = if trimmed.is_empty() && has_v1_header {
        "v1".to_string()
    } else {
        trimmed.to_string()
    };
    if !suffix.is_empty() {
        let probe = format!("{final_out}{suffix}");
        if probe.chars().count() <= max_chars && estimate_tokens(&probe) <= max_tokens {
            final_out = probe;
        }
    }
    final_out
}

/// Validates that a `memory_summary.md` file begins with exact schema line `v1`.
pub fn validate_memory_summary(summary: &str) -> Result<(), CoreError> {
    match summary.lines().next().map(|line| line.trim_end_matches('\r')) {
        Some("v1") => Ok(()),
        _ => Err(CoreError::Validation(
            "memory_summary.md must start with exact line `v1`".to_string(),
        )),
    }
}

/// Strict consolidation artifact check: exact `v1` line 1, all 4 required Markdown
/// headings, and strict token/char budget compliance (never silently truncates).
pub fn validate_memory_summary_strict(
    summary: &str,
    max_tokens: usize,
    max_chars: usize,
) -> Result<(), CoreError> {
    validate_memory_summary(summary)?;

    let mut missing = Vec::new();
    for heading in REQUIRED_SUMMARY_HEADINGS {
        if !summary.lines().any(|line| line.trim() == *heading) {
            missing.push(*heading);
        }
    }
    if !missing.is_empty() {
        return Err(CoreError::Validation(format!(
            "memory_summary.md missing required heading(s): {}",
            missing.join(", ")
        )));
    }

    let chars = summary.chars().count();
    let tokens = estimate_tokens(summary);
    if chars > max_chars || tokens > max_tokens {
        return Err(CoreError::Validation(format!(
            "memory_summary.md exceeds budget: {chars} chars (max {max_chars}), ~{tokens} tokens (max {max_tokens})"
        )));
    }

    Ok(())
}

fn render_rollout_summary(memory: &Stage1Record) -> String {
    let mut body = String::new();
    let _ = writeln!(body, "thread_id: {}", memory.thread_id);
    let _ = writeln!(body, "updated_at: {}", memory.source_updated_at.to_rfc3339());
    let _ = writeln!(body, "rollout_path: {}", memory.rollout_path.display());
    let _ = writeln!(body, "cwd: {}", memory.cwd.display());
    if let Some(branch) = memory.git_branch.as_deref() {
        let _ = writeln!(body, "git_branch: {branch}");
    }
    let _ = writeln!(body);
    body.push_str(memory.rollout_summary.trim_end());
    body.push('\n');
    body
}

fn prune_stale_rollout_summaries(dir_path: &Path, keep: &HashSet<String>) -> Result<(), CoreError> {
    let entries = match fs::read_dir(dir_path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CoreError::io(dir_path, err)),
    };

    for entry in entries {
        let entry = entry.map_err(|e| CoreError::io(dir_path, e))?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".md") else {
            continue;
        };
        if !keep.contains(stem) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(CoreError::io(&path, err)),
            }
        }
    }
    Ok(())
}

fn short_thread_hash(thread_id: &str) -> String {
    let digest = Sha256::digest(thread_id.as_bytes());
    let mut val = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let mut chars = ['0'; 4];
    let base = SHORT_HASH_ALPHABET.len() as u32;
    for ch in chars.iter_mut().rev() {
        *ch = SHORT_HASH_ALPHABET[(val % base) as usize] as char;
        val /= base;
    }
    chars.iter().collect()
}

fn sanitize_slug(raw_slug: &str) -> String {
    let mut slug = String::with_capacity(ROLLOUT_SLUG_MAX_LEN);
    let mut prev_sep = false;
    for ch in raw_slug.chars() {
        if slug.len() >= ROLLOUT_SLUG_MAX_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            if !slug.is_empty() && !prev_sep {
                slug.push('_');
                prev_sep = true;
            }
        } else if !slug.is_empty() && !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    slug
}

fn sanitize_repo_segment(repo_id: &str) -> String {
    let cleaned: String = repo_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unknown".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use tempfile::TempDir;

    fn sample_record(thread_id: &str, slug: Option<&str>) -> Stage1Record {
        let ts = Utc.with_ymd_and_hms(2026, 5, 10, 9, 30, 0).unwrap();
        Stage1Record {
            thread_id: thread_id.to_string(),
            source_updated_at: ts,
            generated_at: ts,
            raw_memory: format!("raw memory for {thread_id}"),
            rollout_summary: format!("summary for {thread_id}"),
            rollout_slug: slug.map(ToString::to_string),
            rollout_path: PathBuf::from(format!("/tmp/{thread_id}.jsonl")),
            cwd: PathBuf::from("/workspace/project"),
            git_branch: Some("main".to_string()),
            usage_count: 1,
            last_usage: None,
            pinned: false,
        }
    }

    #[test]
    fn memory_paths_layout_and_gitignore() {
        let dir = TempDir::new().unwrap();
        let paths = MemoryPaths::new(dir.path().join(".agy-memory"));
        paths.ensure_root_layout().unwrap();
        let project_scope = MemoryScope::Project("demo__1234abcd".to_string());
        paths.ensure_scope_layout(&project_scope).unwrap();

        assert!(paths.global_dir().join("rollout_summaries").is_dir());
        assert!(paths.rollout_summaries_dir(&project_scope).is_dir());
        let ignore = fs::read_to_string(paths.root().join(".gitignore")).unwrap();
        assert!(ignore.contains("state.db*"));
        assert!(ignore.contains(".staging/"));
        assert!(ignore.contains("phase2_workspace_diff.md"));
        assert!(ignore.contains("config.json"));
        assert!(ignore.contains("config.json.tmp"));
    }

    #[test]
    fn rollout_stem_is_deterministic_and_collision_free() {
        let a = sample_record("thread-alpha", Some("Fix Auth / Flow!"));
        let b = sample_record("thread-beta", Some("Fix Auth / Flow!"));
        let stem_a = rollout_summary_file_stem(&a);
        let stem_b = rollout_summary_file_stem(&b);
        assert!(stem_a.starts_with("2026-05-10_fix_auth_flow-"));
        assert_ne!(stem_a, stem_b);
        assert_eq!(stem_a, rollout_summary_file_stem(&a));

        let no_slug = sample_record("thread-gamma", None);
        assert!(rollout_summary_file_stem(&no_slug).starts_with("2026-05-10_"));
    }

    #[test]
    fn render_raw_memories_uses_stable_ascending_thread_id_order() {
        assert!(render_raw_memories(&[], 10).contains("No raw memories yet."));
        let records = vec![
            sample_record("thread-z", Some("z")),
            sample_record("thread-a", Some("a")),
            sample_record("thread-m", Some("m")),
        ];
        let rendered = render_raw_memories(&records, 10);
        let pos_a = rendered.find("## Thread `thread-a`").unwrap();
        let pos_m = rendered.find("## Thread `thread-m`").unwrap();
        let pos_z = rendered.find("## Thread `thread-z`").unwrap();
        assert!(pos_a < pos_m && pos_m < pos_z);
    }

    #[test]
    fn sync_rollout_summaries_writes_and_prunes_stale_files() {
        let dir = TempDir::new().unwrap();
        let scope_root = dir.path().join("global");
        let summaries = scope_root.join("rollout_summaries");
        fs::create_dir_all(&summaries).unwrap();
        let stale = summaries.join("2025-01-01_stale-0000.md");
        fs::write(&stale, "stale content").unwrap();

        let records = vec![sample_record("conv-1", Some("keep-me"))];
        let written = sync_rollout_summaries(&scope_root, &records, 10).unwrap();
        assert_eq!(written.len(), 1);
        assert!(!stale.exists(), "stale summary should be pruned");
        let content = fs::read_to_string(&written[0]).unwrap();
        assert!(content.contains("thread_id: conv-1"));
        assert!(content.contains("git_branch: main"));
        assert!(content.contains("summary for conv-1"));
    }

    #[test]
    fn truncate_memory_summary_preserves_v1_and_respects_both_caps() {
        let mut big = String::from("v1\n\n## User preferences\n");
        for i in 0..200 {
            big.push_str(&format!("- preference line {i}: 保留中文与 English 混合内容\n"));
        }

        let truncated = truncate_memory_summary(&big, 200, 600);
        assert!(validate_memory_summary(&truncated).is_ok());
        assert!(truncated.chars().count() <= 600);
        assert!(estimate_tokens(&truncated) <= 200);
        assert!(truncated.contains("[... truncated to fit budget ...]"));
    }

    #[test]
    fn validate_memory_summary_rejects_missing_v1() {
        assert!(validate_memory_summary("v1\n\n## User Profile\n").is_ok());
        assert!(validate_memory_summary("v2\n\n## User Profile\n").is_err());
        assert!(validate_memory_summary("").is_err());
    }

    #[test]
    fn validate_memory_summary_strict_checks_headings_and_budgets() {
        let valid = "v1\n\n## User Profile\nML engineer.\n\n## User preferences\n- Concise.\n\n## General Tips\n- Use rg.\n\n## What's in Memory\n- None yet.\n";
        assert!(validate_memory_summary_strict(valid, 1000, 3500).is_ok());

        let missing_heading = "v1\n\n## User Profile\nHi.\n\n## General Tips\n- Tip.\n";
        let err = validate_memory_summary_strict(missing_heading, 1000, 3500).unwrap_err();
        assert!(err.to_string().contains("## User preferences"));
        assert!(err.to_string().contains("## What's in Memory"));

        let over_chars = format!("{valid}{}", "x".repeat(400));
        let err_budget = validate_memory_summary_strict(&over_chars, 1000, 200).unwrap_err();
        assert!(err_budget.to_string().contains("exceeds budget"));
        assert!(err_budget.to_string().contains("max 200"));
    }

    #[test]
    fn gitignore_includes_update_and_lock_files() {
        let dir = TempDir::new().unwrap();
        let paths = MemoryPaths::new(dir.path().join(".agy-memory"));
        paths.ensure_root_layout().unwrap();
        let ignore = fs::read_to_string(paths.root().join(".gitignore")).unwrap();
        assert!(ignore.contains("update-state.json*"));
        assert!(ignore.contains("update.lock"));
        assert!(ignore.contains("*.lock"));
    }

    #[test]
    fn ensure_root_layout_migrates_legacy_gitignore_idempotently() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join(".agy-memory");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(".gitignore"),
            "state.db*\n.staging/\nphase2_workspace_diff.md\nmy-custom.log\n",
        )
        .unwrap();

        let paths = MemoryPaths::new(&root);
        paths.ensure_root_layout().unwrap();
        let first = fs::read_to_string(root.join(".gitignore")).unwrap();
        assert!(first.contains("my-custom.log"));
        assert!(first.contains("config.json"));
        assert!(first.contains("config.json.tmp"));
        assert!(first.contains("update-state.json*"));
        assert!(first.contains("update.lock"));
        assert!(first.contains("*.lock"));

        paths.ensure_root_layout().unwrap();
        let second = fs::read_to_string(root.join(".gitignore")).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn validate_memory_handbook_strict_checks_non_empty_and_byte_cap() {
        assert!(validate_memory_handbook_strict("# Task Group: Demo\n- ok\n", 100).is_ok());
        assert!(validate_memory_handbook_strict("   \n\t", 100).is_err());
        let over = "中".repeat(10); // 30 UTF-8 bytes
        assert!(validate_memory_handbook_strict(&over, 30).is_ok());
        let err = validate_memory_handbook_strict(&over, 29).unwrap_err().to_string();
        assert!(err.contains("30 bytes") && err.contains("max 29 bytes"), "{err}");
    }

    #[test]
    fn remove_obsolete_raw_memories_returns_true_only_when_deleted() {
        let dir = TempDir::new().unwrap();
        let scope = dir.path().join("global");
        fs::create_dir_all(&scope).unwrap();
        assert!(!remove_obsolete_raw_memories(&scope).unwrap());
        fs::write(scope.join("raw_memories.md"), "legacy").unwrap();
        assert!(remove_obsolete_raw_memories(&scope).unwrap());
        assert!(!scope.join("raw_memories.md").exists());
        assert!(!remove_obsolete_raw_memories(&scope).unwrap());
    }

    #[test]
    fn render_global_signal_rollout_bounds_utf8_and_excludes_rollout_summary() {
        let mut rec = sample_record("conv-global", Some("prefs"));
        rec.rollout_summary = "MUST_NOT_APPEAR_FULL_PROJECT_SUMMARY".to_string();
        rec.raw_memory = format!("中文偏好 {}", "优".repeat(1200));

        let rendered = render_global_signal_rollout(&rec, Some("demo__1234abcd"));
        assert!(rendered.len() <= DEFAULT_GLOBAL_SIGNAL_MAX_BYTES);
        assert!(rendered.contains("thread_id: conv-global"));
        assert!(rendered.contains("updated_at: 2026-05-10T09:30:00+00:00"));
        assert!(rendered.contains("source_repo_id: demo__1234abcd"));
        assert!(rendered.contains("cwd: /workspace/project"));
        assert!(rendered.contains("[... truncated ...]"));
        assert!(!rendered.contains("MUST_NOT_APPEAR_FULL_PROJECT_SUMMARY"));

        // Short signal with None repo_id fits intact, and standalone global sessions allow up to 4 KB.
        rec.raw_memory = "Prefers concise diffs.".to_string();
        let short = render_global_signal_rollout(&rec, None);
        assert!(short.contains("source_repo_id: none"));
        assert!(short.contains("Prefers concise diffs."));
        assert!(!short.contains("truncated"));

        rec.raw_memory = "d".repeat(3_000);
        let standalone = render_global_signal_rollout(&rec, None);
        assert!(standalone.len() > DEFAULT_GLOBAL_SIGNAL_MAX_BYTES);
        assert!(standalone.len() <= DEFAULT_GLOBAL_STANDALONE_ROLLOUT_MAX_BYTES);
        assert!(!standalone.contains("truncated"));
    }

    #[test]
    fn extract_cited_rollout_filenames_strips_punctuation_and_ignores_globs() {
        let md = "\
See (rollout_summaries/2026-05-10_a-Ab12.md), `rollout_summaries/2026-05-10_b-Cd34.md`,
[link](projects/demo/rollout_summaries/2026-05-10_c.md):12-20,
and [ref rollout_summaries/2026-05-10_d.md]. Trailing dot rollout_summaries/2026-05-10_e.md.
Exclaim rollout_summaries/2026-05-10_f.md! Question rollout_summaries/2026-05-10_g.md?
参见 rollout_summaries/2026-05-10_h.md。以及（rollout_summaries/2026-05-10_i.md，rollout_summaries/2026-05-10_j.md）、【rollout_summaries/2026-05-10_k.md】；注：rollout_summaries/2026-05-10_l.md
Ignore rollout_summaries/*.md and rollout_summaries/<file>.md and rollout_summaries/../bad.md.
";
        let cited = extract_cited_rollout_filenames(md);
        let expected: HashSet<String> = [
            "2026-05-10_a-Ab12.md",
            "2026-05-10_b-Cd34.md",
            "2026-05-10_c.md",
            "2026-05-10_d.md",
            "2026-05-10_e.md",
            "2026-05-10_f.md",
            "2026-05-10_g.md",
            "2026-05-10_h.md",
            "2026-05-10_i.md",
            "2026-05-10_j.md",
            "2026-05-10_k.md",
            "2026-05-10_l.md",
        ]
        .into_iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(cited, expected);
    }
}
