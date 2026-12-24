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
2. 从 `Gentleman-Programming/engram` 下载最新 Release，用 `checksums.txt` 校验 SHA-256，安装 `engram` 到 `/usr/local/bin/engram`。
3. 从 `sunstrikes/agy-memory` 下载最新 Release 压缩包，用 `SHA256SUMS.txt` 校验 SHA-256，安装 `bin/agy-memory` 到 `/usr/local/bin/agy-memory`。（如果当前平台没有对应预编译包，请克隆仓库并用 `npm --prefix ui ci && npm --prefix ui run build && cargo build --release -p agy-memory-cli` 从源码构建。）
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
SUDO=""; [ -w /usr/local/bin ] || SUDO="sudo"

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

### 方式三：从源码构建

需要 Node.js（`22+`）、Rust stable 和 `engram`（`v3.9.0+`）。

```bash
git clone https://github.com/sunstrikes/agy-memory.git && cd agy-memory
npm --prefix ui ci && npm --prefix ui run build
cargo build --release -p agy-memory-cli
install -m 0755 target/release/agy-memory /usr/local/bin/agy-memory
agy plugin validate --strict "$PWD" && agy plugin install "$PWD"
```

安装完成后，`agy plugin list` 中 `agy-memory` 应显示 `1 skill, 2 agents, 1 rule, 2 MCP servers, 1 hook`。

## 功能与使用

| 功能 | 用途 | 怎么用 |
|---|---|---|
| **自动记忆与召回** | 把重要 bugfix、架构决策和偏好存在本地 Engram 中（支持中英文搜索），需要时自动查回。 | 正常使用 Antigravity 对话即可，全程自动。 |
| **双层手册** | 在 `~/.agy-memory/` 下维护「全局 + 按项目」两层精简 Markdown 手册，新会话自动带入关键上下文。 | 自动生效；可在侧边栏查看或回滚历史版本。 |
| **手动整理** | 把近期会话（默认近 7 天、最多 20 条）提炼进双层手册，并同步摘要回 Engram。 | 在对话中输入 `/consolidate-memory`。 |
| **后台自动整理** | 当前仓库积压 `>= 5` 条新会话，或超过 `24` 小时未整理（且有 `>= 1` 条新会话）时，在后台静默整理，不阻塞当前对话。 | 默认开启；可在 **记忆 → 配置** 调整阈值、模型或开关。 |
| **网关直连模式** | 直接调用你自己的 HTTP LLM 网关（如本地 `codex-mixin` `http://127.0.0.1:8241`）完成整理，省去 Antigravity token 消耗；不可用时可自动回退到原生模型。 | 在 **记忆 → 配置** 切换为网关模式，拉取并选择模型即可。 |
| **侧边栏面板（「记忆」）** | 内置于 Antigravity 左侧边栏的管理界面（无需额外常驻服务）：搜索/置顶/删改记忆，浏览手册与 Git 历史，修改配置并支持面板内热重启。 | 点击 Antigravity 左侧边栏 **记忆**（**记忆总览** / **双层手册** / **配置**）。 |
| **自动更新** | 支持同时检查和更新 `agy-memory` 与 `engram`（支持 `stable` / `beta` 通道），校验失败或异常时自动回滚。 | 在 **记忆 → 配置** 一键操作，或运行 `agy-memory update`。 |

## 配置

绝大多数选项都可以直接在 **记忆 → 配置** 中修改（保存到 `~/.agy-memory/config.json`，无需重启 Antigravity）。

常用环境变量开关：

```bash
export AGY_MEMORY_AUTO_CONSOLIDATE=0   # 关闭后台自动整理
export AGY_MEMORY_AUTO_UPDATE=0        # 关闭后台自动更新检查
export ENGRAM_DATA_DIR=/custom/path    # 自定义 Engram 数据库目录
```

## 常用命令

```bash
agy-memory status --cwd .              # 查看当前项目 Repo ID、待整理数量和摘要预算
agy-memory gateway models              # 查看已配置网关返回的模型列表
agy-memory update --check --target all # 检查 agy-memory 和 engram 更新
agy-memory update --target agy_memory  # 更新 agy-memory（可选 --target engram 或 all）
```

## 致谢与协议

基于 [Apache License 2.0](LICENSE) 开源。整理架构衍生自 [`openai/codex`](https://github.com/openai/codex/tree/52baeae2e1fde193e0f879f33ba5c5e39d385686/codex-rs/memories)（同步说明见 [`upstream/UPSTREAM_SYNC.md`](upstream/UPSTREAM_SYNC.md)）。
