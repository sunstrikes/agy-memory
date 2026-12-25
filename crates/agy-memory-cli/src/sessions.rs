//! Session selection shared by `hook session-start` (backlog count) and
//! `consolidate prepare` (actual selection).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::config::Ctx;
use crate::state_db::{SessionRow, StateDb};
use crate::transcript::{
    ConversationIndex, EligibilityOpts, RepoResolver, SessionFile, discover_sessions, infer_workspace_from_paths,
    is_eligible, parse_transcript,
};

#[derive(Debug, Clone, Serialize)]
pub struct CandidateSession {
    #[serde(flatten)]
    pub file: SessionFile,
    /// `None` = not associated with any repository (global scope only).
    pub repo_id: Option<String>,
    pub workspace: Option<PathBuf>,
    pub title: Option<String>,
}

/// Load session watermarks without creating or mutating `state.db`.
pub fn load_session_rows(ctx: &Ctx) -> HashMap<String, SessionRow> {
    let path = ctx.state_db_path();
    match StateDb::open_readonly(&path) {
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

pub fn load_index(ctx: &Ctx) -> ConversationIndex {
    let app_dirs: Vec<PathBuf> = ctx.brain_dirs.iter().filter_map(|b| b.parent().map(PathBuf::from)).collect();
    ConversationIndex::load(&app_dirs)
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
    let mut resolver = RepoResolver::new();
    let ignore = vec![
        ctx.home.join(".gemini"),
        ctx.memory_root.clone(),
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/proc"),
        PathBuf::from("/dev"),
    ];
    let mut out = Vec::new();
    for file in discover_sessions(&ctx.brain_dirs) {
        if out.len() >= limit {
            break;
        }
        if !is_eligible(&file, rows.get(&file.conversation_id), index, opts) {
            continue;
        }
        let mut workspace = index.workspace_for_dir(&file.conversation_id, &file.app_data_dir);
        if workspace.is_none() && infer_from_transcript
            && let Ok(parsed) = parse_transcript(&file.transcript_path) {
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
        let title = index
            .meta_for_dir(&file.conversation_id, &file.app_data_dir)
            .and_then(|m| m.title.clone());
        out.push(CandidateSession { file, repo_id, workspace, title });
    }
    out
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

/// Cheap backlog count reusing already-loaded `state.db` session rows.
pub fn count_backlog_with_rows(
    ctx: &Ctx,
    rows: &HashMap<String, SessionRow>,
    target_repo: Option<&str>,
    current: Option<&str>,
    days: i64,
) -> usize {
    let index = load_index(ctx);
    let mut opts = EligibilityOpts::for_ctx(ctx, days);
    opts.current_conversation = current.map(str::to_string);
    eligible_sessions(ctx, rows, &index, target_repo, &opts, usize::MAX, false).len()
}

/// Cheap backlog count for the SessionStart hint.
pub fn count_backlog(ctx: &Ctx, target_repo: Option<&str>, current: Option<&str>, days: i64) -> usize {
    let rows = load_session_rows(ctx);
    count_backlog_with_rows(ctx, &rows, target_repo, current, days)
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
        conn.execute_batch(&format!(
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text,
                workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '', not_fully_idle numeric NOT NULL DEFAULT false);
             INSERT INTO conversation_summaries VALUES ('sa', 'A', '[\"file://{}\"]', '', 'IDLE', 0);
             INSERT INTO conversation_summaries VALUES ('sb', 'B', '[\"file://{}\"]', '', 'IDLE', 0);
             INSERT INTO conversation_summaries VALUES ('snone', 'Global', '[]', '', 'IDLE', 0);",
            repo_a.display(),
            repo_b.display()
        ))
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
        let prep_ids: std::collections::HashSet<_> = prep_a.iter().map(|s| s.file.conversation_id.as_str()).collect();
        assert_eq!(prep_ids, std::collections::HashSet::from(["sa", "snone"]));

        // Global multi-repo queue returns all repos and honors limit/current_conv.
        let all = eligible_sessions_all_repos(&ctx, 7, 10, Some("sa"), false);
        let all_ids: std::collections::HashSet<_> = all.iter().map(|s| s.file.conversation_id.as_str()).collect();
        assert_eq!(all_ids, std::collections::HashSet::from(["sb", "snone"]));
        assert_eq!(eligible_sessions_all_repos(&ctx, 7, 1, None, false).len(), 1);
    }
}
