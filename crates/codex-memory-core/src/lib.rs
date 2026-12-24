//! Reusable Codex-derived two-phase memory core for `agy-memory`.
//!
//! Modules and prompt templates in this crate are adapted from `openai/codex`
//! (`codex-rs/memories/`, Apache-2.0) and intentionally decoupled from
//! `codex-core`, `codex-state`, `codex-protocol`, and Antigravity-specific code.
//! See `upstream/UPSTREAM_SYNC.md` for the upstream file mapping and sync playbook.

pub mod error;
pub mod extensions;
pub mod patch;
pub mod phase1_output;
pub mod prompts;
pub mod redact;
pub mod selection;
pub mod storage;
pub mod workspace;
pub mod workspace_lock;

pub use error::CoreError;
pub use extensions::{
    AD_HOC_EXTENSION_NAME, AD_HOC_NOTES_SUBDIR, AdHocNote, EXTENSION_INSTRUCTIONS_FILENAME,
    EXTENSION_RESOURCE_RETENTION_DAYS, EXTENSION_RESOURCES_SUBDIR, EXTENSIONS_SUBDIR,
    add_ad_hoc_note, list_ad_hoc_notes, prune_old_extension_resources, remove_ad_hoc_note,
    seed_ad_hoc_extension,
};
pub use patch::{
    MemoryGroupSection, MemoryPatchOp, ScopedPhase2Output, SelectiveMemoryContext,
    apply_memory_md_patches, build_selective_memory_context, parse_task_group_sections,
    scoped_phase2_output_schema,
};
pub use phase1_output::{Phase1Output, Stage1Record, phase1_output_schema};
pub use prompts::{
    DEFAULT_GLOBAL_MAX_CHARS, DEFAULT_GLOBAL_MAX_TOKENS, DEFAULT_GLOBAL_MEMORY_MAX_BYTES,
    DEFAULT_PROJECT_MAX_CHARS, DEFAULT_PROJECT_MAX_TOKENS, DEFAULT_PROJECT_MEMORY_MAX_BYTES,
    Phase1InputParams, Phase2ConsolidationParams, TokenBudgets, render_phase1_input,
    render_phase1_system, render_phase2_consolidation, render_phase2_consolidation_with_extensions,
};
pub use redact::{
    REDACTED_PRIVATE, REDACTED_SECRET, contains_redacted_targets, estimate_tokens, redact_text,
};
pub use selection::{
    CitedSelectionPolicy, DEFAULT_CITED_GLOBAL_MAX_UNUSED_DAYS,
    DEFAULT_CITED_PROJECT_MAX_UNUSED_DAYS, DEFAULT_GLOBAL_MAX_UNUSED_DAYS, DEFAULT_MAX_SELECTED,
    DEFAULT_MAX_UNUSED_DAYS, PruneReason, PrunedRecord, SelectionPolicy, SelectionResult,
    cited_thread_ids_from_handbook, select_phase2_memories, select_phase2_memories_with_citations,
};
pub use storage::{
    DEFAULT_GLOBAL_SIGNAL_MAX_BYTES, MemoryPaths, MemoryScope, REQUIRED_SUMMARY_HEADINGS,
    extract_cited_rollout_filenames, rebuild_raw_memories_file, remove_obsolete_raw_memories,
    render_global_signal_rollout, render_raw_memories, rollout_summary_file_stem,
    sync_rollout_summaries, truncate_memory_summary, validate_memory_handbook_strict,
    validate_memory_summary, validate_memory_summary_strict,
};
pub use workspace::{
    ChangeStatus, DEFAULT_GITIGNORE_ENTRIES, WORKSPACE_DIFF_FILENAME, WORKSPACE_DIFF_MAX_BYTES,
    WorkspaceChange, WorkspaceDiff, commit_baseline, compute_workspace_diff, current_head_sha,
    ensure_default_gitignore, ensure_git_repo, generate_workspace_diff, has_workspace_changes,
    remove_memory_symlinks, remove_workspace_diff, render_workspace_diff_file,
    reset_git_repository, restore_git_baseline, validate_consolidation_workspace,
    validate_consolidation_workspace_strict,
};
pub use workspace_lock::MemoryWorkspaceLock;
