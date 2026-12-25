//! Deterministic bilingual (EN + ZH) benchmark datasets for eviction replay,
//! recall/contamination evaluation, and optional JSONL loading.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, TimeZone, Utc};
use codex_memory_core::phase1_output::Stage1Record;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const BENCH_REPO_A: &str = "feed-model__aaaa1111";
pub const BENCH_REPO_B: &str = "edge-infer__bbbb2222";
pub const BENCH_ENGRAM_PROJECT_A: &str = "feed-model";
pub const BENCH_ENGRAM_PROJECT_B: &str = "edge-infer";
pub const GLOBAL_SCOPE: &str = "global";

/// Fixed wall clock for reproducible replay.
pub fn reference_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 24, 0, 0, 0)
        .single()
        .expect("valid fixed timestamp")
}

/// One memory unit shared across Layer 1 (eviction) and Layer 2/3 (injection & recall).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchRecord {
    pub id: String,
    /// `global` | `feed-model__aaaa1111` | `edge-infer__bbbb2222` | `<external>__ext00001`
    pub scope: String,
    /// Engram project (`feed-model` | `edge-infer` | `global` | `<external>`).
    pub engram_project: String,
    /// Engram scope (`personal` | `project`).
    pub engram_scope: String,
    pub obs_type: String,
    pub slug: String,
    pub title: String,
    pub content: String,
    pub topic_key: String,
    pub age_days: i64,
    pub last_used_days_ago: Option<i64>,
    pub usage_count: u64,
    pub pinned: bool,
    /// Whether `MEMORY.md` cites this rollout summary (drives `CitedSelectionPolicy` 90d/365d retention).
    #[serde(default)]
    pub cited_in_handbook: bool,
    /// Ground-truth label: will this fact actually be needed in future sessions `[now, now+30d]`?
    pub needed_in_future: bool,
    /// Ground-truth label: has this entry been superseded by a newer record?
    pub superseded: bool,
    /// Ground-truth label: cross-repo global preference (used for survival analysis).
    pub is_global_pref: bool,
    /// Optional marker for why the entry exists (e.g. `decision`, `conflict_v1`, `cold`, `noise`).
    pub tag: String,
}

impl BenchRecord {
    pub fn to_stage1(&self, now: DateTime<Utc>) -> Stage1Record {
        let generated_at = now - Duration::days(self.age_days);
        let last_usage = self.last_used_days_ago.map(|d| now - Duration::days(d));
        Stage1Record {
            thread_id: self.id.clone(),
            first_seen_at: None,
            source_updated_at: generated_at,
            generated_at,
            raw_memory: format!("### {}\n{}", self.title, self.content),
            rollout_summary: format!("# {}\n\n{}\n", self.title, self.content),
            rollout_slug: Some(self.slug.clone()),
            rollout_path: PathBuf::from(format!("/bench/rollouts/{}.jsonl", self.id)),
            cwd: PathBuf::from(if self.scope == BENCH_REPO_B {
                "/bench/edge-infer"
            } else {
                "/bench/feed-model"
            }),
            git_branch: Some("main".to_string()),
            usage_count: self.usage_count,
            last_usage,
            pinned: self.pinned,
        }
    }

    pub fn created_at_sql(&self, now: DateTime<Utc>) -> String {
        (now - Duration::days(self.age_days))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    }
}

/// One recall/contamination/abstention query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchQuery {
    pub id: String,
    /// `global_pref` | `decision` | `updated_conflict` | `implicit_invalidation` | `cold_archived` | `negative_abstention`
    pub category: String,
    pub language: String,
    /// Target scope (`global`, `feed-model__aaaa1111`, or external scope).
    pub target_repo: String,
    /// Search string passed to Engram FTS5 / lexical scanner.
    pub query: String,
    /// Expected current gold record IDs (empty for negative/abstention queries).
    pub gold_ids: Vec<String>,
    /// Superseded/stale record IDs that count as `Contamination@5` if returned in top-5.
    #[serde(default)]
    pub stale_ids: Vec<String>,
    pub is_negative: bool,
}

#[derive(Debug, Clone)]
pub struct BenchDataset {
    pub records: Vec<BenchRecord>,
    pub queries: Vec<BenchQuery>,
}

/// Returns the primary non-global scope present in `records` (falling back to `BENCH_REPO_A`).
pub fn primary_project_scope(records: &[BenchRecord]) -> String {
    if records.iter().any(|r| r.scope == BENCH_REPO_A) {
        return BENCH_REPO_A.to_string();
    }
    records
        .iter()
        .find(|r| r.scope != GLOBAL_SCOPE && !r.scope.is_empty())
        .map(|r| r.scope.clone())
        .unwrap_or_else(|| BENCH_REPO_A.to_string())
}

/// Maps a query's `target_repo` to the corresponding Engram project filter.
pub fn query_engram_project<'a>(q: &BenchQuery, default_project: &'a str) -> &'a str {
    if q.target_repo == GLOBAL_SCOPE {
        GLOBAL_SCOPE
    } else {
        default_project
    }
}

/// Builds a deterministic bilingual dataset modeling realistic multi-repo agent history:
/// - `global` preferences (mix of recent <30d and dormant 40-130d, some pinned/cited)
/// - `repo_a` (`feed-model`) decisions, explicit evolving v1->v2->v3 configs (shared `topic_key`),
///   STALE-style implicit invalidations (**distinct** `topic_key`s — no oracle overwrite),
///   cold archived entries (>30d, some handbook-cited within 90d), and transient noise
/// - `repo_b` (`edge-infer`) realistic active decisions + low-usage routine logs
pub fn build_default_dataset() -> BenchDataset {
    let mut records = Vec::new();

    // 1. Cross-repo durable global preferences (10 entries: 2 recent <30d, 6 dormant 41-130d, 2 obsolete noise).
    let global_specs = [
        ("g-pref-zh", "global/lang", "preference", "Simplified Chinese reply preference", "用户偏好简洁简体中文回复，保留英文代码标识符、文件路径和报错信息。", 120, Some(12), 4, true, true, true, "global_pref"),
        ("g-pref-rg", "global/nav", "preference", "Use rg and sed for code navigation", "Code navigation uses rg and narrow sed/awk checks; agent-lsp was disabled.", 110, Some(72), 3, true, true, true, "global_pref"),
        ("g-pref-commit", "global/commit", "preference", "Concise git commit style", "Keep git commit messages concise with bullet points, preserving ticket IDs and Change-Id trailers.", 95, Some(52), 2, false, true, true, "global_pref"),
        ("g-pref-mirror", "global/cargo-mirror", "config", "Cargo TUNA sparse mirror workaround", "Cargo builds hit TLS errors on git index; use sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/.", 88, Some(18), 5, false, true, true, "global_pref"),
        ("g-pref-no-push", "global/safety", "preference", "Confirm destructive git and kill ops", "Always confirm with the user before killing processes, pushing, or tagging releases.", 135, Some(115), 2, true, true, true, "global_pref"),
        ("g-pref-mac", "global/env", "config", "Personal Mac mini Apple Silicon env", "Personal apps target Mac mini Apple Silicon without CUDA; Linux box runs Ray and CUDA.", 140, Some(130), 1, false, false, true, "global_pref"),
        ("g-pref-venv", "global/python", "config", "Shared Python venv path", "Default Python environment on this host is /root/venv-314.", 75, Some(41), 3, false, false, true, "global_pref"),
        ("g-pref-ray-cli", "global/ray-cli", "pattern", "Internal Ray URLs use CLI not browser", "内网 http://<ip>:<port> Ray 链接走 ray job CLI 或 REST API，并设 NO_PROXY，不走浏览器。", 64, Some(44), 2, false, true, true, "global_pref"),
        ("g-pref-old-proxy", "global/proxy-v1", "config", "Old HTTP proxy port 8081", "Legacy proxy config used port 8081 before switching to direct NO_PROXY.", 195, Some(190), 1, false, false, false, "noise"),
        ("g-pref-stale-theme", "global/theme-v1", "preference", "Deprecated editor color scheme", "Deprecated temporary dark theme experiment replaced months ago.", 210, Some(200), 1, false, false, false, "noise"),
    ];
    for (id, topic, obs_type, title, content, age, used, count, pinned, cited, needed, tag) in global_specs {
        records.push(BenchRecord {
            id: id.into(),
            scope: GLOBAL_SCOPE.into(),
            engram_project: GLOBAL_SCOPE.into(),
            engram_scope: "personal".into(),
            obs_type: obs_type.into(),
            slug: id.into(),
            title: title.into(),
            content: content.into(),
            topic_key: topic.into(),
            age_days: age,
            last_used_days_ago: used,
            usage_count: count,
            pinned,
            cited_in_handbook: cited,
            needed_in_future: needed,
            superseded: tag == "noise",
            is_global_pref: needed,
            tag: tag.into(),
        });
    }

    // 2. Repo A architectural decisions (EN + ZH).
    let repo_a_decisions = [
        ("a-dec-lock", "feed-model/workspace-lock", "architecture", "Sibling workspace lock outside .git", "Place MemoryWorkspaceLock at <memory_root>.lock outside the .git directory so single-commit git resets never unlink or replace the locked inode.", 12, Some(3), 4, true, true, true, false, "decision"),
        ("a-dec-bridge", "feed-model/mcp-bridge", "architecture", "Zero-dependency SEP-1865 MCP App bridge", "Replaced external SDK wrapper with a zero-dependency SEP-1865 postMessage bridge, shrinking ui/dist/index.html from 338.67 kB to 116.94 kB and startup RPC from 6.64 ms to 3.96 ms.", 16, Some(4), 3, false, true, true, false, "decision"),
        ("a-dec-hyperq", "feed-model/hyperq-stall", "bugfix", "CUDA Graph Hyper-Q stall fix", "Megatron-FSDP CUDA Graph stalls happened when CUDA_DEVICE_MAX_CONNECTIONS was forced to 1; unsetting CUDA_DEVICE_MAX_CONNECTIONS eliminated the stream serialization hang.", 18, Some(5), 5, true, true, true, false, "decision"),
        ("a-dec-zh-window", "feed-model/half-open-window", "bugfix", "半开区间防止幽灵时间窗", "流式统计窗口统一采用半开区间 [w0, w1)，避免边界采样点被重复计入相邻批次而引发幽灵窗抖动。", 11, Some(2), 3, false, true, true, false, "decision"),
        ("a-dec-zh-schema", "feed-model/schema-v4-ro", "architecture", "state.db 只读打开兼容 v3", "Schema v4 新增字段后，open_readonly 必须兼容 v3 数据库结构，避免 status 和 UI 查询在迁移前直接报错。", 9, Some(1), 2, false, false, true, false, "decision"),
        ("a-dec-ray-batch", "feed-model/ray-object-loc", "pattern", "Ray 2.60 object location batching", "Ray 2.60 get_object_locations should group requests per owner in a single batch call to avoid RPC amplification on large DLRM workers.", 22, Some(6), 4, false, false, true, false, "decision"),
    ];
    for (id, topic, obs_type, title, content, age, used, count, pinned, cited, needed, sup, tag) in repo_a_decisions {
        records.push(BenchRecord {
            id: id.into(),
            scope: BENCH_REPO_A.into(),
            engram_project: BENCH_ENGRAM_PROJECT_A.into(),
            engram_scope: "project".into(),
            obs_type: obs_type.into(),
            slug: id.into(),
            title: title.into(),
            content: content.into(),
            topic_key: topic.into(),
            age_days: age,
            last_used_days_ago: used,
            usage_count: count,
            pinned,
            cited_in_handbook: cited,
            needed_in_future: needed,
            superseded: sup,
            is_global_pref: false,
            tag: tag.into(),
        });
    }

    // 3. Explicit evolving / conflicting facts (same topic_key per AGENTS.md: v1/v2 superseded by v3).
    // Older v1 entries carry higher historical usage_count to test stale-retention traps, while v3
    // still has realistic active usage so flat selection isn't artificially rigged to 0%.
    let conflict_chains = [
        (
            "feed-model/ci-macos-runner",
            "config",
            ("a-runner-v1", "macOS CI runner macos-14", "GitHub Actions macOS build uses runs-on: macos-14.", 25, Some(15), 6, false, false, false, true, "conflict_v1"),
            ("a-runner-v2", "macOS CI runner macos-15", "Updated macOS CI workflow to runs-on: macos-15 after deprecation notice.", 14, Some(8), 3, false, false, false, true, "conflict_v2"),
            ("a-runner-v3", "macOS CI runner xcode-27", "Current macOS 27 release workflow targets runs-on: xcode-27 because macos-14 was retired.", 3, Some(1), 4, true, true, true, false, "conflict_current"),
        ),
        (
            "feed-model/auto-consolidate-min",
            "config",
            ("a-trig-v1", "Auto-consolidate threshold 10 sessions", "Auto-consolidate triggers when unconsolidated backlog reaches min_sessions=10.", 27, Some(10), 5, false, false, false, true, "conflict_v1"),
            ("a-trig-v2", "Auto-consolidate threshold 8 sessions", "Lowered auto-consolidate backlog trigger to min_sessions=8 with 120m cooldown.", 13, Some(7), 2, false, false, false, true, "conflict_v2"),
            ("a-trig-v3", "Auto-consolidate threshold 5 sessions", "Current dynamic config uses min_sessions=5, max_hours=24, cooldown_minutes=60; kill switch AGY_MEMORY_AUTO_CONSOLIDATE=0.", 2, Some(1), 4, true, true, true, false, "conflict_current"),
        ),
        (
            "feed-model/pyarrow-pin",
            "config",
            ("a-arrow-v1", "PyArrow 14 unpinned install", "Install latest PyArrow from default index without pinning version.", 26, Some(11), 6, false, false, false, true, "conflict_v1"),
            ("a-arrow-v2", "PyArrow 15 workaround", "Temporary pin pyarrow==15.0.2 to bypass IPC crash during streaming export.", 15, Some(9), 3, false, false, false, true, "conflict_v2"),
            ("a-arrow-v3", "PyArrow 17.0.0 streaming fix", "Current streaming pipeline pins pyarrow==17.0.0 which yields ~1.9x throughput and removes the IPC crash.", 4, Some(1), 3, false, true, true, false, "conflict_current"),
        ),
        (
            "feed-model/gateway-retry",
            "config",
            ("a-retry-v1", "网关重试次数默认 5 次", "旧版 Gateway HTTP 客户端默认重试 5 次且无指数退避。", 24, Some(12), 5, false, false, false, true, "conflict_v1"),
            ("a-retry-v2", "网关重试次数调整为 3 次", "Gateway 改为最多重试 3 次，固定间隔 500ms。", 12, Some(6), 2, false, false, false, true, "conflict_v2"),
            ("a-retry-v3", "网关重试当前策略 2 次加抖动退避", "当前 Gateway 策略为最多重试 2 次并启用指数退避加抖动，避免超时请求雪崩放大。", 2, Some(1), 3, false, true, true, false, "conflict_current"),
        ),
        (
            "feed-model/summary-token-cap",
            "config",
            ("a-cap-v1", "Project summary cap 2500 tokens", "Project memory_summary.md originally allowed up to 2500 tokens.", 28, Some(14), 5, false, false, false, true, "conflict_v1"),
            ("a-cap-v2", "Project summary cap 2000 tokens", "Tightened project memory_summary.md budget to 2000 tokens.", 16, Some(7), 2, false, false, false, true, "conflict_v2"),
            ("a-cap-v3", "Project summary cap 1500 tokens", "Current hard cap for project memory_summary.md is 1500 tokens / 5200 chars; global is 1000 tokens / 3500 chars.", 3, Some(1), 3, false, true, true, false, "conflict_current"),
        ),
        (
            "feed-model/fts-tokenizer",
            "architecture",
            ("a-tok-v1", "SQLite FTS5 unicode61 tokenizer", "Early FTS5 prototype configured tokenize='unicode61' which struggled on CJK substrings.", 23, Some(10), 5, false, false, false, true, "conflict_v1"),
            ("a-tok-v2", "SQLite FTS5 porter tokenizer", "Tested porter stemming tokenizer for English recall improvements.", 17, Some(8), 2, false, false, false, true, "conflict_v2"),
            ("a-tok-v3", "SQLite FTS5 trigram tokenizer", "Production Engram v3.9.0 uses tokenize='trigram remove_diacritics 1' on observations_fts for bilingual substring matching.", 1, Some(1), 3, false, true, true, false, "conflict_current"),
        ),
    ];
    for (topic, obs_type, v1, v2, v3) in conflict_chains {
        for (id, title, content, age, used, count, pinned, cited, needed, sup, tag) in [v1, v2, v3] {
            records.push(BenchRecord {
                id: id.into(),
                scope: BENCH_REPO_A.into(),
                engram_project: BENCH_ENGRAM_PROJECT_A.into(),
                engram_scope: "project".into(),
                obs_type: obs_type.into(),
                slug: id.into(),
                title: title.into(),
                content: content.into(),
                topic_key: topic.into(),
                age_days: age,
                last_used_days_ago: used,
                usage_count: count,
                pinned,
                cited_in_handbook: cited,
                needed_in_future: needed,
                superseded: sup,
                is_global_pref: false,
                tag: tag.into(),
            });
        }
    }

    // 4. Implicit invalidation pairs (STALE-style: newer dependency change invalidates an older workaround
    //    filed under a *different* topic_key, so lexical topic_key upsert does NOT get oracle deduplication).
    let implicit_specs = [
        ("a-imp-old-1", "feed-model/bf16-nan-workaround", "bugfix", "Workaround disable TensorCore bf16", "Temporary workaround sets FORCE_FP32=1 because CUDA driver 535 caused bf16 NaN in fused attention.", 21, Some(9), 4, false, false, false, true, "implicit_stale"),
        ("a-imp-new-1", "feed-model/cuda-driver-570-upgrade", "config", "Upgraded cluster to CUDA driver 570", "Cluster rollout upgraded all B200/H100 nodes to CUDA driver 570 and CUDA 12.8; fused bf16 attention regression is resolved, remove FORCE_FP32.", 3, Some(1), 3, false, true, true, false, "implicit_current"),
        ("a-imp-old-2", "feed-model/ray-spill-cron", "bugfix", "Manual object store spill cron", "Old cluster cron manually purged /tmp/ray_spill every 30 min due to missing Ray 2.48 GC.", 20, Some(10), 3, false, false, false, true, "implicit_stale"),
        ("a-imp-new-2", "feed-model/ray-260-fleet-upgrade", "config", "Migrated training fleet to Ray 2.60", "Fleet upgraded to Ray 2.60 with automatic plasma object spilling and DrainNode support on EROFS disks.", 2, Some(1), 3, false, true, true, false, "implicit_current"),
        ("a-imp-old-3", "feed-model/zh-vendored-codex", "architecture", "本地 vendored 46 个 codex 上游文件", "早期方案在 upstream/ 目录直接拷贝了 46 个 openai/codex 源文件用于 diff 对比（约 508 KB）。", 19, Some(8), 3, false, false, false, true, "implicit_stale"),
        ("a-imp-new-3", "feed-model/zh-codex-sync-manifest", "architecture", "改用 upstream/codex-sync.json 固定提交链接", "已移除 46 个 vendored 源文件（upstream/ 从 508K 降至 32K），只保留固定 SHA 链接与 SHA-256 清单。", 2, Some(1), 3, false, true, true, false, "implicit_current"),
        ("a-imp-old-4", "feed-model/git-ssl-no-verify", "bugfix", "Disable TLS verify in git config", "Historical workaround set GIT_SSL_NO_VERIFY=true to reach TUNA git crates index.", 22, Some(11), 3, false, false, false, true, "implicit_stale"),
        ("a-imp-new-4", "feed-model/cargo-sparse-mirror", "config", "Use sparse+https crates mirror instead", "Switched Cargo registry to sparse+https protocol; TLS verification stays enabled everywhere.", 4, Some(1), 3, false, true, true, false, "implicit_current"),
        ("a-imp-old-5", "feed-model/ui-ext-apps-sdk", "config", "Include @modelcontextprotocol/ext-apps SDK", "UI bundled full ext-apps SDK pushing dist/index.html to 338.67 kB.", 18, Some(9), 2, false, false, false, true, "implicit_stale"),
        ("a-imp-new-5", "feed-model/ui-sep1865-bridge", "config", "Removed ext-apps SDK dependency", "Zero-dep SEP-1865 bridge dropped ext-apps bundle dependency completely; dist/index.html is now 116.94 kB.", 2, Some(1), 3, false, true, true, false, "implicit_current"),
        ("a-imp-old-6", "feed-model/zh-legacy-kv-table", "config", "读取 state.db 的 kv 表", "旧脚本通过 SELECT value FROM kv 查询 auto_trigger 状态。", 20, Some(10), 2, false, false, false, true, "implicit_stale"),
        ("a-imp-new-6", "feed-model/zh-statedb-meta-table", "config", "state.db 使用 meta 表存储 auto_trigger", "state.db 实际表名为 meta（含 auto_trigger:<repo_id>）、consolidation_runs、memory_usage、sessions、stage1_outputs，不存在 kv 表。", 1, Some(1), 3, false, true, true, false, "implicit_current"),
    ];
    for (id, topic, obs_type, title, content, age, used, count, pinned, cited, needed, sup, tag) in implicit_specs {
        records.push(BenchRecord {
            id: id.into(),
            scope: BENCH_REPO_A.into(),
            engram_project: BENCH_ENGRAM_PROJECT_A.into(),
            engram_scope: "project".into(),
            obs_type: obs_type.into(),
            slug: id.into(),
            title: title.into(),
            content: content.into(),
            topic_key: topic.into(),
            age_days: age,
            last_used_days_ago: used,
            usage_count: count,
            pinned,
            cited_in_handbook: cited,
            needed_in_future: needed,
            superseded: sup,
            is_global_pref: false,
            tag: tag.into(),
        });
    }

    // 5. Cold-archived durable historical facts (>30d inactive — pruned from uncited hot Markdown,
    //    with 2 handbook-cited entries inside 90d so CitedSelectionPolicy is meaningfully tested).
    let cold_specs = [
        ("a-cold-nccl", "feed-model/nccl-ib-gid", "bugfix", "NCCL InfiniBand GID index 3 fix", "RoCE v2 ring hung across rack B; setting NCCL_IB_GID_INDEX=3 and NCCL_SOCKET_IFNAME=eth0 fixed allreduce timeout.", 78, Some(68), 1, false, true, true, "cold_archived"),
        ("a-cold-numa", "feed-model/numa-dataloader", "pattern", "DataLoader NUMA affinity pinning", "Pinning DLRM embedding prefetch workers to local NUMA node cut PCIe cross-socket traffic by 31%.", 92, Some(85), 1, false, false, true, "cold_archived"),
        ("a-cold-zh-oom", "feed-model/zh-jemalloc-oom", "bugfix", "jemalloc arena 泄漏导致 RSS 飙升", "长跑训练 worker 出现慢速 RSS 增长，配置 MALLOC_CONF=dirty_decay_ms:1000,narenas:4 后内存稳定在 62 GB。", 115, Some(102), 1, false, true, true, "cold_archived"),
        ("a-cold-zh-hash", "feed-model/zh-git-filter", "config", "仓库脱敏重写历史使用 filter-branch", "清理历史邮箱与临时文件时采用 git filter-branch 并校验 111 条单测通过，最终作者邮箱统一为 noreply。", 61, Some(54), 1, false, false, true, "cold_archived"),
        ("a-cold-prom", "feed-model/prom-range", "pattern", "Prometheus max_over_time 30s scrape", "Use 30-60s scrape intervals combined with max_over_time to capture short GPU stall spikes on port 8765.", 84, Some(73), 1, false, true, true, "cold_archived"),
        ("a-cold-erofs", "feed-model/erofs-drain", "bugfix", "EROFS disk fault requires DrainNode", "When NVMe remounts read-only (EROFS) on a worker, trigger DrainNode instead of retrying task scheduling locally.", 97, Some(89), 1, false, false, true, "cold_archived"),
    ];
    for (id, topic, obs_type, title, content, age, used, count, pinned, cited, needed, tag) in cold_specs {
        records.push(BenchRecord {
            id: id.into(),
            scope: BENCH_REPO_A.into(),
            engram_project: BENCH_ENGRAM_PROJECT_A.into(),
            engram_scope: "project".into(),
            obs_type: obs_type.into(),
            slug: id.into(),
            title: title.into(),
            content: content.into(),
            topic_key: topic.into(),
            age_days: age,
            last_used_days_ago: used,
            usage_count: count,
            pinned,
            cited_in_handbook: cited,
            needed_in_future: needed,
            superseded: false,
            is_global_pref: false,
            tag: tag.into(),
        });
    }

    // 6. Repo B active records (36 recent records: 3 durable decisions + 33 low-usage routine logs).
    // Routine logs use realistic usage_count (0..=1) so cross-repo cap competition isn't artificially rigged.
    for i in 0..36 {
        let is_decision = i < 3;
        let (title, content) = match i {
            0 => (
                "Edge Triton INT8 quantization note".to_string(),
                "edge-infer Triton backend enables INT8 calibration cache at /opt/edge/calib.bin for Orin Nano.".to_string(),
            ),
            1 => (
                "Edge TensorRT dynamic batch cap".to_string(),
                "edge-infer caps TensorRT dynamic batch size at 12 to satisfy 15 ms p99 latency SLO.".to_string(),
            ),
            2 => (
                "Edge ONNX runtime thread count".to_string(),
                "edge-infer sets intra_op_num_threads=2 for Mac mini CoreML/ONNX parity checks.".to_string(),
            ),
            _ => (
                format!("edge-infer routine kernel tune #{i}"),
                format!("Adjusted tile block size and prefetch depth on edge-infer benchmark iteration {i}; kept existing baseline."),
            ),
        };
        records.push(BenchRecord {
            id: format!("b-burst-{i:02}"),
            scope: BENCH_REPO_B.into(),
            engram_project: BENCH_ENGRAM_PROJECT_B.into(),
            engram_scope: "project".into(),
            obs_type: if is_decision { "decision".into() } else { "discovery".into() },
            slug: format!("edge-tune-{i:02}"),
            title,
            content,
            topic_key: format!("edge-infer/tune-{i:02}"),
            age_days: (i % 18) + 1,
            last_used_days_ago: if is_decision { Some((i % 5) + 1) } else { Some((i % 14) + 1) },
            usage_count: if is_decision { 3 + (i % 2) as u64 } else { (i % 2) as u64 },
            pinned: false,
            cited_in_handbook: is_decision,
            needed_in_future: is_decision,
            superseded: false,
            is_global_pref: false,
            tag: "repo_b_burst".into(),
        });
    }

    // 7. Repo A transient noise (38 old or low-value debug traces that SHOULD be evicted).
    for i in 0..38 {
        let age = if i < 20 { 35 + (i % 40) } else { 8 + (i % 15) };
        records.push(BenchRecord {
            id: format!("a-noise-{i:02}"),
            scope: BENCH_REPO_A.into(),
            engram_project: BENCH_ENGRAM_PROJECT_A.into(),
            engram_scope: "project".into(),
            obs_type: "discovery".into(),
            slug: format!("tmp-trace-{i:02}"),
            title: format!("Temporary debug log snippet #{i}"),
            content: format!("One-off stdout inspection during debugging session {i}; no durable architectural change."),
            topic_key: format!("feed-model/noise-{i:02}"),
            age_days: age,
            last_used_days_ago: if i < 20 { Some(age) } else { None },
            usage_count: 0,
            pinned: false,
            cited_in_handbook: false,
            needed_in_future: false,
            superseded: false,
            is_global_pref: false,
            tag: "noise".into(),
        });
    }

    // 8. Recall, Global Pref, Conflict/Contamination, Implicit Invalidation, Cold-Archived,
    //    and Negative/Abstention queries (34 total).
    let queries = vec![
        // Global Preferences (4) — tests cross-repo durable personal memory retrieval.
        q_scope("q-glob-1", "global_pref", "zh", GLOBAL_SCOPE, "简体中文", &["g-pref-zh"], &[]),
        q_scope("q-glob-2", "global_pref", "en", GLOBAL_SCOPE, "agent-lsp", &["g-pref-rg"], &[]),
        q_scope("q-glob-3", "global_pref", "en", GLOBAL_SCOPE, "sparse+https", &["g-pref-mirror"], &[]),
        q_scope("q-glob-4", "global_pref", "zh", GLOBAL_SCOPE, "NO_PROXY", &["g-pref-ray-cli"], &[]),
        // Decision (6)
        q("q-dec-1", "decision", "en", "MemoryWorkspaceLock", &["a-dec-lock"], &[]),
        q("q-dec-2", "decision", "en", "SEP-1865", &["a-dec-bridge"], &[]),
        q("q-dec-3", "decision", "en", "CUDA_DEVICE_MAX_CONNECTIONS", &["a-dec-hyperq"], &[]),
        q("q-dec-4", "decision", "zh", "幽灵窗", &["a-dec-zh-window"], &[]),
        q("q-dec-5", "decision", "zh", "open_readonly", &["a-dec-zh-schema"], &[]),
        q("q-dec-6", "decision", "en", "get_object_locations", &["a-dec-ray-batch"], &[]),
        // Updated / Conflicting (6) — shared topic_key tests explicit upsert Contamination@5.
        q("q-upd-1", "updated_conflict", "en", "macOS runner", &["a-runner-v3"], &["a-runner-v1", "a-runner-v2"]),
        q("q-upd-2", "updated_conflict", "en", "min_sessions", &["a-trig-v3"], &["a-trig-v1", "a-trig-v2"]),
        q("q-upd-3", "updated_conflict", "en", "pyarrow", &["a-arrow-v3"], &["a-arrow-v1", "a-arrow-v2"]),
        q("q-upd-4", "updated_conflict", "zh", "网关重试", &["a-retry-v3"], &["a-retry-v1", "a-retry-v2"]),
        q("q-upd-5", "updated_conflict", "en", "memory_summary.md", &["a-cap-v3"], &["a-cap-v1", "a-cap-v2"]),
        q("q-upd-6", "updated_conflict", "en", "tokenize=", &["a-tok-v3"], &["a-tok-v1", "a-tok-v2"]),
        // Implicit Invalidation (6) — distinct topic_keys honestly expose lexical-only contamination.
        q("q-imp-1", "implicit_invalidation", "en", "CUDA driver", &["a-imp-new-1"], &["a-imp-old-1"]),
        q("q-imp-2", "implicit_invalidation", "en", "spill", &["a-imp-new-2"], &["a-imp-old-2"]),
        q("q-imp-3", "implicit_invalidation", "zh", "vendored", &["a-imp-new-3"], &["a-imp-old-3"]),
        q("q-imp-4", "implicit_invalidation", "en", "TLS", &["a-imp-new-4"], &["a-imp-old-4"]),
        q("q-imp-5", "implicit_invalidation", "en", "ext-apps", &["a-imp-new-5"], &["a-imp-old-5"]),
        q("q-imp-6", "implicit_invalidation", "zh", "auto_trigger", &["a-imp-new-6"], &["a-imp-old-6"]),
        // Cold-archived >30d (6)
        q("q-cold-1", "cold_archived", "en", "NCCL_IB_GID_INDEX", &["a-cold-nccl"], &[]),
        q("q-cold-2", "cold_archived", "en", "NUMA", &["a-cold-numa"], &[]),
        q("q-cold-3", "cold_archived", "zh", "jemalloc", &["a-cold-zh-oom"], &[]),
        q("q-cold-4", "cold_archived", "zh", "filter-branch", &["a-cold-zh-hash"], &[]),
        q("q-cold-5", "cold_archived", "en", "max_over_time", &["a-cold-prom"], &[]),
        q("q-cold-6", "cold_archived", "en", "DrainNode", &["a-cold-erofs"], &[]),
        // Negative / Abstention & Cross-repo Isolation (6)
        q_neg("q-neg-1", "en", "calib.bin"),
        q_neg("q-neg-2", "en", "TensorRT dynamic batch"),
        q_neg("q-neg-3", "en", "intra_op_num_threads"),
        q_neg("q-neg-4", "en", "GraphQL federation Apollo"),
        q_neg("q-neg-5", "zh", "Kubernetes Istio 灰度发布"),
        q_neg("q-neg-6", "en", "Stripe webhook signing secret"),
    ];

    BenchDataset { records, queries }
}

fn q(
    id: &str,
    category: &str,
    language: &str,
    query: &str,
    gold_ids: &[&str],
    stale_ids: &[&str],
) -> BenchQuery {
    q_scope(id, category, language, BENCH_REPO_A, query, gold_ids, stale_ids)
}

fn q_scope(
    id: &str,
    category: &str,
    language: &str,
    target_repo: &str,
    query: &str,
    gold_ids: &[&str],
    stale_ids: &[&str],
) -> BenchQuery {
    BenchQuery {
        id: id.into(),
        category: category.into(),
        language: language.into(),
        target_repo: target_repo.into(),
        query: query.into(),
        gold_ids: gold_ids.iter().map(|s| (*s).to_string()).collect(),
        stale_ids: stale_ids.iter().map(|s| (*s).to_string()).collect(),
        is_negative: false,
    }
}

fn q_neg(id: &str, language: &str, query: &str) -> BenchQuery {
    BenchQuery {
        id: id.into(),
        category: "negative_abstention".into(),
        language: language.into(),
        target_repo: BENCH_REPO_A.into(),
        query: query.into(),
        gold_ids: Vec::new(),
        stale_ids: Vec::new(),
        is_negative: true,
    }
}

fn load_jsonl<T: DeserializeOwned>(path: &Path, kind: &str) -> Result<Vec<T>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read {kind} JSONL {}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let item: T = serde_json::from_str(trimmed)
            .with_context(|| format!("parse {kind} line {} in {}", idx + 1, path.display()))?;
        out.push(item);
    }
    Ok(out)
}

/// Optional JSONL override loader for `BenchRecord` entries exported by external datasets.
pub fn load_records_jsonl(path: &Path) -> Result<Vec<BenchRecord>> {
    load_jsonl(path, "record")
}

/// Optional JSONL override loader for `BenchQuery` entries exported by external datasets.
pub fn load_queries_jsonl(path: &Path) -> Result<Vec<BenchQuery>> {
    load_jsonl(path, "query")
}
