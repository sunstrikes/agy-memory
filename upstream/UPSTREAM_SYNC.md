# Upstream `openai/codex` Memory Sync Playbook

This project reuses and adapts the two-phase memory architecture, Rust data/storage/workspace modules, and Phase 1 / Phase 2 prompt templates from `openai/codex` (`codex-rs/memories/`, Apache-2.0).

Upstream source files are **not** vendored in this repository. Instead, this playbook and [`upstream/codex-sync.json`](codex-sync.json) pin the exact `openai/codex` commit SHA (`52baeae2e1fde193e0f879f33ba5c5e39d385686`) and link directly to the corresponding GitHub locations under [`codex-rs/memories/`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories).

---

## 1. File Mapping: Upstream Codex (GitHub) -> `crates/codex-memory-core/`

| Upstream Path (`openai/codex` @ `52baeae2`) | Local Derived Path (`crates/codex-memory-core/...`) | Adaptation Summary |
| --- | --- | --- |
| [`write/src/phase1_output.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/phase1_output.rs) | [`src/phase1_output.rs`](../crates/codex-memory-core/src/phase1_output.rs) | Decoupled from `codex_protocol::MemoryVersion`, `codex_secrets`, `codex_utils_output_truncation`. Keeps `Phase1Output` JSON contract, automatic secret redaction on parse, `is_empty()` No-op gate, and `Stage1Record` (standalone mirror of `codex_state::Stage1Output` plus heat fields). |
| [`write/src/prompts.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/prompts.rs) | [`src/prompts.rs`](../crates/codex-memory-core/src/prompts.rs) | Decoupled from `codex_utils_template` and `ModelInfo`. Uses lightweight embedded template substitution for `render_phase1_system`, `render_phase1_input`, `render_phase2_consolidation`, and `render_phase2_consolidation_with_extensions` with dual-layer budgets (`MEMORY.md`: `global <= 24 KB`, `project <= 32 KB`; summaries: `global <= 1000 tokens / 3500 chars`, `project <= 1500 tokens / 5200 chars`). |
| [`write/templates/memories/stage_one_system.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/stage_one_system.md) (and [`_v2.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/stage_one_system_v2.md)) | [`templates/memories/stage_one_system.md`](../crates/codex-memory-core/templates/memories/stage_one_system.md) | Preserves Codex's No-op gate, task outcome triage, evidence-first `Preference signals:`, `rollout_summary` + `raw_memory` formats, and prompt-injection safety. Adds dual-layer scope awareness (`global` vs `project`), restricts `global_raw_memory` to concise cross-project signals (`<= 2 KB`, no duplicating project `rollout_summary`), and strips Antigravity-specific noise. |
| [`write/templates/memories/stage_one_input.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/stage_one_input.md) (and [`_v2.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/stage_one_input_v2.md)) | [`templates/memories/stage_one_input.md`](../crates/codex-memory-core/templates/memories/stage_one_input.md) | Adds `repo_id`, `rollout_git_branch`, and optional `engram_observations` section while keeping rollout metadata as hints and treating rollout text as untrusted data. |
| [`write/templates/memories/consolidation.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/consolidation.md) (and [`_v2.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/consolidation_v2.md)) | [`templates/memories/consolidation.md`](../crates/codex-memory-core/templates/memories/consolidation.md) | Preserves Codex's INIT / INCREMENTAL UPDATE workflow, `phase2_workspace_diff.md` diff-first routing, `# Task Group` `MEMORY.md` schema, and `v1`-prefixed `memory_summary.md` schema. **Intentional divergence**: removes `raw_memories.md` and `skills/` auto-generation (skills are handled by Antigravity `/learn`), adds `extensions_block` (`[ad-hoc note]`), enforces `MEMORY.md` byte caps (`global <= 24 KB`, `project <= 32 KB`) plus summary budgets (`global <= 1000 tokens / 3500 chars`, `project <= 1500 tokens / 5200 chars`), requires cited `rollout_summaries/*.md` files to exist on disk, and documents handbook-only pruning (never deleting from Engram during consolidation). |
| *(local addition complementing [`consolidation_v2.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/memories/consolidation_v2.md))* | [`src/patch.rs`](../crates/codex-memory-core/src/patch.rs) | Structured Scoped Patch engine for Gateway Phase 2 (`MemoryPatchOp`: `UpsertGroup`, `RemoveGroup`, `ReplaceBlock`), `ScopedPhase2Output` with lenient JSON/fence/balanced-brace extraction and redaction, strict OpenAI Responses schema (`scoped_phase2_output_schema`), and `apply_memory_md_patches`. |
| [`write/src/extensions/ad_hoc.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/extensions/ad_hoc.rs), [`prune.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/extensions/prune.rs), [`templates/extensions/ad_hoc/instructions.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/templates/extensions/ad_hoc/instructions.md) | [`src/extensions.rs`](../crates/codex-memory-core/src/extensions.rs) | Mirrors `extensions/ad_hoc/` seeding (atomic `create_new`, never overwriting user edits), note CRUD (`list_ad_hoc_notes`, `add_ad_hoc_note`, `remove_ad_hoc_note` with traversal/symlink guards), and 14-day TTL pruning of `extensions/<ext>/resources/*.md` when `<ext>/instructions.md` exists (never pruning `ad_hoc/notes/`). |
| [`write/src/storage.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/storage.rs) & [`write/src/lib.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/lib.rs) | [`src/storage.rs`](../crates/codex-memory-core/src/storage.rs) | Decoupled from `tokio`, `codex_state`, and `uuid`. Drops `raw_memories.md` from active layout (`remove_obsolete_raw_memories`), adds `render_global_signal_rollout` (`<= 2 KB` UTF-8 safe cap), `validate_memory_handbook_strict` (`24 KB` / `32 KB` caps), `extract_cited_rollout_filenames` (handling trailing ASCII/CJK punctuation), deterministic `<YYYY-MM-DD>_<slug>-<hash4>` rollout filenames, and `v1`-preserving summary truncation. |
| [`write/src/workspace.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/workspace.rs) | [`src/workspace.rs`](../crates/codex-memory-core/src/workspace.rs) | Decoupled from `codex_git_utils` and `tokio`. Standard `git` CLI helpers for `phase2_workspace_diff.md`, symlink defense, `validate_consolidation_workspace_strict` (`raw_memories.md` permitted only as `Deleted`, `extensions/` whitelist, `MEMORY.md` 24 KB / 32 KB caps, cited `rollout_summaries/*.md` existence check), hardened `restore_git_baseline` (restores tracked `extensions/`, preserves valid `extensions/ad_hoc/`, removes disallowed root entries such as `skills/` while keeping gitignored runtime files), and single-commit baseline reset. |
| [`write/src/workspace_lock.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/workspace_lock.rs) | [`src/workspace_lock.rs`](../crates/codex-memory-core/src/workspace_lock.rs) | Sibling OS advisory file lock (`<memory_root>.lock`) via `std::fs::File::try_lock()` so git resets never replace the locked inode. |
| [`README.md`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/README.md) & [`write/src/phase2.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/phase2.rs) (Phase 2 selection rules) | [`src/selection.rs`](../crates/codex-memory-core/src/selection.rs) | Layered inactivity windows plus handbook-cited retention (`CitedSelectionPolicy`: `project` 30d uncited / 90d cited; `global` 180d uncited / 365d cited), `cited_thread_ids_from_handbook`, and `pinned DESC -> cited DESC -> usage_count DESC -> effective_activity DESC -> source_updated_at DESC -> thread_id ASC` ranking. |
| [`write/src/control.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/control.rs) | [`crates/agy-memory-cli/src/control.rs`](../crates/agy-memory-cli/src/control.rs) | Adapts upstream memory reset/control semantics into cross-store CLI operations: `agy-memory forget` (`--session`, `--topic`, `--query`, `--dry-run`) and `agy-memory reset --scope <global|<repo_id>|all> --yes`, removing matching handbooks, rollouts, `state.db` rows, and Engram entries under `MemoryWorkspaceLock`. |
| `codex_secrets::redact_secrets` (referenced in [`write/src/phase1_output.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/write/src/phase1_output.rs#L4)) | [`src/redact.rs`](../crates/codex-memory-core/src/redact.rs) | Standalone regex redaction pipeline: strips `<agy-memory-context>...</agy-memory-context>`, masks `<private>...</private>` -> `[REDACTED_PRIVATE]`, and redacts API keys, tokens, JWTs, PEM keys, URL basic auth, and credential assignments -> `[REDACTED_SECRET]`. |
| [`read/src/citations.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/read/src/citations.rs), [`read/src/usage.rs`](https://github.com/openai/codex/blob/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories/read/src/usage.rs) | *(reference only, not ported)* | Intentionally omitted from runtime per `agy-memory` design: no `<citation_entries>` XML in assistant replies; read heat is tracked silently via Antigravity `PostToolUse` hook in `crates/agy-memory-cli`. |

---

## 2. How to Pull and Migrate a Future `openai/codex` Memory Upgrade

Follow this repeatable 4-step workflow whenever `openai/codex` updates [`codex-rs/memories/`](https://github.com/openai/codex/tree/main/codex-rs/memories):

### Step 1: Check Upstream Commits Since Pinned SHA

Read `upstream_commit_sha` from `upstream/codex-sync.json`, then inspect upstream changes touching `codex-rs/memories`:

```bash
OLD_SHA=$(jq -r '.upstream_commit_sha' upstream/codex-sync.json)
NEW_SHA=$(curl -fsSL -H "User-Agent: agy-memory" \
  https://api.github.com/repos/openai/codex/commits/main | jq -r '.sha')

echo "Pinned: $OLD_SHA -> Latest: $NEW_SHA"
echo "Compare: https://github.com/openai/codex/compare/${OLD_SHA}...${NEW_SHA}"
curl -fsSL -H "User-Agent: agy-memory" \
  "https://api.github.com/repos/openai/codex/compare/${OLD_SHA}...${NEW_SHA}" \
  | jq -r '.files[] | select(.filename | startswith("codex-rs/memories/")) | "\(.status)\t\(.filename)"'
```

If the output is empty, `codex-rs/memories/` has not changed — nothing to migrate.

### Step 2: Review the Exact Upstream Diff on GitHub

Open the compare URL printed above, or print the patches for `codex-rs/memories/` directly from the GitHub API:

```bash
curl -fsSL -H "User-Agent: agy-memory" \
  "https://api.github.com/repos/openai/codex/compare/${OLD_SHA}...${NEW_SHA}" \
  | jq -r '.files[] | select(.filename | startswith("codex-rs/memories/")) | "=== \(.filename) (\(.status)) ===\n\(.patch // "(no patch)")\n"'
```

Focus first on:
1. Prompt templates (`write/templates/memories/*.md`) — especially No-op gate criteria, `Preference signals:` wording, `memory_summary.md` schema version (`v1` vs future `v2`), and incremental forgetting rules.
2. Output schema (`write/src/phase1_output.rs`) — new or removed JSON keys or version bumps.
3. Storage & workspace invariants (`write/src/storage.rs`, `write/src/workspace.rs`) — diff limits, symlink guards, ordering rules, summary validation.

### Step 3: Port Relevant Changes into `crates/codex-memory-core/`

Apply upstream improvements to the corresponding files in `crates/codex-memory-core/` while preserving the intentional `agy-memory` invariants:
- No `codex-core` / `codex-state` / `codex-protocol` coupling.
- Dual-layer layout (`global/` + `projects/<repo_id>/`) with no `raw_memories.md` and compact `<= 2 KB` `global/rollout_summaries/` signals.
- Hard `MEMORY.md` byte caps (`global`: 24 KB; `project`: 32 KB) and summary token/char caps (`global`: 1000 tokens / 3500 chars; `project`: 1500 tokens / 5200 chars).
- Handbook-cited retention windows (`project`: 30d uncited / 90d cited; `global`: 180d uncited / 365d cited) and `extensions/ad_hoc/` note preservation plus 14-day `extensions/*/resources/` TTL pruning.
- No auto-generated `skills/` directory.
- No `<citation_entries>` XML in user-visible responses.
- Keep `crates/agy-memory-cli/` untouched unless a public API signature intentionally evolves.

### Step 4: Verify & Update Pinned Links

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Update `upstream/codex-sync.json` (`upstream_commit_sha`, `upstream_commit_date`, `upstream_tree_url`, `synced_at`, and per-file `url` / `bytes` / `sha256` entries) and the pinned commit links in this table, then commit the metadata update and `crates/codex-memory-core/` adaptation together so `git show` documents the exact upstream-to-local migration.
