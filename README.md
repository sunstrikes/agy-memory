# agy-memory

English | [简体中文](README.zh-CN.md)

Local dual-layer persistent memory plugin for Antigravity. It automatically remembers decisions, bugfixes, and preferences across sessions, distills them into clean Markdown handbooks, and provides a native sidebar dashboard for browsing and configuration.

## Quick Install

Prebuilt releases support **Linux `x86_64`** and **macOS `arm64`**.

### Option 1: Agent Install Prompt (Recommended)

Paste this prompt into Antigravity (or any coding agent with shell access):

```text
Install the agy-memory Antigravity plugin (https://github.com/sunstrikes/agy-memory):
1. Detect my OS and CPU architecture (prebuilt releases support linux/x86_64 and macos/arm64).
2. Download the latest `engram` release from `Gentleman-Programming/engram`, verify its SHA-256 against `checksums.txt`, install `engram` to `~/.local/bin/engram`, and symlink `/usr/local/bin/engram -> ~/.local/bin/engram`.
3. Download the latest `agy-memory` release tarball from `sunstrikes/agy-memory`, verify its SHA-256 against `SHA256SUMS.txt`, install `bin/agy-memory` to `~/.local/bin/agy-memory`, and symlink `/usr/local/bin/agy-memory -> ~/.local/bin/agy-memory` (keeping real binaries user-writable so one-click and background auto-updates work without `sudo`). (If no prebuilt archive matches this platform, clone the repo and build from source with `npm --prefix ui ci && npm --prefix ui run build && cargo build --release -p agy-memory-cli`.)
4. Run `agy plugin validate --strict <plugin_dir>` and `agy plugin install <plugin_dir>`.
5. Verify with `engram version`, `agy-memory --version`, `agy plugin list`, and `agy-memory status --cwd .`, then report the results briefly.
```

### Option 2: Prebuilt Release Script

```bash
set -euo pipefail
OS="$(uname -s)"; ARCH="$(uname -m)"
case "${OS}/${ARCH}" in
  Linux/x86_64) AGY_TARGET="linux-x86_64"; ENGRAM_SUFFIX="linux_amd64.tar.gz" ;;
  Darwin/arm64) AGY_TARGET="darwin-arm64"; ENGRAM_SUFFIX="darwin_arm64.tar.gz" ;;
  *) echo "Unsupported prebuilt target: ${OS}/${ARCH}"; exit 1 ;;
esac

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
BIN_DIR="${HOME}/.local/bin"
mkdir -p "${BIN_DIR}"
SUDO=""; [ -w /usr/local/bin ] || SUDO="sudo"
$SUDO mkdir -p /usr/local/bin

sha256_check() {
  local actual
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$1" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$1" | awk '{print $1}')"
  fi
  [ "$actual" = "$2" ] || { echo "SHA-256 mismatch for $1"; exit 1; }
}

fetch_asset() {
  local repo="$1" match="$2" out="$3" name url
  read -r name url <<<"$(curl -fsSL "https://api.github.com/repos/${repo}/releases/latest" | python3 -c '
import json, sys
m = sys.argv[1].lower()
for a in json.load(sys.stdin).get("assets", []):
    if a["name"].lower().endswith(m) or a["name"].lower() == m:
        print(a["name"], a["browser_download_url"]); break
' "$match")"
  [ -n "$name" ] || { echo "Missing asset $match in $repo"; exit 1; }
  curl -fsSL -o "${out}/${name}" "$url"
  echo "$name"
}

ENGRAM_TAR="$(fetch_asset Gentleman-Programming/engram "$ENGRAM_SUFFIX" "$TMP")"
ENGRAM_SUMS="$(fetch_asset Gentleman-Programming/engram "checksums.txt" "$TMP")"
sha256_check "${TMP}/${ENGRAM_TAR}" "$(awk -v f="$ENGRAM_TAR" '$2==f || $2=="*"f {print $1; exit}' "${TMP}/${ENGRAM_SUMS}")"
mkdir -p "${TMP}/engram" && tar -xzf "${TMP}/${ENGRAM_TAR}" -C "${TMP}/engram"
install -m 0755 "$(find "${TMP}/engram" -type f -name engram | head -n1)" "${BIN_DIR}/engram"
$SUDO ln -sfn "${BIN_DIR}/engram" /usr/local/bin/engram

AGY_TAR="$(fetch_asset sunstrikes/agy-memory "agy-memory-${AGY_TARGET}.tar.gz" "$TMP")"
AGY_SUMS="$(fetch_asset sunstrikes/agy-memory "SHA256SUMS.txt" "$TMP")"
sha256_check "${TMP}/${AGY_TAR}" "$(awk -v f="$AGY_TAR" '$2==f || $2=="*"f {print $1; exit}' "${TMP}/${AGY_SUMS}")"
mkdir -p "${TMP}/agy" && tar -xzf "${TMP}/${AGY_TAR}" -C "${TMP}/agy"
install -m 0755 "${TMP}/agy/bin/agy-memory" "${BIN_DIR}/agy-memory"
$SUDO ln -sfn "${BIN_DIR}/agy-memory" /usr/local/bin/agy-memory

agy plugin validate --strict "${TMP}/agy/plugin"
agy plugin install "${TMP}/agy/plugin"
engram version && agy-memory --version && agy plugin list
```

### Option 3: Build from Source

Requires Node.js (`22+`), Rust stable, and `engram` (`v3.9.0+`).

```bash
git clone https://github.com/sunstrikes/agy-memory.git && cd agy-memory
npm --prefix ui ci && npm --prefix ui run build
cargo build --release -p agy-memory-cli
mkdir -p "${HOME}/.local/bin"
install -m 0755 target/release/agy-memory "${HOME}/.local/bin/agy-memory"
SUDO=""; [ -w /usr/local/bin ] || SUDO="sudo"
$SUDO mkdir -p /usr/local/bin && $SUDO ln -sfn "${HOME}/.local/bin/agy-memory" /usr/local/bin/agy-memory
agy plugin validate --strict "$PWD" && agy plugin install "$PWD"
```

After installation, `agy plugin list` should show `agy-memory` with `1 skill, 2 agents, 1 rule, 2 MCP servers, 1 hook`.

> **Upgrading from an older root-owned `/usr/local/bin` install?** Migrate once so in-app one-click & background auto-updates work without `sudo`:
> ```bash
> mkdir -p "$HOME/.local/bin"
> for bin in agy-memory engram; do
>   if [ -f "/usr/local/bin/$bin" ] && [ ! -L "/usr/local/bin/$bin" ]; then
>     cp "/usr/local/bin/$bin" "$HOME/.local/bin/$bin" && chmod 0755 "$HOME/.local/bin/$bin" && sudo ln -sfn "$HOME/.local/bin/$bin" "/usr/local/bin/$bin"
>   fi
> done
> ```

## Features & Usage

| Feature | What it does | How to use |
|---|---|---|
| **Auto Save & Recall** | Saves key bugfixes, architecture decisions, and preferences locally in Engram (supports Chinese & English search) and injects `<agy-memory-context>` into new sessions. | Works automatically during normal Antigravity chats. |
| **Dual-Layer Codex V2** | Full Codex V2 alignment (`codex-rs/memories/` + `codex-rs/ext/memories/`) with a dual-layer layout under `~/.agy-memory/` (`memory_summary.md` + `rollout_summaries/` only; no `MEMORY.md`, `raw_memories.md`, or `skills/`): `<= 9,000` B per project rollout, `<= 2 KB` cross-project signals under `global/rollout_summaries/`, strict summary caps (`< 10,000` B; `global <= 1000t / 3500c`, `project <= 1500t / 5200c`), summary-cited retention (`project`: 90d cited / 30d uncited; `global`: 365d cited / 180d uncited), and decoupled Phase 1/2 persistence (Phase 1 commits per session; Phase 2 failure rolls back only summary snapshots). | Loaded automatically at session start; browse read-only handbooks or Git history in the sidebar panel. |
| **Dedicated Memory MCP Tools** | Exposes 4 local memory tools on `memory-ui` (`memory_list`, `memory_read`, `memory_search`, `memory_add_note`), automatically recording recall heat on reads and routing explicit remember/forget/correct requests to `extensions/ad_hoc/notes/` while keeping generated handbooks read-only. | Invoked automatically by agents when rollout detail or ad-hoc notes are needed. |
| **Manual Consolidation** | Distills recent eligible sessions (default: last 7 days, up to 20 sessions, idle `>= 10m`, max `3` failed retries) into multi-scope summaries + rollouts and syncs back to Engram. | Run `/consolidate-memory` in chat. |
| **Auto Background Consolidation** | Triggers automatically when a repo accumulates `>= 5` new sessions or has gone `>= 24h` without consolidation (with `>= 1` eligible session idle `>= 10m`), respecting persisted `cooldown_minutes` (default `60`, range `1-10080`). Gateway mode spawns headless `agy-memory consolidate auto` with zero subagents; Native mode launches a background `Memory Consolidator` subagent. | Enabled by default; adjust or disable in **记忆 → 配置**. |
| **Gateway Direct Mode** | Runs headless `consolidate auto` (`prepare -> run-phase1 -> apply-phase1 -> run-phase2 -> finalize`) directly against your HTTP LLM gateway (`openai_responses`, `anthropic_messages`, or `openai_chat`, e.g., local `codex-mixin` at `http://127.0.0.1:8241`): dynamic Phase 1 context budgets, workspace-wide multi-turn tool-calling Phase 2 (`memory_list`/`read`/`search` + `write_memory_summary` + `finish_consolidation`) across `global/` and all dirty/orphan project scopes, independent `phase2` config (`gateway_model`, `gateway_protocol`, `disable_thinking`, `reasoning_effort`), decoupled Phase 1/2 persistence, and automatic native fallback re-staging at `42 KB / 720 lines`. | Switch backend, fetch `/v1/models`, and configure Phase 1 / Phase 2 in **记忆 → 配置**. |
| **Extensions & Ad-Hoc Notes (`extensions/`)** | Stores authoritative user directives in `extensions/ad_hoc/notes/` (`[ad-hoc note]`) alongside generic `extensions/<ext>/instructions.md` and `resources/*.md`; prunes `resources/*.md` after 14 days (treating deleted resources as a forgetting signal) while keeping `ad_hoc/notes/` permanent. | Call `memory_add_note`, run `agy-memory note add/list/rm`, or manage notes in the dashboard. |
| **Cross-Store Forget & Reset** | `agy-memory forget` removes matching memories across handbooks, `rollout_summaries/`, `state.db`, and Engram (supports `--dry-run`) and writes permanent `forgotten` tombstones so purged sessions never resurrect; `agy-memory reset --scope <scope> --yes [--keep-extensions]` wipes a scope cleanly while optionally keeping `extensions/`. | Run `agy-memory forget` or `agy-memory reset --scope <scope> --yes [--keep-extensions]`. |
| **External Session Import** | Strictly read-only adapters for **Claude Code** (`~/.claude/projects/*.jsonl`), **DSH / dsh-tui** (`~/.dsh/sessions/**/session.{v4.,}jsonl{.zstd,}`, multi-frame Zstd, auto-skips subagents & `dsh-tui migrate` copies, probes `session.lock`), and **Codex** (`~/.codex/sessions/**/rollout-*.jsonl[.zst]` + optional `archived_sessions/`, recovers `repo_id` from `git.repository_url`). Supports fast head/tail scan caching (`external_session_cache`), on-demand CLI/UI backfill, and optional per-source continuous auto-consolidation (off by default). | Browse, preview, and import in **记忆 → 会话导入** (or toggle continuous sync in **记忆 → 设置**), or run `agy-memory import scan` / `agy-memory import run`. |
| **Sidebar Dashboard (`记忆`)** | Full-page UI in Antigravity's left sidebar with zero extra daemon: FTS5 search, pin, soft/hard delete memories; read-only viewer for machine-generated handbooks + Git history, ad-hoc note controls, and one-click **Clear Project Memory** (with 2-step confirmation); external session browser & importer; edit settings and hot-restart the UI server. | Click **记忆** in Antigravity's left sidebar (**总览** / **双层手册** / **会话导入** / **设置**). |
| **Auto Updates** | Checks for updates for both `agy-memory` and `engram` with checksum verification and automatic rollback on failure (`stable` / `beta` channels). | Manage in **记忆 → 配置**, or run `agy-memory update`. |

## Benchmark vs Codex v2

In isolated release benchmarks (`crates/memory-bench`), `agy-memory` outperforms a local replica of [`openai/codex@52baeae2`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories) Memory v2 (flat single-layer 30d/64cap Markdown rules, `3153 B / 939 B / 3128 B` v2 prompt templates, no pin/citation retention, no Engram cold archive) across retention, recall, conflict staleness, cross-repo abstention, and `SessionStart` token budget.

### Measured Results (`--release`, `1k/10k` Scale)

| Benchmark & Metric | `codex-v2` (flat 30d/64) | `agy-memory` (`engram-fts5-direct`) | `agy-memory` (`engram-mcp-warm`) | Delta vs `codex-v2` |
|---|---:|---:|---:|---|
| **`builtin`: Hot / Total Recall** (eviction) | 65.7% / 65.7% | **88.6% / 100.0%** | **88.6% / 100.0%** | **+22.9 pp / +34.3 pp** |
| **`builtin`: Global / Cited / Pinned Survival** | 25.0% / 75.0% / 71.4% | **100.0% / 96.4% / 100.0%** | **100.0% / 96.4% / 100.0%** | **+75.0 / +21.4 / +28.6 pp** |
| **`builtin`: Recall `Hit@1` / `Hit@5` / `MRR`** | 64.3% / 71.4% / 0.679 | **92.9% / 100.0% / 0.964** | 82.1% / **100.0%** / 0.911 | **+28.6 pp / +28.6 pp / +0.285** |
| **`builtin`: `updated_conflict` `Contam@5`** | 100.0% | **0.0%** | **0.0%** | **-100.0 pp** (topic upsert) |
| **`builtin`: Cross-Repo `Abstention`** | 50.0% | **100.0%** | 83.3% | **+50.0 pp** (`fts5-direct`) |
| **`builtin`: `SessionStart` Tokens / `p95`** | 1939 tok / 0.005 ms | **1769 tok** / 2.62 ms | **1769 tok** / 2.62 ms | **-8.8% tokens** (capped at 2500) |
| **`builtin`: `10k` Rows `Hit@5` / `MRR` / `p95`** | n/a (64 cap) | **100.0% / 0.966 / 0.78 ms** | **100.0% / 0.917 / 2.43 ms** | Sub-3 ms at 10k rows, zero drop |
| **`recall-eval`: `Hit@1` / `Hit@5` / `MRR`** | 10.0% / 28.0% / 0.163 | **14.0%** / 31.0% / 0.209 | 13.5% / **38.0% / 0.224** | **+4.0 pp `H@1` / +10.0 pp `H@5` / +0.061 `MRR`** |
| **`recall-eval`: `SessionStart` Tokens / `p95`** | 2261 tok / 0.004 ms | **1444 tok** / 2.89 ms | **1444 tok** / 2.89 ms | **-36.1% tokens** (capped at 2500) |
| **`recall-eval`: `10k` Rows `Hit@5` / `MRR` / `p95`** | n/a (64 cap) | 31.7% / **0.233** / **4.04 ms** | **33.3%** / 0.212 / 29.66 ms | Stable recall at 10k rows |

### Offline Consolidation Token Estimates (`estimated_offline`, First-Turn Prompt Input)

- **`builtin` (5-session batch)**: `codex-v2` `8640 tok` vs `agy-memory` Native `8734 tok` (`+1.1%`, breaks even in **0.6 sessions** via `SessionStart` savings) and `agy-memory-gateway-patch` (Selective `# Task Group` Context) `9522 tok` (breaks even in **5.2 sessions**, single-shot JSON patches instead of multi-turn rewrites).
- **`recall-eval` (32 KB `MEMORY.md`)**: `codex-v2` `39796 tok` vs `agy-memory` Native **`39497 tok`** (`-0.8%`, cheaper on both consolidation and `SessionStart`) and `agy-memory-gateway-patch` `40967 tok` (breaks even in **1.4 sessions**).

### Supported Benchmark Datasets

The benchmark harness (`crates/memory-bench`) and converter ([`fetch_and_convert.py`](.agents/skills/memory-bench/scripts/fetch_and_convert.py)) evaluate the built-in suite and 6 mainstream memory benchmarks (downloaded outside git to `~/.cache/agy-memory-bench/`; full schema mappings and caveats in [`datasets.md`](.agents/skills/memory-bench/references/datasets.md)):

| Dataset | Source | Focus |
|---|---|---|
| `builtin` | `crates/memory-bench/src/dataset.rs` | Dual-layer & cited eviction, explicit `v1->v2->v3` conflicts, distinct-`topic_key` implicit invalidation, `global_pref`, cold `>30d`, cross-repo abstention (EN/ZH, 126 records / 34 queries) |
| `recall-eval` | [`huggingface/recall-eval`](https://huggingface.co/datasets/huggingface/recall-eval) | Real coding-agent traces (`funes-memory`, `sharegpt`, `swe-chat`; EN/ZH/PT; 139 sessions / 200 queries measured above) |
| `longmemeval` | [`xiaowu0162/longmemeval-cleaned`](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned) | Long-horizon extraction, multi-session, temporal reasoning, knowledge updates, abstention |
| `locomo` | [`snap-research/locomo`](https://github.com/snap-research/locomo) | Long multi-session conversations (`multi_hop`, `temporal`, `open_domain`, `single_hop`, adversarial abstention) |
| `memory-agent-bench` | [`ai-hyz/MemoryAgentBench`](https://huggingface.co/datasets/ai-hyz/MemoryAgentBench) | Retrieval, test-time learning, long-range understanding, conflict resolution |
| `stale` | [`STALEproj/STALE`](https://huggingface.co/datasets/STALEproj/STALE) | Implicit conflict and memory invalidation |
| `membench` | [`mteb/MemBench`](https://huggingface.co/datasets/mteb/MemBench) | Factual vs reflective memory effectiveness and capacity |

**Trade-offs & measurement boundaries**: Dual-layer isolation uses more aggregate hot slots across scopes (`100/192` vs flat `64/64` in `builtin`), and full `SessionStart` hook execution (`~2.6-2.9 ms` p95) trades a few milliseconds over raw file reads for redaction, budget enforcement, and `state.db` usage tracking. On `builtin` `implicit_invalidation` pairs (which deliberately use distinct `topic_key`s), pure lexical retrieval without running live Phase 2 semantic supersession reports `100%` contamination (overall `Contam@5 = 50.0%`); live consolidation resolves these via `ScopedPhase2Output.superseded_topics`.

**Reproduce locally** (see [`SKILL.md`](.agents/skills/memory-bench/SKILL.md) for external dataset commands):

```bash
cargo build --release -p memory-bench
./target/release/memory-bench --dataset-name builtin --scales 1000,10000 --queries-per-scale 120 --include-engram-cli
```

## Configuration

Most settings can be changed directly in **记忆 → 配置** (saved to `~/.agy-memory/config.json`, no Antigravity restart needed), including `auto_consolidate.cooldown_minutes` (`1-10080`, default `60`), `min_idle_minutes` (default `10`), `max_fail_count` (default `3`), and independent `phase2` gateway model / protocol / thinking / `reasoning_effort` (`low` | `medium` | `high`) options.

For quick overrides via environment variables:

```bash
export AGY_MEMORY_AUTO_CONSOLIDATE=0                   # Disable automatic background consolidation
export AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES=60 # Override per-repo cooldown window
export AGY_MEMORY_MIN_IDLE_MINUTES=10                  # Wait before consolidating recently active sessions
export AGY_MEMORY_MAX_FAIL_COUNT=3                     # Max retries for failed Phase 1 sessions
export AGY_MEMORY_PHASE2_GATEWAY_MODEL=<model-id>      # Override Phase 2 gateway model (empty uses phase1)
export AGY_MEMORY_PHASE2_REASONING_EFFORT=medium       # low | medium | high
export AGY_MEMORY_AUTO_UPDATE=0                        # Disable background update checks
export AGY_MEMORY_EXTERNAL_CLAUDE_ENABLED=1            # Enable ongoing Claude Code session consolidation
export AGY_MEMORY_EXTERNAL_DSH_ENABLED=1               # Enable ongoing DSH session consolidation
export AGY_MEMORY_EXTERNAL_CODEX_ENABLED=1             # Enable ongoing Codex session consolidation
export AGY_MEMORY_EXTERNAL_CODEX_INCLUDE_ARCHIVED=1    # Also scan ~/.codex/archived_sessions/
export ENGRAM_DATA_DIR=/custom/path                    # Use a custom Engram database directory
```

## Common Commands

```bash
agy-memory status --cwd .                                         # Check Repo ID, budgets, lease, notes & failed count
agy-memory import scan --all-repos --days 30                      # Fast-scan Claude Code / DSH / Codex sessions (zero LLM cost)
agy-memory import run --source claude --days 30 --limit 20 --dry-run # Preview an external session import batch (omit --dry-run to execute)
agy-memory consolidate auto --cwd .                               # Run headless gateway consolidation end-to-end
agy-memory note add --slug <slug> --content "<note>"              # Add authoritative ad-hoc note (also: list, rm)
agy-memory forget --query "<kw>" --dry-run                        # Preview cross-store removal & tombstones (--session / --topic)
agy-memory reset --scope <global|<repo_id>|all> --yes --keep-extensions # Wipe a scope while keeping extensions/ (omit flag to wipe all)
agy-memory gateway models                                         # List models from the configured gateway
agy-memory update --check --target all                            # Check updates for agy-memory and engram
agy-memory update --target agy_memory                             # Update agy-memory (use --target engram or all)
```

## Credits & License

Licensed under [Apache License 2.0](LICENSE). Consolidation and local memory tool architecture are adapted from `openai/codex` ([`codex-rs/memories`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories) and [`codex-rs/ext/memories`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories); see [`upstream/UPSTREAM_SYNC.md`](upstream/UPSTREAM_SYNC.md)).
