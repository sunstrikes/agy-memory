//! Git-baseline workspace helpers for incremental Phase 2 consolidation.
//!
//! Derived from `openai/codex` `codex-rs/memories/write/src/workspace.rs` (Apache-2.0),
//! decoupled from `codex-git-utils` and `tokio` via standard `git` CLI invocations.

use crate::error::CoreError;
use crate::prompts::TokenBudgets;
use crate::storage::{extract_local_cited_rollout_filenames, validate_memory_summary_strict};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Generated diff file the Phase 2 consolidation agent reads before editing memories.
pub const WORKSPACE_DIFF_FILENAME: &str = "phase2_workspace_diff.md";
/// Maximum UTF-8 bytes of unified diff written into `phase2_workspace_diff.md`.
pub const WORKSPACE_DIFF_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default `.gitignore` entries keeping local runtime state, locks, and scratch diffs out of git.
pub const DEFAULT_GITIGNORE_ENTRIES: &[&str] = &[
    "state.db*",
    ".staging/",
    WORKSPACE_DIFF_FILENAME,
    "config.json",
    "config.json.tmp",
    "update-state.json*",
    "update.lock",
    "*.lock",
];

/// Creates `<root>/.gitignore` if missing, or appends any missing entries from
/// [`DEFAULT_GITIGNORE_ENTRIES`] while preserving existing user entries.
pub fn ensure_default_gitignore(root: &Path) -> Result<(), CoreError> {
    let gitignore_path = root.join(".gitignore");
    let existed = gitignore_path.exists();
    let mut content = match fs::read_to_string(&gitignore_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(CoreError::io(&gitignore_path, err)),
    };

    let mut changed = !existed;
    for entry in DEFAULT_GITIGNORE_ENTRIES {
        if !content.lines().any(|line| line.trim() == *entry) {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(entry);
            content.push('\n');
            changed = true;
        }
    }

    if changed {
        fs::write(&gitignore_path, content).map_err(|e| CoreError::io(&gitignore_path, e))?;
    }
    Ok(())
}

/// File change status relative to the previous memory git baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
}

impl ChangeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Added | Self::Untracked => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
        }
    }
}

/// A single changed path in the memory workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceChange {
    pub status: ChangeStatus,
    pub path: String,
}

/// Structured diff between the last baseline commit and the current worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub changes: Vec<WorkspaceChange>,
    pub unified_diff: String,
}

impl WorkspaceDiff {
    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }
}

/// Ensures `root` is a valid standalone git repository with an initial baseline commit.
///
/// If `.git` is missing or corrupted (or points to a parent repository), re-initializes
/// a fresh repository inside `root` without deleting existing memory files. Any stale
/// `phase2_workspace_diff.md` is removed so it never enters the diff or commit.
pub fn ensure_git_repo(root: &Path) -> Result<(), CoreError> {
    fs::create_dir_all(root).map_err(|e| CoreError::io(root, e))?;
    let meta = fs::symlink_metadata(root).map_err(|e| CoreError::io(root, e))?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::InvalidPath(format!(
            "memory workspace cannot be a symbolic link: {}",
            root.display()
        )));
    }

    remove_workspace_diff(root)?;

    ensure_default_gitignore(root)?;
    let gitignore_path = root.join(".gitignore");

    if !is_own_valid_git_repo(root) {
        let dot_git = root.join(".git");
        if dot_git.exists() {
            if dot_git.is_dir() {
                fs::remove_dir_all(&dot_git).map_err(|e| CoreError::io(&dot_git, e))?;
            } else {
                fs::remove_file(&dot_git).map_err(|e| CoreError::io(&dot_git, e))?;
            }
        }
        run_git(root, &["init", "-b", "main"])?;
    }

    // Configure local identity, UTF-8 path rendering & LF line endings so commits never depend on global git config.
    run_git(root, &["config", "user.name", "agy-memory"])?;
    run_git(root, &["config", "user.email", "agy-memory@local"])?;
    run_git(root, &["config", "core.quotepath", "false"])?;
    run_git(root, &["config", "core.autocrlf", "false"])?;

    if current_head_sha(root)?.is_none() {
        // Commit only `.gitignore` (or an empty commit) so existing memory files show as Added
        // in the first Phase 2 diff.
        if gitignore_path.exists() {
            run_git(root, &["add", "--", ".gitignore"])?;
            run_git(
                root,
                &["commit", "-m", "chore(memory): initialize baseline"],
            )?;
        } else {
            run_git(
                root,
                &[
                    "commit",
                    "--allow-empty",
                    "-m",
                    "chore(memory): initialize baseline",
                ],
            )?;
        }
    }

    Ok(())
}

/// Returns `true` if the memory workspace has uncommitted tracked or untracked changes
/// (excluding `phase2_workspace_diff.md` and gitignored files).
pub fn has_workspace_changes(root: &Path) -> Result<bool, CoreError> {
    remove_workspace_diff(root)?;
    let status = run_git(root, &["status", "--porcelain=v1", "-uall", "--no-renames"])?;
    Ok(!status.trim().is_empty())
}

/// Computes the structured workspace diff against `HEAD`, including untracked files.
pub fn compute_workspace_diff(root: &Path) -> Result<WorkspaceDiff, CoreError> {
    remove_workspace_diff(root)?;
    let status_out = run_git(root, &["status", "--porcelain=v1", "-uall", "--no-renames"])?;

    let mut changes = Vec::new();
    let mut untracked_paths = Vec::new();

    for line in status_out.lines() {
        if line.len() < 4 {
            continue;
        }
        let code = &line[..2];
        let raw_path = &line[3..];
        let path = unquote_git_path(raw_path);
        if path == WORKSPACE_DIFF_FILENAME {
            continue;
        }
        let status = match code {
            "??" => {
                untracked_paths.push(path.clone());
                ChangeStatus::Untracked
            }
            c if c.contains('D') => ChangeStatus::Deleted,
            c if c.contains('A') => ChangeStatus::Added,
            c if c.contains('R') => ChangeStatus::Renamed,
            _ => ChangeStatus::Modified,
        };
        changes.push(WorkspaceChange { status, path });
    }

    changes.sort_by(|a, b| a.path.cmp(&b.path));
    untracked_paths.sort();

    let mut unified_diff = String::new();
    if current_head_sha(root)?.is_some() {
        let tracked_diff = run_git(root, &["diff", "--no-color", "HEAD"])?;
        if !tracked_diff.is_empty() {
            unified_diff.push_str(&tracked_diff);
            if !unified_diff.ends_with('\n') {
                unified_diff.push('\n');
            }
        }
    }

    for rel_path in &untracked_paths {
        append_untracked_file_diff(root, rel_path, &mut unified_diff)?;
    }

    Ok(WorkspaceDiff {
        changes,
        unified_diff,
    })
}

/// Computes the workspace diff against the last baseline commit and writes
/// `phase2_workspace_diff.md` inside `root`.
pub fn generate_workspace_diff(root: &Path) -> Result<(WorkspaceDiff, PathBuf), CoreError> {
    let diff = compute_workspace_diff(root)?;
    let diff_path = root.join(WORKSPACE_DIFF_FILENAME);
    let rendered = render_workspace_diff_file(&diff);
    fs::write(&diff_path, rendered).map_err(|e| CoreError::io(&diff_path, e))?;
    Ok((diff, diff_path))
}

/// Renders `phase2_workspace_diff.md` content with bounded unified diff output.
pub fn render_workspace_diff_file(diff: &WorkspaceDiff) -> String {
    let mut rendered = String::from(
        "# Memory Workspace Diff\n\n\
         Generated before Phase 2 memory consolidation. Read this file first and do not edit it.\n\n\
         ## Status\n",
    );

    if !diff.has_changes() {
        rendered.push_str("- none\n");
        return rendered;
    }

    for change in &diff.changes {
        let _ = writeln!(rendered, "- {} {}", change.status.label(), change.path);
    }
    rendered.push_str("\n## Diff\n\n```diff\n");
    append_bounded_diff(&mut rendered, &diff.unified_diff);
    rendered.push_str("```\n");
    rendered
}

/// Removes `phase2_workspace_diff.md` if present.
pub fn remove_workspace_diff(root: &Path) -> Result<(), CoreError> {
    let path = root.join(WORKSPACE_DIFF_FILENAME);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::io(&path, err)),
    }
}

/// Commits the current memory workspace as the new git baseline.
///
/// Always removes `phase2_workspace_diff.md` and stray symlinks BEFORE staging so
/// temporary diff content is never committed. Returns `Ok(Some(sha))` when a new
/// commit was created, or `Ok(None)` when the workspace had no changes to commit.
pub fn commit_baseline(root: &Path, message: &str) -> Result<Option<String>, CoreError> {
    remove_workspace_diff(root)?;
    remove_memory_symlinks(root)?;

    run_git(root, &["add", "-A"])?;
    let staged_clean = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--cached", "--quiet"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map_err(CoreError::io_plain)?;

    if staged_clean.success() {
        return Ok(None);
    }

    run_git(root, &["commit", "-m", message])?;
    current_head_sha(root)
}

/// Replaces `root/.git` with a brand-new single-commit baseline (Codex forgetting guarantee)
/// so deleted memories and redacted secrets cannot linger in unreachable or old git objects.
pub fn reset_git_repository(root: &Path, message: &str) -> Result<Option<String>, CoreError> {
    if !root.exists() {
        return Err(CoreError::InvalidPath(format!(
            "memory workspace does not exist: {}",
            root.display()
        )));
    }
    if root == Path::new("/") || root.parent().is_none() {
        return Err(CoreError::InvalidPath(format!(
            "refusing to reset git repository at root path: {}",
            root.display()
        )));
    }
    let meta = fs::symlink_metadata(root).map_err(|e| CoreError::io(root, e))?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::InvalidPath(format!(
            "memory workspace cannot be a symbolic link: {}",
            root.display()
        )));
    }

    remove_workspace_diff(root)?;
    remove_memory_symlinks(root)?;

    let dot_git = root.join(".git");
    if dot_git.exists() || fs::symlink_metadata(&dot_git).is_ok() {
        if dot_git.is_dir() {
            fs::remove_dir_all(&dot_git).map_err(|e| CoreError::io(&dot_git, e))?;
        } else {
            fs::remove_file(&dot_git).map_err(|e| CoreError::io(&dot_git, e))?;
        }
    }

    ensure_default_gitignore(root)?;

    run_git(root, &["init", "-b", "main"])?;
    run_git(root, &["config", "user.name", "agy-memory"])?;
    run_git(root, &["config", "user.email", "agy-memory@local"])?;
    run_git(root, &["config", "core.quotepath", "false"])?;
    run_git(root, &["add", "-A"])?;

    let staged_clean = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--cached", "--quiet"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map_err(CoreError::io_plain)?;

    if staged_clean.success() {
        run_git(root, &["commit", "--allow-empty", "-m", message])?;
    } else {
        run_git(root, &["commit", "-m", message])?;
    }
    current_head_sha(root)
}

/// Restores `global/`, `projects/`, and tracked `extensions/` to the last committed
/// baseline, preserves valid `extensions/ad_hoc/` notes and runtime files, and removes
/// untracked/disallowed files or directories (such as `skills/` or stray root files).
pub fn restore_git_baseline(root: &Path) -> Result<(), CoreError> {
    if !is_own_valid_git_repo(root) || current_head_sha(root)?.is_none() {
        return Ok(());
    }
    remove_workspace_diff(root)?;
    remove_memory_symlinks(root)?;

    for dir_name in ["global", "projects"] {
        restore_tracked_path(root, dir_name)?;
        if root.join(dir_name).exists() {
            run_git(root, &["clean", "-fd", "--", dir_name])?;
        }
    }

    restore_extensions_preserving_ad_hoc(root)?;
    cleanup_disallowed_root_entries(root)?;
    Ok(())
}

fn restore_tracked_path(root: &Path, rel_path: &str) -> Result<bool, CoreError> {
    let tracked_exists = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-tree", "--name-only", "HEAD", "--", rel_path])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(CoreError::io_plain)?;
    let has_tracked = tracked_exists.status.success()
        && !String::from_utf8_lossy(&tracked_exists.stdout).trim().is_empty();
    if has_tracked {
        run_git(root, &["checkout", "HEAD", "--", rel_path])?;
    }
    Ok(has_tracked)
}

fn restore_extensions_preserving_ad_hoc(root: &Path) -> Result<(), CoreError> {
    restore_tracked_path(root, "extensions")?;
    let ext_root = root.join("extensions");
    if !ext_root.exists() {
        return Ok(());
    }

    let untracked = run_git(
        root,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--",
            "extensions",
        ],
    )?;
    for raw in untracked.lines() {
        let rel = unquote_git_path(raw);
        if rel.is_empty() || is_preserved_ad_hoc_path(&rel) {
            continue;
        }
        let full = root.join(&rel);
        match fs::remove_file(&full) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CoreError::io(&full, err)),
        }
    }

    prune_empty_dirs_preserving(&ext_root, &ext_root.join("ad_hoc").join("notes"))?;
    Ok(())
}

fn prune_empty_dirs_preserving(dir: &Path, preserve_dir: &Path) -> Result<bool, CoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(CoreError::io(dir, err)),
    };
    let mut has_remaining = false;
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::io(dir, e))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| CoreError::io(&path, e))?;
        if file_type.is_dir() {
            let empty = prune_empty_dirs_preserving(&path, preserve_dir)?;
            if empty && path != preserve_dir {
                match fs::remove_dir(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(CoreError::io(&path, err)),
                }
            } else {
                has_remaining = true;
            }
        } else {
            has_remaining = true;
        }
    }
    Ok(!has_remaining)
}

fn cleanup_disallowed_root_entries(root: &Path) -> Result<(), CoreError> {
    let entries = fs::read_dir(root).map_err(|e| CoreError::io(root, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::io(root, e))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            file_name.as_str(),
            ".git" | ".gitignore" | "global" | "projects" | "extensions"
        ) || is_preserved_runtime_entry(&file_name)
            || is_git_ignored(root, &file_name)?
        {
            continue;
        }
        if restore_tracked_path(root, &file_name)? {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| CoreError::io(&path, e))?;
        if file_type.is_dir() {
            fs::remove_dir_all(&path).map_err(|e| CoreError::io(&path, e))?;
        } else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(CoreError::io(&path, err)),
            }
        }
    }
    Ok(())
}

fn is_preserved_runtime_entry(name: &str) -> bool {
    name == ".staging"
        || name.starts_with("state.db")
        || name.starts_with("config.json")
        || name.starts_with("update-state.json")
        || name == "update.lock"
        || name.ends_with(".lock")
}

fn is_git_ignored(root: &Path, rel_path: &str) -> Result<bool, CoreError> {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", "--", rel_path])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .map_err(CoreError::io_plain)?;
    Ok(status.success())
}

fn is_safe_segment(seg: &str) -> bool {
    !seg.is_empty() && seg != "." && seg != ".." && !seg.contains('\\') && !seg.contains('\0')
}

fn is_preserved_ad_hoc_path(rel_path: &str) -> bool {
    let parts: Vec<&str> = rel_path.split('/').collect();
    match parts.as_slice() {
        ["extensions", "ad_hoc", "instructions.md"] => true,
        ["extensions", "ad_hoc", "notes", name] => {
            is_safe_segment(name) && name.ends_with(".md")
        }
        _ => false,
    }
}

/// Checks whether a workspace-relative path is allowed to be changed by Codex V2 Phase 2.
///
/// Active files are strictly `memory_summary.md`, `rollout_summaries/*.md`, and whitelisted
/// `extensions/`. Obsolete V1 files (`raw_memories.md`, `MEMORY.md`) are permitted ONLY as
/// `Deleted` cleanup (returning `Some(None)` so dormant scopes do not require `memory_summary.md`).
fn is_whitelisted_handbook_path(rel_path: &str, status: ChangeStatus) -> Option<Option<String>> {
    if rel_path == ".gitignore" {
        return Some(None);
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    match parts.as_slice() {
        ["global", "memory_summary.md"] => Some(Some("global".to_string())),
        ["global", "raw_memories.md" | "MEMORY.md"] if status == ChangeStatus::Deleted => {
            Some(None)
        }
        ["global", "rollout_summaries", name] if is_safe_segment(name) && name.ends_with(".md") => {
            Some(Some("global".to_string()))
        }
        ["projects", scope, "memory_summary.md"] if is_safe_segment(scope) => {
            Some(Some((*scope).to_string()))
        }
        ["projects", scope, "raw_memories.md" | "MEMORY.md"]
            if is_safe_segment(scope) && status == ChangeStatus::Deleted =>
        {
            Some(None)
        }
        ["projects", scope, "rollout_summaries", name]
            if is_safe_segment(scope) && is_safe_segment(name) && name.ends_with(".md") =>
        {
            Some(Some((*scope).to_string()))
        }
        ["extensions", ext, "instructions.md"] if is_safe_segment(ext) => Some(None),
        ["extensions", "ad_hoc", "notes", name]
            if is_safe_segment(name) && name.ends_with(".md") =>
        {
            Some(None)
        }
        ["extensions", ext, "resources", name]
            if is_safe_segment(ext) && is_safe_segment(name) && name.ends_with(".md") =>
        {
            Some(None)
        }
        _ => None,
    }
}

/// Pre-consolidation snapshot of all `memory_summary.md` files in the workspace.
///
/// Used for safe Phase 2 rollback that restores only `memory_summary.md` files
/// (deleting any newly created ones) without clobbering `extensions/ad_hoc/notes/`,
/// `rollout_summaries/`, or concurrent `delete_rollout` operations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SummarySnapshots {
    /// Map of workspace-relative path (`global/memory_summary.md` or
    /// `projects/<scope>/memory_summary.md`) to its exact pre-consolidation bytes.
    pub files: BTreeMap<PathBuf, Vec<u8>>,
}

impl SummarySnapshots {
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Captures a snapshot of all existing regular `memory_summary.md` files under
/// `global/` and `projects/<scope>/`.
pub fn snapshot_summary_files(root: &Path) -> Result<SummarySnapshots, CoreError> {
    let mut files = BTreeMap::new();
    for rel_path in discover_summary_relative_paths(root)? {
        let full_path = root.join(&rel_path);
        let meta = match fs::symlink_metadata(&full_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoreError::io(&full_path, err)),
        };
        if !meta.is_file() {
            continue;
        }
        let bytes = fs::read(&full_path).map_err(|e| CoreError::io(&full_path, e))?;
        files.insert(rel_path, bytes);
    }
    Ok(SummarySnapshots { files })
}

/// Restores all `memory_summary.md` files to `snapshots`, deleting any newly created
/// `memory_summary.md` files that were absent when the snapshot was taken.
///
/// Never touches `rollout_summaries/`, `extensions/` (including `ad_hoc/notes/`),
/// `.git/`, runtime files, or `delete_rollout` deletions.
pub fn restore_summary_snapshots(
    root: &Path,
    snapshots: &SummarySnapshots,
) -> Result<(), CoreError> {
    if let Ok(root_meta) = fs::symlink_metadata(root) {
        if root_meta.file_type().is_symlink() {
            return Err(CoreError::InvalidPath(format!(
                "refusing to restore summary snapshots into symlinked root: {}",
                root.display()
            )));
        }
        if !root_meta.is_dir() {
            return Err(CoreError::InvalidPath(format!(
                "memory workspace root must be a directory: {}",
                root.display()
            )));
        }
    }

    // Delete any newly created `memory_summary.md` not present in the snapshot.
    for rel_path in discover_summary_relative_paths(root)? {
        if snapshots.files.contains_key(&rel_path) {
            continue;
        }
        let full_path = root.join(&rel_path);
        match fs::symlink_metadata(&full_path) {
            Ok(meta) if meta.file_type().is_symlink() || meta.is_file() => {
                match fs::remove_file(&full_path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(CoreError::io(&full_path, err)),
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CoreError::io(&full_path, err)),
        }
    }

    // Restore every snapshotted `memory_summary.md` back to its exact bytes,
    // refusing to traverse any symlinked parent directory (`global`, `projects`, `projects/<scope>`).
    for (rel_path, bytes) in &snapshots.files {
        validate_summary_snapshot_rel_path(rel_path)?;
        ensure_non_symlink_parent_dirs(root, rel_path)?;
        let full_path = root.join(rel_path);
        if let Ok(meta) = fs::symlink_metadata(&full_path)
            && meta.file_type().is_symlink()
        {
            #[cfg(windows)]
            if meta.file_type().is_symlink_dir() {
                fs::remove_dir(&full_path).map_err(|e| CoreError::io(&full_path, e))?;
            } else {
                fs::remove_file(&full_path).map_err(|e| CoreError::io(&full_path, e))?;
            }
            #[cfg(not(windows))]
            fs::remove_file(&full_path).map_err(|e| CoreError::io(&full_path, e))?;
        }
        fs::write(&full_path, bytes).map_err(|e| CoreError::io(&full_path, e))?;
    }

    Ok(())
}

fn ensure_non_symlink_parent_dirs(root: &Path, rel_path: &Path) -> Result<(), CoreError> {
    let Some(parent_rel) = rel_path.parent() else {
        return Ok(());
    };
    let mut cur = root.to_path_buf();
    for component in parent_rel.components() {
        cur.push(component.as_os_str());
        let mut meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(CoreError::io(&cur, err)),
        };
        if meta.is_none() {
            if let Err(err) = fs::create_dir(&cur)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(CoreError::io(&cur, err));
            }
            meta = Some(fs::symlink_metadata(&cur).map_err(|e| CoreError::io(&cur, e))?);
        }
        let meta = meta.expect("directory metadata checked");
        if meta.file_type().is_symlink() {
            return Err(CoreError::InvalidPath(format!(
                "refusing to restore summary through symlinked directory: {}",
                cur.display()
            )));
        }
        if !meta.is_dir() {
            return Err(CoreError::InvalidPath(format!(
                "expected directory while restoring summary: {}",
                cur.display()
            )));
        }
    }
    Ok(())
}

fn discover_summary_relative_paths(root: &Path) -> Result<Vec<PathBuf>, CoreError> {
    let mut paths = Vec::new();
    let global_dir = root.join("global");
    if let Ok(meta) = fs::symlink_metadata(&global_dir)
        && meta.is_dir()
    {
        let global_summary = global_dir.join("memory_summary.md");
        if fs::symlink_metadata(&global_summary).is_ok() {
            paths.push(PathBuf::from("global").join("memory_summary.md"));
        }
    }

    let projects_dir = root.join("projects");
    if let Ok(meta) = fs::symlink_metadata(&projects_dir)
        && meta.is_dir()
    {
        let entries = match fs::read_dir(&projects_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
            Err(err) => return Err(CoreError::io(&projects_dir, err)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| CoreError::io(&projects_dir, e))?;
            let file_type = entry
                .file_type()
                .map_err(|e| CoreError::io(entry.path(), e))?;
            if !file_type.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            if name.starts_with('.') || !is_safe_segment(&name) {
                continue;
            }
            let summary_path = entry.path().join("memory_summary.md");
            if fs::symlink_metadata(&summary_path).is_ok() {
                paths.push(PathBuf::from("projects").join(&name).join("memory_summary.md"));
            }
        }
    }

    paths.sort();
    Ok(paths)
}

fn validate_summary_snapshot_rel_path(rel_path: &Path) -> Result<(), CoreError> {
    let parts: Vec<&str> = rel_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let valid = rel_path.components().count() == parts.len()
        && match parts.as_slice() {
            ["global", "memory_summary.md"] => true,
            ["projects", scope, "memory_summary.md"] => is_safe_segment(scope),
            _ => false,
        };
    if !valid {
        return Err(CoreError::InvalidPath(format!(
            "invalid summary snapshot path: {}",
            rel_path.display()
        )));
    }
    Ok(())
}

/// Strictly validates the consolidated Codex V2 workspace before baseline reset:
/// 1. Rejects (after removing) any symbolic links inside `root`.
/// 2. Rejects any changed path outside the Codex V2 `memory_summary.md`, `rollout_summaries/`,
///    and `extensions/` whitelist (blocks `skills/`, stray files, and added/modified legacy V1
///    `MEMORY.md` or `raw_memories.md`; permits V1 files only as `Deleted` cleanup, and permits
///    generic `extensions/<ext>/instructions.md`, `extensions/<ext>/resources/*.md`, and
///    `extensions/ad_hoc/notes/*.md` for added/modified/deleted).
/// 3. For every active scope (any scope with `rollout_summaries/*.md` on disk, any workspace
///    change, or an existing `memory_summary.md`), requires `memory_summary.md` to exist and
///    pass `v1`, all 4 headings, `< 10,000` UTF-8 bytes, and exact token/char budgets (never
///    silently truncates).
/// 4. Unconditionally verifies that every local `rollout_summaries/<file>.md` cited in every
///    existing `memory_summary.md` exists on disk (even when `memory_summary.md` was not
///    modified in this run), while ignoring explicit cross-scope references such as
///    `global/rollout_summaries/<file>.md` inside a project summary.
pub fn validate_consolidation_workspace_strict(
    root: &Path,
    repo_id: &str,
    budgets: TokenBudgets,
    extra_scopes: &[String],
) -> Result<(), CoreError> {
    let removed_symlinks = remove_memory_symlinks(root)?;
    if removed_symlinks > 0 {
        return Err(CoreError::Validation(format!(
            "removed {removed_symlinks} disallowed symbolic link(s) from memory workspace"
        )));
    }

    let diff = compute_workspace_diff(root)?;
    let mut errors = Vec::new();
    let mut scopes: BTreeSet<String> = BTreeSet::new();
    scopes.insert("global".to_string());
    if !repo_id.trim().is_empty() {
        scopes.insert(repo_id.to_string());
    }
    for s in extra_scopes {
        if !s.trim().is_empty() {
            scopes.insert(s.to_string());
        }
    }

    // Also discover any existing project scopes on disk that hold a summary or rollout summaries.
    let projects_dir = root.join("projects");
    if let Ok(meta) = fs::symlink_metadata(&projects_dir)
        && meta.is_dir()
        && let Ok(entries) = fs::read_dir(&projects_dir)
    {
        for entry in entries.flatten() {
            if let Ok(ft) = entry.file_type()
                && ft.is_dir()
                && let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
                && is_safe_segment(name)
            {
                let dir = entry.path();
                if dir.join("memory_summary.md").exists()
                    || scope_has_rollout_summaries(&dir).unwrap_or(false)
                {
                    scopes.insert(name.to_string());
                }
            }
        }
    }

    let mut scopes_with_changes: BTreeSet<String> = BTreeSet::new();
    for change in &diff.changes {
        match is_whitelisted_handbook_path(&change.path, change.status) {
            Some(Some(scope)) => {
                scopes.insert(scope.clone());
                scopes_with_changes.insert(scope);
            }
            Some(None) => {}
            None => {
                errors.push(format!(
                    "disallowed path modified outside Codex V2 whitelist: {} ({})",
                    change.path,
                    change.status.label()
                ));
            }
        }
    }

    for scope in scopes {
        let (scope_dir, scope_prefix) = if scope == "global" {
            (root.join("global"), "global".to_string())
        } else {
            (root.join("projects").join(&scope), format!("projects/{scope}"))
        };
        let summary_path = scope_dir.join("memory_summary.md");
        let has_rollouts = scope_has_rollout_summaries(&scope_dir)?;
        let has_change = scopes_with_changes.contains(&scope);
        let must_exist = has_rollouts || has_change || summary_path.exists();
        if !must_exist {
            continue;
        }

        let (max_tokens, max_chars) = if scope == "global" {
            (budgets.global_max_tokens, budgets.global_max_chars)
        } else {
            (budgets.project_max_tokens, budgets.project_max_chars)
        };

        match fs::read_to_string(&summary_path) {
            Ok(summary) => {
                if let Err(err) = validate_memory_summary_strict(&summary, max_tokens, max_chars) {
                    errors.push(format!("{scope}: {err}"));
                }
                let cited: BTreeSet<String> =
                    extract_local_cited_rollout_filenames(&summary, &scope_prefix)
                        .into_iter()
                        .collect();
                let summaries_dir = scope_dir.join("rollout_summaries");
                for filename in cited {
                    if !summaries_dir.join(&filename).is_file() {
                        errors.push(format!(
                            "{scope}/memory_summary.md cites missing rollout summary: rollout_summaries/{filename}"
                        ));
                    }
                }
            }
            Err(_) => errors.push(format!("{scope}/memory_summary.md is missing")),
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(CoreError::Validation(errors.join("; ")))
    }
}

fn scope_has_rollout_summaries(scope_dir: &Path) -> Result<bool, CoreError> {
    let summaries_dir = scope_dir.join("rollout_summaries");
    let entries = match fs::read_dir(&summaries_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(CoreError::io(&summaries_dir, err)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::io(&summaries_dir, e))?;
        let file_type = entry
            .file_type()
            .map_err(|e| CoreError::io(entry.path(), e))?;
        if file_type.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| !name.starts_with('.') && name.ends_with(".md"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns the current `HEAD` commit SHA, or `None` if the repo has no commits yet.
pub fn current_head_sha(root: &Path) -> Result<Option<String>, CoreError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(CoreError::io_plain)?;

    if output.status.success() {
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sha.is_empty() {
            Ok(None)
        } else {
            Ok(Some(sha))
        }
    } else {
        Ok(None)
    }
}

/// Removes any symbolic links anywhere inside `root` (skipping `.git`), mirroring Codex's
/// symlink defense in `workspace.rs`.
pub fn remove_memory_symlinks(root: &Path) -> Result<usize, CoreError> {
    let mut dirs = vec![root.to_path_buf()];
    let mut removed = 0usize;

    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoreError::io(&dir, err)),
        };

        for entry in entries {
            let entry = entry.map_err(|e| CoreError::io(&dir, e))?;
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| CoreError::io(&path, e))?;
            if file_type.is_symlink() {
                #[cfg(windows)]
                if file_type.is_symlink_dir() {
                    fs::remove_dir(&path).map_err(|e| CoreError::io(&path, e))?;
                } else {
                    fs::remove_file(&path).map_err(|e| CoreError::io(&path, e))?;
                }
                #[cfg(not(windows))]
                fs::remove_file(&path).map_err(|e| CoreError::io(&path, e))?;
                removed += 1;
            } else if file_type.is_dir() {
                dirs.push(path);
            }
        }
    }

    Ok(removed)
}

fn is_own_valid_git_repo(root: &Path) -> bool {
    if !root.join(".git").exists() {
        return false;
    }
    let Ok(toplevel) = run_git(root, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    let Ok(expected) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(actual) = fs::canonicalize(toplevel.trim()) else {
        return false;
    };
    expected == actual
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, CoreError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(CoreError::io_plain)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let message = if stderr.is_empty() { stdout } else { stderr };
        return Err(CoreError::Git {
            command: format!("git {}", args.join(" ")),
            message,
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn append_untracked_file_diff(
    root: &Path,
    rel_path: &str,
    out: &mut String,
) -> Result<(), CoreError> {
    let full_path = root.join(rel_path);
    let meta = match fs::symlink_metadata(&full_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CoreError::io(&full_path, err)),
    };
    if !meta.is_file() {
        return Ok(());
    }

    let bytes = fs::read(&full_path).map_err(|e| CoreError::io(&full_path, e))?;
    let _ = writeln!(out, "diff --git a/{rel_path} b/{rel_path}");
    let _ = writeln!(out, "new file mode 100644");
    let _ = writeln!(out, "--- /dev/null");
    let _ = writeln!(out, "+++ b/{rel_path}");

    match String::from_utf8(bytes) {
        Ok(text) => {
            if !text.is_empty() {
                let lines: Vec<&str> = text.lines().collect();
                let _ = writeln!(out, "@@ -0,0 +1,{} @@", lines.len());
                for line in lines {
                    let _ = writeln!(out, "+{line}");
                }
            }
        }
        Err(_) => {
            let _ = writeln!(out, "Binary files /dev/null and b/{rel_path} differ");
        }
    }
    Ok(())
}

fn append_bounded_diff(rendered: &mut String, diff: &str) {
    if diff.len() <= WORKSPACE_DIFF_MAX_BYTES {
        rendered.push_str(diff);
        if !diff.ends_with('\n') {
            rendered.push('\n');
        }
        return;
    }

    let boundary = previous_char_boundary(diff, WORKSPACE_DIFF_MAX_BYTES);
    rendered.push_str(&diff[..boundary]);
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    let _ = writeln!(
        rendered,
        "\n[workspace diff truncated at {WORKSPACE_DIFF_MAX_BYTES} bytes]"
    );
}

fn previous_char_boundary(value: &str, max_bytes: usize) -> usize {
    if max_bytes >= value.len() {
        return value.len();
    }
    let mut index = max_bytes;
    while !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        trimmed[1..trimmed.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn git_baseline_lifecycle_and_diff_cleanup() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();

        assert!(!has_workspace_changes(&root).unwrap());
        assert!(current_head_sha(&root).unwrap().is_some());

        // Write new memory file -> must appear in diff.
        fs::create_dir_all(root.join("global")).unwrap();
        fs::write(root.join("global/MEMORY.md"), "# Task Group: Demo\n").unwrap();
        assert!(has_workspace_changes(&root).unwrap());

        let (diff, diff_path) = generate_workspace_diff(&root).unwrap();
        assert!(diff.has_changes());
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].path, "global/MEMORY.md");
        assert!(diff_path.exists());
        let diff_file_text = fs::read_to_string(&diff_path).unwrap();
        assert!(diff_file_text.contains("- A global/MEMORY.md"));
        assert!(diff_file_text.contains("+# Task Group: Demo"));

        // Commit baseline -> removes phase2_workspace_diff.md before committing.
        let sha = commit_baseline(&root, "chore(memory): test commit")
            .unwrap()
            .expect("commit sha expected");
        assert!(!sha.is_empty());
        assert!(
            !root.join(WORKSPACE_DIFF_FILENAME).exists(),
            "diff file must be removed before commit"
        );
        assert!(!has_workspace_changes(&root).unwrap());

        // Committing again with clean tree returns None.
        assert_eq!(
            commit_baseline(&root, "chore(memory): noop").unwrap(),
            None
        );

        // Modify tracked file -> shows as Modified in next diff.
        fs::write(
            root.join("global/MEMORY.md"),
            "# Task Group: Demo\nUpdated line\n",
        )
        .unwrap();
        let (diff2, _) = generate_workspace_diff(&root).unwrap();
        assert_eq!(diff2.changes.len(), 1);
        assert_eq!(diff2.changes[0].status, ChangeStatus::Modified);
        assert!(diff2.unified_diff.contains("+Updated line"));

        // Delete tracked file -> shows as Deleted in next diff.
        fs::remove_file(root.join("global/MEMORY.md")).unwrap();
        let (diff3, _) = generate_workspace_diff(&root).unwrap();
        assert_eq!(diff3.changes.len(), 1);
        assert_eq!(diff3.changes[0].status, ChangeStatus::Deleted);
        assert!(diff3.unified_diff.contains("-# Task Group: Demo"));
    }

    #[test]
    fn recovers_from_corrupt_git_dir() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("MEMORY.md"), "existing memory\n").unwrap();

        ensure_git_repo(&root).unwrap();
        let (diff, _) = generate_workspace_diff(&root).unwrap();
        assert!(diff.has_changes());
        assert_eq!(diff.changes[0].path, "MEMORY.md");
    }

    #[test]
    fn render_workspace_diff_file_bounds_large_diff() {
        let diff = WorkspaceDiff {
            changes: vec![WorkspaceChange {
                status: ChangeStatus::Modified,
                path: "global/MEMORY.md".to_string(),
            }],
            unified_diff: "a".repeat(WORKSPACE_DIFF_MAX_BYTES + 128),
        };
        let rendered = render_workspace_diff_file(&diff);
        assert!(rendered.contains("- M global/MEMORY.md"));
        assert!(rendered.contains("[workspace diff truncated at 4194304 bytes]"));
        assert!(rendered.ends_with("```\n"));
    }

    #[test]
    fn previous_char_boundary_handles_multibyte_utf8() {
        let text = "a中";
        assert_eq!(previous_char_boundary(text, 2), 1);
        assert_eq!(previous_char_boundary(text, 4), 4);
    }

    #[cfg(unix)]
    #[test]
    fn commit_baseline_removes_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();
        fs::write(root.join("real.md"), "ok\n").unwrap();
        symlink(root.join("real.md"), root.join("link.md")).unwrap();

        let _ = commit_baseline(&root, "chore(memory): test symlink removal").unwrap();
        assert!(!root.join("link.md").exists());
        assert!(root.join("real.md").exists());
    }

    #[test]
    fn reset_git_repository_keeps_single_commit_and_erases_deleted_history() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();
        fs::create_dir_all(root.join("global")).unwrap();
        fs::write(root.join("global/secret.md"), "TOP_SECRET_HISTORICAL_TOKEN_XYZ\n").unwrap();
        let c1 = commit_baseline(&root, "add secret").unwrap().unwrap();
        fs::remove_file(root.join("global/secret.md")).unwrap();
        fs::write(root.join("global/keep.md"), "kept content\n").unwrap();

        let c2 = reset_git_repository(&root, "single baseline").unwrap().unwrap();
        assert_ne!(c1, c2);

        let count = run_git(&root, &["rev-list", "--count", "HEAD"]).unwrap();
        assert_eq!(count.trim(), "1");
        let log_all = run_git(&root, &["log", "--all", "-p"]).unwrap();
        assert!(!log_all.contains("TOP_SECRET_HISTORICAL_TOKEN_XYZ"));
        assert!(log_all.contains("kept content"));
    }

    #[test]
    fn validate_consolidation_workspace_and_restore_baseline() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();

        let valid_summary = "v1\n\n## User Profile\nDev\n\n## User preferences\n- Brief\n\n## General Tips\n- Test\n\n## What's in Memory\n- Item\n";
        fs::create_dir_all(root.join("global")).unwrap();
        fs::write(root.join("global/memory_summary.md"), valid_summary).unwrap();
        commit_baseline(&root, "valid baseline").unwrap().unwrap();

        // Valid baseline passes.
        assert!(
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );

        // Corrupt summary + disallowed skills/ file fail strict validation.
        fs::write(root.join("global/memory_summary.md"), "v1\n- truncated").unwrap();
        fs::create_dir_all(root.join("skills/bad")).unwrap();
        fs::write(root.join("skills/bad/SKILL.md"), "nope").unwrap();
        let err =
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .unwrap_err()
                .to_string();
        assert!(err.contains("skills/bad/SKILL.md"), "{err}");
        assert!(err.contains("missing required heading"), "{err}");

        // Restore baseline rolls back global/memory_summary.md, removes disallowed skills/,
        // and preserves state.db and all runtime files.
        fs::write(root.join("state.db"), "db-bytes").unwrap();
        restore_git_baseline(&root).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("global/memory_summary.md")).unwrap(),
            valid_summary
        );
        assert_eq!(fs::read_to_string(root.join("state.db")).unwrap(), "db-bytes");
        assert!(!root.join("skills").exists(), "disallowed skills/ must be cleaned up");
        assert!(
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );
    }

    #[test]
    fn validate_allows_v1_files_only_on_delete_and_checks_extensions_whitelist() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();

        let valid_summary = "v1\n\n## User Profile\nDev\n\n## User preferences\n- Brief\n\n## General Tips\n- Test\n\n## What's in Memory\n- Item\n";
        fs::create_dir_all(root.join("global")).unwrap();
        fs::write(root.join("global/memory_summary.md"), valid_summary).unwrap();
        fs::create_dir_all(root.join("projects/legacy__00000000")).unwrap();
        fs::write(root.join("projects/legacy__00000000/raw_memories.md"), "old raw\n").unwrap();
        fs::write(root.join("projects/legacy__00000000/MEMORY.md"), "# Old V1\n").unwrap();
        commit_baseline(&root, "baseline with legacy V1 files").unwrap().unwrap();

        // Modifying legacy raw_memories.md or MEMORY.md is rejected in Codex V2 strict mode.
        fs::write(root.join("projects/legacy__00000000/raw_memories.md"), "updated raw\n").unwrap();
        fs::write(root.join("projects/legacy__00000000/MEMORY.md"), "# Updated V1\n").unwrap();
        let mod_err = validate_consolidation_workspace_strict(
            &root,
            "repo__12345678",
            TokenBudgets::default(),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(mod_err.contains("projects/legacy__00000000/raw_memories.md"), "{mod_err}");
        assert!(mod_err.contains("projects/legacy__00000000/MEMORY.md"), "{mod_err}");

        // Deleting legacy raw_memories.md and MEMORY.md is allowed as cleanup without forcing summary creation.
        fs::remove_file(root.join("projects/legacy__00000000/raw_memories.md")).unwrap();
        fs::remove_file(root.join("projects/legacy__00000000/MEMORY.md")).unwrap();
        assert!(
            validate_consolidation_workspace_strict(
                &root,
                "repo__12345678",
                TokenBudgets::default(),
                &[],
            )
            .is_ok()
        );

        // Valid extensions paths pass; disallowed ones fail.
        fs::create_dir_all(root.join("extensions/ad_hoc/notes")).unwrap();
        fs::create_dir_all(root.join("extensions/custom/resources")).unwrap();
        fs::write(root.join("extensions/ad_hoc/instructions.md"), "# ad hoc\n").unwrap();
        fs::write(root.join("extensions/ad_hoc/notes/2026-12-24T00-00-00-n.md"), "note\n").unwrap();
        fs::write(root.join("extensions/custom/instructions.md"), "# custom\n").unwrap();
        fs::write(root.join("extensions/custom/resources/2026-12-24T00-00-00-r.md"), "res\n").unwrap();
        assert!(
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );

        // Deleting whitelisted extension resources and modifying instructions also passes.
        commit_baseline(&root, "baseline with extensions").unwrap().unwrap();
        fs::remove_file(root.join("extensions/custom/resources/2026-12-24T00-00-00-r.md")).unwrap();
        fs::write(root.join("extensions/custom/instructions.md"), "# custom v2\n").unwrap();
        assert!(
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );

        fs::write(root.join("extensions/ad_hoc/extra.md"), "nope\n").unwrap();
        fs::create_dir_all(root.join("extensions/custom/notes")).unwrap();
        fs::write(root.join("extensions/custom/notes/bad.md"), "nope\n").unwrap();
        let ext_err =
            validate_consolidation_workspace_strict(&root, "repo__12345678", TokenBudgets::default(), &[])
                .unwrap_err()
                .to_string();
        assert!(ext_err.contains("extensions/ad_hoc/extra.md"), "{ext_err}");
        assert!(ext_err.contains("extensions/custom/notes/bad.md"), "{ext_err}");
    }

    #[test]
    fn validate_enforces_summary_presence_unconditional_citations_and_cross_scope_refs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();

        let summary_citing_old = "v1\n\n## User Profile\nDev\n\n## User preferences\n- Brief\n\n## General Tips\n- Test\n\n## What's in Memory\n- rollout_summaries/2026-01-01_old.md — old\n";
        fs::create_dir_all(root.join("global/rollout_summaries")).unwrap();
        fs::create_dir_all(root.join("projects/demo__12345678/rollout_summaries")).unwrap();
        fs::write(root.join("global/memory_summary.md"), summary_citing_old).unwrap();
        fs::write(
            root.join("projects/demo__12345678/memory_summary.md"),
            summary_citing_old,
        )
        .unwrap();
        commit_baseline(&root, "baseline").unwrap().unwrap();

        // Even when memory_summary.md was NOT modified (has_summary_change == false),
        // missing local cited rollout summaries MUST unconditionally fail validation.
        let dangling_err = validate_consolidation_workspace_strict(
            &root,
            "demo__12345678",
            TokenBudgets::default(),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(dangling_err.contains("global/memory_summary.md cites missing rollout summary: rollout_summaries/2026-01-01_old.md"), "{dangling_err}");
        assert!(dangling_err.contains("demo__12345678/memory_summary.md cites missing rollout summary: rollout_summaries/2026-01-01_old.md"), "{dangling_err}");

        // Adding the cited rollout summaries makes validation pass.
        fs::write(
            root.join("global/rollout_summaries/2026-01-01_old.md"),
            "global summary\n",
        )
        .unwrap();
        fs::write(
            root.join("projects/demo__12345678/rollout_summaries/2026-01-01_old.md"),
            "project summary\n",
        )
        .unwrap();
        assert!(
            validate_consolidation_workspace_strict(&root, "demo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );

        // Cross-scope reference `global/rollout_summaries/foo.md` inside a project summary
        // is NOT mis-validated as a missing local project file.
        let cross_scope_summary = "v1\n\n## User Profile\nDev\n\n## User preferences\n- Brief\n\n## General Tips\n- See global/rollout_summaries/2026-01-01_old.md\n\n## What's in Memory\n- rollout_summaries/2026-01-01_old.md — ok\n";
        fs::write(
            root.join("projects/demo__12345678/memory_summary.md"),
            cross_scope_summary,
        )
        .unwrap();
        assert!(
            validate_consolidation_workspace_strict(&root, "demo__12345678", TokenBudgets::default(), &[])
                .is_ok()
        );

        // A scope that has rollout_summaries/*.md on disk MUST have memory_summary.md.
        fs::create_dir_all(root.join("projects/newproj__abcdef01/rollout_summaries")).unwrap();
        fs::write(
            root.join("projects/newproj__abcdef01/rollout_summaries/2026-12-25_first.md"),
            "first rollout\n",
        )
        .unwrap();
        let missing_sum_err = validate_consolidation_workspace_strict(
            &root,
            "demo__12345678",
            TokenBudgets::default(),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(
            missing_sum_err.contains("newproj__abcdef01/memory_summary.md is missing"),
            "{missing_sum_err}"
        );

        // Exceeding summary budget fails validation.
        fs::remove_dir_all(root.join("projects/newproj__abcdef01")).unwrap();
        let budgets = TokenBudgets::default();
        fs::write(
            root.join("global/memory_summary.md"),
            format!("{summary_citing_old}{}", "a".repeat(budgets.global_max_chars + 10)),
        )
        .unwrap();
        let cap_err =
            validate_consolidation_workspace_strict(&root, "demo__12345678", budgets, &[])
                .unwrap_err()
                .to_string();
        assert!(cap_err.contains("global:") && cap_err.contains("exceeds budget"), "{cap_err}");
    }

    #[test]
    fn snapshot_and_restore_summary_files_never_clobbers_ad_hoc_notes_or_delete_rollout() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        fs::create_dir_all(root.join("global/rollout_summaries")).unwrap();
        fs::create_dir_all(root.join("projects/alpha/rollout_summaries")).unwrap();
        fs::create_dir_all(root.join("projects/beta")).unwrap();
        fs::create_dir_all(root.join("extensions/ad_hoc/notes")).unwrap();

        fs::write(root.join("global/memory_summary.md"), "v1\n# orig global\n").unwrap();
        fs::write(root.join("projects/alpha/memory_summary.md"), "v1\n# orig alpha\n").unwrap();
        fs::write(
            root.join("projects/alpha/rollout_summaries/2026-12-25_deleted.md"),
            "to be deleted\n",
        )
        .unwrap();

        let snaps = snapshot_summary_files(&root).unwrap();
        assert_eq!(snaps.len(), 2);
        assert!(!snaps.is_empty());

        // Simulate failed Phase 2 mutation + concurrent ad-hoc note + delete_rollout.
        fs::write(root.join("global/memory_summary.md"), "BROKEN").unwrap();
        fs::remove_file(root.join("projects/alpha/memory_summary.md")).unwrap();
        fs::write(root.join("projects/beta/memory_summary.md"), "SPURIOUS NEW").unwrap();
        fs::write(
            root.join("extensions/ad_hoc/notes/2026-12-25T00-00-00-user-note.md"),
            "must survive rollback\n",
        )
        .unwrap();
        fs::remove_file(root.join("projects/alpha/rollout_summaries/2026-12-25_deleted.md"))
            .unwrap();

        restore_summary_snapshots(&root, &snaps).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("global/memory_summary.md")).unwrap(),
            "v1\n# orig global\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("projects/alpha/memory_summary.md")).unwrap(),
            "v1\n# orig alpha\n"
        );
        assert!(
            !root.join("projects/beta/memory_summary.md").exists(),
            "newly created summary absent from snapshot must be removed"
        );
        assert_eq!(
            fs::read_to_string(
                root.join("extensions/ad_hoc/notes/2026-12-25T00-00-00-user-note.md")
            )
            .unwrap(),
            "must survive rollback\n"
        );
        assert!(
            !root
                .join("projects/alpha/rollout_summaries/2026-12-25_deleted.md")
                .exists(),
            "deleted rollout must remain deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_and_restore_reject_symlinked_parent_directories() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("memory_summary.md"), "EXTERNAL_SECRET\n").unwrap();

        // Symlinked `global` directory is skipped during snapshot discovery.
        std::os::unix::fs::symlink(&outside, root.join("global")).unwrap();
        let skipped = snapshot_summary_files(&root).unwrap();
        assert!(skipped.is_empty());

        // Restore refuses to write through symlinked `global` or `projects/<scope>`.
        let mut fake_snaps = SummarySnapshots::default();
        fake_snaps.files.insert(
            PathBuf::from("global/memory_summary.md"),
            b"OVERWRITTEN\n".to_vec(),
        );
        let err = restore_summary_snapshots(&root, &fake_snaps).unwrap_err();
        assert!(matches!(err, CoreError::InvalidPath(_)), "unexpected err: {err}");
        assert_eq!(
            fs::read_to_string(outside.join("memory_summary.md")).unwrap(),
            "EXTERNAL_SECRET\n"
        );

        // Also check symlinked `projects/<scope>` parent directory.
        fs::remove_file(root.join("global")).unwrap();
        fs::create_dir_all(root.join("projects")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("projects/alpha")).unwrap();
        let mut proj_snaps = SummarySnapshots::default();
        proj_snaps.files.insert(
            PathBuf::from("projects/alpha/memory_summary.md"),
            b"OVERWRITTEN\n".to_vec(),
        );
        let proj_err = restore_summary_snapshots(&root, &proj_snaps).unwrap_err();
        assert!(
            matches!(proj_err, CoreError::InvalidPath(_)),
            "unexpected err: {proj_err}"
        );
        assert_eq!(
            fs::read_to_string(outside.join("memory_summary.md")).unwrap(),
            "EXTERNAL_SECRET\n"
        );
    }

    #[test]
    fn restore_git_baseline_handles_extensions_ad_hoc_and_runtime_preservation() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("agy-memory");
        ensure_git_repo(&root).unwrap();

        fs::create_dir_all(root.join("extensions/tracked")).unwrap();
        fs::write(root.join("extensions/tracked/instructions.md"), "original\n").unwrap();
        commit_baseline(&root, "baseline with tracked ext").unwrap().unwrap();

        // Modify tracked extension, add valid ad_hoc note + instructions, add bad ext & root files.
        fs::write(root.join("extensions/tracked/instructions.md"), "mutated\n").unwrap();
        fs::create_dir_all(root.join("extensions/ad_hoc/notes")).unwrap();
        fs::write(root.join("extensions/ad_hoc/instructions.md"), "ad hoc rules\n").unwrap();
        fs::write(
            root.join("extensions/ad_hoc/notes/2026-12-24T00-00-00-keep.md"),
            "keep me\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("extensions/rogue")).unwrap();
        fs::write(root.join("extensions/rogue/bad.sh"), "evil\n").unwrap();
        fs::create_dir_all(root.join("skills/bad")).unwrap();
        fs::write(root.join("skills/bad/SKILL.md"), "bad\n").unwrap();
        fs::write(root.join("stray.txt"), "stray\n").unwrap();

        // Runtime files matching DEFAULT_GITIGNORE_ENTRIES must all survive.
        fs::create_dir_all(root.join(".staging/run1")).unwrap();
        fs::write(root.join(".staging/run1/manifest.json"), "{}").unwrap();
        fs::write(root.join("state.db"), "db").unwrap();
        fs::write(root.join("state.db-wal"), "wal").unwrap();
        fs::write(root.join("config.json"), "{}").unwrap();
        fs::write(root.join("config.json.tmp"), "{}").unwrap();
        fs::write(root.join("update-state.json"), "{}").unwrap();
        fs::write(root.join("update.lock"), "").unwrap();
        fs::write(root.join("custom.lock"), "").unwrap();

        restore_git_baseline(&root).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("extensions/tracked/instructions.md")).unwrap(),
            "original\n"
        );
        assert!(root.join("extensions/ad_hoc/instructions.md").is_file());
        assert!(
            root.join("extensions/ad_hoc/notes/2026-12-24T00-00-00-keep.md")
                .is_file()
        );
        assert!(!root.join("extensions/rogue").exists());
        assert!(!root.join("skills").exists());
        assert!(!root.join("stray.txt").exists());
        assert!(root.join(".git").is_dir());
        assert!(root.join(".gitignore").is_file());
        assert!(root.join(".staging/run1/manifest.json").is_file());
        assert!(root.join("state.db").is_file());
        assert!(root.join("state.db-wal").is_file());
        assert!(root.join("config.json").is_file());
        assert!(root.join("config.json.tmp").is_file());
        assert!(root.join("update-state.json").is_file());
        assert!(root.join("update.lock").is_file());
        assert!(root.join("custom.lock").is_file());
    }

    #[test]
    fn whitelist_rejects_traversal_under_extensions_and_projects() {
        assert!(is_whitelisted_handbook_path("extensions/../x/instructions.md", ChangeStatus::Added).is_none());
        assert!(is_whitelisted_handbook_path("extensions/ad_hoc/notes/sub/a.md", ChangeStatus::Added).is_none());
        assert!(is_whitelisted_handbook_path("extensions/ad_hoc/notes/a.txt", ChangeStatus::Added).is_none());
        assert!(is_whitelisted_handbook_path("projects/../global/MEMORY.md", ChangeStatus::Modified).is_none());
        assert!(is_whitelisted_handbook_path("global/raw_memories.md", ChangeStatus::Added).is_none());
        assert!(is_whitelisted_handbook_path("global/raw_memories.md", ChangeStatus::Deleted).is_some());
    }
}
