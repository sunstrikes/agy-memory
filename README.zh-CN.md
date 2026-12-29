# agy-memory

[English](README.md) | 简体中文

面向 Antigravity 的本地双层持久化记忆插件。它能在日常对话中自动记住架构决策、bugfix 和个人偏好，定期整理成精简的 Markdown 手册，并提供原生左侧边栏管理面板。

## 快速安装

预编译 Release 支持 **Linux `x86_64`** 和 **macOS `arm64`**。

### 方式一：Agent 一键安装提示词（推荐）

将下面这段话直接发给 Antigravity（或任意有终端权限的编码 Agent）：

```text
请在本机安装 Antigravity 插件 agy-memory（https://github.com/sunstrikes/agy-memory）：
1. 检测当前操作系统和 CPU 架构（预编译 Release 支持 linux/x86_64 和 macos/arm64）。
2. 从 `Gentleman-Programming/engram` 下载最新 Release，用 `checksums.txt` 校验 SHA-256，将 `engram` 安装到 `~/.local/bin/engram`，并建立软链 `/usr/local/bin/engram -> ~/.local/bin/engram`。
3. 从 `sunstrikes/agy-memory` 下载最新 Release 压缩包，用 `SHA256SUMS.txt` 校验 SHA-256，将 `bin/agy-memory` 安装到 `~/.local/bin/agy-memory`，并建立软链 `/usr/local/bin/agy-memory -> ~/.local/bin/agy-memory`（真实二进制放在用户可写目录，确保后续面板一键更新与后台自动更新无需 `sudo`）。（如果当前平台没有对应预编译包，请克隆仓库并用 `npm --prefix ui ci && npm --prefix ui run build && cargo build --release -p agy-memory-cli` 从源码构建。）
4. 执行 `agy plugin validate --strict <插件目录>` 和 `agy plugin install <插件目录>`。
5. 用 `engram version`、`agy-memory --version`、`agy plugin list`、`agy-memory status --cwd .` 验证并简洁汇报结果。
```

### 方式二：预编译 Release 安装脚本

```bash
set -euo pipefail
OS="$(uname -s)"; ARCH="$(uname -m)"
case "${OS}/${ARCH}" in
  Linux/x86_64) AGY_TARGET="linux-x86_64"; ENGRAM_SUFFIX="linux_amd64.tar.gz" ;;
  Darwin/arm64) AGY_TARGET="darwin-arm64"; ENGRAM_SUFFIX="darwin_arm64.tar.gz" ;;
  *) echo "暂不支持该预编译平台: ${OS}/${ARCH}"; exit 1 ;;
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
  [ "$actual" = "$2" ] || { echo "SHA-256 校验失败: $1"; exit 1; }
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
  [ -n "$name" ] || { echo "未在 $repo 找到匹配 $match 的资源"; exit 1; }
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

### 方式三：从源码构建

需要 Node.js（`22+`）、Rust stable 和 `engram`（`v3.9.0+`）。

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

安装完成后，`agy plugin list` 中 `agy-memory` 应显示 `1 skill, 2 agents, 1 rule, 2 MCP servers, 1 hook`。

> **旧版本直接装在 root 所有的 `/usr/local/bin`？** 执行一次迁移即可免密使用面板一键更新与后台自动更新：
> ```bash
> mkdir -p "$HOME/.local/bin"
> for bin in agy-memory engram; do
>   if [ -f "/usr/local/bin/$bin" ] && [ ! -L "/usr/local/bin/$bin" ]; then
>     cp "/usr/local/bin/$bin" "$HOME/.local/bin/$bin" && chmod 0755 "$HOME/.local/bin/$bin" && sudo ln -sfn "$HOME/.local/bin/$bin" "/usr/local/bin/$bin"
>   fi
> done
> ```

## 功能与使用

| 功能 | 用途 | 怎么用 |
|---|---|---|
| **自动记忆与召回** | 把重要 bugfix、架构决策和偏好存在本地 Engram 中（支持中英文搜索），并在新会话启动时自动注入 `<agy-memory-context>`。 | 正常使用 Antigravity 对话即可，全程自动。 |
| **Codex V2 完整对齐** | 完整对齐 `openai/codex`（`codex-rs/memories/` + `codex-rs/ext/memories/`）的双层结构（仅 `memory_summary.md` + `rollout_summaries/`，无 `MEMORY.md`、`raw_memories.md` 与 `skills/`）：项目 rollout `<= 9,000 B`，`global/rollout_summaries/` 仅保留 `<= 2 KB` 跨项目信号，摘要严格受控（`< 10,000 B`；`global <= 1000 tokens / 3500 chars`、`project <= 1500 tokens / 5200 chars`），支持引用延长保留期（项目 90d / 全局 365d），且 Phase 1/2 持久化解耦（Phase 1 按会话提交，Phase 2 失败仅回滚摘要快照）。 | 自动生效；可在侧边栏浏览只读手册或 Git 历史。 |
| **专用记忆 MCP 工具** | 在 `memory-ui` MCP 服务上提供 4 个本地记忆工具（`memory_list`、`memory_read`、`memory_search`、`memory_add_note`），读取时自动记录召回热度，用户显式要求记住/遗忘/更正时写入 `extensions/ad_hoc/notes/`，保持自动生成手册只读。 | 对话中需要回查细节或记录临时笔记时由 Agent 自动调用。 |
| **手动整理** | 把近期符合条件的会话（默认近 7 天、最多 20 条、空闲 `>= 10m`、失败重试上限 `3` 次）提炼进多域摘要与归档，并同步回 Engram。 | 在对话中输入 `/consolidate-memory`。 |
| **后台自动整理** | 当前仓库积压 `>= 5` 条新会话，或超过 `24` 小时未整理（且有 `>= 1` 条空闲 `>= 10m` 的新会话）时触发，遵循持久化 `cooldown_minutes` 冷却窗口（默认 `60`，范围 `1-10080`）。网关模式由 `SessionStart` 直接拉起无头 `agy-memory consolidate auto`（零子代理）；原生模式触发后台 `Memory Consolidator` 子代理。 | 默认开启；可在 **记忆 → 配置** 调整阈值、冷却时间、模型或开关。 |
| **网关直连模式** | 直接对你的 HTTP LLM 网关（支持 `openai_responses`、`anthropic_messages`、`openai_chat`，如本地 `codex-mixin` `http://127.0.0.1:8241`）执行无头 `consolidate auto`（`prepare -> run-phase1 -> apply-phase1 -> run-phase2 -> finalize`）：动态 Phase 1 上下文预算、工作区级多轮工具调用 Phase 2（`memory_list`/`read`/`search` + `write_memory_summary` + `finish_consolidation`）覆盖 `global/` 与所有脏/孤立项目域、独立 `phase2` 配置（`gateway_model`、`gateway_protocol`、`disable_thinking`、`reasoning_effort`）、Phase 1/2 持久化解耦，以及网关不可用时按 `42 KB / 720 lines` 重分片回退到原生子代理。 | 在 **记忆 → 配置** 切换为网关模式，拉取 `/v1/models` 并分别配置 Phase 1 / Phase 2。 |
| **扩展与权威临时笔记（`extensions/`）** | 在 `extensions/ad_hoc/notes/` 中持久化记录用户指令（整理时标记 `[ad-hoc note]`），同时支持通用 `extensions/<ext>/instructions.md` 与 `resources/*.md`；`resources/*.md` 按 14 天 TTL 自动清理（删除文件作为遗忘信号），绝不清理 `ad_hoc/notes/`。 | 调用 `memory_add_note`、运行 `agy-memory note add/list/rm` 或在面板中管理。 |
| **跨库遗忘与重置** | `agy-memory forget` 联动清理手册、`rollout_summaries/`、`state.db` 与 Engram（支持 `--dry-run`），并在 `state.db` 写入永久 `forgotten` 墓碑防止已遗忘会话复活；`agy-memory reset --scope <scope> --yes [--keep-extensions]` 彻底重置指定范围，可选保留 `extensions/`。 | 运行 `agy-memory forget` 或 `agy-memory reset --scope <scope> --yes [--keep-extensions]`。 |
| **外部会话导入（Claude Code / DSH / Codex）** | 严格只读解析 **Claude Code**（`~/.claude/projects/*.jsonl`）、**DSH / dsh-tui**（`~/.dsh/sessions/**/session.{v4.,}jsonl{.zstd,}` 多帧 Zstd，自动跳过 subagent 与 `dsh-tui migrate` 迁移副本并探测 `session.lock`）和 **Codex**（`~/.codex/sessions/**/rollout-*.jsonl[.zst]` 及可选 `archived_sessions/`，支持从 `git.repository_url` 恢复旧 worktree 仓库归属），统一走 Codex V2 Phase 1/2 蒸馏并支持指纹快扫缓存与按源持续纳管（默认关闭）。 | 在 **记忆 → 会话导入** 快扫浏览、预览并勾选/批量导入（或在 **记忆 → 设置** 开启按源自动纳管），或运行 `agy-memory import scan` / `agy-memory import run`。 |
| **侧边栏面板（「记忆」）** | 内置于 Antigravity 左侧边栏的管理界面（无需额外常驻服务）：FTS5 搜索、置顶、软/硬删改记忆；机器生成手册只读预览与 Git 历史、临时笔记管理、一键「清空项目记忆」（带两步确认）；外部会话快扫浏览与导入；修改配置并支持热重启。 | 点击 Antigravity 左侧边栏 **记忆**（**总览** / **双层手册** / **会话导入** / **设置**）。 |
| **自动更新** | 支持同时检查和更新 `agy-memory` 与 `engram`（支持 `stable` / `beta` 通道），校验失败或异常时自动回滚。 | 在 **记忆 → 配置** 一键操作，或运行 `agy-memory update`。 |

## 性能对比（vs Codex v2）

在隔离 release 基准测试（`crates/memory-bench`）中，`agy-memory` 对比 [`openai/codex@52baeae2`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories) Memory v2 本地基线（单层 `30d/64cap` Markdown 规则、`3153 B / 939 B / 3128 B` v2 模板、无 pin/引用留存、无 Engram 冷归档），在留存率、召回精度、显式冲突去污、跨仓拒答与 `SessionStart` Token 预算上均显著领先。

### 核心实测数据（`--release`，`1k/10k` 规模）

| 数据集与指标 | `codex-v2`（单层 30d/64） | `agy-memory`（`engram-fts5-direct`） | `agy-memory`（`engram-mcp-warm`） | 相对 `codex-v2` 提升 |
|---|---:|---:|---:|---|
| **`builtin`：热池 / 总可恢复留存率** | 65.7% / 65.7% | **88.6% / 100.0%** | **88.6% / 100.0%** | **+22.9 pp / +34.3 pp** |
| **`builtin`：全局偏好 / 手册引用 / Pin 存活率** | 25.0% / 75.0% / 71.4% | **100.0% / 96.4% / 100.0%** | **100.0% / 96.4% / 100.0%** | **+75.0 / +21.4 / +28.6 pp** |
| **`builtin`：召回 `Hit@1` / `Hit@5` / `MRR`** | 64.3% / 71.4% / 0.679 | **92.9% / 100.0% / 0.964** | 82.1% / **100.0%** / 0.911 | **+28.6 pp / +28.6 pp / +0.285** |
| **`builtin`：`updated_conflict` `Contam@5`** | 100.0% | **0.0%** | **0.0%** | **-100.0 pp**（`topic_key` 覆盖） |
| **`builtin`：跨仓负样本拒答率（`Abstention`）** | 50.0% | **100.0%** | 83.3% | **+50.0 pp**（`fts5-direct`） |
| **`builtin`：`SessionStart` 注入 Token / `p95`** | 1939 tok / 0.005 ms | **1769 tok** / 2.62 ms | **1769 tok** / 2.62 ms | **-8.8% Token**（2500 硬上限） |
| **`builtin`：`10k` 行 `Hit@5` / `MRR` / `p95`** | n/a（64 上限） | **100.0% / 0.966 / 0.78 ms** | **100.0% / 0.917 / 2.43 ms** | 10k 行 `< 3 ms`，召回零衰减 |
| **`recall-eval`：`Hit@1` / `Hit@5` / `MRR`** | 10.0% / 28.0% / 0.163 | **14.0%** / 31.0% / 0.209 | 13.5% / **38.0% / 0.224** | **+4.0 pp `H@1` / +10.0 pp `H@5` / +0.061 `MRR`** |
| **`recall-eval`：`SessionStart` 注入 Token / `p95`** | 2261 tok / 0.004 ms | **1444 tok** / 2.89 ms | **1444 tok** / 2.89 ms | **-36.1% Token**（2500 硬上限） |
| **`recall-eval`：`10k` 行 `Hit@5` / `MRR` / `p95`** | n/a（64 上限） | 31.7% / **0.233** / **4.04 ms** | **33.3%** / 0.212 / 29.66 ms | 10k 噪声下保持稳定召回 |

### 离线整理 Token 估算（`estimated_offline`，首轮 Prompt 输入）

- **`builtin`（5 会话批次）**：`codex-v2` `8640 tok`，`agy-memory` 原生模式 `8734 tok`（`+1.1%`，靠每次 `SessionStart` 节省仅 **0.6 次会话**回本），`agy-memory-gateway-patch`（按需 `# Task Group` 选择性上下文）`9522 tok`（**5.2 次会话**回本，且单轮 JSON Patch 省去多轮整文件重写）。
- **`recall-eval`（32 KB `MEMORY.md`）**：`codex-v2` `39796 tok`，`agy-memory` 原生模式 **`39497 tok`**（`-0.8%`，整理与启动注入双省），`agy-memory-gateway-patch` `40967 tok`（**1.4 次会话**回本）。

### 支持的评测数据集

基准工具（`crates/memory-bench`）与转换脚本（[`fetch_and_convert.py`](.agents/skills/memory-bench/scripts/fetch_and_convert.py)）支持内置双语套件与 6 个主流记忆评测集（外置数据下载至 `~/.cache/agy-memory-bench/`，不入库；字段映射与口径说明见 [`datasets.md`](.agents/skills/memory-bench/references/datasets.md)）：

| 数据集 | 上游来源 | 核心评测维度 |
|---|---|---|
| `builtin` | `crates/memory-bench/src/dataset.rs` | 双层与引用驱逐、`v1->v2->v3` 显式冲突、独立 `topic_key` 隐式失效、全局偏好、`>30d` 冷归档、跨仓拒答（中英双语，126 条记录 / 34 条查询） |
| `recall-eval` | [`huggingface/recall-eval`](https://huggingface.co/datasets/huggingface/recall-eval) | 真实编码 Agent 对话轨迹（`funes-memory`、`sharegpt`、`swe-chat`；EN/ZH/PT；上表实测 139 会话 / 200 查询） |
| `longmemeval` | [`xiaowu0162/longmemeval-cleaned`](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned) | 长周期信息抽取、多会话推理、时序推理、知识更新、不可回答拒答 |
| `locomo` | [`snap-research/locomo`](https://github.com/snap-research/locomo) | 超长多会话对话（`multi_hop`、`temporal`、`open_domain`、`single_hop` 与对抗拒答） |
| `memory-agent-bench` | [`ai-hyz/MemoryAgentBench`](https://huggingface.co/datasets/ai-hyz/MemoryAgentBench) | 精确检索、测试时学习、长程理解、冲突解决与选择性遗忘 |
| `stale` | [`STALEproj/STALE`](https://huggingface.co/datasets/STALEproj/STALE) | 隐式冲突与记忆失效判定 |
| `membench` | [`mteb/MemBench`](https://huggingface.co/datasets/mteb/MemBench) | 事实型与反思型记忆的有效性、效率与容量 |

**权衡与口径说明**：双层隔离会占用更多跨 scope 总热池槽位（`builtin` 为 `100/192` vs 单层 `64/64`），完整 `SessionStart` hook（`p95` 约 `2.6-2.9 ms`）相比纯文件读取多消耗约 2-3 ms 用于脱敏、预算截断与 `state.db` 热度记账；`builtin` 中 `implicit_invalidation` 刻意使用不同 `topic_key`，在不调用在线 LLM 的离线纯词法检索阶段污染率仍为 `100%`（综合 `Contam@5 = 50.0%`），在线整理时通过 `ScopedPhase2Output.superseded_topics` 执行非 pin 软删除闭环。

**本地复现命令**（外置数据集拉取与运行方式见 [`SKILL.md`](.agents/skills/memory-bench/SKILL.md)）：

```bash
cargo build --release -p memory-bench
./target/release/memory-bench --dataset-name builtin --scales 1000,10000 --queries-per-scale 120 --include-engram-cli
```

## 配置

绝大多数选项都可以直接在 **记忆 → 配置** 中修改（保存到 `~/.agy-memory/config.json`，无需重启 Antigravity），包括 `auto_consolidate.cooldown_minutes`（`1-10080`，默认 `60`）、`min_idle_minutes`（默认 `10`）、`max_fail_count`（默认 `3`），以及独立的 `phase2` 网关模型、协议、思考开关和 `reasoning_effort`（`low` | `medium` | `high`）。

常用环境变量开关：

```bash
export AGY_MEMORY_AUTO_CONSOLIDATE=0                   # 关闭后台自动整理
export AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES=60 # 覆盖单仓库冷却分钟数
export AGY_MEMORY_MIN_IDLE_MINUTES=10                  # 跳过近期活跃会话的最小空闲分钟数
export AGY_MEMORY_MAX_FAIL_COUNT=3                     # Phase 1 失败会话最大重试次数
export AGY_MEMORY_PHASE2_GATEWAY_MODEL=<model-id>      # 覆盖 Phase 2 网关模型（为空时回退 phase1）
export AGY_MEMORY_PHASE2_REASONING_EFFORT=medium       # low | medium | high
export AGY_MEMORY_AUTO_UPDATE=0                        # 关闭后台自动更新检查
export AGY_MEMORY_EXTERNAL_CLAUDE_ENABLED=1            # 开启 Claude Code 会话持续自动纳管
export AGY_MEMORY_EXTERNAL_DSH_ENABLED=1               # 开启 DSH 会话持续自动纳管
export AGY_MEMORY_EXTERNAL_CODEX_ENABLED=1             # 开启 Codex 会话持续自动纳管
export AGY_MEMORY_EXTERNAL_CODEX_INCLUDE_ARCHIVED=1    # 同步扫描 ~/.codex/archived_sessions/
export ENGRAM_DATA_DIR=/custom/path                    # 自定义 Engram 数据库目录
```

## 常用命令

```bash
agy-memory status --cwd .                                               # 查看 Repo ID、预算、租约、笔记和失败会话数
agy-memory import scan --all-repos --days 30                            # 零费用快扫 Claude Code / DSH / Codex 待导入会话
agy-memory import run --source claude --days 30 --limit 20 --dry-run    # 预演外部会话导入批次（去掉 --dry-run 执行）
agy-memory consolidate auto --cwd .                                     # 端到端执行无头网关整理
agy-memory note add --slug <slug> --content "<note>"                    # 添加权威临时笔记（另有 list、rm）
agy-memory forget --query "<kw>" --dry-run                              # 预览跨库遗忘与永久墓碑（可选 --session / --topic）
agy-memory reset --scope <global|<repo_id>|all> --yes --keep-extensions # 清空指定范围但保留 extensions/（省略参数则一并清空）
agy-memory gateway models                                               # 查看已配置网关返回的模型列表
agy-memory update --check --target all                                  # 检查 agy-memory 和 engram 更新
agy-memory update --target agy_memory                                   # 更新 agy-memory（可选 --target engram 或 all）
```

## 致谢与协议

基于 [Apache License 2.0](LICENSE) 开源。整理架构与本地记忆工具衍生自 `openai/codex`（[`codex-rs/memories`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/memories) 与 [`codex-rs/ext/memories`](https://github.com/openai/codex/tree/f8cc658d4616a071489aa0d2d67a04b57cb20412/codex-rs/ext/memories)，同步说明见 [`upstream/UPSTREAM_SYNC.md`](upstream/UPSTREAM_SYNC.md)）。
