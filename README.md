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
2. Download the latest `engram` release from `Gentleman-Programming/engram`, verify its SHA-256 against `checksums.txt`, and install `engram` to `/usr/local/bin/engram`.
3. Download the latest `agy-memory` release tarball from `sunstrikes/agy-memory`, verify its SHA-256 against `SHA256SUMS.txt`, and install `bin/agy-memory` to `/usr/local/bin/agy-memory`. (If no prebuilt archive matches this platform, clone the repo and build from source with `npm --prefix ui ci && npm --prefix ui run build && cargo build --release -p agy-memory-cli`.)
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
SUDO=""; [ -w /usr/local/bin ] || SUDO="sudo"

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
$SUDO install -m 0755 "$(find "${TMP}/engram" -type f -name engram | head -n1)" /usr/local/bin/engram

AGY_TAR="$(fetch_asset sunstrikes/agy-memory "agy-memory-${AGY_TARGET}.tar.gz" "$TMP")"
AGY_SUMS="$(fetch_asset sunstrikes/agy-memory "SHA256SUMS.txt" "$TMP")"
sha256_check "${TMP}/${AGY_TAR}" "$(awk -v f="$AGY_TAR" '$2==f || $2=="*"f {print $1; exit}' "${TMP}/${AGY_SUMS}")"
mkdir -p "${TMP}/agy" && tar -xzf "${TMP}/${AGY_TAR}" -C "${TMP}/agy"
$SUDO install -m 0755 "${TMP}/agy/bin/agy-memory" /usr/local/bin/agy-memory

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
install -m 0755 target/release/agy-memory /usr/local/bin/agy-memory
agy plugin validate --strict "$PWD" && agy plugin install "$PWD"
```

After installation, `agy plugin list` should show `agy-memory` with `1 skill, 2 agents, 1 rule, 2 MCP servers, 1 hook`.

## Features & Usage

| Feature | What it does | How to use |
|---|---|---|
| **Auto Save & Recall** | Saves key bugfixes, architecture decisions, and preferences locally in Engram (supports Chinese & English search) and brings relevant context into new sessions. | Works automatically during normal Antigravity chats. |
| **Dual-Layer Handbooks** | Slim dual-layer Markdown layout under `~/.agy-memory/` (no `raw_memories.md`): compact `<= 2 KB` cross-project signals under `global/rollout_summaries/`, `MEMORY.md` hard caps (`global <= 24 KB`, `project <= 32 KB`), summary budgets (`global <= 1000 tokens / 3500 chars`, `project <= 1500 tokens / 5200 chars`), and handbook-cited retention (`project`: 90d cited / 30d uncited; `global`: 365d cited / 180d uncited). | Loaded automatically at session start; browse or revert in the sidebar panel. |
| **Manual Consolidation** | Distills recent sessions (default: last 7 days, up to 20 sessions) into updated handbooks and syncs summaries back to Engram. | Run `/consolidate-memory` in chat. |
| **Auto Background Consolidation** | Triggers automatically when a repo accumulates `>= 5` new sessions or hasn't been consolidated for `>= 24h` (with `>= 1` new session), respecting persisted `cooldown_minutes` (default `60`, range `1-10080`). In Gateway mode, `SessionStart` spawns headless `agy-memory consolidate auto` with zero subagents; in Native mode, it triggers a background `Memory Consolidator` subagent. | Enabled by default; adjust or turn off in **记忆 → 配置**. |
| **Gateway Direct Mode** | Runs headless `consolidate auto` (`prepare -> run-phase1 -> apply-phase1 -> run-phase2 -> finalize`) directly against your HTTP LLM gateway (e.g., local `codex-mixin` at `http://127.0.0.1:8241`) with Scoped Patch `run-phase2`, independent `phase2` config (`gateway_model` fallback, `disable_thinking`, `reasoning_effort`), and automatic native fallback re-staging at `42 KB / 720 lines`. | Switch backend, fetch `/v1/models`, and configure Phase 1 / Phase 2 in **记忆 → 配置**. |
| **Ad-Hoc Notes (`extensions/ad_hoc/`)** | Stores authoritative user notes treated as `[ad-hoc note]` directives during Phase 2 consolidation; prunes `extensions/*/resources/*.md` after 14 days while keeping `ad_hoc/notes/` permanent. | Run `agy-memory note add/list/rm` or manage notes in the dashboard. |
| **Cross-Store Forget & Reset** | Removes matching memories across handbooks, `rollout_summaries/`, `state.db`, and Engram (supports `--dry-run`), or resets a full scope cleanly. | Run `agy-memory forget` or `agy-memory reset --scope <scope> --yes`. |
| **Sidebar Dashboard (`记忆`)** | Full-page UI in Antigravity's left sidebar with zero extra daemon: FTS5 search, pin, soft/hard delete memories; in-UI editing & ops panel; inspect handbooks & Git history; edit settings and hot-restart the UI server. | Click **记忆** in Antigravity's left sidebar (**记忆总览** / **双层手册** / **配置**). |
| **Auto Updates** | Checks for updates for both `agy-memory` and `engram` with checksum verification and automatic rollback on failure (`stable` / `beta` channels). | Manage in **记忆 → 配置**, or run `agy-memory update`. |

## Configuration

Most settings can be changed directly in **记忆 → 配置** (saved to `~/.agy-memory/config.json`, no Antigravity restart needed), including `auto_consolidate.cooldown_minutes` (`1-10080`, default `60`) and independent `phase2` gateway model / thinking / `reasoning_effort` (`low` | `medium` | `high`) options.

For quick overrides via environment variables:

```bash
export AGY_MEMORY_AUTO_CONSOLIDATE=0               # Disable automatic background consolidation
export AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES=60 # Override per-repo cooldown window
export AGY_MEMORY_PHASE2_GATEWAY_MODEL=<model-id>  # Override Phase 2 gateway model (empty uses phase1)
export AGY_MEMORY_PHASE2_REASONING_EFFORT=medium   # low | medium | high
export AGY_MEMORY_AUTO_UPDATE=0                    # Disable background update checks
export ENGRAM_DATA_DIR=/custom/path                # Use a custom Engram database directory
```

## Common Commands

```bash
agy-memory status --cwd .                                    # Check Repo ID, budgets, lease, notes & failed count
agy-memory consolidate auto --cwd .                          # Run headless gateway consolidation end-to-end
agy-memory note add --slug <slug> --content "<note>"         # Add authoritative ad-hoc note (also: list, rm)
agy-memory forget --query "<kw>" --dry-run                   # Preview cross-store removal (--session / --topic)
agy-memory reset --scope <global|<repo_id>|all> --yes        # Wipe a scope across handbooks, state.db & Engram
agy-memory gateway models                                    # List models from the configured gateway
agy-memory update --check --target all                       # Check updates for agy-memory and engram
agy-memory update --target agy_memory                        # Update agy-memory (use --target engram or all)
```

## Credits & License

Licensed under [Apache License 2.0](LICENSE). Consolidation architecture is adapted from [`openai/codex`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories) (see [`upstream/UPSTREAM_SYNC.md`](upstream/UPSTREAM_SYNC.md)).
