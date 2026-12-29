//! `agy-memory status --cwd <dir> [--json]`.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use codex_memory_core::extensions::list_ad_hoc_notes;
use codex_memory_core::prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS,
};
use codex_memory_core::redact::estimate_tokens;
use codex_memory_core::storage::CODEX_V2_SUMMARY_MAX_BYTES;
use serde_json::{Value, json};

use crate::config::{BACKEND_GATEWAY, Ctx, IN_FLIGHT_RUN_WINDOW_MINUTES};
use crate::engram::EngramReader;
use crate::external_sessions::ExternalSourceKind;
use crate::hooks::{
    BACKLOG_WINDOW_DAYS, evaluate_auto_consolidate_for_repo, is_valid_v2_summary_structure,
};
use crate::repo_id::resolve_repo;
use crate::sessions::{count_backlog, count_backlog_global};
use crate::state_db::StateDb;

fn file_stats(path: &Path, max_tokens: Option<usize>, max_chars: Option<usize>) -> Value {
    match fs::read_to_string(path) {
        Ok(text) => {
            let bytes = text.len();
            let chars = text.chars().count();
            let tokens = estimate_tokens(&text);
            let valid_v1 = is_valid_v2_summary_structure(&text);
            let over = max_tokens.is_some_and(|t| tokens > t)
                || max_chars.is_some_and(|c| chars > c)
                || bytes >= CODEX_V2_SUMMARY_MAX_BYTES;
            json!({
                "path": path,
                "exists": true,
                "bytes": bytes,
                "max_bytes": CODEX_V2_SUMMARY_MAX_BYTES,
                "chars": chars,
                "tokens_estimate": tokens,
                "max_tokens": max_tokens,
                "max_chars": max_chars,
                "valid_v1": valid_v1,
                "over_budget": over,
            })
        }
        Err(_) => json!({ "path": path, "exists": false }),
    }
}

fn count_md(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|it| it.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "md")).count())
        .unwrap_or(0)
}

fn git_last_commit(root: &Path) -> Value {
    if !root.join(".git").exists() {
        return Value::Null;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%H%x1f%cI%x1f%s"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let mut parts = s.splitn(3, '\u{1f}');
            json!({ "sha": parts.next(), "date": parts.next(), "subject": parts.next() })
        }
        _ => Value::Null,
    }
}

fn engram_version(bin: &Path) -> Option<String> {
    let out = Command::new(bin).arg("version").env("ENGRAM_NO_UPDATE_CHECK", "1").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then(|| text.lines().next().unwrap_or("").to_string())
}

pub fn status(ctx: &Ctx, cwd: &Path) -> Result<Value> {
    let repo = resolve_repo(cwd);
    let paths = ctx.memory_paths();
    let global_dir = ctx.global_dir();
    let project_dir = ctx.project_dir(&repo.repo_id);

    let engram_bin = ctx.engram_bin();
    let engram_db = ctx.engram_db_path();
    let (engram_total, engram_repo, engram_err) = match EngramReader::open(&engram_db) {
        Ok(Some(r)) => (r.count_all().ok(), r.count_for_projects(&repo.engram_aliases()).ok(), None),
        Ok(None) => (None, None, None),
        Err(e) => (None, None, Some(format!("{e:#}"))),
    };

    let (last_run_repo, last_run_any, active_lease, failed_sessions_count) = match StateDb::open_readonly(&ctx.state_db_path()) {
        Ok(Some(db)) => (
            db.last_finished_run(Some(&repo.repo_id)).ok().flatten(),
            db.last_finished_run(None).ok().flatten(),
            db.active_workspace_lease(ctx.current_time(), chrono::Duration::minutes(IN_FLIGHT_RUN_WINDOW_MINUTES))
                .ok()
                .flatten(),
            db.list_failed_sessions(1_000).map(|v| v.len()).unwrap_or(0),
        ),
        Ok(None) | Err(_) => (None, None, None, 0),
    };

    let is_gateway = ctx.phase1.backend == BACKEND_GATEWAY;
    let unconsolidated = if is_gateway {
        count_backlog_global(ctx, None, BACKLOG_WINDOW_DAYS)
    } else {
        count_backlog(ctx, Some(&repo.repo_id), None, BACKLOG_WINDOW_DAYS)
    };
    let eval_scope = (!is_gateway).then_some(repo.repo_id.as_str());
    let repo_aliases = repo.engram_aliases();
    let auto_eval = evaluate_auto_consolidate_for_repo(
        ctx,
        eval_scope,
        Some((repo.repo_id.as_str(), &repo_aliases)),
        unconsolidated,
        false,
    );
    let ad_hoc_notes_count = list_ad_hoc_notes(paths.root()).map(|v| v.len()).unwrap_or(0);
    let effective_p2_model = if !ctx.phase2.gateway_model.trim().is_empty() {
        ctx.phase2.gateway_model.trim()
    } else {
        ctx.phase1.gateway_model.trim()
    };
    let effective_p2_protocol = if !ctx.phase2.gateway_protocol.trim().is_empty() {
        ctx.phase2.gateway_protocol.trim()
    } else {
        ctx.phase1.gateway_protocol.trim()
    };

    Ok(json!({
        "repo": repo,
        "memory_root": { "path": paths.root(), "exists": paths.root().is_dir(), "last_commit": git_last_commit(paths.root()) },
        "state_db": { "path": ctx.state_db_path(), "exists": ctx.state_db_path().is_file() },
        "engram": {
            "binary": engram_bin,
            "version": engram_bin.as_deref().and_then(engram_version),
            "db_path": engram_db,
            "db_exists": engram_db.is_file(),
            "observations_total": engram_total,
            "observations_repo": engram_repo,
            "error": engram_err,
        },
        "global": {
            "memory_summary": file_stats(&global_dir.join("memory_summary.md"), Some(DEFAULT_GLOBAL_MAX_TOKENS), Some(DEFAULT_GLOBAL_MAX_CHARS)),
            "rollout_summaries": count_md(&global_dir.join("rollout_summaries")),
        },
        "project": {
            "dir": project_dir,
            "memory_summary": file_stats(&project_dir.join("memory_summary.md"), Some(DEFAULT_PROJECT_MAX_TOKENS), Some(DEFAULT_PROJECT_MAX_CHARS)),
            "rollout_summaries": count_md(&project_dir.join("rollout_summaries")),
        },
        "backlog": {
            "window_days": BACKLOG_WINDOW_DAYS,
            "unconsolidated_sessions": unconsolidated,
            "scope": if is_gateway { "global" } else { "repo" },
            "failed_sessions": failed_sessions_count,
        },
        "last_consolidation": { "repo": last_run_repo, "any": last_run_any },
        "active_lease": active_lease,
        "failed_sessions_count": failed_sessions_count,
        "ad_hoc_notes_count": ad_hoc_notes_count,
        "auto_consolidate_due": auto_eval.due,
        "auto_consolidate_reason": auto_eval.reason,
        "last_auto_trigger_at": auto_eval.last_auto_trigger_at,
        "auto_consolidate": {
            "enabled": ctx.auto_consolidate.enabled,
            "model": ctx.auto_consolidate.model,
            "min_sessions": ctx.auto_consolidate.min_sessions,
            "max_hours": ctx.auto_consolidate.max_hours,
            "cooldown_minutes": ctx.auto_consolidate.cooldown_minutes,
            "min_idle_minutes": ctx.auto_consolidate.min_idle_minutes,
            "max_fail_count": ctx.auto_consolidate.max_fail_count,
            "due": auto_eval.due,
            "reason": auto_eval.reason,
            "in_flight": auto_eval.in_flight,
            "in_cooldown": auto_eval.in_cooldown,
            "last_auto_trigger_at": auto_eval.last_auto_trigger_at,
        },
        "phase1": {
            "backend": ctx.phase1.backend,
            "native_model": ctx.phase1.native_model,
            "gateway_url": ctx.phase1.gateway_url,
            "gateway_model": ctx.phase1.gateway_model,
            "gateway_protocol": ctx.phase1.gateway_protocol,
            "disable_thinking": ctx.phase1.disable_thinking,
            "concurrency": ctx.phase1.concurrency,
            "fallback_to_native": ctx.phase1.fallback_to_native,
        },
        "phase2": {
            "gateway_model": ctx.phase2.gateway_model,
            "effective_gateway_model": effective_p2_model,
            "gateway_protocol": ctx.phase2.gateway_protocol,
            "effective_gateway_protocol": effective_p2_protocol,
            "disable_thinking": ctx.phase2.disable_thinking,
            "reasoning_effort": ctx.phase2.reasoning_effort,
        },
        "models": {
            "manual": ctx.manual_model,
            "auto": ctx.auto_consolidate.model,
        },
        "external_sources": {
            "claude_code": {
                "enabled": ctx.external_sources.claude_code.enabled,
                "roots": ctx.external_source_roots(ExternalSourceKind::ClaudeCode, None),
                "roots_exist": ctx.external_source_roots(ExternalSourceKind::ClaudeCode, None).iter().any(|p| p.is_dir()),
            },
            "dsh": {
                "enabled": ctx.external_sources.dsh.enabled,
                "roots": ctx.external_source_roots(ExternalSourceKind::Dsh, None),
                "roots_exist": ctx.external_source_roots(ExternalSourceKind::Dsh, None).iter().any(|p| p.is_dir()),
            },
            "codex": {
                "enabled": ctx.external_sources.codex.enabled,
                "include_archived": ctx.external_sources.codex.include_archived,
                "roots": ctx.external_source_roots(ExternalSourceKind::Codex, None),
                "roots_exist": ctx.external_source_roots(ExternalSourceKind::Codex, None).iter().any(|p| p.is_dir()),
            },
        },
    }))
}

fn fmt_file(label: &str, v: &Value) -> String {
    if v["exists"].as_bool() != Some(true) {
        return format!("  {label}: (missing)");
    }
    let mut s = format!(
        "  {label}: {} bytes, {} chars, ~{} tokens",
        v["bytes"], v["chars"], v["tokens_estimate"]
    );
    if let (Some(t), Some(c)) = (v["max_tokens"].as_u64(), v["max_chars"].as_u64()) {
        s.push_str(&format!(" (budget {t} tokens / {c} chars)"));
    }
    if v["valid_v1"].as_bool() == Some(false) {
        s.push_str(" INVALID_V1");
    }
    if v["over_budget"].as_bool() == Some(true) {
        s.push_str(" OVER BUDGET");
    }
    s
}

pub fn render_human(v: &Value) -> String {
    let mut out = Vec::new();
    out.push(format!("Repo ID: {}", v["repo"]["repo_id"].as_str().unwrap_or("?")));
    out.push(format!("  Engram project: {}", v["repo"]["engram_project"].as_str().unwrap_or("?")));
    out.push(format!("  source: {} {}", v["repo"]["source"]["kind"].as_str().unwrap_or(""), v["repo"]["source"]["value"].as_str().unwrap_or("")));
    let root = &v["memory_root"];
    out.push(format!("Memory root: {} ({})", root["path"].as_str().unwrap_or(""), if root["exists"].as_bool() == Some(true) { "exists" } else { "missing" }));
    if let Some(sha) = root["last_commit"]["sha"].as_str() {
        out.push(format!("  last commit: {} {} {}", &sha[..sha.len().min(12)], root["last_commit"]["date"].as_str().unwrap_or(""), root["last_commit"]["subject"].as_str().unwrap_or("")));
    }
    let e = &v["engram"];
    out.push(format!(
        "Engram: binary {} ({}), db {} ({})",
        e["binary"].as_str().unwrap_or("not found"),
        e["version"].as_str().unwrap_or("?"),
        e["db_path"].as_str().unwrap_or(""),
        if e["db_exists"].as_bool() == Some(true) {
            format!("{} observations, {} for this repo", e["observations_total"], e["observations_repo"])
        } else {
            "missing".to_string()
        }
    ));
    out.push("Global memory:".into());
    out.push(fmt_file("memory_summary.md", &v["global"]["memory_summary"]));
    out.push(format!("  rollout_summaries: {}", v["global"]["rollout_summaries"]));
    out.push(format!("Project memory ({}):", v["project"]["dir"].as_str().unwrap_or("")));
    out.push(fmt_file("memory_summary.md", &v["project"]["memory_summary"]));
    out.push(format!("  rollout_summaries: {}", v["project"]["rollout_summaries"]));
    out.push(format!(
        "Backlog: {} unconsolidated sessions in the last {} days",
        v["backlog"]["unconsolidated_sessions"], v["backlog"]["window_days"]
    ));
    let run = &v["last_consolidation"]["repo"];
    if run.is_null() {
        out.push("Last consolidation (this repo): never".into());
    } else {
        out.push(format!(
            "Last consolidation (this repo): {} at {} ({} sessions, {} Engram upserts, commit {})",
            run["run_id"].as_str().unwrap_or(""),
            run["finished_at"].as_str().unwrap_or(""),
            run["sessions_processed"],
            run["engram_synced"],
            run["commit_sha"].as_str().unwrap_or("-")
        ));
    }
    let last_trigger = v["last_auto_trigger_at"].as_str().unwrap_or("never");
    let cooldown = v["auto_consolidate"]["cooldown_minutes"].as_u64().unwrap_or(60);
    let in_flight = v["auto_consolidate"]["in_flight"].as_bool().unwrap_or(false);
    let in_cooldown = v["auto_consolidate"]["in_cooldown"].as_bool().unwrap_or(false);
    if v["auto_consolidate_due"].as_bool() == Some(true) {
        out.push(format!(
            "Auto-consolidate: due ({}, last auto-trigger: {last_trigger}, cooldown: {cooldown}m, in_flight: {in_flight}, in_cooldown: {in_cooldown})",
            v["auto_consolidate_reason"].as_str().unwrap_or("threshold met")
        ));
    } else {
        out.push(format!(
            "Auto-consolidate: not due (last auto-trigger: {last_trigger}, cooldown: {cooldown}m, in_flight: {in_flight}, in_cooldown: {in_cooldown})"
        ));
    }
    if !v["active_lease"].is_null() {
        out.push(format!(
            "Active lease: run {} (repo {}, expires {})",
            v["active_lease"]["run_id"].as_str().unwrap_or("?"),
            v["active_lease"]["repo_id"].as_str().unwrap_or("?"),
            v["active_lease"]["lease_expires_at"].as_str().unwrap_or("?")
        ));
    }
    out.push(format!(
        "Failed sessions: {} | Ad-hoc notes: {}",
        v["failed_sessions_count"].as_u64().unwrap_or(0),
        v["ad_hoc_notes_count"].as_u64().unwrap_or(0)
    ));
    if let Some(p1) = v.get("phase1") {
        let p2 = &v["phase2"];
        out.push(format!(
            "Phase 1: backend={}, model={}, thinking_disabled={} | Phase 2: model={}, thinking_disabled={}, reasoning_effort={}",
            p1["backend"].as_str().unwrap_or("?"),
            if p1["backend"].as_str() == Some(BACKEND_GATEWAY) {
                p1["gateway_model"].as_str().unwrap_or("")
            } else {
                p1["native_model"].as_str().unwrap_or("")
            },
            p1["disable_thinking"].as_bool().unwrap_or(true),
            p2["effective_gateway_model"].as_str().unwrap_or(""),
            p2["disable_thinking"].as_bool().unwrap_or(false),
            p2["reasoning_effort"].as_str().unwrap_or("medium"),
        ));
    }
    if let Some(models) = v.get("models") {
        out.push(format!(
            "Models: manual={}, auto={}",
            models["manual"].as_str().unwrap_or("?"),
            models["auto"].as_str().unwrap_or("?"),
        ));
    }
    if let Some(ext) = v.get("external_sources") {
        let fmt_src = |key: &str| {
            let on = ext[key]["enabled"].as_bool().unwrap_or(false);
            let exists = ext[key]["roots_exist"].as_bool().unwrap_or(false);
            format!("{key}={}({})", if on { "on" } else { "off" }, if exists { "found" } else { "missing" })
        };
        out.push(format!(
            "External sources: {} | {} | {}",
            fmt_src("claude_code"),
            fmt_src("dsh"),
            fmt_src("codex"),
        ));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn status_reports_min_idle_max_fail_valid_v1_and_byte_cap_over_budget() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        ctx.auto_consolidate.min_idle_minutes = 15;
        ctx.auto_consolidate.max_fail_count = 5;

        let work = tmp.path().join("repo");
        fs::create_dir_all(&work).unwrap();
        let repo = resolve_repo(&work);
        fs::create_dir_all(ctx.global_dir()).unwrap();
        fs::create_dir_all(ctx.project_dir(&repo.repo_id)).unwrap();

        // Valid v1 with all 4 headings, but >= 10_000 UTF-8 bytes (3-byte CJK chars keep char count <= 3500!).
        let big_cjk = "中".repeat(3_400); // 3400 chars <= 3500, but 10200 bytes >= 10000!
        let global_sum = format!(
            "v1\n\n## User Profile\nDev\n\n## User preferences\n- {big_cjk}\n\n## General Tips\n- t\n\n## What's in Memory\n- m\n"
        );
        fs::write(ctx.global_dir().join("memory_summary.md"), &global_sum).unwrap();

        // Missing required headings -> valid_v1 == false even though line 1 is `v1`.
        fs::write(ctx.project_dir(&repo.repo_id).join("memory_summary.md"), "v1\n- incomplete\n").unwrap();

        let st = status(&ctx, &work).unwrap();
        assert_eq!(st["auto_consolidate"]["min_idle_minutes"], json!(15));
        assert_eq!(st["auto_consolidate"]["max_fail_count"], json!(5));
        assert_eq!(st["global"]["memory_summary"]["valid_v1"], json!(true));
        assert_eq!(st["global"]["memory_summary"]["over_budget"], json!(true));
        assert!(st["global"]["memory_summary"]["bytes"].as_u64().unwrap() >= CODEX_V2_SUMMARY_MAX_BYTES as u64);
        assert_eq!(st["project"]["memory_summary"]["valid_v1"], json!(false));

        let human = render_human(&st);
        assert!(human.contains("OVER BUDGET"), "{human}");
        assert!(human.contains("INVALID_V1"), "{human}");
    }
}
