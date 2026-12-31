//! User-facing control commands: `note add/list/rm`, `forget`, and `reset`.
//!
//! Functions in this module are also exported for reuse by the Wave 3 UI backend.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use codex_memory_core::extensions::{add_ad_hoc_note, list_ad_hoc_notes, remove_ad_hoc_note};
use codex_memory_core::storage::{
    MemoryScope, REQUIRED_SUMMARY_HEADINGS, rollout_summary_file_stem,
};
use codex_memory_core::workspace::{
    ensure_git_repo, remove_workspace_diff, reset_git_repository,
};
use codex_memory_core::workspace_lock::MemoryWorkspaceLock;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{Ctx, IN_FLIGHT_RUN_WINDOW_MINUTES};
use crate::engram::{CONSOLIDATED_TOPIC_PREFIX, EngramReader, engram_delete, topic_key};
use crate::repo_id::sanitize_topic_stem;
use crate::state_db::{Stage1Row, StateDb, parse_utc_timestamp};

const WORKSPACE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const GLOBAL_SCOPE: &str = "global";

#[derive(Debug, Clone, Default, Serialize)]
pub struct ForgetReport {
    pub dry_run: bool,
    pub mode: String,
    pub target: String,
    pub matched_sessions: Vec<String>,
    pub matched_stage1: Vec<(String, String)>,
    pub matched_rollouts: Vec<String>,
    pub matched_engram_ids: Vec<i64>,
    pub deleted_sessions: usize,
    pub deleted_stage1: usize,
    pub deleted_rollouts: Vec<String>,
    pub deleted_engram_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleaned_summaries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    pub engram_errors: Vec<String>,
}

/// Refuse mutating control operations while an active consolidation lease is held.
fn ensure_no_active_lease(ctx: &Ctx) -> Result<()> {
    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path())
        && let Some(active) = db.active_workspace_lease(
            ctx.current_time(),
            chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES),
        )?
    {
        bail!(
            "WorkspaceBusy: active consolidation run `{}` (repo `{}`) holds workspace lease until {}; wait for it to finish or abort it first",
            active.run_id,
            active.repo_id.as_deref().unwrap_or("?"),
            active.lease_expires_at.as_deref().unwrap_or("?")
        );
    }
    Ok(())
}

/// Validate a scope argument for `reset`: `"global"`, `"all"`, or a safe repo ID segment.
pub fn validate_scope(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains("..")
    {
        bail!("invalid scope: {raw:?}");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        bail!("invalid scope characters: {raw:?}");
    }
    Ok(trimmed.to_string())
}

fn validate_non_empty_id(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        bail!("invalid {label}: {raw:?}");
    }
    Ok(trimmed.to_string())
}

// ------------------------------------------------------------------ ad-hoc notes

pub fn note_add(ctx: &Ctx, slug: &str, content: &str) -> Result<Value> {
    let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
        .context("acquire memory workspace lock")?;
    ensure_no_active_lease(ctx)?;
    let paths = ctx.memory_paths();
    paths.ensure_root_layout().context("initialize memory root")?;
    let note = add_ad_hoc_note(paths.root(), slug, content, ctx.current_time())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(json!({
        "ok": true,
        "filename": note.filename,
        "path": note.path,
        "created_at": note.created_at,
        "size_bytes": note.size_bytes,
    }))
}

pub fn note_list(ctx: &Ctx) -> Result<Value> {
    let notes = list_ad_hoc_notes(&ctx.memory_root).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(json!({
        "count": notes.len(),
        "notes": notes,
    }))
}

pub fn note_rm(ctx: &Ctx, filename: &str) -> Result<Value> {
    let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
        .context("acquire memory workspace lock")?;
    ensure_no_active_lease(ctx)?;
    let removed = remove_ad_hoc_note(&ctx.memory_root, filename)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(json!({
        "ok": true,
        "filename": filename,
        "removed": removed,
    }))
}

// ------------------------------------------------------------------------ forget

fn rel_to_root(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn scope_rollouts_dir(root: &Path, scope: &str) -> PathBuf {
    if scope == GLOBAL_SCOPE {
        root.join("global").join("rollout_summaries")
    } else {
        root.join("projects").join(scope).join("rollout_summaries")
    }
}

fn stage1_stem(row: &Stage1Row, fallback: chrono::DateTime<chrono::Utc>) -> String {
    let generated_at = row
        .generated_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .unwrap_or(fallback);
    let source_updated_at = row
        .source_updated_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .unwrap_or(generated_at);
    let first_seen_at = row
        .first_seen_at
        .as_deref()
        .and_then(parse_utc_timestamp)
        .or(Some(source_updated_at));
    let rec = codex_memory_core::phase1_output::Stage1Record {
        thread_id: row.conversation_id.clone(),
        first_seen_at,
        source_updated_at,
        generated_at,
        raw_memory: String::new(),
        rollout_summary: String::new(),
        rollout_slug: row.rollout_slug.clone(),
        rollout_path: PathBuf::new(),
        cwd: PathBuf::new(),
        git_branch: row.git_branch.clone(),
        usage_count: 0,
        last_usage: None,
        pinned: false,
    };
    rollout_summary_file_stem(&rec)
}

fn all_rollout_files(root: &Path) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    let mut scopes = vec![(GLOBAL_SCOPE.to_string(), root.join("global/rollout_summaries"))];
    if let Ok(entries) = fs::read_dir(root.join("projects")) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    scopes.push((name, entry.path().join("rollout_summaries")));
                }
            }
        }
    }
    for (scope, dir) in scopes {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "md")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                out.push((scope.clone(), stem.to_string(), path));
            }
        }
    }
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    out
}

fn rollout_thread_id(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    for line in content.lines().take(12) {
        if let Some(rest) = line.strip_prefix("thread_id:") {
            let id = rest.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
        if line.trim().is_empty() {
            break;
        }
    }
    None
}

fn exact_engram_ids_for_topic_keys(reader: &EngramReader, keys: &BTreeSet<String>) -> BTreeSet<i64> {
    let mut ids = BTreeSet::new();
    for tk in keys {
        if let Ok(found) = reader.find_live_ids_by_topic_key(tk) {
            ids.extend(found);
        }
    }
    ids
}

fn parse_consolidated_topic(tk: &str) -> Option<(String, String)> {
    let trimmed = tk.trim();
    if !trimmed
        .get(..CONSOLIDATED_TOPIC_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(CONSOLIDATED_TOPIC_PREFIX))
    {
        return None;
    }
    let rest = trimmed.get(CONSOLIDATED_TOPIC_PREFIX.len()..)?;
    let (scope, stem) = rest.split_once('/')?;
    if scope.is_empty() || stem.is_empty() || stem.contains('/') {
        return None;
    }
    Some((scope.to_string(), stem.to_string()))
}

fn normalized_scope_stem(scope: &str, stem: &str) -> (String, String) {
    (
        scope.trim().to_ascii_lowercase(),
        sanitize_topic_stem(stem).to_ascii_lowercase(),
    )
}

struct ForgetMatches {
    sessions: BTreeSet<String>,
    stage1: BTreeSet<(String, String)>,
    rollouts: BTreeMap<String, PathBuf>,
    engram_ids: BTreeSet<i64>,
}

fn summary_paths_for_forget(root: &Path, affected_scopes: &BTreeSet<String>) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let scopes: BTreeSet<String> = if affected_scopes.is_empty() {
        let mut all = BTreeSet::from([GLOBAL_SCOPE.to_string()]);
        if let Ok(entries) = fs::read_dir(root.join("projects")) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.is_empty() && !name.starts_with('.') {
                        all.insert(name);
                    }
                }
            }
        }
        all
    } else {
        affected_scopes.clone()
    };
    for scope in scopes {
        let path = if scope == GLOBAL_SCOPE {
            root.join("global").join("memory_summary.md")
        } else {
            root.join("projects").join(&scope).join("memory_summary.md")
        };
        if path.is_file() {
            out.push((rel_to_root(root, &path), path));
        }
    }
    out
}

fn is_protected_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed == "v1" || REQUIRED_SUMMARY_HEADINGS.contains(&trimmed)
}

fn is_id_boundary_char(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn line_contains_exact_thread_id(line: &str, tid: &str) -> bool {
    if tid.is_empty() {
        return false;
    }
    let needle = format!("thread_id={tid}");
    let mut start = 0usize;
    while let Some(rel_idx) = line[start..].find(&needle) {
        let idx = start + rel_idx;
        let end = idx + needle.len();
        let before_ok = line[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let after_ok = line[end..].chars().next().is_none_or(is_id_boundary_char);
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
        while start < line.len() && !line.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn line_contains_exact_filename(line: &str, filename: &str) -> bool {
    if filename.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel_idx) = line[start..].find(filename) {
        let idx = start + rel_idx;
        let end = idx + filename.len();
        let before_ok = line[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        let after_ok = line[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
        while start < line.len() && !line.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

/// Remove forgotten citations (rollout filenames, `thread_id=<id>`, and in `query` mode
/// non-heading lines matching the query) plus their indented sub-bullets from `memory_summary.md`,
/// always preserving `v1` and all 4 required Codex V2 headings.
fn scrub_summary_for_forget(
    content: &str,
    rollout_filenames: &BTreeSet<String>,
    thread_ids: &BTreeSet<String>,
    query_lower: Option<&str>,
) -> Option<String> {
    let mut kept = Vec::new();
    let mut changed = false;
    let mut skipping_sub_bullets = false;
    let mut parent_indent = 0usize;

    for (idx, line) in content.lines().enumerate() {
        if (idx == 0 && line.trim() == "v1") || is_protected_summary_line(line) {
            skipping_sub_bullets = false;
            kept.push(line);
            continue;
        }
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if skipping_sub_bullets {
            if !trimmed.is_empty() && indent > parent_indent && !trimmed.starts_with('#') {
                changed = true;
                continue;
            }
            skipping_sub_bullets = false;
        }

        let hits_rollout = rollout_filenames
            .iter()
            .any(|f| line_contains_exact_filename(line, f));
        let hits_thread = thread_ids
            .iter()
            .any(|tid| line_contains_exact_thread_id(line, tid));
        let hits_query = query_lower
            .filter(|q| !q.is_empty())
            .is_some_and(|q| !trimmed.starts_with('#') && line.to_lowercase().contains(q));

        if hits_rollout || hits_thread || hits_query {
            changed = true;
            if trimmed.starts_with('-') || trimmed.starts_with('*') {
                skipping_sub_bullets = true;
                parent_indent = indent;
            }
            continue;
        }
        kept.push(line);
    }

    if !changed {
        return None;
    }
    let mut out = kept.join("\n");
    if content.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out)
}

fn execute_forget(
    ctx: &Ctx,
    mode: &str,
    target: &str,
    matches: ForgetMatches,
    dry_run: bool,
) -> Result<ForgetReport> {
    let ForgetMatches { sessions, stage1, rollouts, engram_ids } = matches;
    let mut report = ForgetReport {
        dry_run,
        mode: mode.to_string(),
        target: target.to_string(),
        matched_sessions: sessions.iter().cloned().collect(),
        matched_stage1: stage1.iter().cloned().collect(),
        matched_rollouts: rollouts.keys().cloned().collect(),
        matched_engram_ids: engram_ids.iter().copied().collect(),
        ..ForgetReport::default()
    };

    if dry_run {
        return Ok(report);
    }

    ensure_no_active_lease(ctx)?;
    let now = ctx.current_time();

    let mut topic_keys_for_usage = Vec::new();
    let mut affected_scopes = BTreeSet::new();
    let mut rollout_filenames = BTreeSet::new();
    for (rel, path) in &rollouts {
        if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
            rollout_filenames.insert(fname.to_string());
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let scope = if rel.starts_with("global/") {
                GLOBAL_SCOPE.to_string()
            } else if let Some(rest) = rel.strip_prefix("projects/") {
                rest.split('/').next().unwrap_or(GLOBAL_SCOPE).to_string()
            } else {
                GLOBAL_SCOPE.to_string()
            };
            affected_scopes.insert(scope.clone());
            topic_keys_for_usage.push(topic_key(&scope, stem));
        }
    }
    for (_, scope) in &stage1 {
        affected_scopes.insert(scope.clone());
    }

    let tombstone_sessions: BTreeSet<String> = {
        let mut set = sessions.clone();
        if mode == "session" && !target.trim().is_empty() {
            set.insert(target.trim().to_string());
        }
        set
    };

    if !stage1.is_empty()
        || !tombstone_sessions.is_empty()
        || !rollouts.is_empty()
        || !engram_ids.is_empty()
    {
        let db = StateDb::open_resilient(&ctx.state_db_path())?;
        for (conv_id, scope) in &stage1 {
            db.delete_stage1(conv_id, scope)?;
            report.deleted_stage1 += 1;
        }
        for conv_id in &tombstone_sessions {
            let changed = db.mark_session_forgotten(conv_id, now)?;
            if sessions.contains(conv_id) || mode == "session" {
                report.deleted_sessions += changed;
            }
        }
        let rollout_rels: Vec<String> = rollouts.keys().cloned().collect();
        let engram_vec: Vec<i64> = engram_ids.iter().copied().collect();
        let _ = db.delete_usage_matching_forget(&rollout_rels, &topic_keys_for_usage, &engram_vec);
    }

    for (rel, path) in &rollouts {
        match fs::remove_file(path) {
            Ok(()) => report.deleted_rollouts.push(rel.clone()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("remove {}", path.display())),
        }
    }

    let query_lower = (mode == "query").then(|| target.to_lowercase());
    let summary_targets = if query_lower.is_some() {
        summary_paths_for_forget(&ctx.memory_root, &BTreeSet::new())
    } else {
        summary_paths_for_forget(&ctx.memory_root, &affected_scopes)
    };
    for (rel_path, sum_path) in summary_targets {
        if let Ok(content) = fs::read_to_string(&sum_path)
            && let Some(cleaned) =
                scrub_summary_for_forget(&content, &rollout_filenames, &tombstone_sessions, query_lower.as_deref())
        {
            fs::write(&sum_path, cleaned).with_context(|| format!("write {}", sum_path.display()))?;
            report.cleaned_summaries.push(rel_path);
        }
    }

    if (!report.deleted_rollouts.is_empty() || !report.cleaned_summaries.is_empty())
        && ctx.memory_root.join(".git").exists()
    {
        report.commit_sha = reset_git_repository(
            &ctx.memory_root,
            &format!("memory: forget {mode}"),
        )?;
    }

    if !engram_ids.is_empty() {
        match ctx.engram_bin() {
            Some(bin) => {
                for id in &engram_ids {
                    match engram_delete(&bin, &ctx.engram_data_dir, *id, true) {
                        Ok(()) => report.deleted_engram_ids.push(*id),
                        Err(err) => report.engram_errors.push(format!("engram #{id}: {err:#}")),
                    }
                }
            }
            None => report
                .engram_errors
                .push("engram binary not found; skipped Engram hard deletion".to_string()),
        }
    }

    Ok(report)
}

/// Forget all memory artifacts derived from a conversation ID (`--session`).
pub fn forget_by_session(ctx: &Ctx, conv_id: &str, dry_run: bool) -> Result<ForgetReport> {
    let conv_id = validate_non_empty_id(conv_id, "session id")?;
    let _lock = if dry_run {
        None
    } else {
        Some(
            MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?,
        )
    };

    let mut sessions = BTreeSet::new();
    let mut stage1 = BTreeSet::new();
    let mut rollouts = BTreeMap::new();
    let mut topic_keys = BTreeSet::new();

    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
        if db.get_session(&conv_id)?.is_some() {
            sessions.insert(conv_id.clone());
        }
        for row in db.all_stage1()? {
            if row.conversation_id == conv_id {
                let stem = stage1_stem(&row, ctx.current_time());
                topic_keys.insert(topic_key(&row.scope, &stem));
                let candidate = scope_rollouts_dir(&ctx.memory_root, &row.scope).join(format!("{stem}.md"));
                if candidate.is_file() {
                    rollouts.insert(rel_to_root(&ctx.memory_root, &candidate), candidate);
                }
                stage1.insert((row.conversation_id, row.scope));
            }
        }
    }

    for (scope, stem, path) in all_rollout_files(&ctx.memory_root) {
        if rollout_thread_id(&path).as_deref() == Some(conv_id.as_str()) {
            rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
            topic_keys.insert(topic_key(&scope, &stem));
        }
    }

    let engram_ids = EngramReader::open(&ctx.engram_db_path())
        .ok()
        .flatten()
        .map(|reader| exact_engram_ids_for_topic_keys(&reader, &topic_keys))
        .unwrap_or_default();

    execute_forget(
        ctx,
        "session",
        &conv_id,
        ForgetMatches { sessions, stage1, rollouts, engram_ids },
        dry_run,
    )
}

/// Forget memory artifacts matching a topic key prefix (`--topic`).
pub fn forget_by_topic(ctx: &Ctx, key: &str, dry_run: bool) -> Result<ForgetReport> {
    let key = key.trim();
    if key.is_empty() {
        bail!("topic key must be non-empty");
    }
    let _lock = if dry_run {
        None
    } else {
        Some(
            MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?,
        )
    };

    let mut sessions = BTreeSet::new();
    let mut stage1 = BTreeSet::new();
    let mut rollouts = BTreeMap::new();
    let mut engram_ids = BTreeSet::new();
    let mut topic_keys = BTreeSet::new();
    let mut matched_scope_stems: BTreeSet<(String, String)> = BTreeSet::new();

    if let Some((scope, stem)) = parse_consolidated_topic(key) {
        matched_scope_stems.insert(normalized_scope_stem(&scope, &stem));
        topic_keys.insert(topic_key(&scope, &stem));
    }

    if let Ok(Some(reader)) = EngramReader::open(&ctx.engram_db_path()) {
        for id in reader.find_ids_by_topic_prefix(key)? {
            engram_ids.insert(id);
            if let Ok(Some(tk)) = reader.topic_key_for_id(id)
                && let Some((scope, stem)) = parse_consolidated_topic(&tk)
            {
                matched_scope_stems.insert(normalized_scope_stem(&scope, &stem));
            }
        }
    }

    let key_lower = key.to_ascii_lowercase();
    for (scope, stem, path) in all_rollout_files(&ctx.memory_root) {
        let tk = topic_key(&scope, &stem);
        let pair = normalized_scope_stem(&scope, &stem);
        let hit = tk.to_ascii_lowercase().starts_with(&key_lower)
            || matched_scope_stems.contains(&pair);
        if hit {
            if let Some(tid) = rollout_thread_id(&path) {
                sessions.insert(tid);
            }
            rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
            topic_keys.insert(tk);
            matched_scope_stems.insert(pair);
        }
    }

    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
        for row in db.all_stage1()? {
            let stem = stage1_stem(&row, ctx.current_time());
            let tk = topic_key(&row.scope, &stem);
            let pair = normalized_scope_stem(&row.scope, &stem);
            if tk.to_ascii_lowercase().starts_with(&key_lower)
                || matched_scope_stems.contains(&pair)
            {
                topic_keys.insert(tk);
                sessions.insert(row.conversation_id.clone());
                stage1.insert((row.conversation_id, row.scope));
            }
        }
    }

    if !topic_keys.is_empty()
        && let Ok(Some(reader)) = EngramReader::open(&ctx.engram_db_path())
    {
        engram_ids.extend(exact_engram_ids_for_topic_keys(&reader, &topic_keys));
    }

    execute_forget(
        ctx,
        "topic",
        key,
        ForgetMatches { sessions, stage1, rollouts, engram_ids },
        dry_run,
    )
}

/// Forget memory artifacts matching a keyword query (`--query`).
pub fn forget_by_query(ctx: &Ctx, kw: &str, dry_run: bool) -> Result<ForgetReport> {
    let kw = kw.trim();
    if kw.is_empty() {
        bail!("query keyword must be non-empty");
    }
    let _lock = if dry_run {
        None
    } else {
        Some(
            MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?,
        )
    };

    let kw_lower = kw.to_lowercase();
    let mut sessions = BTreeSet::new();
    let mut stage1 = BTreeSet::new();
    let mut rollouts = BTreeMap::new();
    let mut engram_ids = BTreeSet::new();
    let mut topic_keys = BTreeSet::new();
    let mut scope_stems: BTreeSet<(String, String)> = BTreeSet::new();

    if let Ok(Some(reader)) = EngramReader::open(&ctx.engram_db_path()) {
        for id in reader.find_ids_matching_query(kw)? {
            engram_ids.insert(id);
            if let Ok(Some(tk)) = reader.topic_key_for_id(id)
                && let Some((scope, stem)) = parse_consolidated_topic(&tk)
            {
                scope_stems.insert(normalized_scope_stem(&scope, &stem));
            }
        }
    }

    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
        for row in db.all_stage1()? {
            let stem = stage1_stem(&row, ctx.current_time());
            let pair = normalized_scope_stem(&row.scope, &stem);
            let matched = row.raw_memory.to_lowercase().contains(&kw_lower)
                || row.rollout_summary.to_lowercase().contains(&kw_lower)
                || row
                    .rollout_slug
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(&kw_lower))
                || scope_stems.contains(&pair);
            if matched {
                topic_keys.insert(topic_key(&row.scope, &stem));
                scope_stems.insert(pair);
                sessions.insert(row.conversation_id.clone());
                stage1.insert((row.conversation_id, row.scope));
            }
        }
    }

    for (scope, stem, path) in all_rollout_files(&ctx.memory_root) {
        let pair = normalized_scope_stem(&scope, &stem);
        let content_hit = fs::read_to_string(&path)
            .is_ok_and(|c| c.to_lowercase().contains(&kw_lower));
        if stem.to_lowercase().contains(&kw_lower)
            || content_hit
            || scope_stems.contains(&pair)
        {
            if let Some(tid) = rollout_thread_id(&path) {
                sessions.insert(tid);
            }
            topic_keys.insert(topic_key(&scope, &stem));
            rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
        }
    }

    if let Ok(Some(reader)) = EngramReader::open(&ctx.engram_db_path()) {
        engram_ids.extend(exact_engram_ids_for_topic_keys(&reader, &topic_keys));
    }

    execute_forget(
        ctx,
        "query",
        kw,
        ForgetMatches { sessions, stage1, rollouts, engram_ids },
        dry_run,
    )
}

/// Forget a single Engram observation by ID (plus its paired consolidated rollout/stage1/session if any).
pub fn forget_by_engram_id(ctx: &Ctx, obs_id: i64, dry_run: bool) -> Result<ForgetReport> {
    if obs_id <= 0 {
        bail!("invalid engram observation id: {obs_id}");
    }
    let _lock = if dry_run {
        None
    } else {
        Some(
            MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
                .context("acquire memory workspace lock")?,
        )
    };

    let mut sessions = BTreeSet::new();
    let mut stage1 = BTreeSet::new();
    let mut rollouts = BTreeMap::new();
    let engram_ids = BTreeSet::from([obs_id]);

    let topic = EngramReader::open(&ctx.engram_db_path())
        .ok()
        .flatten()
        .and_then(|r| r.topic_key_for_id(obs_id).ok().flatten());

    if let Some(tk) = topic.as_deref()
        && let Some((scope, stem)) = parse_consolidated_topic(tk)
    {
        let target_pair = normalized_scope_stem(&scope, &stem);
        for (r_scope, r_stem, path) in all_rollout_files(&ctx.memory_root) {
            if normalized_scope_stem(&r_scope, &r_stem) == target_pair {
                if let Some(tid) = rollout_thread_id(&path) {
                    sessions.insert(tid);
                }
                rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
            }
        }
        if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
            for row in db.all_stage1()? {
                let r_stem = stage1_stem(&row, ctx.current_time());
                if normalized_scope_stem(&row.scope, &r_stem) == target_pair {
                    sessions.insert(row.conversation_id.clone());
                    stage1.insert((row.conversation_id, row.scope));
                }
            }
        }
    }

    execute_forget(
        ctx,
        "engram_id",
        &obs_id.to_string(),
        ForgetMatches { sessions, stage1, rollouts, engram_ids },
        dry_run,
    )
}

// ------------------------------------------------------------------------- reset

fn wipe_scope_dir(dir: &Path, keep_empty_layout: bool) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    if keep_empty_layout {
        fs::create_dir_all(dir.join("rollout_summaries"))
            .with_context(|| format!("recreate {}", dir.join("rollout_summaries").display()))?;
    }
    Ok(())
}

/// Completely reset a memory scope (`"global"`, `<repo_id>`, or `"all"`), wiping
/// summaries, rollouts, legacy V1 files, `stage1_outputs`, `sessions` watermarks,
/// matching `consolidated/<scope>/*` Engram observations, and resetting the git
/// baseline to a single fresh commit.
///
/// Backwards-compatible wrapper around [`reset_scope_with_opts`] with `keep_extensions = false`.
pub fn reset_scope(ctx: &Ctx, raw_scope: &str) -> Result<Value> {
    reset_scope_with_opts(ctx, raw_scope, false)
}

/// Reset a memory scope (`"global"`, `<repo_id>`, or `"all"`) with explicit control over
/// whether `extensions/` (including `ad_hoc/notes/` and custom extensions) are preserved
/// when `scope == "all"`.
pub fn reset_scope_with_opts(ctx: &Ctx, raw_scope: &str, keep_extensions: bool) -> Result<Value> {
    let scope = validate_scope(raw_scope)?;
    let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
        .context("acquire memory workspace lock")?;
    ensure_no_active_lease(ctx)?;
    let paths = ctx.memory_paths();
    paths.ensure_root_layout().context("initialize memory root")?;
    ensure_git_repo(paths.root()).context("initialize memory git repo")?;
    let _ = remove_workspace_diff(paths.root());

    if scope == "all" {
        wipe_scope_dir(&paths.global_dir(), true)?;
        let projects_dir = paths.projects_dir();
        if projects_dir.exists() {
            fs::remove_dir_all(&projects_dir)
                .with_context(|| format!("remove {}", projects_dir.display()))?;
        }
        fs::create_dir_all(&projects_dir)
            .with_context(|| format!("recreate {}", projects_dir.display()))?;
        if !keep_extensions {
            let ext_dir = paths.root().join("extensions");
            if ext_dir.exists() {
                fs::remove_dir_all(&ext_dir)
                    .with_context(|| format!("remove {}", ext_dir.display()))?;
            }
        }
        let staging = ctx.staging_root();
        if staging.exists() {
            fs::remove_dir_all(&staging)
                .with_context(|| format!("remove {}", staging.display()))?;
        }
    } else if scope == GLOBAL_SCOPE {
        wipe_scope_dir(&paths.global_dir(), true)?;
    } else {
        let dir = paths.scope_dir(&MemoryScope::Project(scope.clone()));
        wipe_scope_dir(&dir, false)?;
    }

    let db = StateDb::open_resilient(&ctx.state_db_path())?;
    let deleted_stage1 = if scope == "all" {
        db.delete_stage1_all()?
    } else {
        db.delete_stage1_for_scope(&scope)?
    };
    let reset_sessions = db.reset_sessions_for_scope(&scope)?;
    let reextract_project_sessions = if scope == GLOBAL_SCOPE {
        db.mark_project_sessions_for_global_reextract()?
    } else {
        0
    };
    let _ = db.delete_usage_for_scope(&scope);
    let wm_scope = (scope != "all").then_some(scope.as_str());
    let cleared_watermarks = db.clear_engram_watermarks_for_scope(wm_scope)?;
    let cleared_auto_triggers = db.clear_auto_trigger_meta(wm_scope)?;

    let prefix = if scope == "all" {
        CONSOLIDATED_TOPIC_PREFIX.to_string()
    } else {
        format!("{CONSOLIDATED_TOPIC_PREFIX}{scope}/")
    };
    let engram_ids = EngramReader::open(&ctx.engram_db_path())
        .ok()
        .flatten()
        .and_then(|r| r.find_ids_by_topic_prefix(&prefix).ok())
        .unwrap_or_default();
    let mut deleted_engram_ids = Vec::new();
    let mut engram_errors = Vec::new();
    if !engram_ids.is_empty() {
        match ctx.engram_bin() {
            Some(bin) => {
                for id in engram_ids {
                    match engram_delete(&bin, &ctx.engram_data_dir, id, true) {
                        Ok(()) => deleted_engram_ids.push(id),
                        Err(err) => engram_errors.push(format!("engram #{id}: {err:#}")),
                    }
                }
            }
            None => engram_errors.push("engram binary not found; skipped Engram hard deletion".to_string()),
        }
    }

    let commit_sha = reset_git_repository(paths.root(), &format!("memory: reset scope {scope}"))?;
    Ok(json!({
        "ok": true,
        "scope": scope,
        "keep_extensions": keep_extensions,
        "commit_sha": commit_sha,
        "deleted_stage1": deleted_stage1,
        "reset_sessions": reset_sessions,
        "reextract_project_sessions": reextract_project_sessions,
        "cleared_watermarks": cleared_watermarks,
        "cleared_auto_triggers": cleared_auto_triggers,
        "deleted_engram_ids": deleted_engram_ids,
        "engram_errors": engram_errors,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_db::{SessionRow, now_rfc3339, status};
    use tempfile::TempDir;

    #[test]
    fn active_lease_blocks_mutating_control_operations_with_workspace_busy() {
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        let db = StateDb::open(&ctx.state_db_path()).unwrap();
        let exp = now_rfc3339(ctx.now + chrono::Duration::minutes(20));
        db.start_run_with_lease("run-active", "repo-a", Path::new("/tmp/s"), "run-active", &exp, ctx.now)
            .unwrap();
        drop(db);

        let err_add = note_add(&ctx, "pref", "hello").unwrap_err().to_string();
        assert!(err_add.contains("WorkspaceBusy"), "{err_add}");

        let err_rm = note_rm(&ctx, "2026-01-01T00-00-00-pref.md").unwrap_err().to_string();
        assert!(err_rm.contains("WorkspaceBusy"), "{err_rm}");

        let err_forget = forget_by_session(&ctx, "s1", false).unwrap_err().to_string();
        assert!(err_forget.contains("WorkspaceBusy"), "{err_forget}");

        let err_reset = reset_scope_with_opts(&ctx, "all", false).unwrap_err().to_string();
        assert!(err_reset.contains("WorkspaceBusy"), "{err_reset}");

        // Dry-run forget still works read-only.
        assert!(forget_by_session(&ctx, "s1", true).unwrap().dry_run);
    }

    #[test]
    fn forget_creates_tombstone_cleans_usage_scrubs_summary_and_resets_git() {
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        let paths = ctx.memory_paths();
        paths.ensure_root_layout().unwrap();
        ensure_git_repo(paths.root()).unwrap();

        let repo_id = "demo__12345678";
        let proj_dir = paths.project_dir(repo_id);
        fs::create_dir_all(proj_dir.join("rollout_summaries")).unwrap();
        let rollout_name = "2026-12-20_secret-topic-Ab12.md";
        let rollout_path = proj_dir.join("rollout_summaries").join(rollout_name);
        fs::write(
            &rollout_path,
            "thread_id: conv-secret\nupdated_at: 2026-12-20T00:00:00Z\n\nSecret details SECRET_TOKEN_99.\n",
        )
        .unwrap();
        let summary_path = proj_dir.join("memory_summary.md");
        fs::write(
            &summary_path,
            format!(
                "v1\n\n## User Profile\nDev\n\n## User preferences\n- Keep offline\n\n## General Tips\n- Check tests\n\n## What's in Memory\n- rollout_summaries/{rollout_name} — Secret work; thread_id=conv-secret\n  - Sub-bullet about SECRET_TOKEN_99\n- Keep unrelated line\n"
            ),
        )
        .unwrap();
        reset_git_repository(paths.root(), "initial").unwrap();

        let db = StateDb::open(&ctx.state_db_path()).unwrap();
        db.upsert_session(
            &SessionRow {
                conversation_id: "conv-secret".into(),
                source_path: Some("/t.jsonl".into()),
                repo_id: Some(repo_id.into()),
                last_mtime: Some(100.0),
                last_line_count: Some(5),
                consolidated_at: Some(now_rfc3339(ctx.now)),
                status: Some(status::CONSOLIDATED.into()),
                run_id: Some("r1".into()),
                fail_count: 0,
                retry_after: None,
                last_error: None,
            },
            ctx.now,
        )
        .unwrap();
        db.record_usage(
            &format!("file:projects/{repo_id}/rollout_summaries/{rollout_name}"),
            "file",
            Some(repo_id),
            ctx.now,
        )
        .unwrap();
        drop(db);

        let report = forget_by_session(&ctx, "conv-secret", false).unwrap();
        assert_eq!(report.deleted_sessions, 1);
        assert_eq!(report.deleted_rollouts.len(), 1);
        assert_eq!(report.cleaned_summaries, vec![format!("projects/{repo_id}/memory_summary.md")]);
        assert!(report.commit_sha.is_some());
        assert!(!rollout_path.exists());

        // Summary keeps v1 + 4 headings and unrelated content, but removes forgotten citation + sub-bullet.
        let cleaned = fs::read_to_string(&summary_path).unwrap();
        assert!(cleaned.starts_with("v1\n"));
        for h in REQUIRED_SUMMARY_HEADINGS {
            assert!(cleaned.contains(h), "missing heading {h} in:\n{cleaned}");
        }
        assert!(!cleaned.contains(rollout_name), "{cleaned}");
        assert!(!cleaned.contains("SECRET_TOKEN_99"), "{cleaned}");
        assert!(cleaned.contains("Keep unrelated line"), "{cleaned}");

        // Session row stays as permanent 'forgotten' tombstone and usage row is removed.
        let db = StateDb::open_readonly(&ctx.state_db_path()).unwrap().unwrap();
        let srow = db.get_session("conv-secret").unwrap().unwrap();
        assert_eq!(srow.status.as_deref(), Some(status::FORGOTTEN));
        assert!(
            db.usage(&format!("file:projects/{repo_id}/rollout_summaries/{rollout_name}"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reset_scope_with_opts_handles_keep_extensions_watermarks_and_global_reextract() {
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        note_add(&ctx, "keep-me", "User prefers Rust").unwrap();
        let custom_ext = ctx.memory_root.join("extensions/jira/instructions.md");
        fs::create_dir_all(custom_ext.parent().unwrap()).unwrap();
        fs::write(&custom_ext, "# Jira\n").unwrap();
        fs::create_dir_all(ctx.staging_root().join("old-run")).unwrap();

        let db = StateDb::open(&ctx.state_db_path()).unwrap();
        db.upsert_session(
            &SessionRow {
                conversation_id: "proj-s1".into(),
                source_path: Some("/p.jsonl".into()),
                repo_id: Some("demo__12345678".into()),
                last_mtime: Some(100.0),
                last_line_count: Some(5),
                consolidated_at: Some(now_rfc3339(ctx.now)),
                status: Some(status::CONSOLIDATED.into()),
                run_id: Some("r1".into()),
                fail_count: 0,
                retry_after: None,
                last_error: None,
            },
            ctx.now,
        )
        .unwrap();
        db.finish_run("r1", "global", 1, 0, None, Some(10), Some("2026-12-20T00:00:00Z"), ctx.now)
            .unwrap();
        db.set_meta(&StateDb::auto_trigger_meta_key(None), "2026-12-23T00:00:00Z").unwrap();
        drop(db);

        // 1) reset --scope global marks project sessions for global re-extract and clears global watermarks/cooldown.
        let r_glob = reset_scope_with_opts(&ctx, "global", false).unwrap();
        assert_eq!(r_glob["reextract_project_sessions"], json!(1));
        assert!(r_glob["cleared_watermarks"].as_u64().unwrap() >= 1);
        assert_eq!(r_glob["cleared_auto_triggers"], json!(1));
        let db = StateDb::open_readonly(&ctx.state_db_path()).unwrap().unwrap();
        assert!(db.get_session("proj-s1").unwrap().unwrap().consolidated_at.is_none());
        assert!(db.get_meta(&StateDb::auto_trigger_meta_key(None)).unwrap().is_none());
        drop(db);

        // 2) reset --scope all --keep-extensions preserves extensions/ while wiping .staging/.
        let r_keep = reset_scope_with_opts(&ctx, "all", true).unwrap();
        assert_eq!(r_keep["keep_extensions"], json!(true));
        assert!(custom_ext.is_file(), "keep_extensions=true must preserve extensions/");
        assert!(!ctx.staging_root().exists(), "reset all must wipe .staging/");

        // 3) reset --scope all (keep_extensions=false) wipes extensions/ completely.
        let r_wipe = reset_scope_with_opts(&ctx, "all", false).unwrap();
        assert_eq!(r_wipe["keep_extensions"], json!(false));
        assert!(!ctx.memory_root.join("extensions").exists());
    }

    #[test]
    fn scrub_summary_for_forget_enforces_exact_thread_id_boundaries() {
        let md = concat!(
            "v1\n\n## User Profile\nDev\n\n## User preferences\n- p\n\n## General Tips\n- t\n\n## What's in Memory\n",
            "- item 1; thread_id=s1\n",
            "  - sub-bullet for s1\n",
            "- item 2 (thread_id=s1)\n",
            "- item 10; thread_id=s10\n",
            "- item extra; thread_id=s1-extra\n",
            "- item under; thread_id=s1_alt\n",
        );
        let tids = BTreeSet::from(["s1".to_string()]);
        let cleaned = scrub_summary_for_forget(md, &BTreeSet::new(), &tids, None).unwrap();
        assert!(!cleaned.contains("item 1;"), "{cleaned}");
        assert!(!cleaned.contains("sub-bullet for s1"), "{cleaned}");
        assert!(!cleaned.contains("item 2 (thread_id=s1)"), "{cleaned}");
        assert!(cleaned.contains("item 10; thread_id=s10"), "{cleaned}");
        assert!(cleaned.contains("item extra; thread_id=s1-extra"), "{cleaned}");
        assert!(cleaned.contains("item under; thread_id=s1_alt"), "{cleaned}");
    }

    #[cfg(unix)]
    #[test]
    fn forget_matches_mixed_case_hash4_against_engram_lowercased_topic_keys() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let mock = tmp.path().join("mock-engram");
        fs::write(
            &mock,
            r#"#!/usr/bin/env python3
import os, sqlite3, sys
db = os.path.join(os.environ["ENGRAM_DATA_DIR"], "engram.db")
conn = sqlite3.connect(db)
args = sys.argv[1:]
if args[0] == "delete":
    obs_id = int(args[1])
    if "--hard" in args[2:]:
        conn.execute("DELETE FROM observations WHERE id = ?", (obs_id,))
    else:
        conn.execute("UPDATE observations SET deleted_at = '2026-12-25 00:00:00' WHERE id = ?", (obs_id,))
    conn.commit()
"#,
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();
        ctx.engram_bin_override = Some(mock);

        let paths = ctx.memory_paths();
        paths.ensure_root_layout().unwrap();
        ensure_git_repo(paths.root()).unwrap();

        let repo_id = "demo-repo__682b7cf6";
        let proj_rollouts = paths.project_dir(repo_id).join("rollout_summaries");
        fs::create_dir_all(&proj_rollouts).unwrap();

        // Find two conversation IDs whose derived rollout stem contains uppercase letters in `-<hash4>`.
        let ts = now_rfc3339(ctx.now);
        let mut mixed_cases = Vec::new();
        for idx in 0..100 {
            let cid = format!("conv-hash4-case-{idx}");
            let row = Stage1Row {
                conversation_id: cid.clone(),
                scope: repo_id.into(),
                raw_memory: format!("raw {cid}"),
                rollout_summary: format!("summary {cid}"),
                rollout_slug: Some("ringbuffer_v2_wraparound_fix".into()),
                rollout_path: None,
                cwd: None,
                git_branch: None,
                first_seen_at: Some(ts.clone()),
                source_updated_at: Some(ts.clone()),
                generated_at: Some(ts.clone()),
                run_id: Some("r1".into()),
            };
            let stem = stage1_stem(&row, ctx.now);
            if stem.chars().any(|c| c.is_ascii_uppercase()) {
                mixed_cases.push((row, stem));
                if mixed_cases.len() == 2 {
                    break;
                }
            }
        }
        assert_eq!(mixed_cases.len(), 2);

        let (row_sess, stem_sess) = &mixed_cases[0];
        let (row_eid, stem_eid) = &mixed_cases[1];

        let file_sess = proj_rollouts.join(format!("{stem_sess}.md"));
        let file_eid = proj_rollouts.join(format!("{stem_eid}.md"));
        fs::write(&file_sess, format!("thread_id: {}\nupdated_at: {ts}\n\nSess body\n", row_sess.conversation_id))
            .unwrap();
        fs::write(&file_eid, format!("thread_id: {}\nupdated_at: {ts}\n\nEid body\n", row_eid.conversation_id))
            .unwrap();

        // Also seed a standalone mixed-case `-wmdC` rollout for `forget --topic`.
        let topic_stem = "2026-12-25_foo-wmdC";
        let file_topic = proj_rollouts.join(format!("{topic_stem}.md"));
        fs::write(&file_topic, format!("thread_id: conv-topic-wmdc\nupdated_at: {ts}\n\nTopic body\n")).unwrap();
        reset_git_repository(paths.root(), "seed").unwrap();

        let db = StateDb::open(&ctx.state_db_path()).unwrap();
        for row in [row_sess, row_eid] {
            db.upsert_stage1(row).unwrap();
            db.upsert_session(
                &SessionRow {
                    conversation_id: row.conversation_id.clone(),
                    source_path: Some("/t.jsonl".into()),
                    repo_id: Some(repo_id.into()),
                    last_mtime: Some(100.0),
                    last_line_count: Some(5),
                    consolidated_at: Some(ts.clone()),
                    status: Some(status::CONSOLIDATED.into()),
                    run_id: Some("r1".into()),
                    fail_count: 0,
                    retry_after: None,
                    last_error: None,
                },
                ctx.now,
            )
            .unwrap();
        }
        drop(db);

        // Seed engram.db with unconditionally LOWERCASED topic_keys (matching real engram 3.9.0!).
        fs::create_dir_all(&ctx.engram_data_dir).unwrap();
        let econn = rusqlite::Connection::open(ctx.engram_db_path()).unwrap();
        econn
            .execute_batch(
                "CREATE TABLE observations (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT, title TEXT, content TEXT,
                    project TEXT, scope TEXT, topic_key TEXT, deleted_at TEXT);",
            )
            .unwrap();
        let lower_tk_sess = format!("consolidated/{repo_id}/{}", sanitize_topic_stem(stem_sess).to_ascii_lowercase());
        let lower_tk_eid = format!("consolidated/{repo_id}/{}", sanitize_topic_stem(stem_eid).to_ascii_lowercase());
        let lower_tk_topic = format!("consolidated/{repo_id}/2026-12-25_foo-wmdc");
        for (title, tk) in [
            ("Obs Sess", &lower_tk_sess),
            ("Obs Eid", &lower_tk_eid),
            ("Obs Topic", &lower_tk_topic),
        ] {
            econn
                .execute(
                    "INSERT INTO observations (type, title, content, project, scope, topic_key) VALUES ('summary', ?1, 'body', 'demo-repo', 'project', ?2)",
                    rusqlite::params![title, tk],
                )
                .unwrap();
        }
        drop(econn);

        // 1) forget --session finds and deletes lowercased engram row #1 + mixed-case rollout + stage1.
        let r_sess = forget_by_session(&ctx, &row_sess.conversation_id, false).unwrap();
        assert_eq!(r_sess.matched_engram_ids, vec![1], "{r_sess:?}");
        assert_eq!(r_sess.deleted_engram_ids, vec![1], "{r_sess:?}");
        assert_eq!(r_sess.deleted_rollouts.len(), 1);
        assert_eq!(r_sess.deleted_stage1, 1);
        assert!(!file_sess.exists());

        // 2) forget --engram-id 2 (lowercased topic_key in engram.db) deletes mixed-case rollout + stage1 + session.
        let r_eid = forget_by_engram_id(&ctx, 2, false).unwrap();
        assert_eq!(r_eid.deleted_engram_ids, vec![2], "{r_eid:?}");
        assert_eq!(r_eid.deleted_rollouts.len(), 1, "{r_eid:?}");
        assert_eq!(r_eid.deleted_stage1, 1, "{r_eid:?}");
        assert_eq!(r_eid.deleted_sessions, 1, "{r_eid:?}");
        assert!(!file_eid.exists());

        // 3) forget --topic with mixed-case `-wmdC` matches lowercased engram row #3 + mixed-case rollout on disk.
        let r_topic = forget_by_topic(&ctx, &format!("consolidated/{repo_id}/2026-12-25_foo-wmdC"), false).unwrap();
        assert_eq!(r_topic.deleted_engram_ids, vec![3], "{r_topic:?}");
        assert_eq!(r_topic.deleted_rollouts.len(), 1, "{r_topic:?}");
        assert!(!file_topic.exists());

        // 4) Non-ASCII topic keys crossing byte index 13 must never panic in parse_consolidated_topic.
        assert_eq!(parse_consolidated_topic("中文记忆主题测试/abc"), None);
        assert_eq!(parse_consolidated_topic("中文记忆主题测试"), None);
        assert_eq!(
            parse_consolidated_topic("CONSOLIDATED/global/2026-12-25_foo-wmdC"),
            Some(("global".to_string(), "2026-12-25_foo-wmdC".to_string()))
        );
    }
}
