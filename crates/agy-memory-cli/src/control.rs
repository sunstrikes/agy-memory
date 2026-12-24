//! User-facing control commands: `note add/list/rm`, `forget`, and `reset`.
//!
//! Functions in this module are also exported for reuse by the Wave 3 UI backend.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use codex_memory_core::extensions::{add_ad_hoc_note, list_ad_hoc_notes, remove_ad_hoc_note};
use codex_memory_core::storage::{MemoryScope, rollout_summary_file_stem};
use codex_memory_core::workspace::{ensure_git_repo, reset_git_repository};
use codex_memory_core::workspace_lock::MemoryWorkspaceLock;
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::Ctx;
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
    pub engram_errors: Vec<String>,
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
    let paths = ctx.memory_paths();
    paths.ensure_root_layout().context("initialize memory root")?;
    let note = add_ad_hoc_note(paths.root(), slug, content, ctx.now)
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
        .to_string()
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
    let rec = codex_memory_core::phase1_output::Stage1Record {
        thread_id: row.conversation_id.clone(),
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
        if let Ok(found) = reader.find_ids_by_topic_prefix(tk) {
            for id in found {
                if reader.topic_key_for_id(id).ok().flatten().as_deref() == Some(tk.as_str()) {
                    ids.insert(id);
                }
            }
        }
    }
    ids
}

fn parse_consolidated_topic(tk: &str) -> Option<(String, String)> {
    let rest = tk.strip_prefix(CONSOLIDATED_TOPIC_PREFIX)?;
    let (scope, stem) = rest.split_once('/')?;
    if scope.is_empty() || stem.is_empty() || stem.contains('/') {
        return None;
    }
    Some((scope.to_string(), stem.to_string()))
}

struct ForgetMatches {
    sessions: BTreeSet<String>,
    stage1: BTreeSet<(String, String)>,
    rollouts: BTreeMap<String, PathBuf>,
    engram_ids: BTreeSet<i64>,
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

    if !stage1.is_empty() || !sessions.is_empty() {
        let db = StateDb::open_resilient(&ctx.state_db_path())?;
        for (conv_id, scope) in &stage1 {
            db.delete_stage1(conv_id, scope)?;
            report.deleted_stage1 += 1;
        }
        for conv_id in &sessions {
            report.deleted_sessions += db.reset_session_for_conversation(conv_id)?;
        }
    }

    for (rel, path) in &rollouts {
        match fs::remove_file(path) {
            Ok(()) => report.deleted_rollouts.push(rel.clone()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("remove {}", path.display())),
        }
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
                let stem = stage1_stem(&row, ctx.now);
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
    let mut matched_scope_stems: BTreeSet<(String, String)> = BTreeSet::new();

    if let Some((scope, stem)) = parse_consolidated_topic(key) {
        matched_scope_stems.insert((scope, sanitize_topic_stem(&stem)));
    }

    if let Ok(Some(reader)) = EngramReader::open(&ctx.engram_db_path()) {
        for id in reader.find_ids_by_topic_prefix(key)? {
            engram_ids.insert(id);
            if let Ok(Some(tk)) = reader.topic_key_for_id(id)
                && let Some((scope, stem)) = parse_consolidated_topic(&tk)
            {
                matched_scope_stems.insert((scope, sanitize_topic_stem(&stem)));
            }
        }
    }

    let key_lower = key.to_ascii_lowercase();
    for (scope, stem, path) in all_rollout_files(&ctx.memory_root) {
        let tk = topic_key(&scope, &stem);
        let hit = tk.starts_with(key)
            || tk.to_ascii_lowercase().starts_with(&key_lower)
            || matched_scope_stems.contains(&(scope.clone(), sanitize_topic_stem(&stem)));
        if hit {
            if let Some(tid) = rollout_thread_id(&path) {
                sessions.insert(tid);
            }
            rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
            matched_scope_stems.insert((scope, sanitize_topic_stem(&stem)));
        }
    }

    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
        for row in db.all_stage1()? {
            let stem = stage1_stem(&row, ctx.now);
            let tk = topic_key(&row.scope, &stem);
            let norm = sanitize_topic_stem(&stem);
            if tk.starts_with(key)
                || tk.to_ascii_lowercase().starts_with(&key_lower)
                || matched_scope_stems.contains(&(row.scope.clone(), norm))
            {
                sessions.insert(row.conversation_id.clone());
                stage1.insert((row.conversation_id, row.scope));
            }
        }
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
                scope_stems.insert((scope, sanitize_topic_stem(&stem)));
            }
        }
    }

    if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
        for row in db.all_stage1()? {
            let stem = stage1_stem(&row, ctx.now);
            let norm = sanitize_topic_stem(&stem);
            let matched = row.raw_memory.to_lowercase().contains(&kw_lower)
                || row.rollout_summary.to_lowercase().contains(&kw_lower)
                || row
                    .rollout_slug
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(&kw_lower))
                || scope_stems.contains(&(row.scope.clone(), norm.clone()));
            if matched {
                topic_keys.insert(topic_key(&row.scope, &stem));
                scope_stems.insert((row.scope.clone(), norm));
                sessions.insert(row.conversation_id.clone());
                stage1.insert((row.conversation_id, row.scope));
            }
        }
    }

    for (scope, stem, path) in all_rollout_files(&ctx.memory_root) {
        let norm = sanitize_topic_stem(&stem);
        let content_hit = fs::read_to_string(&path)
            .is_ok_and(|c| c.to_lowercase().contains(&kw_lower));
        if stem.to_lowercase().contains(&kw_lower)
            || content_hit
            || scope_stems.contains(&(scope.clone(), norm))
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
        let target_norm = sanitize_topic_stem(&stem);
        for (r_scope, r_stem, path) in all_rollout_files(&ctx.memory_root) {
            if r_scope == scope && sanitize_topic_stem(&r_stem) == target_norm {
                if let Some(tid) = rollout_thread_id(&path) {
                    sessions.insert(tid);
                }
                rollouts.insert(rel_to_root(&ctx.memory_root, &path), path);
            }
        }
        if let Ok(Some(db)) = StateDb::open_readonly(&ctx.state_db_path()) {
            for row in db.stage1_for_scope(&scope)? {
                let r_stem = stage1_stem(&row, ctx.now);
                if sanitize_topic_stem(&r_stem) == target_norm {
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
/// handbooks, rollouts, `raw_memories.md`, `stage1_outputs`, `sessions` watermarks,
/// matching `consolidated/<scope>/*` Engram observations, and resetting the git
/// baseline to a single fresh commit.
pub fn reset_scope(ctx: &Ctx, raw_scope: &str) -> Result<Value> {
    let scope = validate_scope(raw_scope)?;
    let _lock = MemoryWorkspaceLock::acquire_with_timeout(&ctx.memory_root, WORKSPACE_LOCK_TIMEOUT)
        .context("acquire memory workspace lock")?;
    let paths = ctx.memory_paths();
    paths.ensure_root_layout().context("initialize memory root")?;
    ensure_git_repo(paths.root()).context("initialize memory git repo")?;

    if scope == "all" {
        wipe_scope_dir(&paths.global_dir(), true)?;
        let projects_dir = paths.projects_dir();
        if projects_dir.exists() {
            fs::remove_dir_all(&projects_dir)
                .with_context(|| format!("remove {}", projects_dir.display()))?;
        }
        fs::create_dir_all(&projects_dir)
            .with_context(|| format!("recreate {}", projects_dir.display()))?;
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
    let _ = db.delete_usage_for_scope(&scope);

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
        "commit_sha": commit_sha,
        "deleted_stage1": deleted_stage1,
        "reset_sessions": reset_sessions,
        "deleted_engram_ids": deleted_engram_ids,
        "engram_errors": engram_errors,
    }))
}
