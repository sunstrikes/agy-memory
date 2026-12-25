# Upstream `openai/codex` memory sync playbook

This project adapts the two-phase memory pipeline, Rust storage and workspace modules, local memory backend, MCP read/note tools, and Phase 1 / Phase 2 / read-path prompt templates from `openai/codex` (`codex-rs/memories/` and `codex-rs/ext/memories/`, Apache-2.0).

Upstream source files are **not** vendored in this repository. Instead, this playbook and [`upstream/codex-sync.json`](codex-sync.json) pin the exact `openai/codex` commit SHA (`f8cc658d4616a071489aa0d2d67a04b57cb20412`) and link directly to GitHub under [`codex-rs/memories/`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories) and [`codex-rs/ext/memories/`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories).

---

## 1. File mapping: upstream Codex (GitHub) to local repository

| Upstream path (`openai/codex` @ `f8cc658d`) | Local derived path | Adaptation summary |
| --- | --- | --- |
| [`codex-rs/memories/write/src/phase1_output.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/phase1_output.rs) | [`crates/codex-memory-core/src/phase1_output.rs`](../crates/codex-memory-core/src/phase1_output.rs) | Pure Codex V2 contract (`rollout_summary` capped at `9,000` UTF-8 bytes with 40%/60% head+tail truncation, `rollout_slug`, optional dual-layer `global_raw_memory`), strict `rollout_summary` string presence check on lenient parse, automatic secret redaction, `is_empty()` no-op gate, and `Stage1Record` with `first_seen_at`. |
| [`codex-rs/memories/write/src/prompts.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/prompts.rs) | [`crates/codex-memory-core/src/prompts.rs`](../crates/codex-memory-core/src/prompts.rs) | Decoupled from `codex_utils_template` and `ModelInfo`. Embedded template rendering for `render_phase1_system`, `render_phase1_input`, `render_phase2_consolidation`, and `render_phase2_consolidation_with_extensions` with Codex V2 `memory_summary.md` budgets (`< 10,000` bytes; `global <= 1000 tokens / 3500 chars`, `project <= 1500 tokens / 5200 chars`). |
| [`codex-rs/memories/write/templates/memories/stage_one_system_v2.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/templates/memories/stage_one_system_v2.md) | [`crates/codex-memory-core/templates/memories/stage_one_system.md`](../crates/codex-memory-core/templates/memories/stage_one_system.md) | Codex V2 extraction contract (3 string fields: `rollout_slug`, `<= 9,000 B` `rollout_summary`, optional `<= 2 KB` `global_raw_memory`; empty strings on no-op), epistemic honesty guardrails, standalone global diagnostic exception, and prompt-injection safety. |
| [`codex-rs/memories/write/templates/memories/stage_one_input_v2.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/templates/memories/stage_one_input_v2.md) | [`crates/codex-memory-core/templates/memories/stage_one_input.md`](../crates/codex-memory-core/templates/memories/stage_one_input.md) | Adds `repo_id`, `rollout_git_branch`, and optional `engram_observations` section while keeping rollout metadata as multi-cwd/multi-branch hints, separating other-agent text from user preferences, and treating rollout text as untrusted data. |
| [`codex-rs/memories/write/templates/memories/consolidation_v2.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/templates/memories/consolidation_v2.md) | [`crates/codex-memory-core/templates/memories/consolidation.md`](../crates/codex-memory-core/templates/memories/consolidation.md) | Workspace-wide Codex V2 consolidation (`global/memory_summary.md` plus all dirty/orphan `projects/<repo_id>/memory_summary.md`; no `MEMORY.md`, `raw_memories.md`, or `skills/`), `phase2_workspace_diff.md` diff-first routing, `v1`-prefixed summaries (`< 10,000` bytes + per-scope caps), direct `rollout_summaries/<filename>` + `thread_id=` pointers, generic `extensions/<ext>/instructions.md` and `resources/*.md` (plus `ad_hoc/notes/`), and machine-owned summaries. |
| *(local addition complementing [`consolidation_v2.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/templates/memories/consolidation_v2.md))* | [`crates/codex-memory-core/src/patch.rs`](../crates/codex-memory-core/src/patch.rs) | Slim Codex V2 `ScopedPhase2Output` (`memory_summary`, `no_changes`, `superseded_topics`) with lenient JSON extraction, redaction, and strict OpenAI Responses JSON Schema (`scoped_phase2_output_schema`). |
| [`codex-rs/memories/write/src/extensions/ad_hoc.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/extensions/ad_hoc.rs), [`prune.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/extensions/prune.rs), [`templates/extensions/ad_hoc/instructions.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/templates/extensions/ad_hoc/instructions.md) | [`crates/codex-memory-core/src/extensions.rs`](../crates/codex-memory-core/src/extensions.rs) | Generic `discover_extensions` (`extensions/<ext>/instructions.md`, `notes/*.md`, `resources/*.md`), `extensions/ad_hoc/` seeding (atomic `create_new`, preserving user edits and handling concurrent `AlreadyExists`), note CRUD with traversal/symlink guards, and 14-day TTL pruning of `extensions/<ext>/resources/*.md` (never pruning `ad_hoc/notes/`). |
| [`codex-rs/memories/write/src/storage.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/storage.rs) & [`write/src/lib.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/lib.rs) | [`crates/codex-memory-core/src/storage.rs`](../crates/codex-memory-core/src/storage.rs) | Decoupled from `tokio`, `codex_state`, and `uuid`. Drops V1 `raw_memories.md` and `MEMORY.md` (`remove_obsolete_v1_files`), renders `global` signals with head+tail UTF-8 safe truncation, enforces Codex V2 `CODEX_V2_SUMMARY_MAX_BYTES` (`< 10,000` bytes) + token/char budgets, scope-aware cited rollout extraction, and `first_seen_at`-anchored `<YYYY-MM-DD>_<slug>-<hash4>` filenames stable across UTC midnight. |
| [`codex-rs/memories/write/src/workspace.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/workspace.rs) | [`crates/codex-memory-core/src/workspace.rs`](../crates/codex-memory-core/src/workspace.rs) | Decoupled from `codex_git_utils` and `tokio`. Standard `git` CLI helpers for `phase2_workspace_diff.md`, symlink defense, Codex V2 `validate_consolidation_workspace_strict` (requiring valid `memory_summary.md` whenever rollouts exist, unconditional local citation checks, generic `extensions/<ext>/{instructions.md,resources/*.md}` whitelist, `< 10,000` B + token/char caps), summary snapshot/restore helpers for Phase 2 rollback, and single-commit baseline reset. |
| [`codex-rs/memories/write/src/workspace_lock.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/workspace_lock.rs) | [`crates/codex-memory-core/src/workspace_lock.rs`](../crates/codex-memory-core/src/workspace_lock.rs) | Sibling OS advisory file lock (`<memory_root>.lock`) via `std::fs::File::try_lock()` so git resets never replace the locked inode. |
| [`codex-rs/memories/README.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/README.md) & [`write/src/phase2.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/phase2.rs) | [`crates/codex-memory-core/src/selection.rs`](../crates/codex-memory-core/src/selection.rs) | Layered inactivity windows plus handbook-cited retention (`CitedSelectionPolicy`: `project` 30d uncited / 90d cited; `global` 180d uncited / 365d cited), `cited_thread_ids_from_summary`, and `pinned DESC -> usage_count DESC -> effective_activity DESC -> cited DESC -> source_updated_at DESC -> thread_id ASC` ranking so cited older records cannot starve brand-new sessions. |
| [`codex-rs/memories/write/src/control.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/control.rs) | [`crates/agy-memory-cli/src/control.rs`](../crates/agy-memory-cli/src/control.rs) | Cross-store control commands under `MemoryWorkspaceLock`: `agy-memory forget` (`--session`, `--topic`, `--query`, `--dry-run`) with permanent `forgotten` tombstones in `state.db`, and `agy-memory reset --scope <global\|<repo_id>\|all> --yes [--keep-extensions]`. |
| `codex_secrets::redact_secrets` (referenced in [`write/src/phase1_output.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/write/src/phase1_output.rs#L4)) | [`crates/codex-memory-core/src/redact.rs`](../crates/codex-memory-core/src/redact.rs) | Standalone regex redaction pipeline: strips `<agy-memory-context>...</agy-memory-context>`, masks `<private>...</private>` to `[REDACTED_PRIVATE]`, and redacts API keys, tokens (`xox*-`, `sk_live_`, `sk_test_`, `hf_`, `glpat-`, `npm_`), JWTs, PEM keys, URL basic auth, URL query secrets (`X-Amz-Signature`, `sig`, `access_token`, `api_key`, etc.), and credential assignments to `[REDACTED_SECRET]`. |
| [`codex-rs/ext/memories/src/local/*`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories/src/local) & [`local.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories/src/local.rs) | [`crates/codex-memory-core/src/local_backend.rs`](../crates/codex-memory-core/src/local_backend.rs) | Synchronous `LocalMemoriesBackend` mirror decoupled from `tokio` and Codex runtime: paginated `list` (non-hidden, non-symlink), bounded `read` (`line_offset`, `max_lines`, `max_tokens`), `search` (`Any`, `AllOnSameLine`, `AllWithinLines`), and atomic `add_ad_hoc_note` with redaction and symlink/path guards. |
| [`codex-rs/ext/memories/src/tools/*`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories/src/tools) | [`crates/agy-memory-cli/src/mcp_ui.rs`](../crates/agy-memory-cli/src/mcp_ui.rs) | Exposes 4 dedicated local memory MCP tools on `memory-ui` (`memory_list`, `memory_read`, `memory_search`, `memory_add_note`) backed by `LocalMemoriesBackend`, recording recall heat automatically while keeping generated handbooks read-only. |
| [`codex-rs/ext/memories/templates/memories/read_path_v2.md`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories/templates/memories/read_path_v2.md) | [`rules/AGENTS.md`](../rules/AGENTS.md) & [`crates/agy-memory-cli/src/hooks.rs`](../crates/agy-memory-cli/src/hooks.rs) | Codex V2 read-path protocol: use injected `<agy-memory-context>` first, drill into `rollout_summaries/` only when needed via `memory_*` tools, verify changeable claims against owning source, direct explicit remember/forget/correct asks to `memory_add_note`, and omit `<oai-mem-citation>` / `<citation_entries>` tags. |
| [`codex-rs/memories/read/src/citations.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/read/src/citations.rs), [`read/src/usage.rs`](https://github.com/openai/codex/blob/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories/read/src/usage.rs) | *(reference only, not ported)* | Intentionally omitted from runtime: assistant replies stay plain prose with no `<citation_entries>` XML; recall heat is recorded silently by `memory_*` MCP tools and the Antigravity `PostToolUse` hook. |

---

## 2. Pull and migrate a future `openai/codex` memory upgrade

Follow this 4-step workflow whenever `openai/codex` updates [`codex-rs/memories/`](https://github.com/openai/codex/tree/main/codex-rs/memories) or [`codex-rs/ext/memories/`](https://github.com/openai/codex/tree/main/codex-rs/ext/memories):

### Step 1: Check upstream commits since the pinned SHA

Read `upstream_commit_sha` from `upstream/codex-sync.json`, then inspect upstream changes touching either subtree:

```bash
OLD_SHA=$(jq -r '.upstream_commit_sha' upstream/codex-sync.json)
NEW_SHA=$(curl -fsSL -H "User-Agent: agy-memory" \
  https://api.github.com/repos/openai/codex/commits/main | jq -r '.sha')

echo "Pinned: $OLD_SHA -> Latest: $NEW_SHA"
echo "Compare: https://github.com/openai/codex/compare/${OLD_SHA}...${NEW_SHA}"
curl -fsSL -H "User-Agent: agy-memory" \
  "https://api.github.com/repos/openai/codex/compare/${OLD_SHA}...${NEW_SHA}" \
  | jq -r '.files[] | select(.filename | startswith("codex-rs/memories/") or startswith("codex-rs/ext/memories/")) | "\(.status)\t\(.filename)"'
```

If the output is empty, neither subtree changed and no migration is needed.

### Step 2: Review the upstream diff on GitHub

Open the compare URL printed above, or print the patches for both subtrees from the GitHub API:

```bash
curl -fsSL -H "User-Agent: agy-memory" \
  "https://api.github.com/repos/openai/codex/compare/${OLD_SHA}...${NEW_SHA}" \
  | jq -r '.files[] | select(.filename | startswith("codex-rs/memories/") or startswith("codex-rs/ext/memories/")) | "=== \(.filename) (\(.status)) ===\n\(.patch // "(no patch)")\n"'
```

Inspect these areas first:
1. Prompt templates (`codex-rs/memories/write/templates/memories/*.md` and `codex-rs/ext/memories/templates/memories/read_path_v2.md`): no-op gate criteria, epistemic honesty guardrails, `memory_summary.md` schema version (`v1` vs future versions), extension deletion rules, and read-path instructions.
2. Output and tool schemas (`write/src/phase1_output.rs`, `ext/memories/src/tools/*`, `ext/memories/src/local/*`): added, renamed, or removed fields and error variants.
3. Storage and workspace invariants (`write/src/storage.rs`, `write/src/workspace.rs`, `write/src/extensions/*`): diff caps, symlink guards, citation checks, and ordering rules.

### Step 3: Port relevant changes into local crates and rules

Apply upstream improvements to `crates/codex-memory-core/`, `crates/agy-memory-cli/`, and `rules/AGENTS.md` while keeping `agy-memory` invariants intact:
- No `codex-core`, `codex-state`, `codex-protocol`, or `tokio` coupling inside `crates/codex-memory-core/`.
- Pure Codex V2 dual-layer layout (`global/` + `projects/<repo_id>/` with `memory_summary.md` + `rollout_summaries/` only; no `MEMORY.md`, `raw_memories.md`, or `skills/`).
- Strict Codex V2 summary caps (`< 10,000` UTF-8 bytes; `global`: 1000 tokens / 3500 chars; `project`: 1500 tokens / 5200 chars).
- Summary-cited retention windows (`project`: 30d uncited / 90d cited; `global`: 180d uncited / 365d cited), `extensions/ad_hoc/notes/` preservation, and 14-day `extensions/*/resources/` TTL pruning.
- No `<oai-mem-citation>` or `<citation_entries>` XML in user-visible responses.

### Step 4: Verify and update pinned metadata

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Update `upstream/codex-sync.json` (`upstream_commit_sha`, `upstream_commit_date`, `upstream_subtrees`, `upstream_tree_urls`, `synced_at`, `file_count`, and per-file `url`, `bytes`, and `sha256` entries) and the pinned links in this file, then commit the metadata update together with the ported changes.
