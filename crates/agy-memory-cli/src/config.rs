//! Runtime context and persistent configuration (`~/.agy-memory/config.json`).
//!
//! All paths derive from `HOME` (plus a few explicit env overrides) so tests can
//! run against an isolated temporary home without touching real user data.
//! Configuration precedence is strictly:
//! `env vars > ~/.agy-memory/config.json > compiled defaults`.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use codex_memory_core::storage::MemoryPaths;
use serde::{Deserialize, Serialize};

/// Env var overriding the memory workspace root (default `$HOME/.agy-memory`).
pub const ENV_MEMORY_HOME: &str = "AGY_MEMORY_HOME";
/// Env var overriding the Antigravity brain directories (`:`-separated).
pub const ENV_BRAIN_DIRS: &str = "AGY_MEMORY_BRAIN_DIRS";
/// Env var overriding the `engram` binary location.
pub const ENV_ENGRAM_BIN: &str = "AGY_MEMORY_ENGRAM_BIN";
/// Engram's own data-dir override (shared with the `engram` binary).
pub const ENV_ENGRAM_DATA_DIR: &str = "ENGRAM_DATA_DIR";
/// Env var enabling/disabling Plan B automatic background consolidation (`0`/`false`/`off` disables).
pub const ENV_AUTO_CONSOLIDATE: &str = "AGY_MEMORY_AUTO_CONSOLIDATE";
/// Env var overriding the backlog threshold for automatic consolidation (default `5`).
pub const ENV_AUTO_CONSOLIDATE_MIN_SESSIONS: &str = "AGY_MEMORY_AUTO_CONSOLIDATE_MIN_SESSIONS";
/// Env var overriding the max hours since last consolidation before triggering (default `24`).
pub const ENV_AUTO_CONSOLIDATE_MAX_HOURS: &str = "AGY_MEMORY_AUTO_CONSOLIDATE_MAX_HOURS";
/// Env var overriding the per-repo cooldown window in minutes (default `60`).
pub const ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES: &str = "AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES";
/// Env var overriding the minimum idle minutes before a session is eligible for extraction (default `10`).
pub const ENV_MIN_IDLE_MINUTES: &str = "AGY_MEMORY_MIN_IDLE_MINUTES";
/// Env var overriding the maximum Phase 1 failure retries before skipping a session (default `3`).
pub const ENV_MAX_FAIL_COUNT: &str = "AGY_MEMORY_MAX_FAIL_COUNT";
/// Env var overriding the automatic background consolidation model name.
pub const ENV_AUTO_MODEL: &str = "AGY_MEMORY_AUTO_MODEL";
/// Env var overriding the manual `/consolidate-memory` Phase 2 model name.
pub const ENV_MANUAL_MODEL: &str = "AGY_MEMORY_MANUAL_MODEL";
/// Env var overriding the Phase 1 extraction model name (Codex parity: Low effort).
pub const ENV_PHASE1_MODEL: &str = "AGY_MEMORY_PHASE1_MODEL";
/// Env var overriding the Phase 1 extraction backend (`native` | `gateway`).
pub const ENV_PHASE1_BACKEND: &str = "AGY_MEMORY_PHASE1_BACKEND";
/// Env var overriding the Phase 1 gateway base URL (e.g. `http://127.0.0.1:8241`).
pub const ENV_PHASE1_GATEWAY_URL: &str = "AGY_MEMORY_PHASE1_GATEWAY_URL";
/// Env var overriding the exact Phase 1 gateway model ID (no prefix/alias mapping).
pub const ENV_PHASE1_GATEWAY_MODEL: &str = "AGY_MEMORY_PHASE1_GATEWAY_MODEL";
/// Env var overriding the Phase 2 gateway model ID (empty falls back to `phase1.gateway_model`).
pub const ENV_PHASE2_GATEWAY_MODEL: &str = "AGY_MEMORY_PHASE2_GATEWAY_MODEL";
/// Env var overriding the Phase 2 gateway protocol (`openai_responses` | `anthropic_messages` | `openai_chat`; empty inherits `phase1.gateway_protocol`).
pub const ENV_PHASE2_GATEWAY_PROTOCOL: &str = "AGY_MEMORY_PHASE2_GATEWAY_PROTOCOL";
/// Env var overriding Phase 2 extended-thinking toggle (`1`/`true`/`on`/`yes` disables thinking).
pub const ENV_PHASE2_DISABLE_THINKING: &str = "AGY_MEMORY_PHASE2_DISABLE_THINKING";
/// Env var overriding Phase 2 reasoning effort (`low` | `medium` | `high`).
pub const ENV_PHASE2_REASONING_EFFORT: &str = "AGY_MEMORY_PHASE2_REASONING_EFFORT";
/// Env var overriding the Phase 1 gateway protocol (`anthropic_messages` | `openai_responses` | `openai_chat`).
pub const ENV_PHASE1_GATEWAY_PROTOCOL: &str = "AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL";
/// Env var specifying the name of the environment variable holding the gateway API key.
pub const ENV_PHASE1_GATEWAY_API_KEY_ENV: &str = "AGY_MEMORY_PHASE1_GATEWAY_API_KEY_ENV";
/// Env var overriding Phase 1 gateway parallel concurrency (`1..=8`).
pub const ENV_PHASE1_CONCURRENCY: &str = "AGY_MEMORY_PHASE1_CONCURRENCY";
/// Env var overriding the embedded MCP App HTML with a local file path (dev hot-reload).
pub const ENV_UI_HTML: &str = "AGY_MEMORY_UI_HTML";
/// Env var enabling/disabling background auto-update checks (`0`/`false`/`off` disables).
pub const ENV_AUTO_UPDATE: &str = "AGY_MEMORY_AUTO_UPDATE";
/// Env var overriding the update channel (`stable` | `beta`).
pub const ENV_UPDATE_CHANNEL: &str = "AGY_MEMORY_UPDATE_CHANNEL";
/// Env var overriding the GitHub repository slug used for self-updates.
pub const ENV_UPDATE_REPO: &str = "AGY_MEMORY_UPDATE_REPO";
/// Env var overriding Phase 1 max rendered transcript UTF-8 bytes per session.
pub const ENV_PHASE1_MAX_CHARS: &str = "AGY_MEMORY_PHASE1_MAX_CHARS";
/// Env vars enabling/disabling ongoing consolidation for external session sources.
pub const ENV_EXTERNAL_CLAUDE_ENABLED: &str = "AGY_MEMORY_EXTERNAL_CLAUDE_ENABLED";
pub const ENV_EXTERNAL_DSH_ENABLED: &str = "AGY_MEMORY_EXTERNAL_DSH_ENABLED";
pub const ENV_EXTERNAL_CODEX_ENABLED: &str = "AGY_MEMORY_EXTERNAL_CODEX_ENABLED";
pub const ENV_EXTERNAL_CODEX_INCLUDE_ARCHIVED: &str = "AGY_MEMORY_EXTERNAL_CODEX_INCLUDE_ARCHIVED";
pub const MAX_EXTERNAL_ROOTS_PER_SOURCE: usize = 16;

pub const CONFIG_FILENAME: &str = "config.json";
pub const CONFIG_TMP_FILENAME: &str = "config.json.tmp";
pub const CONFIG_VERSION: u32 = 1;

pub const DEFAULT_AUTO_CONSOLIDATE_ENABLED: bool = true;
pub const DEFAULT_AUTO_MODEL: &str = "Gemini Helium (Low)";
pub const DEFAULT_MANUAL_MODEL: &str = "Gemini Helium (Medium)";
pub const DEFAULT_PHASE1_MODEL: &str = "Gemini Helium (Low)";
pub const BACKEND_NATIVE: &str = "native";
pub const BACKEND_GATEWAY: &str = "gateway";
pub const PROTOCOL_ANTHROPIC_MESSAGES: &str = "anthropic_messages";
pub const PROTOCOL_OPENAI_RESPONSES: &str = "openai_responses";
pub const PROTOCOL_OPENAI_CHAT: &str = "openai_chat";
pub const DEFAULT_PHASE1_GATEWAY_URL: &str = "http://127.0.0.1:8241";
pub const DEFAULT_PHASE1_GATEWAY_PROTOCOL: &str = PROTOCOL_OPENAI_RESPONSES;
pub const DEFAULT_PHASE1_CONCURRENCY: usize = 6;
pub const MAX_PHASE1_CONCURRENCY: usize = 8;
pub const DEFAULT_PHASE1_DISABLE_THINKING: bool = true;
pub const DEFAULT_PHASE1_FALLBACK_TO_NATIVE: bool = true;
pub const DEFAULT_PHASE2_DISABLE_THINKING: bool = false;
pub const REASONING_EFFORT_LOW: &str = "low";
pub const REASONING_EFFORT_MEDIUM: &str = "medium";
pub const REASONING_EFFORT_HIGH: &str = "high";
pub const DEFAULT_PHASE2_REASONING_EFFORT: &str = REASONING_EFFORT_MEDIUM;
pub const DEFAULT_AUTO_CONSOLIDATE_MIN_SESSIONS: usize = 5;
pub const DEFAULT_AUTO_CONSOLIDATE_MAX_HOURS: u64 = 24;
pub const DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES: u64 = 60;
pub const MIN_AUTO_CONSOLIDATE_COOLDOWN_MINUTES: u64 = 1;
pub const MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES: u64 = 10_080;
pub const DEFAULT_MIN_IDLE_MINUTES: u64 = 10;
pub const MAX_MIN_IDLE_MINUTES: u64 = 10_080;
pub const DEFAULT_MAX_FAIL_COUNT: i64 = 3;
pub const MIN_MAX_FAIL_COUNT: i64 = 1;
pub const MAX_MAX_FAIL_COUNT: i64 = 100;
pub const DEFAULT_AUTO_UPDATE_ENABLED: bool = true;
pub const DEFAULT_UPDATE_CHANNEL: &str = "stable";
pub const DEFAULT_UPDATE_CHECK_INTERVAL_HOURS: u64 = 24;
pub const DEFAULT_UPDATE_REPO: &str = "sunstrikes/agy-memory";
/// Fits comfortably inside a single `read_file` window (46,080 bytes / 800 lines) with prompt framing.
pub const DEFAULT_PHASE1_MAX_CHARS: usize = 42_000;
/// Larger per-session UTF-8 byte budget used when Phase 1 runs directly against a gateway API (no `read_file` cap).
pub const DEFAULT_PHASE1_GATEWAY_MAX_BYTES: usize = 100_000;
/// Unfinished consolidation runs started within this window suppress auto-triggers.
pub const IN_FLIGHT_RUN_WINDOW_MINUTES: i64 = 30;

/// Default location of the Engram binary installed by the plugin.
pub const DEFAULT_ENGRAM_BIN: &str = "/usr/local/bin/engram";

/// Built-in model presets offered by the configuration UI (free-form custom strings also allowed).
pub const MODEL_PRESETS: &[&str] = &[
    "Gemini Helium (Low)",
    "Gemini Helium (Medium)",
    "Gemini Helium (High)",
    "Gemini Helium (XHigh)",
    "Gemini Hydrogen (Low)",
    "Gemini Hydrogen (Medium)",
    "Gemini Hydrogen (High)",
    "Gemini Carbon (Medium)",
    "Gemini Carbon (High)",
    "Gemini Neon (Medium)",
    "Gemini Neon (High)",
    "Gemini Neon (XHigh)",
    "inherit",
    "flash_lite",
    "flash",
    "pro",
];

fn default_config_version() -> u32 {
    CONFIG_VERSION
}
fn default_auto_enabled() -> bool {
    DEFAULT_AUTO_CONSOLIDATE_ENABLED
}
fn default_auto_model() -> String {
    DEFAULT_AUTO_MODEL.to_string()
}
fn default_manual_model() -> String {
    DEFAULT_MANUAL_MODEL.to_string()
}
fn default_min_sessions() -> usize {
    DEFAULT_AUTO_CONSOLIDATE_MIN_SESSIONS
}
fn default_max_hours() -> u64 {
    DEFAULT_AUTO_CONSOLIDATE_MAX_HOURS
}
fn default_cooldown_minutes() -> u64 {
    DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
}
fn default_min_idle_minutes() -> u64 {
    DEFAULT_MIN_IDLE_MINUTES
}
fn default_max_fail_count() -> i64 {
    DEFAULT_MAX_FAIL_COUNT
}
fn default_update_enabled() -> bool {
    DEFAULT_AUTO_UPDATE_ENABLED
}
fn default_update_channel() -> String {
    DEFAULT_UPDATE_CHANNEL.to_string()
}
fn default_update_interval_hours() -> u64 {
    DEFAULT_UPDATE_CHECK_INTERVAL_HOURS
}
fn default_phase1_backend() -> String {
    BACKEND_NATIVE.to_string()
}
fn default_phase1_model() -> String {
    DEFAULT_PHASE1_MODEL.to_string()
}
fn default_phase1_gateway_url() -> String {
    DEFAULT_PHASE1_GATEWAY_URL.to_string()
}
fn default_phase1_gateway_protocol() -> String {
    DEFAULT_PHASE1_GATEWAY_PROTOCOL.to_string()
}
fn default_phase1_disable_thinking() -> bool {
    DEFAULT_PHASE1_DISABLE_THINKING
}
fn default_phase1_concurrency() -> usize {
    DEFAULT_PHASE1_CONCURRENCY
}
fn default_phase1_fallback_to_native() -> bool {
    DEFAULT_PHASE1_FALLBACK_TO_NATIVE
}
fn default_phase2_disable_thinking() -> bool {
    DEFAULT_PHASE2_DISABLE_THINKING
}
fn default_phase2_reasoning_effort() -> String {
    DEFAULT_PHASE2_REASONING_EFFORT.to_string()
}

pub fn normalize_reasoning_effort(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some(REASONING_EFFORT_LOW),
        "medium" => Some(REASONING_EFFORT_MEDIUM),
        "high" => Some(REASONING_EFFORT_HIGH),
        _ => None,
    }
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

pub fn normalize_phase1_backend(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "native" | "gemini" | "subagent" => Some(BACKEND_NATIVE),
        "gateway" | "api" => Some(BACKEND_GATEWAY),
        _ => None,
    }
}

pub fn normalize_phase1_protocol(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "anthropic_messages" | "anthropic" | "messages" => Some(PROTOCOL_ANTHROPIC_MESSAGES),
        "openai_responses" | "open_ai_responses" | "responses" => Some(PROTOCOL_OPENAI_RESPONSES),
        "openai_chat" | "chat_completions" | "openai_chat_completions" | "openai" => Some(PROTOCOL_OPENAI_CHAT),
        _ => None,
    }
}

pub fn is_valid_env_var_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phase1ConfigData {
    /// `"native"` (Antigravity / Gemini stripped subagent) or `"gateway"` (direct gateway HTTP API).
    #[serde(default = "default_phase1_backend")]
    pub backend: String,
    /// Native Antigravity / Gemini model used in `"native"` mode (or fallback).
    #[serde(default = "default_phase1_model")]
    pub native_model: String,
    /// Gateway base URL (e.g. `http://127.0.0.1:8241`).
    #[serde(default = "default_phase1_gateway_url")]
    pub gateway_url: String,
    /// Exact verbatim model ID selected by the user from the gateway's `/v1/models` list.
    #[serde(default)]
    pub gateway_model: String,
    /// Wire protocol: `anthropic_messages` | `openai_responses` | `openai_chat`.
    #[serde(default = "default_phase1_gateway_protocol")]
    pub gateway_protocol: String,
    /// Optional env var name holding a gateway API key (empty for local no-auth gateways like `codex-mixin`).
    #[serde(default)]
    pub gateway_api_key_env: String,
    /// Disable extended thinking / use low reasoning effort for fast Phase 1 extraction.
    #[serde(default = "default_phase1_disable_thinking")]
    pub disable_thinking: bool,
    /// Max parallel requests for `consolidate run-phase1` (`1..=8`).
    #[serde(default = "default_phase1_concurrency")]
    pub concurrency: usize,
    /// When `true`, fall back to native stripped subagents if the gateway is unreachable.
    #[serde(default = "default_phase1_fallback_to_native")]
    pub fallback_to_native: bool,
}

impl Default for Phase1ConfigData {
    fn default() -> Self {
        Self {
            backend: BACKEND_NATIVE.to_string(),
            native_model: DEFAULT_PHASE1_MODEL.to_string(),
            gateway_url: DEFAULT_PHASE1_GATEWAY_URL.to_string(),
            gateway_model: String::new(),
            gateway_protocol: DEFAULT_PHASE1_GATEWAY_PROTOCOL.to_string(),
            gateway_api_key_env: String::new(),
            disable_thinking: DEFAULT_PHASE1_DISABLE_THINKING,
            concurrency: DEFAULT_PHASE1_CONCURRENCY,
            fallback_to_native: DEFAULT_PHASE1_FALLBACK_TO_NATIVE,
        }
    }
}

/// Phase 2 consolidation config (gateway model/protocol fallback and reasoning controls).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phase2ConfigData {
    /// Exact verbatim gateway model ID for Phase 2; empty falls back to `phase1.gateway_model`.
    #[serde(default)]
    pub gateway_model: String,
    /// Optional wire protocol override for Phase 2 (`openai_responses` | `anthropic_messages` | `openai_chat`); empty inherits `phase1.gateway_protocol`.
    #[serde(default)]
    pub gateway_protocol: String,
    /// Disable extended thinking for Phase 2 (default `false`; Codex parity: medium reasoning effort).
    #[serde(default = "default_phase2_disable_thinking")]
    pub disable_thinking: bool,
    /// Reasoning effort for Phase 2 (`"low"` | `"medium"` | `"high"`, default `"medium"`).
    #[serde(default = "default_phase2_reasoning_effort")]
    pub reasoning_effort: String,
}

impl Default for Phase2ConfigData {
    fn default() -> Self {
        Self {
            gateway_model: String::new(),
            gateway_protocol: String::new(),
            disable_thinking: DEFAULT_PHASE2_DISABLE_THINKING,
            reasoning_effort: DEFAULT_PHASE2_REASONING_EFFORT.to_string(),
        }
    }
}

pub fn normalize_update_channel(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stable" | "release" => Some("stable"),
        "beta" | "prerelease" | "pre" => Some("beta"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfigData {
    #[serde(default = "default_update_enabled")]
    pub auto_enabled: bool,
    #[serde(default = "default_update_channel")]
    pub channel: String,
    #[serde(default = "default_update_interval_hours")]
    pub check_interval_hours: u64,
}

impl Default for UpdateConfigData {
    fn default() -> Self {
        Self {
            auto_enabled: DEFAULT_AUTO_UPDATE_ENABLED,
            channel: DEFAULT_UPDATE_CHANNEL.to_string(),
            check_interval_hours: DEFAULT_UPDATE_CHECK_INTERVAL_HOURS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoConsolidateData {
    #[serde(default = "default_auto_enabled")]
    pub enabled: bool,
    #[serde(default = "default_auto_model")]
    pub model: String,
    #[serde(default = "default_min_sessions")]
    pub min_sessions: usize,
    #[serde(default = "default_max_hours")]
    pub max_hours: u64,
    #[serde(default = "default_cooldown_minutes")]
    pub cooldown_minutes: u64,
    #[serde(default = "default_min_idle_minutes")]
    pub min_idle_minutes: u64,
    #[serde(default = "default_max_fail_count")]
    pub max_fail_count: i64,
}

impl Default for AutoConsolidateData {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_AUTO_CONSOLIDATE_ENABLED,
            model: DEFAULT_AUTO_MODEL.to_string(),
            min_sessions: DEFAULT_AUTO_CONSOLIDATE_MIN_SESSIONS,
            max_hours: DEFAULT_AUTO_CONSOLIDATE_MAX_HOURS,
            cooldown_minutes: DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES,
            min_idle_minutes: DEFAULT_MIN_IDLE_MINUTES,
            max_fail_count: DEFAULT_MAX_FAIL_COUNT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualConsolidateData {
    #[serde(default = "default_manual_model")]
    pub model: String,
}

impl Default for ManualConsolidateData {
    fn default() -> Self {
        Self {
            model: DEFAULT_MANUAL_MODEL.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalSourceToggle {
    /// When `true`, ongoing `consolidate` / `SessionStart` backlog includes this source.
    #[serde(default)]
    pub enabled: bool,
    /// Optional custom root directories overriding the default discovery path(s).
    #[serde(default)]
    pub roots: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodexExternalSourceToggle {
    /// When `true`, ongoing `consolidate` / `SessionStart` backlog includes Codex sessions.
    #[serde(default)]
    pub enabled: bool,
    /// Optional custom root directories overriding `~/.codex/sessions`.
    #[serde(default)]
    pub roots: Vec<String>,
    /// Also include `~/.codex/archived_sessions/` when scanning Codex sessions.
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalSourcesConfigData {
    #[serde(default)]
    pub claude_code: ExternalSourceToggle,
    #[serde(default)]
    pub dsh: ExternalSourceToggle,
    #[serde(default)]
    pub codex: CodexExternalSourceToggle,
}

impl ExternalSourcesConfigData {
    pub fn is_enabled(&self, kind: crate::external_sessions::ExternalSourceKind) -> bool {
        match kind {
            crate::external_sessions::ExternalSourceKind::ClaudeCode => self.claude_code.enabled,
            crate::external_sessions::ExternalSourceKind::Dsh => self.dsh.enabled,
            crate::external_sessions::ExternalSourceKind::Codex => self.codex.enabled,
        }
    }

    pub fn enabled_sources(&self) -> Vec<crate::external_sessions::ExternalSourceKind> {
        crate::external_sessions::ExternalSourceKind::ALL
            .into_iter()
            .filter(|&k| self.is_enabled(k))
            .collect()
    }

    pub fn roots_for(&self, kind: crate::external_sessions::ExternalSourceKind) -> &[String] {
        match kind {
            crate::external_sessions::ExternalSourceKind::ClaudeCode => &self.claude_code.roots,
            crate::external_sessions::ExternalSourceKind::Dsh => &self.dsh.roots,
            crate::external_sessions::ExternalSourceKind::Codex => &self.codex.roots,
        }
    }
}

/// User-facing config structure shared between `~/.agy-memory/config.json` and the UI contract.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConfigData {
    #[serde(default)]
    pub auto_consolidate: AutoConsolidateData,
    #[serde(default)]
    pub manual_consolidate: ManualConsolidateData,
    #[serde(default)]
    pub phase1: Phase1ConfigData,
    #[serde(default)]
    pub phase2: Phase2ConfigData,
    #[serde(default)]
    pub update: UpdateConfigData,
    #[serde(default)]
    pub external_sources: ExternalSourcesConfigData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedConfigFile {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub auto_consolidate: AutoConsolidateData,
    #[serde(default)]
    pub manual_consolidate: ManualConsolidateData,
    #[serde(default)]
    pub phase1: Phase1ConfigData,
    #[serde(default)]
    pub phase2: Phase2ConfigData,
    #[serde(default)]
    pub update: UpdateConfigData,
    #[serde(default)]
    pub external_sources: ExternalSourcesConfigData,
}

impl From<&ConfigData> for PersistedConfigFile {
    fn from(data: &ConfigData) -> Self {
        Self {
            version: CONFIG_VERSION,
            auto_consolidate: data.auto_consolidate.clone(),
            manual_consolidate: data.manual_consolidate.clone(),
            phase1: data.phase1.clone(),
            phase2: data.phase2.clone(),
            update: data.update.clone(),
            external_sources: data.external_sources.clone(),
        }
    }
}

impl From<PersistedConfigFile> for ConfigData {
    fn from(file: PersistedConfigFile) -> Self {
        Self {
            auto_consolidate: file.auto_consolidate,
            manual_consolidate: file.manual_consolidate,
            phase1: file.phase1,
            phase2: file.phase2,
            update: file.update,
            external_sources: file.external_sources,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvOverride {
    pub env_var: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigState {
    /// Values persisted in `~/.agy-memory/config.json` (or defaults if absent/corrupt).
    pub config: ConfigData,
    /// Effective values after applying environment variable overrides.
    pub effective: ConfigData,
    /// Map of config field dot-paths to the active overriding env var and raw value.
    pub env_overrides: BTreeMap<String, EnvOverride>,
    /// Effective cooldown window (mirrors `effective.auto_consolidate.cooldown_minutes`).
    #[serde(skip)]
    pub cooldown_minutes: u64,
    pub config_path: String,
    pub model_presets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoConsolidateConfig {
    pub enabled: bool,
    pub model: String,
    pub min_sessions: usize,
    pub max_hours: u64,
    pub cooldown_minutes: u64,
    pub min_idle_minutes: u64,
    pub max_fail_count: i64,
}

impl Default for AutoConsolidateConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_AUTO_CONSOLIDATE_ENABLED,
            model: DEFAULT_AUTO_MODEL.to_string(),
            min_sessions: DEFAULT_AUTO_CONSOLIDATE_MIN_SESSIONS,
            max_hours: DEFAULT_AUTO_CONSOLIDATE_MAX_HOURS,
            cooldown_minutes: DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES,
            min_idle_minutes: DEFAULT_MIN_IDLE_MINUTES,
            max_fail_count: DEFAULT_MAX_FAIL_COUNT,
        }
    }
}

impl AutoConsolidateConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Some(raw) = non_empty_env(ENV_AUTO_CONSOLIDATE) {
            cfg.enabled = parse_auto_consolidate_enabled(&raw);
        }
        if let Some(raw) = non_empty_env(ENV_AUTO_MODEL) {
            cfg.model = raw.trim().to_string();
        }
        if let Some(raw) = non_empty_env(ENV_AUTO_CONSOLIDATE_MIN_SESSIONS)
            && let Ok(val) = raw.trim().parse::<usize>()
            && val >= 1
        {
            cfg.min_sessions = val;
        }
        if let Some(raw) = non_empty_env(ENV_AUTO_CONSOLIDATE_MAX_HOURS)
            && let Ok(val) = raw.trim().parse::<u64>()
        {
            cfg.max_hours = val;
        }
        if let Some(raw) = non_empty_env(ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES)
            && let Ok(val) = raw.trim().parse::<u64>()
            && val <= MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        {
            cfg.cooldown_minutes = val;
        }
        if let Some(raw) = non_empty_env(ENV_MIN_IDLE_MINUTES)
            && let Ok(val) = raw.trim().parse::<u64>()
            && val <= MAX_MIN_IDLE_MINUTES
        {
            cfg.min_idle_minutes = val;
        }
        if let Some(raw) = non_empty_env(ENV_MAX_FAIL_COUNT)
            && let Ok(val) = raw.trim().parse::<i64>()
            && (MIN_MAX_FAIL_COUNT..=MAX_MAX_FAIL_COUNT).contains(&val)
        {
            cfg.max_fail_count = val;
        }
        cfg
    }
}

pub fn parse_auto_consolidate_enabled(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off")
}

/// Sanitize loaded config fields so malformed/empty values fall back to defaults safely.
fn sanitize_loaded_config(mut data: ConfigData) -> ConfigData {
    let auto_model = data.auto_consolidate.model.trim().to_string();
    if auto_model.is_empty() || auto_model.chars().any(char::is_control) {
        data.auto_consolidate.model = DEFAULT_AUTO_MODEL.to_string();
    } else {
        data.auto_consolidate.model = auto_model;
    }
    if data.auto_consolidate.min_sessions < 1 {
        data.auto_consolidate.min_sessions = DEFAULT_AUTO_CONSOLIDATE_MIN_SESSIONS;
    }
    data.auto_consolidate.cooldown_minutes =
        if data.auto_consolidate.cooldown_minutes < MIN_AUTO_CONSOLIDATE_COOLDOWN_MINUTES {
            DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        } else {
            data.auto_consolidate
                .cooldown_minutes
                .min(MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES)
        };
    data.auto_consolidate.min_idle_minutes =
        data.auto_consolidate.min_idle_minutes.min(MAX_MIN_IDLE_MINUTES);
    data.auto_consolidate.max_fail_count =
        if data.auto_consolidate.max_fail_count < MIN_MAX_FAIL_COUNT {
            DEFAULT_MAX_FAIL_COUNT
        } else {
            data.auto_consolidate.max_fail_count.min(MAX_MAX_FAIL_COUNT)
        };
    let manual_model = data.manual_consolidate.model.trim().to_string();
    if manual_model.is_empty() || manual_model.chars().any(char::is_control) {
        data.manual_consolidate.model = DEFAULT_MANUAL_MODEL.to_string();
    } else {
        data.manual_consolidate.model = manual_model;
    }
    data.phase1.backend = normalize_phase1_backend(&data.phase1.backend)
        .unwrap_or(BACKEND_NATIVE)
        .to_string();
    let p1_native = data.phase1.native_model.trim().to_string();
    if p1_native.is_empty() || p1_native.chars().any(char::is_control) {
        data.phase1.native_model = DEFAULT_PHASE1_MODEL.to_string();
    } else {
        data.phase1.native_model = p1_native;
    }
    let gw_url = data.phase1.gateway_url.trim().to_string();
    if gw_url.is_empty() || gw_url.chars().any(char::is_control) {
        data.phase1.gateway_url = DEFAULT_PHASE1_GATEWAY_URL.to_string();
    } else {
        data.phase1.gateway_url = gw_url;
    }
    data.phase1.gateway_model = if data.phase1.gateway_model.chars().any(char::is_control) {
        String::new()
    } else {
        data.phase1.gateway_model.trim().to_string()
    };
    data.phase1.gateway_protocol = normalize_phase1_protocol(&data.phase1.gateway_protocol)
        .unwrap_or(DEFAULT_PHASE1_GATEWAY_PROTOCOL)
        .to_string();
    let key_env = data.phase1.gateway_api_key_env.trim().to_string();
    data.phase1.gateway_api_key_env = if key_env.is_empty() || is_valid_env_var_name(&key_env) {
        key_env
    } else {
        String::new()
    };
    data.phase1.concurrency = data.phase1.concurrency.clamp(1, MAX_PHASE1_CONCURRENCY);
    data.phase2.gateway_model = if data.phase2.gateway_model.chars().any(char::is_control) {
        String::new()
    } else {
        data.phase2.gateway_model.trim().to_string()
    };
    data.phase2.gateway_protocol = if data.phase2.gateway_protocol.trim().is_empty() {
        String::new()
    } else {
        normalize_phase1_protocol(&data.phase2.gateway_protocol)
            .map(ToString::to_string)
            .unwrap_or_default()
    };
    data.phase2.reasoning_effort = normalize_reasoning_effort(&data.phase2.reasoning_effort)
        .unwrap_or(DEFAULT_PHASE2_REASONING_EFFORT)
        .to_string();
    data.update.channel = normalize_update_channel(&data.update.channel)
        .unwrap_or(DEFAULT_UPDATE_CHANNEL)
        .to_string();
    if data.update.check_interval_hours < 1 {
        data.update.check_interval_hours = DEFAULT_UPDATE_CHECK_INTERVAL_HOURS;
    }
    let clean_roots = |roots: Vec<String>| -> Vec<String> {
        roots
            .into_iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty() && r.len() <= 1024 && !r.chars().any(char::is_control))
            .take(MAX_EXTERNAL_ROOTS_PER_SOURCE)
            .collect()
    };
    data.external_sources.claude_code.roots = clean_roots(data.external_sources.claude_code.roots);
    data.external_sources.dsh.roots = clean_roots(data.external_sources.dsh.roots);
    data.external_sources.codex.roots = clean_roots(data.external_sources.codex.roots);
    data
}

fn validate_external_roots(label: &str, roots: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in roots {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
            bail!("{label} contains an invalid path (must be <= 1024 chars without control characters)");
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    if out.len() > MAX_EXTERNAL_ROOTS_PER_SOURCE {
        bail!("{label} accepts at most {MAX_EXTERNAL_ROOTS_PER_SOURCE} paths");
    }
    Ok(out)
}

/// Strictly validate user-supplied config before writing `config.json`.
pub fn validate_config_data(data: &ConfigData) -> Result<ConfigData> {
    let auto_model = data.auto_consolidate.model.trim();
    if auto_model.is_empty() || auto_model.len() > 200 || auto_model.chars().any(char::is_control) {
        bail!("auto_consolidate.model must be a non-empty single-line string (<= 200 chars)");
    }
    let manual_model = data.manual_consolidate.model.trim();
    if manual_model.is_empty() || manual_model.len() > 200 || manual_model.chars().any(char::is_control) {
        bail!("manual_consolidate.model must be a non-empty single-line string (<= 200 chars)");
    }
    if data.auto_consolidate.min_sessions < 1 {
        bail!("auto_consolidate.min_sessions must be >= 1");
    }
    if !(MIN_AUTO_CONSOLIDATE_COOLDOWN_MINUTES..=MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES)
        .contains(&data.auto_consolidate.cooldown_minutes)
    {
        bail!(
            "auto_consolidate.cooldown_minutes must be between {MIN_AUTO_CONSOLIDATE_COOLDOWN_MINUTES} and {MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES}"
        );
    }
    if data.auto_consolidate.min_idle_minutes > MAX_MIN_IDLE_MINUTES {
        bail!("auto_consolidate.min_idle_minutes must be <= {MAX_MIN_IDLE_MINUTES}");
    }
    if !(MIN_MAX_FAIL_COUNT..=MAX_MAX_FAIL_COUNT).contains(&data.auto_consolidate.max_fail_count) {
        bail!(
            "auto_consolidate.max_fail_count must be between {MIN_MAX_FAIL_COUNT} and {MAX_MAX_FAIL_COUNT}"
        );
    }
    let Some(backend) = normalize_phase1_backend(&data.phase1.backend) else {
        bail!("phase1.backend must be `native` or `gateway`");
    };
    let native_model = data.phase1.native_model.trim();
    if native_model.is_empty() || native_model.len() > 200 || native_model.chars().any(char::is_control) {
        bail!("phase1.native_model must be a non-empty single-line string (<= 200 chars)");
    }
    let Some(gateway_protocol) = normalize_phase1_protocol(&data.phase1.gateway_protocol) else {
        bail!("phase1.gateway_protocol must be `anthropic_messages`, `openai_responses`, or `openai_chat`");
    };
    let gateway_url = data.phase1.gateway_url.trim();
    let gateway_model = data.phase1.gateway_model.trim();
    if gateway_model.len() > 200 || gateway_model.chars().any(char::is_control) {
        bail!("phase1.gateway_model must be a single-line string (<= 200 chars)");
    }
    if !gateway_url.is_empty()
        && ((!gateway_url.starts_with("http://") && !gateway_url.starts_with("https://"))
            || gateway_url.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        bail!("phase1.gateway_url must be a valid http:// or https:// URL without spaces");
    }
    if backend == BACKEND_GATEWAY {
        if gateway_url.is_empty() {
            bail!("phase1.gateway_url is required when phase1.backend is `gateway`");
        }
        if gateway_model.is_empty() {
            bail!("phase1.gateway_model is required when phase1.backend is `gateway` (connect to gateway and select a model)");
        }
    }
    let gateway_api_key_env = data.phase1.gateway_api_key_env.trim();
    if !gateway_api_key_env.is_empty() && !is_valid_env_var_name(gateway_api_key_env) {
        bail!("phase1.gateway_api_key_env must be an environment variable name (e.g. DEEPSEEK_API_KEY), not a raw secret key");
    }
    if data.phase1.concurrency < 1 || data.phase1.concurrency > MAX_PHASE1_CONCURRENCY {
        bail!("phase1.concurrency must be between 1 and {MAX_PHASE1_CONCURRENCY}");
    }
    let phase2_gateway_model = data.phase2.gateway_model.trim();
    if phase2_gateway_model.len() > 200 || phase2_gateway_model.chars().any(char::is_control) {
        bail!("phase2.gateway_model must be a single-line string (<= 200 chars)");
    }
    let phase2_gateway_protocol = if data.phase2.gateway_protocol.trim().is_empty() {
        String::new()
    } else {
        let Some(proto) = normalize_phase1_protocol(&data.phase2.gateway_protocol) else {
            bail!(
                "phase2.gateway_protocol must be empty or one of `openai_responses`, `anthropic_messages`, `openai_chat`"
            );
        };
        proto.to_string()
    };
    let Some(phase2_reasoning_effort) = normalize_reasoning_effort(&data.phase2.reasoning_effort)
    else {
        bail!("phase2.reasoning_effort must be `low`, `medium`, or `high`");
    };
    let Some(channel) = normalize_update_channel(&data.update.channel) else {
        bail!("update.channel must be `stable` or `beta`");
    };
    if data.update.check_interval_hours < 1 {
        bail!("update.check_interval_hours must be >= 1");
    }
    let claude_roots = validate_external_roots(
        "external_sources.claude_code.roots",
        &data.external_sources.claude_code.roots,
    )?;
    let dsh_roots = validate_external_roots(
        "external_sources.dsh.roots",
        &data.external_sources.dsh.roots,
    )?;
    let codex_roots = validate_external_roots(
        "external_sources.codex.roots",
        &data.external_sources.codex.roots,
    )?;
    Ok(ConfigData {
        auto_consolidate: AutoConsolidateData {
            enabled: data.auto_consolidate.enabled,
            model: auto_model.to_string(),
            min_sessions: data.auto_consolidate.min_sessions,
            max_hours: data.auto_consolidate.max_hours,
            cooldown_minutes: data.auto_consolidate.cooldown_minutes,
            min_idle_minutes: data.auto_consolidate.min_idle_minutes,
            max_fail_count: data.auto_consolidate.max_fail_count,
        },
        manual_consolidate: ManualConsolidateData {
            model: manual_model.to_string(),
        },
        phase1: Phase1ConfigData {
            backend: backend.to_string(),
            native_model: native_model.to_string(),
            gateway_url: if gateway_url.is_empty() {
                DEFAULT_PHASE1_GATEWAY_URL.to_string()
            } else {
                gateway_url.to_string()
            },
            gateway_model: gateway_model.to_string(),
            gateway_protocol: gateway_protocol.to_string(),
            gateway_api_key_env: gateway_api_key_env.to_string(),
            disable_thinking: data.phase1.disable_thinking,
            concurrency: data.phase1.concurrency,
            fallback_to_native: data.phase1.fallback_to_native,
        },
        phase2: Phase2ConfigData {
            gateway_model: phase2_gateway_model.to_string(),
            gateway_protocol: phase2_gateway_protocol,
            disable_thinking: data.phase2.disable_thinking,
            reasoning_effort: phase2_reasoning_effort.to_string(),
        },
        update: UpdateConfigData {
            auto_enabled: data.update.auto_enabled,
            channel: channel.to_string(),
            check_interval_hours: data.update.check_interval_hours,
        },
        external_sources: ExternalSourcesConfigData {
            claude_code: ExternalSourceToggle {
                enabled: data.external_sources.claude_code.enabled,
                roots: claude_roots,
            },
            dsh: ExternalSourceToggle {
                enabled: data.external_sources.dsh.enabled,
                roots: dsh_roots,
            },
            codex: CodexExternalSourceToggle {
                enabled: data.external_sources.codex.enabled,
                roots: codex_roots,
                include_archived: data.external_sources.codex.include_archived,
            },
        },
    })
}

/// Load `~/.agy-memory/config.json` with graceful fallback to defaults if missing or corrupt.
pub fn load_file_config(config_path: &Path) -> ConfigData {
    let raw = match fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ConfigData::default(),
        Err(err) => {
            eprintln!("agy-memory: failed to read {}: {err}; falling back to defaults", config_path.display());
            return ConfigData::default();
        }
    };
    match serde_json::from_str::<PersistedConfigFile>(&raw) {
        Ok(file) => sanitize_loaded_config(file.into()),
        Err(err) => {
            eprintln!("agy-memory: corrupt {}: {err}; falling back to defaults", config_path.display());
            ConfigData::default()
        }
    }
}

/// Resolve file config + env overrides using a custom env lookup (testable without mutating global env).
pub fn load_config_state_with_env<F>(config_path: &Path, mut env_get: F) -> ConfigState
where
    F: FnMut(&str) -> Option<String>,
{
    let file_cfg = load_file_config(config_path);
    let mut effective = file_cfg.clone();
    let mut env_overrides = BTreeMap::new();
    let mut cooldown_minutes = file_cfg.auto_consolidate.cooldown_minutes;

    if let Some(raw) = env_get(ENV_AUTO_CONSOLIDATE) {
        effective.auto_consolidate.enabled = parse_auto_consolidate_enabled(&raw);
        env_overrides.insert(
            "auto_consolidate.enabled".to_string(),
            EnvOverride { env_var: ENV_AUTO_CONSOLIDATE.to_string(), value: raw },
        );
    }
    if let Some(raw) = env_get(ENV_AUTO_MODEL) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            effective.auto_consolidate.model = trimmed.clone();
            env_overrides.insert(
                "auto_consolidate.model".to_string(),
                EnvOverride { env_var: ENV_AUTO_MODEL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_AUTO_CONSOLIDATE_MIN_SESSIONS)
        && let Ok(val) = raw.trim().parse::<usize>()
        && val >= 1
    {
        effective.auto_consolidate.min_sessions = val;
        env_overrides.insert(
            "auto_consolidate.min_sessions".to_string(),
            EnvOverride { env_var: ENV_AUTO_CONSOLIDATE_MIN_SESSIONS.to_string(), value: raw.trim().to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_AUTO_CONSOLIDATE_MAX_HOURS)
        && let Ok(val) = raw.trim().parse::<u64>()
    {
        effective.auto_consolidate.max_hours = val;
        env_overrides.insert(
            "auto_consolidate.max_hours".to_string(),
            EnvOverride { env_var: ENV_AUTO_CONSOLIDATE_MAX_HOURS.to_string(), value: raw.trim().to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES)
        && let Ok(val) = raw.trim().parse::<u64>()
        && val <= MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
    {
        // Allow 0 via env override to disable cooldown at runtime (used by e2e tests);
        // persisted config.json remains bounded to 1..=10_080.
        effective.auto_consolidate.cooldown_minutes = val;
        cooldown_minutes = val;
        env_overrides.insert(
            "auto_consolidate.cooldown_minutes".to_string(),
            EnvOverride {
                env_var: ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES.to_string(),
                value: val.to_string(),
            },
        );
    }
    if let Some(raw) = env_get(ENV_MIN_IDLE_MINUTES)
        && let Ok(val) = raw.trim().parse::<u64>()
        && val <= MAX_MIN_IDLE_MINUTES
    {
        effective.auto_consolidate.min_idle_minutes = val;
        env_overrides.insert(
            "auto_consolidate.min_idle_minutes".to_string(),
            EnvOverride {
                env_var: ENV_MIN_IDLE_MINUTES.to_string(),
                value: val.to_string(),
            },
        );
    }
    if let Some(raw) = env_get(ENV_MAX_FAIL_COUNT)
        && let Ok(val) = raw.trim().parse::<i64>()
        && (MIN_MAX_FAIL_COUNT..=MAX_MAX_FAIL_COUNT).contains(&val)
    {
        effective.auto_consolidate.max_fail_count = val;
        env_overrides.insert(
            "auto_consolidate.max_fail_count".to_string(),
            EnvOverride {
                env_var: ENV_MAX_FAIL_COUNT.to_string(),
                value: val.to_string(),
            },
        );
    }
    if let Some(raw) = env_get(ENV_MANUAL_MODEL) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            effective.manual_consolidate.model = trimmed.clone();
            env_overrides.insert(
                "manual_consolidate.model".to_string(),
                EnvOverride { env_var: ENV_MANUAL_MODEL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE1_BACKEND)
        && let Some(backend) = normalize_phase1_backend(&raw)
    {
        effective.phase1.backend = backend.to_string();
        env_overrides.insert(
            "phase1.backend".to_string(),
            EnvOverride { env_var: ENV_PHASE1_BACKEND.to_string(), value: backend.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_PHASE1_MODEL) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            effective.phase1.native_model = trimmed.clone();
            env_overrides.insert(
                "phase1.native_model".to_string(),
                EnvOverride { env_var: ENV_PHASE1_MODEL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE1_GATEWAY_URL) {
        let trimmed = raw.trim().to_string();
        if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            effective.phase1.gateway_url = trimmed.clone();
            env_overrides.insert(
                "phase1.gateway_url".to_string(),
                EnvOverride { env_var: ENV_PHASE1_GATEWAY_URL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE1_GATEWAY_MODEL) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            effective.phase1.gateway_model = trimmed.clone();
            env_overrides.insert(
                "phase1.gateway_model".to_string(),
                EnvOverride { env_var: ENV_PHASE1_GATEWAY_MODEL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE1_GATEWAY_PROTOCOL)
        && let Some(proto) = normalize_phase1_protocol(&raw)
    {
        effective.phase1.gateway_protocol = proto.to_string();
        env_overrides.insert(
            "phase1.gateway_protocol".to_string(),
            EnvOverride { env_var: ENV_PHASE1_GATEWAY_PROTOCOL.to_string(), value: proto.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_PHASE1_GATEWAY_API_KEY_ENV) {
        let trimmed = raw.trim().to_string();
        if is_valid_env_var_name(&trimmed) {
            effective.phase1.gateway_api_key_env = trimmed.clone();
            env_overrides.insert(
                "phase1.gateway_api_key_env".to_string(),
                EnvOverride { env_var: ENV_PHASE1_GATEWAY_API_KEY_ENV.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE1_CONCURRENCY)
        && let Ok(val) = raw.trim().parse::<usize>()
        && (1..=MAX_PHASE1_CONCURRENCY).contains(&val)
    {
        effective.phase1.concurrency = val;
        env_overrides.insert(
            "phase1.concurrency".to_string(),
            EnvOverride { env_var: ENV_PHASE1_CONCURRENCY.to_string(), value: val.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_PHASE2_GATEWAY_MODEL) {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() && trimmed.len() <= 200 && !trimmed.chars().any(char::is_control) {
            effective.phase2.gateway_model = trimmed.clone();
            env_overrides.insert(
                "phase2.gateway_model".to_string(),
                EnvOverride { env_var: ENV_PHASE2_GATEWAY_MODEL.to_string(), value: trimmed },
            );
        }
    }
    if let Some(raw) = env_get(ENV_PHASE2_GATEWAY_PROTOCOL)
        && let Some(proto) = normalize_phase1_protocol(&raw)
    {
        effective.phase2.gateway_protocol = proto.to_string();
        env_overrides.insert(
            "phase2.gateway_protocol".to_string(),
            EnvOverride { env_var: ENV_PHASE2_GATEWAY_PROTOCOL.to_string(), value: proto.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_PHASE2_DISABLE_THINKING)
        && let Some(val) = parse_bool_flag(&raw)
    {
        effective.phase2.disable_thinking = val;
        env_overrides.insert(
            "phase2.disable_thinking".to_string(),
            EnvOverride {
                env_var: ENV_PHASE2_DISABLE_THINKING.to_string(),
                value: val.to_string(),
            },
        );
    }
    if let Some(raw) = env_get(ENV_PHASE2_REASONING_EFFORT)
        && let Some(effort) = normalize_reasoning_effort(&raw)
    {
        effective.phase2.reasoning_effort = effort.to_string();
        env_overrides.insert(
            "phase2.reasoning_effort".to_string(),
            EnvOverride {
                env_var: ENV_PHASE2_REASONING_EFFORT.to_string(),
                value: effort.to_string(),
            },
        );
    }
    if let Some(raw) = env_get(ENV_AUTO_UPDATE) {
        effective.update.auto_enabled = parse_auto_consolidate_enabled(&raw);
        env_overrides.insert(
            "update.auto_enabled".to_string(),
            EnvOverride { env_var: ENV_AUTO_UPDATE.to_string(), value: raw },
        );
    }
    if let Some(raw) = env_get(ENV_UPDATE_CHANNEL)
        && let Some(chan) = normalize_update_channel(&raw)
    {
        effective.update.channel = chan.to_string();
        env_overrides.insert(
            "update.channel".to_string(),
            EnvOverride { env_var: ENV_UPDATE_CHANNEL.to_string(), value: chan.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_EXTERNAL_CLAUDE_ENABLED)
        && let Some(val) = parse_bool_flag(&raw)
    {
        effective.external_sources.claude_code.enabled = val;
        env_overrides.insert(
            "external_sources.claude_code.enabled".to_string(),
            EnvOverride { env_var: ENV_EXTERNAL_CLAUDE_ENABLED.to_string(), value: val.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_EXTERNAL_DSH_ENABLED)
        && let Some(val) = parse_bool_flag(&raw)
    {
        effective.external_sources.dsh.enabled = val;
        env_overrides.insert(
            "external_sources.dsh.enabled".to_string(),
            EnvOverride { env_var: ENV_EXTERNAL_DSH_ENABLED.to_string(), value: val.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_EXTERNAL_CODEX_ENABLED)
        && let Some(val) = parse_bool_flag(&raw)
    {
        effective.external_sources.codex.enabled = val;
        env_overrides.insert(
            "external_sources.codex.enabled".to_string(),
            EnvOverride { env_var: ENV_EXTERNAL_CODEX_ENABLED.to_string(), value: val.to_string() },
        );
    }
    if let Some(raw) = env_get(ENV_EXTERNAL_CODEX_INCLUDE_ARCHIVED)
        && let Some(val) = parse_bool_flag(&raw)
    {
        effective.external_sources.codex.include_archived = val;
        env_overrides.insert(
            "external_sources.codex.include_archived".to_string(),
            EnvOverride {
                env_var: ENV_EXTERNAL_CODEX_INCLUDE_ARCHIVED.to_string(),
                value: val.to_string(),
            },
        );
    }

    ConfigState {
        config: file_cfg,
        effective,
        env_overrides,
        cooldown_minutes,
        config_path: config_path.display().to_string(),
        model_presets: MODEL_PRESETS.iter().map(|s| (*s).to_string()).collect(),
    }
}

/// Resolve file config + process environment overrides.
pub fn load_config_state(config_path: &Path) -> ConfigState {
    load_config_state_with_env(config_path, non_empty_env)
}

/// Ensure `<memory_root>/.gitignore` ignores local config, update state, and lock files
/// so runtime state never pollutes memory handbook git commits.
pub fn ensure_config_gitignored(memory_root: &Path) -> Result<()> {
    codex_memory_core::workspace::ensure_default_gitignore(memory_root)
        .with_context(|| format!("update {}/.gitignore", memory_root.display()))
}

/// Validate and atomically write `<memory_root>/config.json` (`config.json.tmp` -> `rename`).
pub fn save_config_data(memory_root: &Path, data: &ConfigData) -> Result<ConfigData> {
    let validated = validate_config_data(data)?;
    fs::create_dir_all(memory_root).with_context(|| format!("create {}", memory_root.display()))?;
    ensure_config_gitignored(memory_root)?;

    let target = memory_root.join(CONFIG_FILENAME);
    let tmp = memory_root.join(CONFIG_TMP_FILENAME);
    let persisted = PersistedConfigFile::from(&validated);
    let mut payload = serde_json::to_string_pretty(&persisted)?;
    payload.push('\n');

    {
        let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(payload.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all().with_context(|| format!("sync {}", tmp.display()))?;
    }
    fs::rename(&tmp, &target).with_context(|| format!("rename {} -> {}", tmp.display(), target.display()))?;
    Ok(validated)
}

#[derive(Debug, Clone)]
pub struct Ctx {
    pub home: PathBuf,
    /// `~/.agy-memory`
    pub memory_root: PathBuf,
    /// Antigravity `<appDataDir>/brain` directories to scan for transcripts.
    pub brain_dirs: Vec<PathBuf>,
    /// Engram data dir (contains `engram.db`).
    pub engram_data_dir: PathBuf,
    /// Explicit Engram binary override (`None` = auto-detect).
    pub engram_bin_override: Option<PathBuf>,
    /// Automatic threshold-triggered background consolidation knobs.
    pub auto_consolidate: AutoConsolidateConfig,
    /// Effective model used for manual `/consolidate-memory` Phase 2 consolidation.
    pub manual_model: String,
    /// Effective model used for native Phase 1 extraction (mirrors `phase1.native_model`).
    pub phase1_model: String,
    /// Effective Phase 1 extraction backend config (`native` vs `gateway`).
    pub phase1: Phase1ConfigData,
    /// Effective Phase 2 consolidation config (gateway model fallback and reasoning controls).
    pub phase2: Phase2ConfigData,
    /// Auto-update preferences.
    pub auto_update: UpdateConfigData,
    /// Ongoing external session source toggles and root overrides.
    pub external_sources: ExternalSourcesConfigData,
    /// Whether external-source env vars (`CLAUDE_CONFIG_DIR`/`DSH_HOME`/`CODEX_HOME`) should be read.
    /// `true` in live runtime (`from_env`), `false` in isolated tests (`for_home`).
    pub use_external_env: bool,
    /// GitHub repo slug (`owner/repo`) for self-updates.
    pub update_repo: String,
    /// Max rendered transcript UTF-8 bytes per Phase 1 session (native mode default, or env override).
    pub phase1_max_chars: usize,
    /// Whether `AGY_MEMORY_PHASE1_MAX_CHARS` was explicitly set by the caller.
    pub phase1_max_chars_explicit: bool,
    pub now: DateTime<Utc>,
    live_clock_started: Option<std::time::Instant>,
}

impl Ctx {
    /// Build the context from the process environment and `~/.agy-memory/config.json`.
    pub fn from_env() -> Ctx {
        let home = env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/root"));
        let mut ctx = Ctx::for_home(&home);
        // Enable live wall-clock progression in real CLI/server runtime (tests using `for_home` keep deterministic `now`).
        ctx.live_clock_started = Some(std::time::Instant::now());
        ctx.use_external_env = true;
        // Enable auto-update by default in real runtime; `for_home` defaults to off so unit tests stay offline.
        ctx.auto_update.auto_enabled = DEFAULT_AUTO_UPDATE_ENABLED;
        if let Some(root) = non_empty_env(ENV_MEMORY_HOME) {
            ctx.memory_root = expand_tilde(&root, &home);
        }
        if let Some(dirs) = non_empty_env(ENV_BRAIN_DIRS) {
            ctx.brain_dirs = dirs
                .split(':')
                .filter(|s| !s.trim().is_empty())
                .map(|s| expand_tilde(s.trim(), &home))
                .collect();
        }
        if let Some(dir) = non_empty_env(ENV_ENGRAM_DATA_DIR) {
            ctx.engram_data_dir = expand_tilde(&dir, &home);
        }
        if let Some(bin) = non_empty_env(ENV_ENGRAM_BIN) {
            ctx.engram_bin_override = Some(expand_tilde(&bin, &home));
        }
        if let Some(repo) = non_empty_env(ENV_UPDATE_REPO) {
            ctx.update_repo = repo.trim().to_string();
        }
        if let Some(raw) = non_empty_env(ENV_PHASE1_MAX_CHARS)
            && let Ok(val) = raw.trim().parse::<usize>()
            && val >= 2_000
        {
            ctx.phase1_max_chars = val;
            ctx.phase1_max_chars_explicit = true;
        }
        let cfg_state = load_config_state(&ctx.config_path());
        ctx.apply_config_state(&cfg_state);
        ctx
    }

    /// Context rooted at an explicit home directory (used by tests; reads `config.json` if present, no env vars).
    pub fn for_home(home: &Path) -> Ctx {
        let memory_root = home.join(".agy-memory");
        let cfg_path = memory_root.join(CONFIG_FILENAME);
        let cfg_exists = cfg_path.is_file();
        let cfg_state = load_config_state_with_env(&cfg_path, |_| None);
        let mut ctx = Ctx {
            home: home.to_path_buf(),
            memory_root,
            brain_dirs: vec![
                home.join(".gemini").join("antigravity").join("brain"),
                home.join(".gemini").join("antigravity-cli").join("brain"),
            ],
            engram_data_dir: home.join(".engram"),
            engram_bin_override: None,
            auto_consolidate: AutoConsolidateConfig::default(),
            manual_model: DEFAULT_MANUAL_MODEL.to_string(),
            phase1_model: DEFAULT_PHASE1_MODEL.to_string(),
            phase1: Phase1ConfigData::default(),
            phase2: Phase2ConfigData::default(),
            auto_update: UpdateConfigData {
                auto_enabled: false,
                ..UpdateConfigData::default()
            },
            external_sources: ExternalSourcesConfigData::default(),
            use_external_env: false,
            update_repo: DEFAULT_UPDATE_REPO.to_string(),
            phase1_max_chars: DEFAULT_PHASE1_MAX_CHARS,
            phase1_max_chars_explicit: false,
            now: Utc::now(),
            live_clock_started: None,
        };
        ctx.apply_config_state(&cfg_state);
        if !cfg_exists {
            ctx.auto_update.auto_enabled = false;
        }
        ctx
    }

    /// Returns the current wall-clock UTC timestamp in live runtime (`from_env`), or the
    /// pinned deterministic `self.now` in tests (`for_home`).
    pub fn current_time(&self) -> DateTime<Utc> {
        match self.live_clock_started {
            Some(started) => self.now + chrono::Duration::from_std(started.elapsed()).unwrap_or_default(),
            None => self.now,
        }
    }

    /// Resets `self.now` to `Utc::now()` and restarts the live monotonic clock anchor (used per RPC in `mcp-ui`).
    pub fn refresh_now(&mut self) {
        self.now = Utc::now();
        if self.live_clock_started.is_some() {
            self.live_clock_started = Some(std::time::Instant::now());
        }
    }

    fn apply_config_state(&mut self, state: &ConfigState) {
        self.auto_consolidate = AutoConsolidateConfig {
            enabled: state.effective.auto_consolidate.enabled,
            model: state.effective.auto_consolidate.model.clone(),
            min_sessions: state.effective.auto_consolidate.min_sessions,
            max_hours: state.effective.auto_consolidate.max_hours,
            cooldown_minutes: state.cooldown_minutes,
            min_idle_minutes: state.effective.auto_consolidate.min_idle_minutes,
            max_fail_count: state.effective.auto_consolidate.max_fail_count,
        };
        self.manual_model = state.effective.manual_consolidate.model.clone();
        self.phase1 = state.effective.phase1.clone();
        self.phase1_model = state.effective.phase1.native_model.clone();
        self.phase2 = state.effective.phase2.clone();
        self.auto_update = state.effective.update.clone();
        self.external_sources = state.effective.external_sources.clone();
    }

    /// Resolve effective filesystem roots for an external session source.
    pub fn external_source_roots(
        &self,
        kind: crate::external_sessions::ExternalSourceKind,
        include_archived_override: Option<bool>,
    ) -> Vec<PathBuf> {
        let include_archived = match kind {
            crate::external_sessions::ExternalSourceKind::Codex => {
                include_archived_override.unwrap_or(self.external_sources.codex.include_archived)
            }
            _ => false,
        };
        crate::external_sessions::resolve_source_roots(
            kind,
            &self.home,
            self.external_sources.roots_for(kind),
            include_archived,
            self.use_external_env,
        )
    }

    /// Minimum session idle duration in seconds before extraction eligibility (default `600.0`).
    pub fn min_idle_secs(&self) -> f64 {
        (self.auto_consolidate.min_idle_minutes as f64) * 60.0
    }

    /// Maximum Phase 1 failure count before a failed session is skipped (default `3`).
    pub fn max_fail_count(&self) -> i64 {
        self.auto_consolidate.max_fail_count
    }

    /// Effective Phase 2 gateway wire protocol: uses `phase2.gateway_protocol` when set,
    /// otherwise inherits `phase1.gateway_protocol` (default `openai_responses`).
    pub fn effective_phase2_gateway_protocol(&self) -> &str {
        let p2 = self.phase2.gateway_protocol.trim();
        if !p2.is_empty() {
            return p2;
        }
        let p1 = self.phase1.gateway_protocol.trim();
        if !p1.is_empty() {
            p1
        } else {
            DEFAULT_PHASE1_GATEWAY_PROTOCOL
        }
    }

    /// Effective per-session UTF-8 byte ceiling for Phase 1 staging:
    /// respects explicit `AGY_MEMORY_PHASE1_MAX_CHARS`, otherwise uses 100 KB in
    /// direct gateway mode (no `read_file` limit) and 42 KB in native subagent mode.
    pub fn effective_phase1_max_bytes(&self) -> usize {
        if self.phase1_max_chars_explicit {
            self.phase1_max_chars
        } else if self.phase1.backend == BACKEND_GATEWAY {
            DEFAULT_PHASE1_GATEWAY_MAX_BYTES
        } else {
            self.phase1_max_chars
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.memory_root.join(CONFIG_FILENAME)
    }

    pub fn state_db_path(&self) -> PathBuf {
        self.memory_root.join("state.db")
    }

    pub fn engram_db_path(&self) -> PathBuf {
        self.engram_data_dir.join("engram.db")
    }

    pub fn staging_root(&self) -> PathBuf {
        self.memory_root.join(".staging")
    }

    pub fn memory_paths(&self) -> MemoryPaths {
        MemoryPaths::new(&self.memory_root)
    }

    pub fn global_dir(&self) -> PathBuf {
        self.memory_paths().global_dir()
    }

    pub fn project_dir(&self, repo_id: &str) -> PathBuf {
        self.memory_paths().project_dir(repo_id)
    }

    /// Resolve the `engram` binary: explicit override, `/usr/local/bin/engram`,
    /// `~/.local/bin/engram`, then `$PATH`.
    pub fn engram_bin(&self) -> Option<PathBuf> {
        self.engram_bin_with_default(Path::new(DEFAULT_ENGRAM_BIN))
    }

    fn engram_bin_with_default(&self, default_bin: &Path) -> Option<PathBuf> {
        if let Some(bin) = &self.engram_bin_override {
            return is_executable(bin).then(|| bin.clone());
        }
        if is_executable(default_bin) {
            return Some(default_bin.to_path_buf());
        }
        let bin_name = if cfg!(windows) { "engram.exe" } else { "engram" };
        let user_local = self.home.join(".local/bin").join(bin_name);
        if is_executable(&user_local) {
            return Some(user_local);
        }
        let path = env::var_os("PATH")?;
        env::split_paths(&path)
            .map(|dir| dir.join(bin_name))
            .find(|candidate| is_executable(candidate))
    }

    /// Expand `~` / `$HOME` prefixes against this context's home.
    pub fn expand(&self, raw: &str) -> PathBuf {
        expand_tilde(raw, &self.home)
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

pub fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" || raw == "$HOME" || raw == "${HOME}" {
        return home.to_path_buf();
    }
    for prefix in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[test]
    fn for_home_layout() {
        let ctx = Ctx::for_home(Path::new("/tmp/h"));
        assert_eq!(ctx.memory_root, PathBuf::from("/tmp/h/.agy-memory"));
        assert_eq!(ctx.config_path(), PathBuf::from("/tmp/h/.agy-memory/config.json"));
        assert_eq!(ctx.state_db_path(), PathBuf::from("/tmp/h/.agy-memory/state.db"));
        assert_eq!(ctx.engram_db_path(), PathBuf::from("/tmp/h/.engram/engram.db"));
        assert_eq!(ctx.brain_dirs.len(), 2);
        assert!(ctx.brain_dirs[1].ends_with(".gemini/antigravity-cli/brain"));
    }

    #[test]
    fn tilde_expansion() {
        let home = Path::new("/home/u");
        assert_eq!(expand_tilde("~/.agy-memory/x", home), PathBuf::from("/home/u/.agy-memory/x"));
        assert_eq!(expand_tilde("$HOME/a", home), PathBuf::from("/home/u/a"));
        assert_eq!(expand_tilde("~", home), PathBuf::from("/home/u"));
        assert_eq!(expand_tilde("/abs", home), PathBuf::from("/abs"));
    }

    #[test]
    fn auto_consolidate_config_defaults_and_bool_parsing() {
        let cfg = AutoConsolidateConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.model, DEFAULT_AUTO_MODEL);
        assert_eq!(cfg.min_sessions, 5);
        assert_eq!(cfg.max_hours, 24);
        assert_eq!(cfg.cooldown_minutes, 60);

        for disabled in ["0", "false", "FALSE", "off", " Off "] {
            assert!(!parse_auto_consolidate_enabled(disabled), "{disabled:?}");
        }
        for enabled in ["1", "true", "on", "yes", "anything"] {
            assert!(parse_auto_consolidate_enabled(enabled), "{enabled:?}");
        }
    }

    #[test]
    fn config_persistence_overrides_and_corrupt_fallback() {
        let tmp = TempDir::new().unwrap();
        let mem_root = tmp.path().join(".agy-memory");
        let cfg_path = mem_root.join(CONFIG_FILENAME);

        // Missing file -> defaults.
        let s0 = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(s0.effective, ConfigData::default());
        assert!(s0.env_overrides.is_empty());

        // Atomic save + gitignore update.
        let custom = ConfigData {
            auto_consolidate: AutoConsolidateData {
                enabled: false,
                model: "Gemini Hydrogen (Low)".into(),
                min_sessions: 9,
                max_hours: 48,
                cooldown_minutes: 90,
                min_idle_minutes: 15,
                max_fail_count: 5,
            },
            manual_consolidate: ManualConsolidateData {
                model: "Gemini Neon (High)".into(),
            },
            phase1: Phase1ConfigData {
                backend: BACKEND_GATEWAY.into(),
                native_model: "Gemini Helium (Low)".into(),
                gateway_url: "http://127.0.0.1:8241".into(),
                gateway_model: "deepseek-flash-example".into(),
                gateway_protocol: PROTOCOL_ANTHROPIC_MESSAGES.into(),
                gateway_api_key_env: String::new(),
                disable_thinking: true,
                concurrency: 6,
                fallback_to_native: true,
            },
            phase2: Phase2ConfigData {
                gateway_model: "deepseek-reasoner-example".into(),
                gateway_protocol: PROTOCOL_OPENAI_RESPONSES.into(),
                disable_thinking: false,
                reasoning_effort: REASONING_EFFORT_HIGH.into(),
            },
            update: UpdateConfigData {
                auto_enabled: false,
                channel: "beta".into(),
                check_interval_hours: 12,
            },
            external_sources: ExternalSourcesConfigData::default(),
        };
        save_config_data(&mem_root, &custom).unwrap();
        assert!(cfg_path.is_file());
        assert!(!mem_root.join(CONFIG_TMP_FILENAME).exists());
        let raw = fs::read_to_string(&cfg_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], 1);
        let ignore = fs::read_to_string(mem_root.join(".gitignore")).unwrap();
        assert!(ignore.lines().any(|l| l.trim() == "config.json"));
        assert!(ignore.lines().any(|l| l.trim() == "config.json.tmp"));

        // File values loaded when no env vars set.
        let s1 = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(s1.config, custom);
        assert_eq!(s1.effective, custom);
        assert!(s1.env_overrides.is_empty());

        // Env vars override file config and surface in env_overrides.
        let envs: HashMap<&str, &str> = HashMap::from([
            (ENV_AUTO_CONSOLIDATE, "1"),
            (ENV_AUTO_MODEL, "Gemini Carbon (Medium)"),
            (ENV_AUTO_CONSOLIDATE_MIN_SESSIONS, "3"),
            (ENV_AUTO_CONSOLIDATE_MAX_HOURS, "12"),
            (ENV_MANUAL_MODEL, "inherit"),
            (ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES, "15"),
        ]);
        let s2 = load_config_state_with_env(&cfg_path, |k| envs.get(k).map(|v| (*v).to_string()));
        assert_eq!(s2.config, custom, "file config preserved separately from effective");
        assert!(s2.effective.auto_consolidate.enabled);
        assert_eq!(s2.effective.auto_consolidate.model, "Gemini Carbon (Medium)");
        assert_eq!(s2.effective.auto_consolidate.min_sessions, 3);
        assert_eq!(s2.effective.auto_consolidate.max_hours, 12);
        assert_eq!(s2.effective.manual_consolidate.model, "inherit");
        assert_eq!(s2.effective.auto_consolidate.cooldown_minutes, 15);
        assert_eq!(s2.cooldown_minutes, 15);
        assert_eq!(s2.env_overrides.len(), 6);
        assert_eq!(s2.env_overrides["auto_consolidate.model"].env_var, ENV_AUTO_MODEL);
        assert_eq!(
            s2.env_overrides["auto_consolidate.cooldown_minutes"].env_var,
            ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );
        assert_eq!(s2.env_overrides["manual_consolidate.model"].env_var, ENV_MANUAL_MODEL);

        // Corrupt JSON gracefully falls back to defaults.
        fs::write(&cfg_path, "{not valid json!!!").unwrap();
        let s3 = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(s3.effective, ConfigData::default());

        // Invalid save inputs rejected.
        let mut bad = custom.clone();
        bad.auto_consolidate.min_sessions = 0;
        assert!(save_config_data(&mem_root, &bad).is_err());
        let mut bad_model = custom.clone();
        bad_model.manual_consolidate.model = "   ".into();
        assert!(save_config_data(&mem_root, &bad_model).is_err());

        // Phase 1 gateway mode requires an exact gateway_model and rejects raw secrets in api_key_env.
        let mut bad_gw_empty = custom.clone();
        bad_gw_empty.phase1.gateway_model = " ".into();
        assert!(save_config_data(&mem_root, &bad_gw_empty).is_err());

        let mut bad_gw_key = custom.clone();
        bad_gw_key.phase1.gateway_api_key_env = "sk-proj-secret123".into();
        assert!(save_config_data(&mem_root, &bad_gw_key).is_err());

        // Native mode allows empty gateway_model and preserves user's gateway_url.
        let mut native_ok = custom;
        native_ok.phase1.backend = BACKEND_NATIVE.into();
        native_ok.phase1.gateway_model = String::new();
        assert!(save_config_data(&mem_root, &native_ok).is_ok());

        // Legacy config.json without `phase1`, `phase2`, or `cooldown_minutes` deserializes cleanly to defaults.
        fs::write(&cfg_path, r#"{"version":1,"auto_consolidate":{"enabled":true,"model":"Gemini Helium (Low)","min_sessions":5,"max_hours":24},"manual_consolidate":{"model":"Gemini Helium (Medium)"}}"#).unwrap();
        let legacy = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(legacy.effective.phase1, Phase1ConfigData::default());
        assert_eq!(legacy.effective.phase2, Phase2ConfigData::default());
        assert_eq!(
            legacy.effective.auto_consolidate.cooldown_minutes,
            DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );
        assert_eq!(legacy.cooldown_minutes, DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES);
    }

    #[test]
    fn phase2_defaults_env_overrides_persistence_and_validation() {
        let tmp = TempDir::new().unwrap();
        let mem_root = tmp.path().join(".agy-memory");
        let cfg_path = mem_root.join(CONFIG_FILENAME);

        let def = Phase2ConfigData::default();
        assert_eq!(def.gateway_model, "");
        assert_eq!(def.gateway_protocol, "");
        assert!(!def.disable_thinking);
        assert_eq!(def.reasoning_effort, REASONING_EFFORT_MEDIUM);
        assert_eq!(Phase1ConfigData::default().gateway_protocol, PROTOCOL_OPENAI_RESPONSES);

        assert_eq!(normalize_reasoning_effort(" LOW "), Some(REASONING_EFFORT_LOW));
        assert_eq!(normalize_reasoning_effort("Medium"), Some(REASONING_EFFORT_MEDIUM));
        assert_eq!(normalize_reasoning_effort("HIGH"), Some(REASONING_EFFORT_HIGH));
        assert_eq!(normalize_reasoning_effort("xhigh"), None);
        assert_eq!(normalize_reasoning_effort(""), None);

        let mut cfg = ConfigData::default();
        cfg.phase2.gateway_model = "  claude-sonnet-4  ".into();
        cfg.phase2.gateway_protocol = " ANTHROPIC_MESSAGES ".into();
        cfg.phase2.disable_thinking = true;
        cfg.phase2.reasoning_effort = " HIGH ".into();
        let saved = save_config_data(&mem_root, &cfg).unwrap();
        assert_eq!(saved.phase2.gateway_model, "claude-sonnet-4");
        assert_eq!(saved.phase2.gateway_protocol, PROTOCOL_ANTHROPIC_MESSAGES);
        assert!(saved.phase2.disable_thinking);
        assert_eq!(saved.phase2.reasoning_effort, REASONING_EFFORT_HIGH);

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(raw["phase2"]["gateway_model"], "claude-sonnet-4");
        assert_eq!(raw["phase2"]["gateway_protocol"], PROTOCOL_ANTHROPIC_MESSAGES);
        assert_eq!(raw["phase2"]["disable_thinking"], true);
        assert_eq!(raw["phase2"]["reasoning_effort"], "high");

        // Ctx::for_home reads persisted phase2 and cooldown_minutes.
        let ctx = Ctx::for_home(tmp.path());
        assert_eq!(ctx.phase2, saved.phase2);

        // Env overrides take precedence over persisted phase2 values.
        let envs: HashMap<&str, &str> = HashMap::from([
            (ENV_PHASE2_GATEWAY_MODEL, "deepseek-chat"),
            (ENV_PHASE2_GATEWAY_PROTOCOL, "openai_responses"),
            (ENV_PHASE2_DISABLE_THINKING, "false"),
            (ENV_PHASE2_REASONING_EFFORT, "low"),
        ]);
        let overridden = load_config_state_with_env(&cfg_path, |k| envs.get(k).map(|v| (*v).into()));
        assert_eq!(overridden.config.phase2, saved.phase2);
        assert_eq!(overridden.effective.phase2.gateway_model, "deepseek-chat");
        assert_eq!(overridden.effective.phase2.gateway_protocol, PROTOCOL_OPENAI_RESPONSES);
        assert!(!overridden.effective.phase2.disable_thinking);
        assert_eq!(overridden.effective.phase2.reasoning_effort, REASONING_EFFORT_LOW);
        assert_eq!(overridden.env_overrides["phase2.gateway_model"].env_var, ENV_PHASE2_GATEWAY_MODEL);
        assert_eq!(
            overridden.env_overrides["phase2.gateway_protocol"].env_var,
            ENV_PHASE2_GATEWAY_PROTOCOL
        );
        assert_eq!(
            overridden.env_overrides["phase2.disable_thinking"].env_var,
            ENV_PHASE2_DISABLE_THINKING
        );
        assert_eq!(
            overridden.env_overrides["phase2.reasoning_effort"].env_var,
            ENV_PHASE2_REASONING_EFFORT
        );

        // Invalid env values are ignored rather than corrupting effective config.
        let bad_envs: HashMap<&str, &str> = HashMap::from([
            (ENV_PHASE2_GATEWAY_MODEL, "bad\nmodel"),
            (ENV_PHASE2_DISABLE_THINKING, "maybe"),
            (ENV_PHASE2_REASONING_EFFORT, "ultra"),
        ]);
        let kept = load_config_state_with_env(&cfg_path, |k| bad_envs.get(k).map(|v| (*v).into()));
        assert_eq!(kept.effective.phase2, saved.phase2);
        assert!(kept.env_overrides.is_empty());

        // Validation rejects invalid effort and control/overlong gateway_model; empty model is allowed.
        let mut bad_effort = ConfigData::default();
        bad_effort.phase2.reasoning_effort = "xhigh".into();
        assert!(save_config_data(&mem_root, &bad_effort).is_err());

        let mut bad_proto = ConfigData::default();
        bad_proto.phase2.gateway_protocol = "invalid_proto".into();
        assert!(save_config_data(&mem_root, &bad_proto).is_err());

        let mut bad_model_ctrl = ConfigData::default();
        bad_model_ctrl.phase2.gateway_model = "foo\nbar".into();
        assert!(save_config_data(&mem_root, &bad_model_ctrl).is_err());

        let mut bad_model_len = ConfigData::default();
        bad_model_len.phase2.gateway_model = "a".repeat(201);
        assert!(save_config_data(&mem_root, &bad_model_len).is_err());

        let empty_model_ok = ConfigData::default();
        assert!(save_config_data(&mem_root, &empty_model_ok).is_ok());

        // Malformed persisted phase2 fields sanitize back to safe defaults on load.
        fs::write(
            &cfg_path,
            r#"{"version":1,"phase2":{"gateway_model":"bad\nvalue","disable_thinking":true,"reasoning_effort":"bogus"}}"#,
        )
        .unwrap();
        let sanitized = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(sanitized.effective.phase2.gateway_model, "");
        assert!(sanitized.effective.phase2.disable_thinking);
        assert_eq!(sanitized.effective.phase2.reasoning_effort, REASONING_EFFORT_MEDIUM);
    }

    #[test]
    fn cooldown_minutes_persistence_bounds_and_env_override() {
        let tmp = TempDir::new().unwrap();
        let mem_root = tmp.path().join(".agy-memory");
        let cfg_path = mem_root.join(CONFIG_FILENAME);

        let mut low = ConfigData::default();
        low.auto_consolidate.cooldown_minutes = MIN_AUTO_CONSOLIDATE_COOLDOWN_MINUTES;
        assert!(save_config_data(&mem_root, &low).is_ok());

        let mut high = ConfigData::default();
        high.auto_consolidate.cooldown_minutes = MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES;
        assert!(save_config_data(&mem_root, &high).is_ok());

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(raw["auto_consolidate"]["cooldown_minutes"], 10_080);

        let ctx = Ctx::for_home(tmp.path());
        assert_eq!(ctx.auto_consolidate.cooldown_minutes, 10_080);

        // Bounds rejected on save.
        let mut zero = ConfigData::default();
        zero.auto_consolidate.cooldown_minutes = 0;
        assert!(save_config_data(&mem_root, &zero).is_err());

        let mut too_high = ConfigData::default();
        too_high.auto_consolidate.cooldown_minutes = MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES + 1;
        assert!(save_config_data(&mem_root, &too_high).is_err());

        // Out-of-range persisted values sanitize cleanly on load.
        fs::write(&cfg_path, r#"{"version":1,"auto_consolidate":{"cooldown_minutes":0}}"#).unwrap();
        let s_zero = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(
            s_zero.effective.auto_consolidate.cooldown_minutes,
            DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );
        assert_eq!(s_zero.cooldown_minutes, DEFAULT_AUTO_CONSOLIDATE_COOLDOWN_MINUTES);

        fs::write(&cfg_path, r#"{"version":1,"auto_consolidate":{"cooldown_minutes":99999}}"#)
            .unwrap();
        let s_high = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(
            s_high.effective.auto_consolidate.cooldown_minutes,
            MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );
        assert_eq!(s_high.cooldown_minutes, MAX_AUTO_CONSOLIDATE_COOLDOWN_MINUTES);

        // Env override allows 0 to disable cooldown at runtime; > 10_080 is ignored; in-range overrides file config.
        let mut persisted = ConfigData::default();
        persisted.auto_consolidate.cooldown_minutes = 120;
        save_config_data(&mem_root, &persisted).unwrap();

        let zero_env: HashMap<&str, &str> =
            HashMap::from([(ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES, "0")]);
        let s_zero_env =
            load_config_state_with_env(&cfg_path, |k| zero_env.get(k).map(|v| (*v).into()));
        assert_eq!(s_zero_env.config.auto_consolidate.cooldown_minutes, 120);
        assert_eq!(s_zero_env.effective.auto_consolidate.cooldown_minutes, 0);
        assert_eq!(s_zero_env.cooldown_minutes, 0);
        assert_eq!(
            s_zero_env.env_overrides["auto_consolidate.cooldown_minutes"].env_var,
            ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );

        let too_high_env: HashMap<&str, &str> =
            HashMap::from([(ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES, "10081")]);
        let s_high_env =
            load_config_state_with_env(&cfg_path, |k| too_high_env.get(k).map(|v| (*v).into()));
        assert_eq!(s_high_env.effective.auto_consolidate.cooldown_minutes, 120);
        assert_eq!(s_high_env.cooldown_minutes, 120);
        assert!(s_high_env.env_overrides.is_empty());

        let good_env: HashMap<&str, &str> =
            HashMap::from([(ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES, "30")]);
        let s_good_env =
            load_config_state_with_env(&cfg_path, |k| good_env.get(k).map(|v| (*v).into()));
        assert_eq!(s_good_env.config.auto_consolidate.cooldown_minutes, 120);
        assert_eq!(s_good_env.effective.auto_consolidate.cooldown_minutes, 30);
        assert_eq!(s_good_env.cooldown_minutes, 30);
        assert_eq!(
            s_good_env.env_overrides["auto_consolidate.cooldown_minutes"].env_var,
            ENV_AUTO_CONSOLIDATE_COOLDOWN_MINUTES
        );
    }

    #[test]
    fn current_time_is_pinned_in_tests_and_advances_when_live() {
        let tmp = TempDir::new().unwrap();
        let fixed = Ctx::for_home(tmp.path());
        let t0 = fixed.current_time();
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert_eq!(fixed.current_time(), t0, "for_home clock must stay deterministic");

        let mut live = Ctx::for_home(tmp.path());
        live.live_clock_started = Some(std::time::Instant::now());
        let l0 = live.current_time();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            live.current_time() > l0,
            "live clock must advance so consolidation duration_ms reflects real wall-clock time"
        );
    }

    #[test]
    fn min_idle_minutes_and_max_fail_count_defaults_persistence_validation_and_env() {
        let tmp = TempDir::new().unwrap();
        let mem_root = tmp.path().join(".agy-memory");
        let cfg_path = mem_root.join(CONFIG_FILENAME);

        // Compiled defaults + Ctx helpers + phase2 protocol inheritance.
        let ctx_def = Ctx::for_home(tmp.path());
        assert_eq!(ctx_def.auto_consolidate.min_idle_minutes, 10);
        assert_eq!(ctx_def.min_idle_secs(), 600.0);
        assert_eq!(ctx_def.max_fail_count(), 3);
        assert_eq!(ctx_def.effective_phase2_gateway_protocol(), PROTOCOL_OPENAI_RESPONSES);

        // Inheriting phase1.gateway_protocol when phase2.gateway_protocol is "".
        let mut cfg = ConfigData::default();
        cfg.phase1.gateway_protocol = PROTOCOL_ANTHROPIC_MESSAGES.into();
        cfg.phase2.gateway_protocol = String::new();
        cfg.auto_consolidate.min_idle_minutes = 20;
        cfg.auto_consolidate.max_fail_count = 5;
        let saved = save_config_data(&mem_root, &cfg).unwrap();
        assert_eq!(saved.auto_consolidate.min_idle_minutes, 20);
        assert_eq!(saved.auto_consolidate.max_fail_count, 5);
        assert_eq!(saved.phase2.gateway_protocol, "");

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(raw["auto_consolidate"]["min_idle_minutes"], 20);
        assert_eq!(raw["auto_consolidate"]["max_fail_count"], 5);
        assert_eq!(raw["phase2"]["gateway_protocol"], "");

        let ctx_loaded = Ctx::for_home(tmp.path());
        assert_eq!(ctx_loaded.min_idle_secs(), 1200.0);
        assert_eq!(ctx_loaded.max_fail_count(), 5);
        assert_eq!(ctx_loaded.effective_phase2_gateway_protocol(), PROTOCOL_ANTHROPIC_MESSAGES);

        // Explicit phase2.gateway_protocol overrides phase1.
        let mut cfg_p2 = saved.clone();
        cfg_p2.phase2.gateway_protocol = PROTOCOL_OPENAI_CHAT.into();
        save_config_data(&mem_root, &cfg_p2).unwrap();
        let ctx_p2 = Ctx::for_home(tmp.path());
        assert_eq!(ctx_p2.effective_phase2_gateway_protocol(), PROTOCOL_OPENAI_CHAT);

        // Env overrides take precedence over persisted values (including min_idle_minutes = 0).
        let envs: HashMap<&str, &str> = HashMap::from([
            (ENV_MIN_IDLE_MINUTES, "0"),
            (ENV_MAX_FAIL_COUNT, "7"),
        ]);
        let state = load_config_state_with_env(&cfg_path, |k| envs.get(k).map(|v| (*v).into()));
        assert_eq!(state.config.auto_consolidate.min_idle_minutes, 20);
        assert_eq!(state.effective.auto_consolidate.min_idle_minutes, 0);
        assert_eq!(state.config.auto_consolidate.max_fail_count, 5);
        assert_eq!(state.effective.auto_consolidate.max_fail_count, 7);
        assert_eq!(
            state.env_overrides["auto_consolidate.min_idle_minutes"].env_var,
            ENV_MIN_IDLE_MINUTES
        );
        assert_eq!(
            state.env_overrides["auto_consolidate.max_fail_count"].env_var,
            ENV_MAX_FAIL_COUNT
        );

        // Invalid env values are ignored.
        let bad_envs: HashMap<&str, &str> = HashMap::from([
            (ENV_MIN_IDLE_MINUTES, "999999"),
            (ENV_MAX_FAIL_COUNT, "0"),
        ]);
        let kept = load_config_state_with_env(&cfg_path, |k| bad_envs.get(k).map(|v| (*v).into()));
        assert_eq!(kept.effective.auto_consolidate.min_idle_minutes, 20);
        assert_eq!(kept.effective.auto_consolidate.max_fail_count, 5);
        assert!(kept.env_overrides.is_empty());

        // Validation rejects out-of-range values; 0 min_idle_minutes is allowed.
        let mut zero_idle = ConfigData::default();
        zero_idle.auto_consolidate.min_idle_minutes = 0;
        assert!(save_config_data(&mem_root, &zero_idle).is_ok());

        let mut bad_idle = ConfigData::default();
        bad_idle.auto_consolidate.min_idle_minutes = MAX_MIN_IDLE_MINUTES + 1;
        assert!(save_config_data(&mem_root, &bad_idle).is_err());

        let mut bad_fail_low = ConfigData::default();
        bad_fail_low.auto_consolidate.max_fail_count = 0;
        assert!(save_config_data(&mem_root, &bad_fail_low).is_err());

        let mut bad_fail_high = ConfigData::default();
        bad_fail_high.auto_consolidate.max_fail_count = MAX_MAX_FAIL_COUNT + 1;
        assert!(save_config_data(&mem_root, &bad_fail_high).is_err());

        // Legacy config without min_idle_minutes / max_fail_count deserializes cleanly to defaults.
        fs::write(
            &cfg_path,
            r#"{"version":1,"auto_consolidate":{"enabled":true,"model":"Gemini Helium (Low)","min_sessions":5,"max_hours":24,"cooldown_minutes":60}}"#,
        )
        .unwrap();
        let legacy = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(legacy.effective.auto_consolidate.min_idle_minutes, DEFAULT_MIN_IDLE_MINUTES);
        assert_eq!(legacy.effective.auto_consolidate.max_fail_count, DEFAULT_MAX_FAIL_COUNT);

        // Out-of-range persisted values sanitize cleanly on load.
        fs::write(
            &cfg_path,
            r#"{"version":1,"auto_consolidate":{"min_idle_minutes":999999,"max_fail_count":-2}}"#,
        )
        .unwrap();
        let sanitized = load_config_state_with_env(&cfg_path, |_| None);
        assert_eq!(sanitized.effective.auto_consolidate.min_idle_minutes, MAX_MIN_IDLE_MINUTES);
        assert_eq!(sanitized.effective.auto_consolidate.max_fail_count, DEFAULT_MAX_FAIL_COUNT);
    }

    #[cfg(unix)]
    #[test]
    fn engram_bin_falls_back_to_user_local_bin() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let ctx = Ctx::for_home(tmp.path());
        let missing_default = tmp.path().join("usr/local/bin/engram");

        let user_bin = tmp.path().join(".local/bin/engram");
        fs::create_dir_all(user_bin.parent().unwrap()).unwrap();
        fs::write(&user_bin, "#!/bin/sh\necho 'engram v3.9.0'\n").unwrap();
        fs::set_permissions(&user_bin, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(ctx.engram_bin_with_default(&missing_default), Some(user_bin));
    }
}
