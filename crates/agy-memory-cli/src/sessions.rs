//! Session selection shared by `hook session-start` (backlog count),
//! `consolidate prepare` (actual selection), `import scan/run`, and the UI.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Ctx;
use crate::external_sessions::{
    DiscoveredExternalFile, ExternalSourceKind, QuickScanMeta, SessionSource,
    default_ignore_paths, discover_external_files_with_lock_cutoff, parse_external_session,
    quick_scan_external_file, resolve_external_repo, sanitize_git_remote_url, secs_f64_to_rfc3339,
};
use crate::repo_id::RepoInfo;
use crate::state_db::{ExternalSessionCacheRow, SessionRow, StateDb, parse_utc_timestamp};
use crate::transcript::{
    ConversationIndex, EligibilityOpts, ParsedTranscript, RepoResolver, SessionFile,
    THREAD_SCAN_LIMIT, discover_sessions, infer_workspace_from_paths, is_eligible, parse_transcript,
};

/// Which session sources a selection or consolidation run should include.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SourceSelection {
    /// Antigravity + any external sources enabled in `config.json` (`external_sources.*.enabled`).
    #[default]
    Configured,
    /// Antigravity transcripts only.
    AntigravityOnly,
    /// Only the listed external sources (used by `agy-memory import run`).
    ExternalOnly(Vec<ExternalSourceKind>),
    /// Explicit combination of Antigravity and external sources.
    Explicit {
        include_antigravity: bool,
        external: Vec<ExternalSourceKind>,
    },
}

impl SourceSelection {
    pub fn includes_antigravity(&self) -> bool {
        match self {
            SourceSelection::Configured | SourceSelection::AntigravityOnly => true,
            SourceSelection::ExternalOnly(_) => false,
            SourceSelection::Explicit { include_antigravity, .. } => *include_antigravity,
        }
    }

    pub fn is_external_only(&self) -> bool {
        matches!(
            self,
            SourceSelection::ExternalOnly(_)
                | SourceSelection::Explicit { include_antigravity: false, .. }
        )
    }

    pub fn external_kinds(&self, ctx: &Ctx) -> Vec<ExternalSourceKind> {
        match self {
            SourceSelection::Configured => ctx.external_sources.enabled_sources(),
            SourceSelection::AntigravityOnly => Vec::new(),
            SourceSelection::ExternalOnly(kinds)
            | SourceSelection::Explicit { external: kinds, .. } => kinds.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateSession {
    #[serde(flatten)]
    pub file: SessionFile,
    pub source_kind: SessionSource,
    pub source_id: String,
    /// `None` = not associated with any repository (global scope only).
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engram_project: Option<String>,
    pub workspace: Option<PathBuf>,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_remote_url: Option<String>,
    #[serde(default)]
    pub active_lock: bool,
}

/// Unified parsed transcript plus external filter flags discovered during full parsing.
#[derive(Debug, Clone)]
pub struct ParsedUnitTranscript {
    pub transcript: ParsedTranscript,
    pub is_subagent: bool,
    pub is_migrated_copy: bool,
    pub is_consolidation: bool,
}

/// Parse a session transcript regardless of whether it originated in Antigravity or an external agent.
pub fn parse_unit_transcript(
    source_kind: SessionSource,
    path: &Path,
) -> Result<ParsedUnitTranscript> {
    match source_kind.as_external() {
        None => Ok(ParsedUnitTranscript {
            transcript: parse_transcript(path)?,
            is_subagent: false,
            is_migrated_copy: false,
            is_consolidation: false,
        }),
        Some(ext) => {
            let parsed = parse_external_session(ext, path)?;
            Ok(ParsedUnitTranscript {
                transcript: parsed.transcript,
                is_subagent: parsed.is_subagent,
                is_migrated_copy: parsed.is_migrated_copy,
                is_consolidation: parsed.is_consolidation,
            })
        }
    }
}

/// Load session watermarks without creating or mutating `state.db`.
pub fn load_session_rows(ctx: &Ctx) -> HashMap<String, SessionRow> {
    load_session_rows_with_timeout(ctx, Duration::from_millis(2000))
}

/// Like [`load_session_rows`], with a caller-specified SQLite busy timeout.
pub fn load_session_rows_with_timeout(ctx: &Ctx, busy: Duration) -> HashMap<String, SessionRow> {
    let path = ctx.state_db_path();
    match StateDb::open_readonly_with_timeout(&path, busy) {
        Ok(Some(db)) => match db.all_sessions() {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("agy-memory: cannot read state.db sessions: {err:#}");
                HashMap::new()
            }
        },
        Ok(None) => HashMap::new(),
        Err(err) => {
            eprintln!("agy-memory: cannot read state.db sessions: {err:#}");
            HashMap::new()
        }
    }
}

/// Load cached external fast-scan metadata without creating or mutating `state.db`.
pub fn load_external_cache(ctx: &Ctx) -> HashMap<String, ExternalSessionCacheRow> {
    let path = ctx.state_db_path();
    match StateDb::open_readonly_with_timeout(&path, Duration::from_millis(500)) {
        Ok(Some(db)) => db.load_external_cache().unwrap_or_default(),
        Ok(None) | Err(_) => HashMap::new(),
    }
}

fn persist_external_cache(ctx: &Ctx, updates: &[ExternalSessionCacheRow]) {
    if updates.is_empty() {
        return;
    }
    if let Ok(db) = StateDb::open_resilient(&ctx.state_db_path()) {
        let _ = db.upsert_external_cache_batch(updates, ctx.current_time());
    }
}

fn persist_external_cache_best_effort(ctx: &Ctx, updates: &[ExternalSessionCacheRow]) {
    if updates.is_empty() || !ctx.state_db_path().is_file() {
        return;
    }
    if let Ok(db) = StateDb::open_with_timeout(&ctx.state_db_path(), Duration::from_millis(300)) {
        let _ = db.upsert_external_cache_batch(updates, ctx.current_time());
    }
}

pub fn load_index(ctx: &Ctx) -> ConversationIndex {
    let app_dirs: Vec<PathBuf> = ctx
        .brain_dirs
        .iter()
        .filter_map(|b| b.parent().map(PathBuf::from))
        .collect();
    ConversationIndex::load(&app_dirs)
}

/// Like [`load_index`], with caller-bounded SQLite busy timeout and retry delays.
pub fn load_index_with_timeout(
    ctx: &Ctx,
    busy_timeout_ms: u64,
    retry_delays_ms: &[u64],
) -> ConversationIndex {
    let app_dirs: Vec<PathBuf> = ctx
        .brain_dirs
        .iter()
        .filter_map(|b| b.parent().map(PathBuf::from))
        .collect();
    ConversationIndex::load_with_busy_timeout(&app_dirs, busy_timeout_ms, retry_delays_ms)
}

type ExternalRepoCache = HashMap<(Option<PathBuf>, Option<String>), (Option<PathBuf>, Option<RepoInfo>)>;

fn resolve_external_repo_cached(
    cache: &mut ExternalRepoCache,
    cwd: Option<&Path>,
    git_remote_url: Option<&str>,
    home: &Path,
    ignore: &[PathBuf],
) -> (Option<PathBuf>, Option<RepoInfo>) {
    let key = (cwd.map(Path::to_path_buf), git_remote_url.map(str::to_string));
    if let Some(hit) = cache.get(&key) {
        return hit.clone();
    }
    let resolved = resolve_external_repo(cwd, git_remote_url, &[], home, ignore);
    cache.insert(key, resolved.clone());
    resolved
}

const PARALLEL_QUICK_SCAN_THRESHOLD: usize = 4;
const MAX_QUICK_SCAN_THREADS: usize = 6;

fn quick_scan_uncached_batch(
    kind: ExternalSourceKind,
    files: &[(usize, &DiscoveredExternalFile)],
    home: &Path,
) -> Vec<(usize, QuickScanMeta)> {
    if files.len() < PARALLEL_QUICK_SCAN_THRESHOLD {
        return files
            .iter()
            .map(|&(idx, dfile)| (idx, quick_scan_external_file(kind, &dfile.path, dfile.mtime, dfile.size, home)))
            .collect();
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, MAX_QUICK_SCAN_THREADS)
        .min(files.len());
    let chunk_size = files.len().div_ceil(threads);
    std::thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(chunk_size)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|&(idx, dfile)| {
                            (idx, quick_scan_external_file(kind, &dfile.path, dfile.mtime, dfile.size, home))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(files.len());
        for h in handles {
            if let Ok(part) = h.join() {
                out.extend(part);
            }
        }
        out
    })
}

fn cache_matches(entry: &ExternalSessionCacheRow, file: &DiscoveredExternalFile) -> bool {
    entry.size == file.size
        && (entry.mtime - file.mtime).abs() < 0.001
        && entry.source_kind == file.source_kind.as_str()
}

fn cache_row_to_meta(entry: &ExternalSessionCacheRow, kind: ExternalSourceKind) -> QuickScanMeta {
    QuickScanMeta {
        source_kind: kind,
        source_id: entry.source_id.clone().unwrap_or_default(),
        conversation_id: entry.conversation_id.clone().unwrap_or_default(),
        cwd: entry.cwd.as_ref().filter(|s| !s.is_empty()).map(PathBuf::from),
        git_branch: entry.git_branch.clone(),
        git_remote_url: entry.git_remote_url.clone(),
        title: entry.title.clone(),
        created_at: entry.created_at.clone(),
        skip_reason: entry.skip_reason.clone(),
    }
}

fn meta_to_cache_row(
    file: &DiscoveredExternalFile,
    meta: &QuickScanMeta,
    repo_id: Option<&str>,
) -> ExternalSessionCacheRow {
    ExternalSessionCacheRow {
        source_path: file.path.to_string_lossy().to_string(),
        source_kind: file.source_kind.as_str().to_string(),
        mtime: file.mtime,
        size: file.size,
        source_id: Some(meta.source_id.clone()),
        conversation_id: Some(meta.conversation_id.clone()),
        cwd: meta.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
        repo_id: repo_id.map(str::to_string),
        git_branch: meta.git_branch.clone(),
        git_remote_url: meta
            .git_remote_url
            .as_deref()
            .and_then(sanitize_git_remote_url),
        title: meta.title.clone(),
        created_at: meta.created_at.clone(),
        skip_reason: meta.skip_reason.clone(),
    }
}

/// Evaluate whether an external session file's state.db row makes it eligible for consolidation/import.
fn external_state_eligible(
    mtime: f64,
    state: Option<&SessionRow>,
    opts: &EligibilityOpts,
) -> bool {
    match state {
        None => true,
        Some(row) => {
            if row.status.as_deref() == Some("forgotten") {
                return false;
            }
            let mtime_advanced = row.last_mtime.is_none_or(|last| mtime > last + 0.5);
            if row.status.as_deref() == Some("failed") {
                if row.fail_count >= opts.max_fail_count {
                    return false;
                }
                if let Some(retry_str) = row.retry_after.as_deref()
                    && let Some(retry_at) = parse_utc_timestamp(retry_str)
                    && retry_at > opts.now
                {
                    return false;
                }
                true
            } else {
                if let Some(retry_str) = row.retry_after.as_deref()
                    && let Some(retry_at) = parse_utc_timestamp(retry_str)
                    && retry_at > opts.now
                    && !mtime_advanced
                {
                    return false;
                }
                row.consolidated_at.is_none() || mtime_advanced
            }
        }
    }
}

fn is_skip_reason_allowed(skip_reason: Option<&str>, include_subagents: bool) -> bool {
    match skip_reason {
        None => true,
        Some("subagent") => include_subagents,
        Some(_) => false,
    }
}

/// Unified multi-source session selection (newest first) supporting Antigravity + Claude Code / DSH / Codex.
#[allow(clippy::too_many_arguments)]
pub fn eligible_sessions_with_selection(
    ctx: &Ctx,
    rows: &HashMap<String, SessionRow>,
    index: &ConversationIndex,
    target_repo: Option<&str>,
    opts: &EligibilityOpts,
    limit: usize,
    infer_from_transcript: bool,
    selection: &SourceSelection,
    session_ids: Option<&HashSet<String>>,
    include_archived_override: Option<bool>,
    update_cache: bool,
) -> Vec<CandidateSession> {
    if limit == 0 {
        return Vec::new();
    }
    let mut resolver = RepoResolver::new();
    let ignore = default_ignore_paths(&ctx.home, &ctx.memory_root);
    let now_secs = opts.now.timestamp_millis() as f64 / 1000.0;
    let mut combined: Vec<CandidateSession> = Vec::new();
    let explicit_mode = session_ids.is_some();

    // 1. Antigravity sessions
    if selection.includes_antigravity() {
        let mut agy_added = 0usize;
        for file in discover_sessions(&ctx.brain_dirs) {
            if let Some(wanted) = session_ids
                && !wanted.contains(&file.conversation_id)
            {
                continue;
            }
            let mut effective_opts = opts.clone();
            if effective_opts.days <= 0 {
                effective_opts.days = 36_500;
            }
            if !is_eligible(&file, rows.get(&file.conversation_id), index, &effective_opts) {
                continue;
            }
            let mut workspace = index.workspace_for_dir(&file.conversation_id, &file.app_data_dir);
            if workspace.is_none()
                && infer_from_transcript
                && let Ok(parsed) = parse_transcript(&file.transcript_path)
            {
                workspace = infer_workspace_from_paths(&parsed.path_hints, &ignore, &ctx.home);
            }
            let repo_id = workspace.as_deref().map(|ws| resolver.repo_for_workspace(ws));
            let matches = match (target_repo, repo_id.as_deref()) {
                (None, _) => true,
                (Some(target), Some(repo)) => target == repo,
                // Hook backlog count (`infer_from_transcript == false`) must not attribute
                // unassociated sessions into every repository's backlog.
                (Some(_), None) => infer_from_transcript,
            };
            if !matches {
                continue;
            }
            let engram_project = workspace
                .as_deref()
                .map(|ws| crate::repo_id::resolve_repo(ws).engram_project);
            let title = index
                .meta_for_dir(&file.conversation_id, &file.app_data_dir)
                .and_then(|m| m.title.clone());
            let source_id = file.conversation_id.clone();
            combined.push(CandidateSession {
                file,
                source_kind: SessionSource::Antigravity,
                source_id,
                repo_id,
                engram_project,
                workspace,
                title,
                git_branch: None,
                git_remote_url: None,
                active_lock: false,
            });
            agy_added += 1;
            if !explicit_mode && agy_added >= limit {
                break;
            }
        }
    }

    // 2. External sessions (Claude Code, DSH, Codex)
    let ext_kinds = selection.external_kinds(ctx);
    if !ext_kinds.is_empty() {
        let cache = load_external_cache(ctx);
        let mut ext_repo_cache = ExternalRepoCache::new();
        let mut cache_updates: Vec<ExternalSessionCacheRow> = Vec::new();
        let mut by_conv_id: HashMap<String, CandidateSession> = HashMap::new();
        let min_lock_probe_mtime = (!explicit_mode && opts.days > 0)
            .then_some(now_secs - (opts.days as f64) * 86_400.0);

        for kind in ext_kinds {
            let roots = ctx.external_source_roots(kind, include_archived_override);
            let discovered = discover_external_files_with_lock_cutoff(
                kind,
                &roots,
                THREAD_SCAN_LIMIT,
                min_lock_probe_mtime,
            );
            let mut kind_added = 0usize;
            for dfile in discovered {
                // Live OS lock (DSH `session.lock`) always blocks ingestion.
                if dfile.active_lock {
                    continue;
                }
                let age = now_secs - dfile.mtime;
                if age < opts.min_idle_secs {
                    continue;
                }
                if !explicit_mode && opts.days > 0 && age > (opts.days as f64) * 86_400.0 {
                    continue;
                }

                let path_key = dfile.path.to_string_lossy().to_string();
                let (mut meta, cached_hit) = match cache.get(&path_key) {
                    Some(entry) if cache_matches(entry, &dfile) => {
                        (cache_row_to_meta(entry, kind), true)
                    }
                    _ => (
                        quick_scan_external_file(kind, &dfile.path, dfile.mtime, dfile.size, &ctx.home),
                        false,
                    ),
                };

                if !is_skip_reason_allowed(meta.skip_reason.as_deref(), opts.include_subagents) {
                    if !cached_hit && update_cache {
                        cache_updates.push(meta_to_cache_row(&dfile, &meta, None));
                    }
                    continue;
                }
                if meta.conversation_id.is_empty() {
                    continue;
                }
                if let Some(wanted) = session_ids
                    && !wanted.contains(&meta.conversation_id)
                {
                    if !cached_hit && update_cache {
                        let (_, rinfo) = resolve_external_repo_cached(
                            &mut ext_repo_cache,
                            meta.cwd.as_deref(),
                            meta.git_remote_url.as_deref(),
                            &ctx.home,
                            &ignore,
                        );
                        cache_updates.push(meta_to_cache_row(
                            &dfile,
                            &meta,
                            rinfo.as_ref().map(|r| r.repo_id.as_str()),
                        ));
                    }
                    continue;
                }

                let state = rows.get(&meta.conversation_id);
                if !external_state_eligible(dfile.mtime, state, opts) {
                    if !cached_hit && update_cache {
                        let (_, rinfo) = resolve_external_repo_cached(
                            &mut ext_repo_cache,
                            meta.cwd.as_deref(),
                            meta.git_remote_url.as_deref(),
                            &ctx.home,
                            &ignore,
                        );
                        cache_updates.push(meta_to_cache_row(
                            &dfile,
                            &meta,
                            rinfo.as_ref().map(|r| r.repo_id.as_str()),
                        ));
                    }
                    continue;
                }

                let (mut workspace, mut repo_info) = resolve_external_repo_cached(
                    &mut ext_repo_cache,
                    meta.cwd.as_deref(),
                    meta.git_remote_url.as_deref(),
                    &ctx.home,
                    &ignore,
                );
                let mut git_branch = meta.git_branch.clone();
                let mut git_remote_url = meta.git_remote_url.clone();
                if repo_info.is_none()
                    && infer_from_transcript
                    && let Ok(parsed) = parse_external_session(kind, &dfile.path)
                {
                    let detected_skip = if parsed.is_migrated_copy {
                        Some("migrated_copy")
                    } else if parsed.is_consolidation {
                        Some("consolidation_session")
                    } else if !opts.include_subagents && parsed.is_subagent {
                        Some("subagent")
                    } else {
                        None
                    };
                    if let Some(reason) = detected_skip {
                        meta.skip_reason = Some(reason.to_string());
                        if update_cache {
                            cache_updates.push(meta_to_cache_row(&dfile, &meta, None));
                        }
                        continue;
                    }
                    if git_branch.is_none() {
                        git_branch = parsed.transcript.git_branch.clone();
                    }
                    if git_remote_url.is_none() {
                        git_remote_url = parsed.git_remote_url.clone();
                    }
                    let (ws2, info2) = resolve_external_repo(
                        parsed.cwd.as_deref().or(meta.cwd.as_deref()),
                        git_remote_url.as_deref(),
                        &parsed.transcript.path_hints,
                        &ctx.home,
                        &ignore,
                    );
                    workspace = ws2;
                    repo_info = info2;
                }

                let engram_project = repo_info.as_ref().map(|r| r.engram_project.clone());
                let repo_id = repo_info.map(|r| r.repo_id);
                if !cached_hit && update_cache {
                    cache_updates.push(meta_to_cache_row(&dfile, &meta, repo_id.as_deref()));
                }

                let matches = match (target_repo, repo_id.as_deref()) {
                    (None, _) => true,
                    (Some("global"), None) => true,
                    (Some("global"), Some(_)) => false,
                    (Some(target), Some(repo)) => target == repo,
                    (Some(_), None) => !selection.is_external_only() && infer_from_transcript,
                };
                if !matches {
                    continue;
                }

                let app_data_dir = dfile
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| ctx.home.clone());
                let cand = CandidateSession {
                    file: SessionFile {
                        conversation_id: meta.conversation_id.clone(),
                        transcript_path: dfile.path,
                        app_data_dir,
                        mtime: dfile.mtime,
                        size: dfile.size,
                    },
                    source_kind: kind.to_session_source(),
                    source_id: meta.source_id,
                    repo_id,
                    engram_project,
                    workspace,
                    title: meta.title,
                    git_branch,
                    git_remote_url,
                    active_lock: dfile.active_lock,
                };
                let is_new_id = !by_conv_id.contains_key(&cand.file.conversation_id);
                match by_conv_id.get(&cand.file.conversation_id) {
                    Some(existing) if existing.file.mtime >= cand.file.mtime => {}
                    _ => {
                        by_conv_id.insert(cand.file.conversation_id.clone(), cand);
                    }
                }
                if is_new_id {
                    kind_added += 1;
                    if !explicit_mode && kind_added >= limit {
                        break;
                    }
                }
            }
        }

        if update_cache && !cache_updates.is_empty() {
            if infer_from_transcript {
                persist_external_cache(ctx, &cache_updates);
            } else {
                persist_external_cache_best_effort(ctx, &cache_updates);
            }
        }
        combined.extend(by_conv_id.into_values());
    }

    combined.sort_by(|a, b| {
        b.file
            .mtime
            .total_cmp(&a.file.mtime)
            .then_with(|| a.file.conversation_id.cmp(&b.file.conversation_id))
    });
    combined.truncate(limit);
    combined
}

/// Eligible sessions (newest first) belonging to `target_repo` or to no repo.
/// `target_repo == None` accepts every repo. With `infer_from_transcript`,
/// conversations without an indexed workspace are parsed to guess their repo
/// from tool-call paths (slower; used by `prepare`, not by hooks).
pub fn eligible_sessions(
    ctx: &Ctx,
    rows: &HashMap<String, SessionRow>,
    index: &ConversationIndex,
    target_repo: Option<&str>,
    opts: &EligibilityOpts,
    limit: usize,
    infer_from_transcript: bool,
) -> Vec<CandidateSession> {
    let update_cache = infer_from_transcript || ctx.state_db_path().is_file();
    eligible_sessions_with_selection(
        ctx,
        rows,
        index,
        target_repo,
        opts,
        limit,
        infer_from_transcript,
        &SourceSelection::Configured,
        None,
        None,
        update_cache,
    )
}

/// Eligible sessions across all repositories (newest first), inferring repo
/// association from transcript paths when missing from the index.
pub fn eligible_sessions_all_repos(
    ctx: &Ctx,
    days: i64,
    limit: usize,
    current_conv: Option<&str>,
    include_subagents: bool,
) -> Vec<CandidateSession> {
    let rows = load_session_rows(ctx);
    let index = load_index(ctx);
    let mut opts = EligibilityOpts::for_ctx(ctx, days);
    opts.current_conversation = current_conv.map(str::to_string);
    opts.include_subagents = include_subagents;
    eligible_sessions(ctx, &rows, &index, None, &opts, limit, true)
}

/// Cheap backlog count across all repositories (Codex-style global queue).
pub fn count_backlog_global(ctx: &Ctx, current_conv: Option<&str>, days: i64) -> usize {
    count_backlog(ctx, None, current_conv, days)
}

/// Cheap backlog count reusing already-loaded `state.db` session rows and `ConversationIndex`.
pub fn count_backlog_with_index(
    ctx: &Ctx,
    rows: &HashMap<String, SessionRow>,
    index: &ConversationIndex,
    target_repo: Option<&str>,
    current: Option<&str>,
    days: i64,
) -> usize {
    let mut opts = EligibilityOpts::for_ctx(ctx, days);
    opts.current_conversation = current.map(str::to_string);
    eligible_sessions(ctx, rows, index, target_repo, &opts, usize::MAX, false).len()
}

/// Cheap backlog count reusing already-loaded `state.db` session rows.
pub fn count_backlog_with_rows(
    ctx: &Ctx,
    rows: &HashMap<String, SessionRow>,
    target_repo: Option<&str>,
    current: Option<&str>,
    days: i64,
) -> usize {
    let index = load_index(ctx);
    count_backlog_with_index(ctx, rows, &index, target_repo, current, days)
}

/// Cheap backlog count for the SessionStart hint.
pub fn count_backlog(
    ctx: &Ctx,
    target_repo: Option<&str>,
    current: Option<&str>,
    days: i64,
) -> usize {
    let rows = load_session_rows(ctx);
    count_backlog_with_rows(ctx, &rows, target_repo, current, days)
}

// --------------------------------------------------- external session scanner

#[derive(Debug, Clone, Default)]
pub struct ExternalScanFilter {
    pub sources: Vec<ExternalSourceKind>,
    /// `0` = all history (no age filter).
    pub days: i64,
    /// `None` = all repos; `Some("global")` = unassociated/global only; `Some(<repo_id>)` = exact repo.
    pub target_repo: Option<String>,
    pub include_imported: bool,
    pub include_archived: Option<bool>,
    pub include_subagents: bool,
    /// Optional status filter: `"pending"` (default when `!include_imported`), `"new"`, `"updated"`,
    /// `"imported"`, `"forgotten"`, `"active"`, `"failed"`, `"all"`.
    pub status_filter: Option<String>,
    pub query: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalSessionItem {
    pub conversation_id: String,
    pub source_kind: ExternalSourceKind,
    pub source_label: String,
    pub source_id: String,
    pub source_path: String,
    pub title: String,
    pub cwd: Option<String>,
    pub repo_id: Option<String>,
    pub git_branch: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub mtime: f64,
    pub size_bytes: u64,
    /// `"new"` | `"updated"` | `"imported"` | `"forgotten"` | `"active"` | `"failed"` | `"cooldown"` | `"too_recent"`
    pub import_status: String,
    pub fail_count: i64,
    pub last_error: Option<String>,
    pub active_lock: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalSourceStats {
    pub source_kind: ExternalSourceKind,
    pub label: String,
    pub enabled_for_auto: bool,
    pub roots: Vec<String>,
    pub roots_exist: bool,
    pub total_files: usize,
    pub pending_count: usize,
    pub new_count: usize,
    pub updated_count: usize,
    pub imported_count: usize,
    pub forgotten_count: usize,
    pub active_count: usize,
    pub failed_count: usize,
    pub skipped_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalScanReport {
    pub sources: Vec<ExternalSourceStats>,
    pub repos: Vec<String>,
    pub total_matched: usize,
    pub limit: usize,
    pub offset: usize,
    pub items: Vec<ExternalSessionItem>,
}

fn classify_import_status(
    dfile: &DiscoveredExternalFile,
    state: Option<&SessionRow>,
    opts: &EligibilityOpts,
    now_secs: f64,
) -> &'static str {
    if dfile.active_lock {
        return "active";
    }
    if let Some(row) = state {
        if row.status.as_deref() == Some("forgotten") {
            return "forgotten";
        }
        let mtime_advanced = row.last_mtime.is_none_or(|last| dfile.mtime > last + 0.5);
        if row.status.as_deref() == Some("failed") {
            if row.fail_count >= opts.max_fail_count {
                return "failed_max";
            }
            if let Some(retry_str) = row.retry_after.as_deref()
                && let Some(retry_at) = parse_utc_timestamp(retry_str)
                && retry_at > opts.now
            {
                return "cooldown";
            }
            return "failed";
        }
        if row.consolidated_at.is_some() && !mtime_advanced {
            return "imported";
        }
        if now_secs - dfile.mtime < opts.min_idle_secs {
            return "too_recent";
        }
        if row.consolidated_at.is_some() && mtime_advanced {
            return "updated";
        }
    }
    if now_secs - dfile.mtime < opts.min_idle_secs {
        return "too_recent";
    }
    "new"
}

fn status_matches_filter(status: &str, filter: &str) -> bool {
    match filter {
        "all" => true,
        "pending" => matches!(status, "new" | "updated" | "failed" | "too_recent"),
        "ready" => matches!(status, "new" | "updated" | "failed"),
        "failed" => matches!(status, "failed" | "failed_max" | "cooldown"),
        other => status == other,
    }
}

/// Fast-scan external sessions across Claude Code / DSH / Codex with `state.db` fingerprint caching.
pub fn scan_external_sessions(
    ctx: &Ctx,
    filter: &ExternalScanFilter,
    update_cache: bool,
) -> ExternalScanReport {
    let kinds = if filter.sources.is_empty() {
        ExternalSourceKind::ALL.to_vec()
    } else {
        filter.sources.clone()
    };
    let rows = load_session_rows(ctx);
    let cache = load_external_cache(ctx);
    let ignore = default_ignore_paths(&ctx.home, &ctx.memory_root);
    let opts = EligibilityOpts::for_ctx(ctx, filter.days);
    let now_secs = opts.now.timestamp_millis() as f64 / 1000.0;

    let effective_status_filter = filter
        .status_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            if filter.include_imported {
                "all".to_string()
            } else {
                "pending".to_string()
            }
        });
    let query_lower = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut source_stats = Vec::new();
    let mut cache_updates: Vec<ExternalSessionCacheRow> = Vec::new();
    let mut ext_repo_cache = ExternalRepoCache::new();
    let mut matched: Vec<ExternalSessionItem> = Vec::new();
    let mut repos_set: HashSet<String> = HashSet::new();
    let min_lock_probe_mtime = (filter.days > 0).then_some(now_secs - (filter.days as f64) * 86_400.0);

    for kind in kinds {
        let roots = ctx.external_source_roots(kind, filter.include_archived);
        let roots_exist = roots.iter().any(|r| r.is_dir());
        let discovered = discover_external_files_with_lock_cutoff(
            kind,
            &roots,
            THREAD_SCAN_LIMIT,
            min_lock_probe_mtime,
        );
        let mut stats = ExternalSourceStats {
            source_kind: kind,
            label: kind.display_label().to_string(),
            enabled_for_auto: ctx.external_sources.is_enabled(kind),
            roots: roots.iter().map(|r| r.display().to_string()).collect(),
            roots_exist,
            total_files: discovered.len(),
            pending_count: 0,
            new_count: 0,
            updated_count: 0,
            imported_count: 0,
            forgotten_count: 0,
            active_count: 0,
            failed_count: 0,
            skipped_count: 0,
        };

        let in_window: Vec<DiscoveredExternalFile> = discovered
            .into_iter()
            .filter(|dfile| {
                if filter.days > 0 {
                    now_secs - dfile.mtime <= (filter.days as f64) * 86_400.0
                } else {
                    true
                }
            })
            .collect();

        let mut resolved_metas: Vec<Option<(QuickScanMeta, bool)>> = vec![None; in_window.len()];
        let mut uncached: Vec<(usize, &DiscoveredExternalFile)> = Vec::new();
        for (idx, dfile) in in_window.iter().enumerate() {
            let path_key = dfile.path.to_string_lossy();
            match cache.get(path_key.as_ref()) {
                Some(entry) if cache_matches(entry, dfile) => {
                    resolved_metas[idx] = Some((cache_row_to_meta(entry, kind), true));
                }
                _ => uncached.push((idx, dfile)),
            }
        }
        for (idx, meta) in quick_scan_uncached_batch(kind, &uncached, &ctx.home) {
            resolved_metas[idx] = Some((meta, false));
        }

        let mut seen_conv_ids: HashSet<String> = HashSet::new();
        for (dfile, meta_slot) in in_window.into_iter().zip(resolved_metas) {
            let Some((meta, cached_hit)) = meta_slot else { continue };
            let path_key = dfile.path.to_string_lossy().to_string();

            if !is_skip_reason_allowed(meta.skip_reason.as_deref(), filter.include_subagents)
                || meta.conversation_id.is_empty()
            {
                stats.skipped_count += 1;
                if !cached_hit && update_cache {
                    cache_updates.push(meta_to_cache_row(&dfile, &meta, None));
                }
                continue;
            }

            if !seen_conv_ids.insert(meta.conversation_id.clone()) {
                continue;
            }

            let (workspace, repo_info) = resolve_external_repo_cached(
                &mut ext_repo_cache,
                meta.cwd.as_deref(),
                meta.git_remote_url.as_deref(),
                &ctx.home,
                &ignore,
            );
            let repo_id = repo_info.map(|r| r.repo_id);
            if !cached_hit && update_cache {
                cache_updates.push(meta_to_cache_row(&dfile, &meta, repo_id.as_deref()));
            }

            let state = rows.get(&meta.conversation_id);
            let status_str = classify_import_status(&dfile, state, &opts, now_secs);
            match status_str {
                "new" => stats.new_count += 1,
                "updated" => stats.updated_count += 1,
                "imported" => stats.imported_count += 1,
                "forgotten" => stats.forgotten_count += 1,
                "active" => stats.active_count += 1,
                "failed" | "failed_max" | "cooldown" => stats.failed_count += 1,
                _ => {}
            }
            if status_matches_filter(status_str, "pending") {
                stats.pending_count += 1;
            }

            if let Some(ref rid) = repo_id {
                repos_set.insert(rid.clone());
            }

            if let Some(target) = filter.target_repo.as_deref() {
                let repo_match = if target == "global" {
                    repo_id.is_none()
                } else {
                    repo_id.as_deref() == Some(target)
                };
                if !repo_match {
                    continue;
                }
            }

            if !status_matches_filter(status_str, &effective_status_filter) {
                continue;
            }

            let display_title = meta
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| meta.source_id.clone());
            let cwd_str = workspace
                .or(meta.cwd)
                .map(|p| p.display().to_string());

            if let Some(ref q) = query_lower {
                let haystack = format!(
                    "{} {} {} {} {}",
                    display_title,
                    meta.conversation_id,
                    repo_id.as_deref().unwrap_or("global"),
                    cwd_str.as_deref().unwrap_or(""),
                    meta.git_branch.as_deref().unwrap_or("")
                )
                .to_ascii_lowercase();
                if !haystack.contains(q.as_str()) {
                    continue;
                }
            }

            matched.push(ExternalSessionItem {
                conversation_id: meta.conversation_id,
                source_kind: kind,
                source_label: kind.display_label().to_string(),
                source_id: meta.source_id,
                source_path: path_key,
                title: display_title,
                cwd: cwd_str,
                repo_id,
                git_branch: meta.git_branch,
                created_at: meta.created_at,
                updated_at: secs_f64_to_rfc3339(dfile.mtime),
                mtime: dfile.mtime,
                size_bytes: dfile.size,
                import_status: status_str.to_string(),
                fail_count: state.map(|r| r.fail_count).unwrap_or(0),
                last_error: state.and_then(|r| r.last_error.clone()),
                active_lock: dfile.active_lock,
            });
        }

        source_stats.push(stats);
    }

    if update_cache && !cache_updates.is_empty() {
        persist_external_cache(ctx, &cache_updates);
    }

    matched.sort_by(|a, b| {
        b.mtime
            .total_cmp(&a.mtime)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    let total_matched = matched.len();
    let offset = filter.offset.min(total_matched);
    let limit = if filter.limit == 0 { 100 } else { filter.limit };
    let items: Vec<ExternalSessionItem> = matched.into_iter().skip(offset).take(limit).collect();

    let mut repos: Vec<String> = repos_set.into_iter().collect();
    repos.sort();

    ExternalScanReport {
        sources: source_stats,
        repos,
        total_matched,
        limit,
        offset,
        items,
    }
}

/// Render a concise human-readable CLI summary for `agy-memory import scan`.
pub fn render_external_scan_human(report: &ExternalScanReport) -> String {
    let mut lines = Vec::new();
    lines.push("External session sources:".to_string());
    for s in &report.sources {
        let auto_tag = if s.enabled_for_auto { "auto:on" } else { "auto:off" };
        let exist_tag = if s.roots_exist { "found" } else { "missing" };
        lines.push(format!(
            "  [{:<11}] {:<7} {:<8} files={} pending={} (new={}, updated={}) imported={} forgotten={} active={} skipped={}",
            s.source_kind.as_str(),
            exist_tag,
            auto_tag,
            s.total_files,
            s.pending_count,
            s.new_count,
            s.updated_count,
            s.imported_count,
            s.forgotten_count,
            s.active_count,
            s.skipped_count,
        ));
    }
    lines.push(format!(
        "\nMatched {} session(s) (showing {}..{}):",
        report.total_matched,
        if report.items.is_empty() { 0 } else { report.offset + 1 },
        report.offset + report.items.len()
    ));
    for item in &report.items {
        let repo = item.repo_id.as_deref().unwrap_or("global");
        let ts = item.updated_at.as_deref().unwrap_or("?");
        lines.push(format!(
            "  [{:<11}] {:<10} {} | {} | {} | {}",
            item.source_kind.as_str(),
            item.import_status,
            item.conversation_id,
            repo,
            ts,
            item.title
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::Path;
    use chrono::DateTime;
    use rusqlite::Connection;
    use tempfile::TempDir;

    fn seed_session(brain: &Path, id: &str) {
        let dir = brain.join(id).join(".system_generated/logs");
        fs::create_dir_all(&dir).unwrap();
        let mut f = File::create(dir.join("transcript.jsonl")).unwrap();
        writeln!(f, r#"{{"type":"USER_INPUT","content":"hi"}}"#).unwrap();
    }

    #[test]
    fn hook_backlog_excludes_unassociated_sessions_and_global_helpers_span_repos() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let app = tmp.path().join(".gemini/antigravity");
        let brain = app.join("brain");
        ctx.brain_dirs = vec![brain.clone()];

        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        crate::repo_id::tests::fake_git(&repo_a, Some("[remote \"origin\"]\n\turl = https://github.com/o/a.git\n"));
        crate::repo_id::tests::fake_git(&repo_b, Some("[remote \"origin\"]\n\turl = https://github.com/o/b.git\n"));
        let id_a = crate::repo_id::resolve_repo(&repo_a).repo_id;

        seed_session(&brain, "sa");
        seed_session(&brain, "sb");
        seed_session(&brain, "snone");
        let mtime = fs::metadata(brain.join("sa/.system_generated/logs/transcript.jsonl"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        ctx.now = DateTime::from_timestamp(mtime + 660, 0).unwrap();

        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        let uri_a = serde_json::json!([format!("file://{}", repo_a.display())]).to_string();
        let uri_b = serde_json::json!([format!("file://{}", repo_b.display())]).to_string();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text,
                workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false);
             INSERT INTO conversation_summaries VALUES ('snone', 'Global', '[]', '', 'IDLE', 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sa', 'A', ?1, '', 'IDLE', 0)",
            [&uri_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sb', 'B', ?1, '', 'IDLE', 0)",
            [&uri_b],
        )
        .unwrap();
        drop(conn);

        // Hook backlog for repo_a counts ONLY sa (not snone or sb).
        assert_eq!(count_backlog(&ctx, Some(&id_a), None, 7), 1);
        // Global backlog counts sa + sb + snone; excludes current_conv if passed.
        assert_eq!(count_backlog_global(&ctx, None, 7), 3);
        assert_eq!(count_backlog_global(&ctx, Some("sb"), 7), 2);

        // Prepare mode (`infer_from_transcript = true`) keeps snone when targeting repo_a.
        let index = load_index(&ctx);
        let opts = EligibilityOpts::for_ctx(&ctx, 7);
        let prep_a = eligible_sessions(&ctx, &HashMap::new(), &index, Some(&id_a), &opts, 10, true);
        let prep_ids: std::collections::HashSet<_> =
            prep_a.iter().map(|s| s.file.conversation_id.as_str()).collect();
        assert_eq!(prep_ids, std::collections::HashSet::from(["sa", "snone"]));

        // Global multi-repo queue returns all repos and honors limit/current_conv.
        let all = eligible_sessions_all_repos(&ctx, 7, 10, Some("sa"), false);
        let all_ids: std::collections::HashSet<_> =
            all.iter().map(|s| s.file.conversation_id.as_str()).collect();
        assert_eq!(all_ids, std::collections::HashSet::from(["sb", "snone"]));
        assert_eq!(eligible_sessions_all_repos(&ctx, 7, 1, None, false).len(), 1);
    }

    #[test]
    fn external_scan_caches_results_and_respects_auto_toggle() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let repo = tmp.path().join("my-app");
        crate::repo_id::tests::fake_git(&repo, Some("[remote \"origin\"]\n\turl = https://github.com/o/my-app.git\n"));
        let expected_repo_id = crate::repo_id::resolve_repo(&repo).repo_id;

        // Seed one Claude Code session.
        let claude_proj = tmp.path().join(".claude/projects/-my-app");
        fs::create_dir_all(&claude_proj).unwrap();
        let claude_path = claude_proj.join("cc-1.jsonl");
        let repo_json = serde_json::to_string(&repo.display().to_string()).unwrap();
        fs::write(
            &claude_path,
            format!(
                r#"{{"type":"user","sessionId":"cc-1","cwd":{repo_json},"timestamp":"2026-12-20T10:00:00Z","message":{{"role":"user","content":"Tune training pipeline"}}}}
{{"type":"assistant","sessionId":"cc-1","timestamp":"2026-12-20T10:00:05Z","message":{{"role":"assistant","content":[{{"type":"text","text":"Done tuning."}}]}}}}
"#
            ),
        )
        .unwrap();
        let mtime = fs::metadata(&claude_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        ctx.now = DateTime::from_timestamp(mtime + 900, 0).unwrap();

        // By default external_sources are disabled -> regular backlog is 0.
        assert_eq!(count_backlog_global(&ctx, None, 7), 0);

        // Explicit scan sees it regardless of auto toggle and populates cache.
        let report = scan_external_sessions(
            &ctx,
            &ExternalScanFilter {
                sources: vec![ExternalSourceKind::ClaudeCode],
                days: 30,
                ..ExternalScanFilter::default()
            },
            true,
        );
        assert_eq!(report.total_matched, 1);
        assert_eq!(report.items[0].conversation_id, "claude-cc-1");
        assert_eq!(report.items[0].repo_id.as_deref(), Some(expected_repo_id.as_str()));
        assert_eq!(report.items[0].import_status, "new");

        // Cache table now has 1 entry.
        assert_eq!(load_external_cache(&ctx).len(), 1);

        // Turning on claude_code ongoing toggle makes it appear in global & repo backlog!
        ctx.external_sources.claude_code.enabled = true;
        assert_eq!(count_backlog_global(&ctx, None, 7), 1);
        assert_eq!(count_backlog(&ctx, Some(&expected_repo_id), None, 7), 1);
    }

    #[test]
    fn codex_cache_strips_pat_preserves_engram_project_and_aligns_failed_max_pending() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let codex_day = tmp
            .path()
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("20");
        fs::create_dir_all(&codex_day).unwrap();

        // 1. Deleted worktree Codex session with PAT-embedded git remote URL.
        let id1 = "01a11abc-0000-7000-8000-000000000101";
        let conv1 = format!("codex-{id1}");
        let s1_path = codex_day.join(format!("rollout-2026-12-20T01-00-00-{id1}.jsonl"));
        let fake_pat = format!("{}{}", "ghp_", "1234567890abcdefghijklmnop1234567890");
        fs::write(
            &s1_path,
            format!(
                r#"{{"timestamp":"2026-12-20T01:00:00Z","type":"session_meta","payload":{{"id":"{id1}","cwd":"/tmp/deleted-wt-999","git":{{"branch":"main","repository_url":"https://{fake_pat}@github.com/org/My-Service.git?token=leak"}}}}}}
{{"timestamp":"2026-12-20T01:00:01Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"Audit service timeout"}}]}}}}
{{"timestamp":"2026-12-20T01:00:02Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"Adjusted timeout."}}]}}}}
"#
            ),
        )
        .unwrap();

        // 2. Exhausted-failure session (fail_count >= max_fail_count) -> `failed_max`, NOT pending.
        let id2 = "01a11abc-0000-7000-8000-000000000102";
        let conv2 = format!("codex-{id2}");
        let s2_path = codex_day.join(format!("rollout-2026-12-20T01-05-00-{id2}.jsonl"));
        fs::write(
            &s2_path,
            format!(
                r#"{{"timestamp":"2026-12-20T01:05:00Z","type":"session_meta","payload":{{"id":"{id2}","cwd":"/tmp/deleted-wt-999","git":{{"repository_url":"https://github.com/org/My-Service.git"}}}}}}
{{"timestamp":"2026-12-20T01:05:01Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"Broken run"}}]}}}}
"#
            ),
        )
        .unwrap();

        let mtime = fs::metadata(&s2_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        ctx.now = DateTime::from_timestamp(mtime + 900, 0).unwrap();

        // Seed exhausted failure in state.db for conv2.
        let db = StateDb::open_resilient(&ctx.state_db_path()).unwrap();
        let s2_str = s2_path.to_string_lossy().to_string();
        for _ in 0..ctx.auto_consolidate.max_fail_count {
            db.mark_session_failed(
                &conv2,
                &s2_str,
                None,
                "run-test",
                "gateway 500",
                0,
                Some(mtime as f64),
                ctx.now - chrono::Duration::hours(3),
            )
            .unwrap();
        }
        drop(db);

        let report = scan_external_sessions(
            &ctx,
            &ExternalScanFilter {
                sources: vec![ExternalSourceKind::Codex],
                days: 30,
                status_filter: Some("pending".to_string()),
                ..ExternalScanFilter::default()
            },
            true,
        );
        // Only conv1 is pending; conv2 is failed_max and excluded from pending_count + table!
        assert_eq!(report.sources[0].pending_count, 1);
        assert_eq!(report.sources[0].failed_count, 1);
        assert_eq!(report.total_matched, 1);
        assert_eq!(report.items[0].conversation_id, conv1);

        // Verify state.db cache never persisted raw PAT or query token!
        let cache = load_external_cache(&ctx);
        let cached = cache
            .get(&s1_path.to_string_lossy().to_string())
            .expect("cached codex entry");
        assert_eq!(
            cached.git_remote_url.as_deref(),
            Some("github.com/org/my-service")
        );

        // Verify all-status scan classifies conv2 as `failed_max`.
        let all_report = scan_external_sessions(
            &ctx,
            &ExternalScanFilter {
                sources: vec![ExternalSourceKind::Codex],
                days: 30,
                status_filter: Some("all".to_string()),
                ..ExternalScanFilter::default()
            },
            false,
        );
        let max_item = all_report
            .items
            .iter()
            .find(|i| i.conversation_id == conv2)
            .expect("conv2 present in all");
        assert_eq!(max_item.import_status, "failed_max");

        // Verify eligible_sessions_with_selection preserves remote-derived `engram_project`
        // (`my-service`, NOT dead worktree basename `deleted-wt-999`).
        let rows = load_session_rows(&ctx);
        let index = ConversationIndex::default();
        let opts = EligibilityOpts::for_ctx(&ctx, 30);
        let cands = eligible_sessions_with_selection(
            &ctx,
            &rows,
            &index,
            None,
            &opts,
            10,
            true,
            &SourceSelection::ExternalOnly(vec![ExternalSourceKind::Codex]),
            None,
            None,
            false,
        );
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].engram_project.as_deref(), Some("my-service"));
        let expected = crate::repo_id::resolve_repo_from_remote_url(
            "https://github.com/org/My-Service.git",
        )
        .unwrap();
        assert_eq!(cands[0].repo_id.as_deref(), Some(expected.repo_id.as_str()));
    }
}
