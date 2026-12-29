use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use agy_memory_cli::config::Ctx;
use agy_memory_cli::consolidate::{self, ImportRunOpts, PrepareOpts};
use agy_memory_cli::control;
use agy_memory_cli::external_sessions::parse_external_sources_arg;
use agy_memory_cli::gateway;
use agy_memory_cli::hooks::{HookKind, run_hook_stdio};
use agy_memory_cli::mcp_ui;
use agy_memory_cli::repo_id::resolve_repo;
use agy_memory_cli::sessions::{
    ExternalScanFilter, SourceSelection, render_external_scan_human, scan_external_sessions,
};
use agy_memory_cli::status;
use agy_memory_cli::updater;
use clap::{ArgGroup, Parser, Subcommand};
use serde_json::json;

#[derive(Parser)]
#[command(name = "agy-memory", version, about = "Antigravity dual-layer memory runtime (Engram + Codex-style consolidation)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lifecycle hook handlers (JSON on stdin, JSON on stdout; never fail).
    Hook {
        /// session-start | pre-tool-use | post-tool-use
        event: String,
    },
    /// Two-phase consolidation pipeline driven by /consolidate-memory.
    Consolidate {
        #[command(subcommand)]
        step: ConsolidateStep,
    },
    /// Scan and import sessions from external agents (Claude Code, DSH, Codex).
    Import {
        #[command(subcommand)]
        action: ImportAction,
    },
    /// Show Repo ID, Engram availability, summary budgets, backlog and last run.
    Status {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Print the canonical Repo ID for a directory.
    RepoId {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect external/local LLM gateways and fetch their exact available models.
    Gateway {
        #[command(subcommand)]
        action: GatewayAction,
    },
    /// Run the MCP App stdio server (memory dashboard UI + app-only tools).
    McpUi,
    /// Manage authoritative user ad-hoc notes under `extensions/ad_hoc/notes/`.
    Note {
        #[command(subcommand)]
        action: NoteAction,
    },
    /// Forget memory artifacts by session ID, topic key prefix, or keyword query.
    #[command(group(
        ArgGroup::new("forget_target")
            .required(true)
            .multiple(false)
            .args(["session", "topic", "query"])
    ))]
    Forget {
        /// Conversation/session ID to forget.
        #[arg(long)]
        session: Option<String>,
        /// Topic key or prefix to forget (e.g. `consolidated/global/...`).
        #[arg(long)]
        topic: Option<String>,
        /// Keyword query to match across Engram, stage1, and rollouts.
        #[arg(long)]
        query: Option<String>,
        /// Preview matches without modifying files, state.db, or Engram.
        #[arg(long)]
        dry_run: bool,
    },
    /// Wipe a scope (`global`, `<repo_id>`, or `all`) and reset git to a fresh commit.
    Reset {
        /// Target scope: `global`, `<repo_id>`, or `all`.
        #[arg(long)]
        scope: String,
        /// Explicit confirmation required for destructive reset.
        #[arg(long)]
        yes: bool,
        /// Preserve `extensions/` (including `ad_hoc/notes/` and custom extensions) when resetting `all`.
        #[arg(long)]
        keep_extensions: bool,
    },
    /// Check for or apply updates for agy-memory and optionally engram.
    Update {
        /// Check only without installing.
        #[arg(long)]
        check: bool,
        /// Release channel override: stable | beta.
        #[arg(long)]
        channel: Option<String>,
        /// Also check/update the engram binary (`agy_memory` | `engram` | `all`).
        #[arg(long, default_value = "agy_memory")]
        target: String,
        /// Reinstall even if already up to date.
        #[arg(long)]
        force: bool,
        /// Silent non-blocking background auto-update check (used by SessionStart).
        #[arg(long)]
        background: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum NoteAction {
    /// Add a new authoritative ad-hoc note (reads stdin if `--content` is omitted).
    Add {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        content: Option<String>,
    },
    /// List existing ad-hoc notes.
    List,
    /// Remove an ad-hoc note by filename.
    Rm {
        filename: String,
    },
}

#[derive(Subcommand)]
enum GatewayAction {
    /// Connect to a gateway endpoint and fetch its live `/v1/models` catalog verbatim.
    Models {
        /// Gateway base URL (defaults to `phase1.gateway_url` in config.json).
        #[arg(long)]
        url: Option<String>,
        /// Optional environment variable name providing the API key.
        #[arg(long)]
        api_key_env: Option<String>,
    },
}

#[derive(Subcommand)]
enum ImportAction {
    /// Fast-scan external sessions (Claude Code, DSH, Codex) with zero LLM cost.
    Scan {
        /// External source(s): claude | dsh | codex | all (repeatable or comma-separated).
        #[arg(long)]
        source: Vec<String>,
        /// Time window in days (`0` = all history).
        #[arg(long, default_value_t = 30)]
        days: i64,
        /// Filter to the repository matching this working directory (ignored when `--all-repos` or `--repo` is set).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Filter to an exact Repo ID or `"global"`.
        #[arg(long)]
        repo: Option<String>,
        /// Scan sessions across all repositories and global scope.
        #[arg(long)]
        all_repos: bool,
        /// Include sessions that have already been imported.
        #[arg(long)]
        include_imported: bool,
        /// Also include `~/.codex/archived_sessions/`.
        #[arg(long)]
        include_archived: bool,
        /// Include subagent sessions (skipped by default).
        #[arg(long)]
        include_subagents: bool,
        /// Optional status filter: pending | ready | new | updated | imported | forgotten | active | failed | all.
        #[arg(long)]
        status: Option<String>,
        /// Filter by substring across title, conversation_id, repo_id, cwd, or branch.
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        json: bool,
    },
    /// Import selected external sessions through the Codex V2 consolidation pipeline.
    Run {
        /// External source(s): claude | dsh | codex | all (repeatable or comma-separated).
        #[arg(long)]
        source: Vec<String>,
        /// Explicit external conversation ID(s) to import (e.g. `claude-<uuid>`, `dsh-<uuid>`, `codex-<uuid>`).
        #[arg(long)]
        session: Vec<String>,
        /// Time window in days (`0` = all history; defaults to `30`, or `0` when `--session` is passed).
        #[arg(long)]
        days: Option<i64>,
        /// Maximum sessions to process in this run (default `20`).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Target repository directory (ignored when `--all-repos`, `--repo`, or `--session` is set).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Filter to an exact Repo ID or `"global"`.
        #[arg(long)]
        repo: Option<String>,
        /// Import sessions across every repository and global scope.
        #[arg(long)]
        all_repos: bool,
        /// Also include `~/.codex/archived_sessions/`.
        #[arg(long)]
        include_archived: bool,
        /// Include subagent sessions (skipped by default).
        #[arg(long)]
        include_subagents: bool,
        /// Override minimum idle cooldown in minutes (e.g. `--min-idle 0` to bypass wait).
        #[arg(long)]
        min_idle: Option<u64>,
        /// Preview matching sessions without acquiring locks or running extraction.
        #[arg(long)]
        dry_run: bool,
        /// Stage Phase 1 inputs (`prepare`) without invoking the gateway even in gateway mode.
        #[arg(long)]
        prepare_only: bool,
    },
}

#[derive(Subcommand)]
enum ConsolidateStep {
    /// Select eligible sessions + new Engram observations and stage Phase 1 inputs.
    Prepare {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Conversation running the consolidation (always skipped).
        #[arg(long)]
        current_conversation: Option<String>,
        /// Also consider subagent conversations (skipped by default).
        #[arg(long)]
        include_subagents: bool,
        /// Consider sessions from every repository, not only the current one.
        #[arg(long)]
        all_repos: bool,
        /// Optional external source(s) to include alongside Antigravity (claude | dsh | codex | all).
        #[arg(long)]
        source: Vec<String>,
        /// Also include `~/.codex/archived_sessions/` when Codex is included.
        #[arg(long)]
        include_archived: bool,
    },
    /// Run Phase 1 extraction directly via the configured gateway API (or report native subagent fallback).
    #[command(name = "run-phase1")]
    RunPhase1 {
        #[arg(long)]
        run_id: String,
        /// Optional concurrency override (`1..=8`).
        #[arg(long)]
        concurrency: Option<usize>,
    },
    /// Run workspace-wide multi-turn Phase 2 consolidation directly via the configured gateway API.
    #[command(name = "run-phase2")]
    RunPhase2 {
        #[arg(long)]
        run_id: String,
    },
    /// Run the full headless consolidation pipeline (prepare -> run-phase1 -> apply-phase1 -> run-phase2 -> finalize).
    Auto {
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        current_conversation: Option<String>,
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Ingest Phase 1 JSON results, rebuild rollout summaries and write the Phase 2 diff.
    #[command(name = "apply-phase1")]
    ApplyPhase1 {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        input: PathBuf,
    },
    /// Redact + strictly validate handbooks, sync Engram, reset single-commit baseline and advance watermarks.
    Finalize {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        no_engram_sync: bool,
    },
    /// Strictly validate Phase 2 handbooks without committing or restoring (for agent self-check).
    Validate {
        #[arg(long)]
        run_id: String,
    },
    /// Abort an active consolidation run, restore the last valid baseline, and release its lease.
    Fail {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        reason: String,
    },
}

fn hook_kind(event: &str) -> Option<HookKind> {
    match event.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "session-start" | "sessionstart" => Some(HookKind::SessionStart),
        "pre-tool-use" | "pretooluse" => Some(HookKind::PreToolUse),
        "post-tool-use" | "posttooluse" => Some(HookKind::PostToolUse),
        _ => None,
    }
}

fn cwd_or_current(cwd: Option<PathBuf>) -> PathBuf {
    cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
}

fn main() -> ExitCode {
    // Hooks bypass clap entirely so that no argument problem can ever produce
    // non-JSON output or a non-zero exit on the hook protocol channel.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("hook") {
        match args.get(2).and_then(|e| hook_kind(e)) {
            Some(kind) => run_hook_stdio(kind),
            None => {
                eprintln!("agy-memory hook: unknown event {:?}", args.get(2));
                println!("{{}}");
            }
        }
        return ExitCode::SUCCESS;
    }

    let cli = Cli::parse();
    let ctx = Ctx::from_env();
    let (label, result) = match cli.command {
        Command::Hook { .. } => unreachable!("handled above"),
        Command::Status { cwd, json } => {
            let cwd = cwd_or_current(cwd);
            match status::status(&ctx, &cwd) {
                Ok(v) if json => {
                    println!("{v}");
                    return ExitCode::SUCCESS;
                }
                Ok(v) => {
                    println!("{}", status::render_human(&v));
                    return ExitCode::SUCCESS;
                }
                Err(e) => ("status", Err(e)),
            }
        }
        Command::RepoId { cwd, json } => {
            let info = resolve_repo(&cwd_or_current(cwd));
            if json {
                println!("{}", serde_json::to_string(&info).unwrap_or_default());
            } else {
                println!("{}", info.repo_id);
            }
            return ExitCode::SUCCESS;
        }
        Command::Gateway { action } => match action {
            GatewayAction::Models { url, api_key_env } => {
                let target_url = url.as_deref().unwrap_or(&ctx.phase1.gateway_url);
                let key_env = api_key_env.as_deref().or_else(|| {
                    (!ctx.phase1.gateway_api_key_env.trim().is_empty())
                        .then_some(ctx.phase1.gateway_api_key_env.as_str())
                });
                let res = gateway::probe_gateway(target_url, key_env);
                ("gateway models", Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
            }
        },
        Command::McpUi => {
            if let Err(err) = mcp_ui::run_stdio_server(&ctx) {
                eprintln!("agy-memory mcp-ui: {err:#}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        Command::Note { action } => match action {
            NoteAction::Add { slug, content } => {
                let text = match content {
                    Some(c) => Ok(c),
                    None => {
                        let mut buf = String::new();
                        std::io::stdin().read_to_string(&mut buf).map(|_| buf).map_err(anyhow::Error::from)
                    }
                };
                ("note add", text.and_then(|t| control::note_add(&ctx, &slug, &t)))
            }
            NoteAction::List => ("note list", control::note_list(&ctx)),
            NoteAction::Rm { filename } => ("note rm", control::note_rm(&ctx, &filename)),
        },
        Command::Forget { session, topic, query, dry_run } => {
            let res = if let Some(id) = session {
                control::forget_by_session(&ctx, &id, dry_run)
            } else if let Some(key) = topic {
                control::forget_by_topic(&ctx, &key, dry_run)
            } else if let Some(kw) = query {
                control::forget_by_query(&ctx, &kw, dry_run)
            } else {
                Err(anyhow::anyhow!("one of --session, --topic, or --query is required"))
            };
            ("forget", res.and_then(|r| Ok(serde_json::to_value(r)?)))
        }
        Command::Reset { scope, yes, keep_extensions } => {
            let res = if !yes {
                Err(anyhow::anyhow!("refusing to reset scope `{scope}` without --yes"))
            } else {
                control::reset_scope_with_opts(&ctx, &scope, keep_extensions)
            };
            ("reset", res)
        }
        Command::Update { check, channel, target, force, background, json: _ } => {
            if background {
                updater::run_background_update(&ctx);
                return ExitCode::SUCCESS;
            }
            let target_norm = target.trim().to_ascii_lowercase();
            let res = if check {
                let include_engram = matches!(target_norm.as_str(), "engram" | "all");
                updater::check_updates(&ctx, channel.as_deref(), include_engram)
                    .and_then(|r| Ok(serde_json::to_value(r)?))
            } else if target_norm == "engram" {
                updater::apply_engram_update(&ctx, force).and_then(|r| Ok(serde_json::to_value(r)?))
            } else if target_norm == "all" {
                let r1 = updater::apply_agy_memory_update(&ctx, channel.as_deref(), force);
                let r2 = updater::apply_engram_update(&ctx, force);
                match (r1, r2) {
                    (Ok(a), Ok(e)) => Ok(json!({ "agy_memory": a, "engram": e })),
                    (Err(err), _) | (_, Err(err)) => Err(err),
                }
            } else {
                updater::apply_agy_memory_update(&ctx, channel.as_deref(), force)
                    .and_then(|r| Ok(serde_json::to_value(r)?))
            };
            ("update", res)
        }
        Command::Import { action } => match action {
            ImportAction::Scan {
                source,
                days,
                cwd,
                repo,
                all_repos,
                include_imported,
                include_archived,
                include_subagents,
                status,
                query,
                limit,
                offset,
                json,
            } => {
                let res = parse_external_sources_arg(&source).map(|sources| {
                    let target_repo = if let Some(r) = repo.filter(|s| !s.trim().is_empty()) {
                        Some(r.trim().to_string())
                    } else if all_repos {
                        None
                    } else {
                        cwd.as_deref()
                            .map(|dir| resolve_repo(&agy_memory_cli::repo_id::canonical_or_lexical(dir)).repo_id)
                    };
                    let filter = ExternalScanFilter {
                        sources,
                        days,
                        target_repo,
                        include_imported,
                        include_archived: include_archived.then_some(true),
                        include_subagents,
                        status_filter: status,
                        query,
                        limit,
                        offset,
                    };
                    scan_external_sessions(&ctx, &filter, true)
                });
                match res {
                    Ok(report) if json => {
                        println!("{}", serde_json::to_string(&report).unwrap_or_default());
                        return ExitCode::SUCCESS;
                    }
                    Ok(report) => {
                        println!("{}", render_external_scan_human(&report));
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => ("import scan", Err(e)),
                }
            }
            ImportAction::Run {
                source,
                session,
                days,
                limit,
                cwd,
                repo,
                all_repos,
                include_archived,
                include_subagents,
                min_idle,
                dry_run,
                prepare_only,
            } => {
                let res = parse_external_sources_arg(&source).and_then(|sources| {
                    let explicit_sessions = (!session.is_empty()).then_some(session);
                    let target_repo = repo
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let effective_days = days.unwrap_or(if explicit_sessions.is_some() { 0 } else { 30 });
                    let effective_all_repos = all_repos
                        || explicit_sessions.is_some()
                        || (cwd.is_none() && target_repo.is_none());
                    let opts = ImportRunOpts {
                        cwd: agy_memory_cli::repo_id::canonical_or_lexical(&cwd_or_current(cwd)),
                        sources,
                        session_ids: explicit_sessions,
                        target_repo,
                        days: effective_days,
                        limit,
                        all_repos: effective_all_repos,
                        include_archived: include_archived.then_some(true),
                        include_subagents,
                        min_idle_override: min_idle,
                        dry_run,
                        prepare_only,
                    };
                    consolidate::import_run(&ctx, &opts)
                });
                ("import run", res)
            }
        },
        Command::Consolidate { step } => match step {
            ConsolidateStep::Prepare {
                cwd,
                days,
                limit,
                current_conversation,
                include_subagents,
                all_repos,
                source,
                include_archived,
            } => {
                let res = if source.is_empty() {
                    Ok(SourceSelection::Configured)
                } else {
                    parse_external_sources_arg(&source).map(|external| SourceSelection::Explicit {
                        include_antigravity: true,
                        external,
                    })
                }
                .and_then(|sources| {
                    let opts = PrepareOpts {
                        cwd: agy_memory_cli::repo_id::canonical_or_lexical(&cwd_or_current(cwd)),
                        days,
                        limit,
                        current_conversation,
                        include_subagents,
                        all_repos,
                        sources,
                        session_ids: None,
                        target_repo_override: None,
                        min_idle_override: None,
                        include_archived: include_archived.then_some(true),
                    };
                    consolidate::prepare(&ctx, &opts)
                });
                ("consolidate prepare", res)
            }
            ConsolidateStep::RunPhase1 { run_id, concurrency } => {
                ("consolidate run-phase1", consolidate::run_phase1(&ctx, &run_id, concurrency))
            }
            ConsolidateStep::RunPhase2 { run_id } => {
                ("consolidate run-phase2", consolidate::run_phase2(&ctx, &run_id))
            }
            ConsolidateStep::Auto { cwd, current_conversation, days, limit } => {
                let resolved_cwd = agy_memory_cli::repo_id::canonical_or_lexical(&cwd_or_current(cwd));
                (
                    "consolidate auto",
                    consolidate::consolidate_auto(&ctx, &resolved_cwd, current_conversation.as_deref(), days, limit),
                )
            }
            ConsolidateStep::ApplyPhase1 { run_id, input } => {
                ("consolidate apply-phase1", consolidate::apply_phase1(&ctx, &run_id, &input))
            }
            ConsolidateStep::Validate { run_id } => {
                ("consolidate validate", consolidate::validate(&ctx, &run_id))
            }
            ConsolidateStep::Fail { run_id, reason } => {
                ("consolidate fail", consolidate::fail(&ctx, &run_id, &reason))
            }
            ConsolidateStep::Finalize { run_id, no_engram_sync } => {
                ("consolidate finalize", consolidate::finalize(&ctx, &run_id, no_engram_sync))
            }
        },
    };
    match result {
        Ok(v) => {
            println!("{v}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            println!("{}", json!({ "error": format!("{err:#}"), "command": label }));
            eprintln!("agy-memory {label}: {err:#}");
            ExitCode::FAILURE
        }
    }
}
