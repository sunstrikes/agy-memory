//! Direct stateless HTTP gateway client for Phase 1 extraction and Phase 2 multi-turn tool consolidation.
//!
//! Zero external HTTP/TLS Rust crates: invokes `curl` (matching `updater.rs`),
//! passes JSON bodies via a private `0600` temporary file (`--data-binary @<path>`)
//! and headers via a private `0600` temporary config file, both removed on drop via
//! RAII guards so no credentials ever appear in process argv and large (>64 KB)
//! payloads never hit stdin pipe deadlocks or `Broken pipe` error masking.
//!
//! Design invariant: **NO model ID aliasing or prefix remapping**. Callers fetch
//! the exact model catalog from `GET <endpoint>/v1/models` and send the user's
//! chosen model ID verbatim.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use codex_memory_core::patch::{ScopedPhase2Output, scoped_phase2_output_schema};
use codex_memory_core::phase1_output::{Phase1Output, phase1_output_schema};
use codex_memory_core::redact::{REDACTED_SECRET, redact_text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{
    PROTOCOL_ANTHROPIC_MESSAGES, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES,
    REASONING_EFFORT_HIGH, REASONING_EFFORT_LOW, REASONING_EFFORT_MEDIUM,
    normalize_phase1_protocol, normalize_reasoning_effort,
};

const HEALTH_TIMEOUT_SECS: u64 = 3;
const MODELS_TIMEOUT_SECS: u64 = 10;
const EXTRACT_TIMEOUT_SECS: u64 = 90;
const EXTRACT_MAX_OUTPUT_TOKENS: u64 = 8_192;
pub const EXTRACT_RETRY_MAX_OUTPUT_TOKENS: u64 = 12_288;
pub const PHASE2_TIMEOUT_SECS: u64 = 180;
/// OpenAI `/v1/responses` counts reasoning tokens inside `max_output_tokens`; 32k leaves
/// comfortable headroom for `reasoning.effort = medium` plus Codex V2 `memory_summary.md` JSON.
pub const PHASE2_MAX_OUTPUT_TOKENS: u64 = 32_768;
/// Expanded output ceiling used on Phase 2 truncation retries.
pub const PHASE2_RETRY_MAX_OUTPUT_TOKENS: u64 = 65_536;
pub const MAX_GATEWAY_RETRIES: usize = 3;
const MAX_RETRY_AFTER_SECS: u64 = 10;
const BASE_RETRY_BACKOFF_MS: u64 = 500;
/// Fallback model context window (tokens) when `/v1/models` does not report one.
pub const DEFAULT_MODEL_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
/// Minimum Phase 1 per-unit UTF-8 char/byte budget computed from model context window.
pub const PHASE1_CHAR_BUDGET_MIN: usize = 48_000;
/// Maximum Phase 1 per-unit UTF-8 char/byte budget computed from model context window.
pub const PHASE1_CHAR_BUDGET_MAX: usize = 320_000;
const MODEL_CATALOG_CACHE_TTL: Duration = Duration::from_secs(300);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct CachedModelCatalog {
    fetched_at: Instant,
    models: Vec<GatewayModelInfo>,
}

type ModelCatalogCacheKey = (String, Option<String>);

static MODEL_CATALOG_CACHE: OnceLock<Mutex<HashMap<ModelCatalogCacheKey, CachedModelCatalog>>> =
    OnceLock::new();

fn model_catalog_cache() -> &'static Mutex<HashMap<ModelCatalogCacheKey, CachedModelCatalog>> {
    MODEL_CATALOG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_key(base_url: &str, api_key_env: Option<&str>) -> ModelCatalogCacheKey {
    let env_key = api_key_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (base_url.to_string(), env_key)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayModelInfo {
    /// Exact verbatim model ID returned by the gateway (`data[].id`).
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    /// Raw protocol string reported by the gateway (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_protocol: Option<String>,
    /// Canonical protocol suggestion for the UI (`anthropic_messages` | `openai_responses` | `openai_chat`).
    pub suggested_protocol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayProbeResult {
    pub ok: bool,
    pub endpoint: String,
    pub healthy: bool,
    pub latency_ms: u64,
    pub models: Vec<GatewayModelInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayTokenUsage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl GatewayTokenUsage {
    pub fn add_assign(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

/// Alias for [`GatewayTokenUsage`] used by the unified multi-turn tool-calling API.
pub type GatewayUsage = GatewayTokenUsage;

/// Connection & model configuration for multi-turn tool-calling gateway requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayCallConfig {
    pub endpoint: String,
    pub protocol: String,
    /// Exact verbatim model ID configured by the user.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// Tool schema definition passed to `call_gateway_tool_turn` across all wire protocols.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Single tool invocation emitted by the model in a multi-turn tool loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayToolCall {
    pub call_id: String,
    pub name: String,
    /// Raw JSON arguments string (matching OpenAI Responses/Chat; serialized from `input` on Anthropic).
    pub arguments: String,
}

impl GatewayToolCall {
    /// Parse `arguments` as JSON (treating empty/whitespace as `{}`).
    pub fn parse_arguments(&self) -> Result<Value> {
        let trimmed = self.arguments.trim();
        if trimmed.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str(trimmed)
            .with_context(|| format!("parse JSON arguments for tool `{}`", self.name))
    }
}

/// Protocol-agnostic conversation turn message for multi-turn tool calling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GatewayTurnMessage {
    User(String),
    Assistant {
        text: String,
        tool_calls: Vec<GatewayToolCall>,
        /// Raw provider output items (e.g. OpenAI Responses `output[]`, Anthropic `content[]`
        /// thinking blocks, or OpenAI Chat assistant message with `reasoning_content`).
        #[serde(default)]
        raw_output_items: Vec<Value>,
    },
    ToolResult {
        call_id: String,
        name: String,
        output: String,
    },
}

/// Normalized response from one turn of `call_gateway_tool_turn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayToolTurnResult {
    pub text: String,
    pub tool_calls: Vec<GatewayToolCall>,
    #[serde(default)]
    pub raw_output_items: Vec<Value>,
    pub usage: GatewayUsage,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl GatewayToolTurnResult {
    /// Convert this turn's response into a `GatewayTurnMessage::Assistant` for replay on the next turn.
    pub fn to_assistant_message(&self) -> GatewayTurnMessage {
        GatewayTurnMessage::Assistant {
            text: self.text.clone(),
            tool_calls: self.tool_calls.clone(),
            raw_output_items: self.raw_output_items.clone(),
        }
    }

    /// Consume this turn's response into a `GatewayTurnMessage::Assistant` for replay on the next turn.
    pub fn into_assistant_message(self) -> GatewayTurnMessage {
        GatewayTurnMessage::Assistant {
            text: self.text,
            tool_calls: self.tool_calls,
            raw_output_items: self.raw_output_items,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GatewayExtractRequest<'a> {
    pub endpoint: &'a str,
    pub protocol: &'a str,
    /// Exact verbatim model ID configured by the user.
    pub model: &'a str,
    pub api_key_env: Option<&'a str>,
    pub disable_thinking: bool,
    pub reasoning_effort: Option<&'a str>,
    pub max_output_tokens: Option<u64>,
    pub timeout_secs: Option<u64>,
    pub system_prompt: &'a str,
    pub user_input: &'a str,
}

#[derive(Debug, Clone)]
pub struct GatewayExtractOutcome {
    pub output: Phase1Output,
    pub usage: GatewayTokenUsage,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct GatewayScopedPhase2Outcome {
    pub output: ScopedPhase2Output,
    pub usage: GatewayTokenUsage,
    pub duration_ms: u64,
}

/// Normalize gateway base URL by trimming whitespace and stripping trailing `/` or `/v1`.
pub fn normalize_gateway_base(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("gateway_url is empty");
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        bail!("gateway_url must start with http:// or https://");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("gateway_url cannot contain whitespace or control characters");
    }
    let stripped = trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/');
    Ok(stripped.to_string())
}

/// Returns `true` when `url` targets a loopback address (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with("[::1]") {
        return true;
    }
    let host = host_port.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

/// Resolve API key value from an optional environment variable name.
/// For local loopback gateways with no env var configured, returns a harmless placeholder token.
pub fn resolve_api_key(api_key_env: Option<&str>, base_url: &str) -> Result<String> {
    let env_name = api_key_env.map(str::trim).filter(|s| !s.is_empty());
    match env_name {
        Some(name) => std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("environment variable `{name}` is not set or empty")),
        None if is_loopback_url(base_url) => Ok("agy-memory-local".to_string()),
        None => Ok(String::new()),
    }
}

/// Infer the best canonical protocol from a `/v1/models` entry's `protocol` and `api_path`.
fn infer_model_protocol(raw_protocol: Option<&str>, api_path: Option<&str>) -> String {
    if let Some(p) = raw_protocol.and_then(normalize_phase1_protocol) {
        return p.to_string();
    }
    if let Some(path) = api_path {
        let lower = path.trim().to_ascii_lowercase();
        if lower.contains("/messages") {
            return PROTOCOL_ANTHROPIC_MESSAGES.to_string();
        }
        if lower.contains("/responses") {
            return PROTOCOL_OPENAI_RESPONSES.to_string();
        }
        if lower.contains("/chat/completions") {
            return PROTOCOL_OPENAI_CHAT.to_string();
        }
    }
    PROTOCOL_OPENAI_CHAT.to_string()
}

/// Parse a `/v1/models` JSON response (supports both rich `codex-mixin` and standard OpenAI shapes).
pub fn parse_models_catalog(raw: &str) -> Result<Vec<GatewayModelInfo>> {
    let val: Value = serde_json::from_str(raw.trim()).context("parse /v1/models JSON")?;
    let items = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.as_array())
        .ok_or_else(|| anyhow!("/v1/models response has no `data` array"))?;

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let raw_protocol = item
            .get("protocol")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let api_path = item
            .get("api_path")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let suggested_protocol = infer_model_protocol(raw_protocol.as_deref(), api_path.as_deref());
        out.push(GatewayModelInfo {
            id: id.to_string(),
            display_name: item
                .get("display_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            owned_by: item
                .get("owned_by")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            raw_protocol,
            suggested_protocol,
            api_path,
            ratio: item
                .get("ratio")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            context_window: item
                .get("context_window")
                .or_else(|| item.get("context_length"))
                .or_else(|| item.get("max_context_length"))
                .and_then(Value::as_u64),
            max_output_tokens: item.get("max_output_tokens").and_then(Value::as_u64),
            supports_thinking: item.get("supports_thinking").and_then(Value::as_bool),
            price_type: item
                .get("price_type")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        });
    }
    Ok(out)
}

/// Compute the conservative Phase 1 per-session UTF-8 char/byte budget from a model's
/// `context_window` (in tokens).
///
/// Uses 70% of the context window (defaulting to `128_000` tokens when `None` or `0`),
/// scaled conservatively at 3 UTF-8 bytes/chars per token for mixed CJK/English transcripts,
/// and clamped to `[PHASE1_CHAR_BUDGET_MIN, PHASE1_CHAR_BUDGET_MAX]` (`[48_000, 320_000]`).
pub fn phase1_char_budget_from_context_window(context_window: Option<u64>) -> usize {
    let tokens = context_window
        .filter(|&w| w > 0)
        .unwrap_or(DEFAULT_MODEL_CONTEXT_WINDOW_TOKENS);
    let usable_tokens = (tokens as u128).saturating_mul(70) / 100;
    let chars = usable_tokens.saturating_mul(3);
    chars.clamp(PHASE1_CHAR_BUDGET_MIN as u128, PHASE1_CHAR_BUDGET_MAX as u128) as usize
}

/// Look up a model's positive `context_window` (verbatim ID match) in a pre-fetched catalog.
pub fn find_model_context_window(models: &[GatewayModelInfo], model: &str) -> Option<u64> {
    let target = model.trim();
    if target.is_empty() {
        return None;
    }
    models
        .iter()
        .find(|m| m.id == target)
        .and_then(|m| m.context_window)
        .filter(|&w| w > 0)
}

/// Resolve a model's `context_window` (tokens) from the gateway's `/v1/models` catalog,
/// reusing an in-process TTL cache (populated by both this helper and `probe_gateway`).
pub fn resolve_model_context_window(
    endpoint: &str,
    api_key_env: Option<&str>,
    model: &str,
) -> Option<u64> {
    let target = model.trim();
    if target.is_empty() {
        return None;
    }
    let base = normalize_gateway_base(endpoint).ok()?;
    let key = cache_key(&base, api_key_env);
    {
        let cache = model_catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key)
            && entry.fetched_at.elapsed() < MODEL_CATALOG_CACHE_TTL
        {
            return find_model_context_window(&entry.models, target);
        }
    }
    let probe = probe_gateway(&base, api_key_env);
    if !probe.ok {
        return None;
    }
    find_model_context_window(&probe.models, target)
}

/// Connect to a gateway endpoint, check `/healthz` (best-effort), and fetch exact models from `/v1/models`.
pub fn probe_gateway(endpoint: &str, api_key_env: Option<&str>) -> GatewayProbeResult {
    let start = Instant::now();
    let base = match normalize_gateway_base(endpoint) {
        Ok(b) => b,
        Err(err) => {
            return GatewayProbeResult {
                ok: false,
                endpoint: endpoint.trim().to_string(),
                healthy: false,
                latency_ms: start.elapsed().as_millis() as u64,
                models: Vec::new(),
                error: Some(err.to_string()),
            };
        }
    };

    let api_key = match resolve_api_key(api_key_env, &base) {
        Ok(k) => k,
        Err(err) => {
            return GatewayProbeResult {
                ok: false,
                endpoint: base,
                healthy: false,
                latency_ms: start.elapsed().as_millis() as u64,
                models: Vec::new(),
                error: Some(err.to_string()),
            };
        }
    };

    // Best-effort health probe (optional; standard OpenAI / Ollama endpoints may return 404).
    let health_ok = curl_http(
        "GET",
        &format!("{base}/healthz"),
        &[],
        None,
        HEALTH_TIMEOUT_SECS,
        is_loopback_url(&base),
    )
    .is_ok_and(|(code, _)| (200..300).contains(&code));

    let mut headers = Vec::new();
    if !api_key.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
        headers.push(("x-api-key".to_string(), api_key.clone()));
    }

    let models_url = format!("{base}/v1/models");
    match curl_http("GET", &models_url, &headers, None, MODELS_TIMEOUT_SECS, is_loopback_url(&base)) {
        Ok((code, body)) if (200..300).contains(&code) => match parse_models_catalog(&body) {
            Ok(models) => {
                let mut cache = model_catalog_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache.insert(
                    cache_key(&base, api_key_env),
                    CachedModelCatalog {
                        fetched_at: Instant::now(),
                        models: models.clone(),
                    },
                );
                GatewayProbeResult {
                    ok: true,
                    endpoint: base,
                    healthy: health_ok || !models.is_empty(),
                    latency_ms: start.elapsed().as_millis() as u64,
                    models,
                    error: None,
                }
            }
            Err(err) => GatewayProbeResult {
                ok: false,
                endpoint: base,
                healthy: health_ok,
                latency_ms: start.elapsed().as_millis() as u64,
                models: Vec::new(),
                error: Some(redact_gateway_error(
                    &format!("failed to parse {models_url}: {err:#}"),
                    &api_key,
                )),
            },
        },
        Ok((code, body)) => {
            let snippet: String = redact_gateway_error(body.trim(), &api_key).chars().take(240).collect();
            GatewayProbeResult {
                ok: false,
                endpoint: base,
                healthy: health_ok,
                latency_ms: start.elapsed().as_millis() as u64,
                models: Vec::new(),
                error: Some(format!("GET {models_url} returned HTTP {code}: {snippet}")),
            }
        }
        Err(err) => GatewayProbeResult {
            ok: false,
            endpoint: base,
            healthy: false,
            latency_ms: start.elapsed().as_millis() as u64,
            models: Vec::new(),
            error: Some(redact_gateway_error(
                &format!("cannot reach {models_url}: {err:#}"),
                &api_key,
            )),
        },
    }
}

/// Run a single stateless Phase 1 extraction against the configured gateway using the exact model ID.
pub fn extract_phase1_unit(req: &GatewayExtractRequest<'_>) -> Result<GatewayExtractOutcome> {
    let start = Instant::now();
    let mut schema = phase1_output_schema();
    // Strict OpenAI Responses JSON Schema requires every property in `required` and plain string types.
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "properties".to_string(),
            json!({
                "rollout_summary": { "type": "string" },
                "rollout_slug": { "type": "string" },
                "global_raw_memory": { "type": "string" }
            }),
        );
        obj.insert(
            "required".to_string(),
            json!(["rollout_summary", "rollout_slug", "global_raw_memory"]),
        );
        obj.insert("additionalProperties".to_string(), json!(false));
    }
    let (raw_text, usage) = call_gateway_raw(
        req,
        "phase1_output",
        schema,
        EXTRACT_MAX_OUTPUT_TOKENS,
        EXTRACT_TIMEOUT_SECS,
    )?;
    let model = req.model.trim();
    let output = Phase1Output::parse_lenient(&raw_text)
        .map_err(|e| anyhow!("invalid Phase 1 JSON from model `{model}`: {e}"))?;

    Ok(GatewayExtractOutcome {
        output,
        usage,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

/// Run a single scoped Phase 2 patch consolidation call against the configured gateway.
pub fn consolidate_phase2_scope_via_gateway(
    req: &GatewayExtractRequest<'_>,
) -> Result<GatewayScopedPhase2Outcome> {
    let start = Instant::now();
    let (raw_text, usage) = call_gateway_raw(
        req,
        "scoped_phase2_output",
        scoped_phase2_output_schema(),
        PHASE2_MAX_OUTPUT_TOKENS,
        PHASE2_TIMEOUT_SECS,
    )?;
    let model = req.model.trim();
    let output = ScopedPhase2Output::parse_lenient(&raw_text)
        .map_err(|e| anyhow!("invalid Phase 2 JSON from model `{model}`: {e}"))?;

    Ok(GatewayScopedPhase2Outcome {
        output,
        usage,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn redact_gateway_error(raw: &str, api_key: &str) -> String {
    let mut scrubbed = redact_text(raw);
    let key = api_key.trim();
    if !key.is_empty() && key != "agy-memory-local" && key.len() >= 8 {
        scrubbed = scrubbed.replace(key, REDACTED_SECRET);
    }
    scrubbed
}

/// Resolve OpenAI `/v1/responses` `reasoning.effort`.
///
/// Gateways such as OneAPI/DeepSeek honor `reasoning: {"effort": "low"}` reliably whereas
/// omitting `reasoning` falls back to default `medium` thinking effort and can exhaust
/// `max_output_tokens`. Therefore:
/// - Explicit valid `reasoning_effort` is always honored (even if `disable_thinking` is true).
/// - When `disable_thinking` is true and no explicit effort is given, send `"low"`.
/// - Otherwise omit `"reasoning"`.
fn resolve_openai_responses_reasoning_effort(
    disable_thinking: bool,
    reasoning_effort: Option<&str>,
) -> Option<&'static str> {
    if let Some(effort) = reasoning_effort.and_then(normalize_reasoning_effort) {
        return Some(effort);
    }
    if disable_thinking {
        return Some(REASONING_EFFORT_LOW);
    }
    None
}

/// Compute Anthropic extended-thinking `budget_tokens` for `low`/`medium`/`high` effort,
/// respecting Anthropic's `1024 <= budget_tokens < max_tokens` invariant while preserving
/// at least 25% (and >=1024 tokens) for final output.
fn anthropic_thinking_budget(effort: &str, max_tokens: u64) -> Option<u64> {
    let target = match normalize_reasoning_effort(effort)? {
        REASONING_EFFORT_LOW => 2_048,
        REASONING_EFFORT_MEDIUM => 8_192,
        REASONING_EFFORT_HIGH => 16_384,
        _ => return None,
    };
    let cap = max_tokens
        .saturating_sub(1_024)
        .min(max_tokens.saturating_mul(3) / 4);
    if cap < 1_024 {
        return None;
    }
    Some(target.min(cap).max(1_024))
}

fn apply_anthropic_thinking(
    obj: &mut serde_json::Map<String, Value>,
    max_tokens: u64,
    disable_thinking: bool,
    reasoning_effort: Option<&str>,
) {
    if disable_thinking {
        obj.insert("thinking".to_string(), json!({ "type": "disabled" }));
    } else if let Some(budget) =
        reasoning_effort.and_then(|e| anthropic_thinking_budget(e, max_tokens))
    {
        obj.insert(
            "thinking".to_string(),
            json!({ "type": "enabled", "budget_tokens": budget }),
        );
    }
}

fn build_anthropic_messages_body(
    model: &str,
    max_output_tokens: u64,
    req: &GatewayExtractRequest<'_>,
) -> Value {
    let mut body = json!({
        "model": model,
        "max_tokens": max_output_tokens,
        "system": req.system_prompt,
        "messages": [{ "role": "user", "content": req.user_input }],
    });
    if let Some(obj) = body.as_object_mut() {
        apply_anthropic_thinking(obj, max_output_tokens, req.disable_thinking, req.reasoning_effort);
    }
    body
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenAiChatFallback {
    drop_json_schema: bool,
    drop_reasoning_effort: bool,
    drop_parallel_tool_calls: bool,
}

impl OpenAiChatFallback {
    fn any(self) -> bool {
        self.drop_json_schema || self.drop_reasoning_effort || self.drop_parallel_tool_calls
    }
}

fn detect_openai_chat_compat_fallback(
    code: u16,
    body: &str,
    used_json_schema: bool,
    used_reasoning_effort: bool,
    used_parallel_tool_calls: bool,
) -> OpenAiChatFallback {
    let none = OpenAiChatFallback {
        drop_json_schema: false,
        drop_reasoning_effort: false,
        drop_parallel_tool_calls: false,
    };
    if code != 400 && code != 422 {
        return none;
    }
    let lower = body.to_ascii_lowercase();
    for fatal in [
        "context_length",
        "maximum context",
        "too many tokens",
        "model_not_found",
        "does not exist",
        "invalid_api_key",
        "unauthorized",
        "insufficient_quota",
        "rate_limit",
    ] {
        if lower.contains(fatal) {
            return none;
        }
    }
    let mentions_schema = lower.contains("json_schema")
        || lower.contains("response_format")
        || lower.contains("structured")
        || lower.contains("strict")
        || lower.contains("schema");
    let mentions_reasoning =
        lower.contains("reasoning_effort") || lower.contains("reasoning");
    let mentions_parallel = lower.contains("parallel_tool_calls");
    let generic_unsupported = lower.contains("unsupported")
        || lower.contains("unknown field")
        || lower.contains("unrecognized")
        || lower.contains("extra inputs are not permitted")
        || lower.contains("invalid parameter");

    let drop_json_schema = used_json_schema && (mentions_schema || generic_unsupported);
    let drop_reasoning_effort =
        used_reasoning_effort && (mentions_reasoning || (generic_unsupported && !mentions_schema));
    let drop_parallel_tool_calls = used_parallel_tool_calls && mentions_parallel;

    OpenAiChatFallback {
        drop_json_schema,
        drop_reasoning_effort,
        drop_parallel_tool_calls,
    }
}

fn build_openai_chat_body(
    model: &str,
    max_output_tokens: u64,
    req: &GatewayExtractRequest<'_>,
    schema_name: Option<&str>,
    schema: Option<&Value>,
    include_reasoning_effort: bool,
) -> Value {
    let response_format = match (schema_name, schema) {
        (Some(name), Some(s)) => json!({
            "type": "json_schema",
            "json_schema": {
                "name": name,
                "strict": true,
                "schema": s
            }
        }),
        _ => json!({ "type": "json_object" }),
    };
    let mut body = json!({
        "model": model,
        "max_tokens": max_output_tokens,
        "stream": false,
        "response_format": response_format,
        "messages": [
            { "role": "system", "content": req.system_prompt },
            { "role": "user", "content": req.user_input }
        ]
    });
    if include_reasoning_effort
        && !req.disable_thinking
        && let Some(effort) = req.reasoning_effort.and_then(normalize_reasoning_effort)
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("reasoning_effort".to_string(), json!(effort));
    }
    body
}

fn call_gateway_raw(
    req: &GatewayExtractRequest<'_>,
    schema_name: &str,
    schema: Value,
    default_max_output_tokens: u64,
    default_timeout_secs: u64,
) -> Result<(String, GatewayTokenUsage)> {
    let base = normalize_gateway_base(req.endpoint)?;
    let model = req.model.trim();
    if model.is_empty() {
        bail!("gateway model is empty; connect to your gateway and select a model first");
    }
    let protocol = normalize_phase1_protocol(req.protocol)
        .ok_or_else(|| anyhow!("unsupported gateway protocol: {:?}", req.protocol))?;
    let api_key = resolve_api_key(req.api_key_env, &base)?;
    let loopback = is_loopback_url(&base);
    let max_output_tokens = req.max_output_tokens.unwrap_or(default_max_output_tokens);
    let timeout_secs = req.timeout_secs.unwrap_or(default_timeout_secs);

    match protocol {
        PROTOCOL_ANTHROPIC_MESSAGES => {
            let body = build_anthropic_messages_body(model, max_output_tokens, req);
            let mut headers = vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ];
            if !api_key.is_empty() {
                headers.push(("x-api-key".to_string(), api_key.clone()));
            }
            let payload = serde_json::to_vec(&body)?;
            let (code, resp) = curl_http_with_retry(
                "POST",
                &format!("{base}/v1/messages"),
                &headers,
                Some(&payload),
                timeout_secs,
                loopback,
            )?;
            ensure_http_ok("POST /v1/messages", code, &resp, &api_key)?;
            parse_anthropic_messages_response(&resp)
        }
        PROTOCOL_OPENAI_RESPONSES => {
            let body = build_openai_responses_body(model, max_output_tokens, req, schema_name, schema);
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            let payload = serde_json::to_vec(&body)?;
            let (code, resp) = curl_http_with_retry(
                "POST",
                &format!("{base}/v1/responses"),
                &headers,
                Some(&payload),
                timeout_secs,
                loopback,
            )?;
            ensure_http_ok("POST /v1/responses", code, &resp, &api_key)?;
            parse_openai_responses_body(&resp)
        }
        PROTOCOL_OPENAI_CHAT => {
            let mut use_schema = true;
            let mut use_reasoning = !req.disable_thinking
                && req.reasoning_effort.and_then(normalize_reasoning_effort).is_some();
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            let url = format!("{base}/v1/chat/completions");
            let (code, resp) = loop {
                let body = build_openai_chat_body(
                    model,
                    max_output_tokens,
                    req,
                    use_schema.then_some(schema_name),
                    use_schema.then_some(&schema),
                    use_reasoning,
                );
                let payload = serde_json::to_vec(&body)?;
                let (code, resp) = curl_http_with_retry(
                    "POST",
                    &url,
                    &headers,
                    Some(&payload),
                    timeout_secs,
                    loopback,
                )?;
                let fallback = detect_openai_chat_compat_fallback(
                    code,
                    &resp,
                    use_schema,
                    use_reasoning,
                    false,
                );
                if !fallback.any() {
                    break (code, resp);
                }
                if fallback.drop_json_schema {
                    use_schema = false;
                }
                if fallback.drop_reasoning_effort {
                    use_reasoning = false;
                }
            };
            ensure_http_ok("POST /v1/chat/completions", code, &resp, &api_key)?;
            parse_openai_chat_response(&resp)
        }
        _ => bail!("unsupported protocol: {protocol}"),
    }
}

fn build_openai_responses_body(
    model: &str,
    max_output_tokens: u64,
    req: &GatewayExtractRequest<'_>,
    schema_name: &str,
    schema: Value,
) -> Value {
    let mut body = json!({
        "model": model,
        "max_output_tokens": max_output_tokens,
        "instructions": req.system_prompt,
        "input": [{ "role": "user", "content": req.user_input }],
        "stream": true,
        "text": {
            "format": {
                "type": "json_schema",
                "name": schema_name,
                "strict": true,
                "schema": schema
            }
        }
    });
    if let Some(obj) = body.as_object_mut()
        && let Some(effort) =
            resolve_openai_responses_reasoning_effort(req.disable_thinking, req.reasoning_effort)
    {
        obj.insert("reasoning".to_string(), json!({ "effort": effort }));
    }
    body
}

fn ensure_http_ok(label: &str, code: u16, body: &str, api_key: &str) -> Result<()> {
    if (200..300).contains(&code) {
        return Ok(());
    }
    let snippet: String = redact_gateway_error(body.trim(), api_key).chars().take(320).collect();
    bail!("{label} returned HTTP {code}: {snippet}");
}

pub fn parse_anthropic_messages_response(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse Anthropic /v1/messages JSON")?;
    if v.get("type").and_then(Value::as_str) == Some("error") {
        let msg = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Anthropic /v1/messages error");
        bail!("Anthropic /v1/messages error: {}", redact_text(msg));
    }
    if v.get("stop_reason").and_then(Value::as_str) == Some("max_tokens") {
        bail!("Anthropic /v1/messages response was truncated (stop_reason == \"max_tokens\")");
    }
    let mut text = String::new();
    if let Some(blocks) = v.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = block.get("text").and_then(Value::as_str)
            {
                text.push_str(t);
            }
        }
    }
    if text.trim().is_empty() {
        bail!("Anthropic /v1/messages response contained no text block");
    }
    let u = v.get("usage");
    let usage = extract_anthropic_usage(u);
    Ok((text, usage))
}

fn extract_anthropic_usage(u: Option<&Value>) -> GatewayTokenUsage {
    GatewayTokenUsage {
        input_tokens: u.and_then(|x| x.get("input_tokens")).and_then(Value::as_u64).unwrap_or(0),
        cached_tokens: u
            .and_then(|x| x.get("cache_read_input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: u.and_then(|x| x.get("output_tokens")).and_then(Value::as_u64).unwrap_or(0),
    }
}

fn check_responses_object_status(resp: &Value, context_label: &str) -> Result<Option<String>> {
    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("responses error");
        bail!("{context_label} error: {}", redact_text(msg));
    }
    let status = resp.get("status").and_then(Value::as_str);
    if status == Some("incomplete") {
        let reason = resp
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!("{context_label} was incomplete/truncated (reason: {reason})");
    }
    if let Some(s) = status
        && s != "completed"
    {
        let msg = resp
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("non-completed status");
        bail!("{context_label} ended with non-completed status `{s}`: {}", redact_text(msg));
    }
    Ok(status.map(str::to_string))
}

pub fn parse_openai_responses_body(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let trimmed = raw.trim();
    // Handle non-streaming JSON fallback if a gateway returns a plain JSON object.
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).context("parse /v1/responses JSON")?;
        check_responses_object_status(&v, "/v1/responses output")?;
        let text = extract_responses_object_text(&v)
            .ok_or_else(|| anyhow!("/v1/responses JSON contained no output text"))?;
        let usage = extract_responses_usage(v.get("usage"));
        return Ok((text, usage));
    }

    let mut delta_text = String::new();
    let mut completed_text: Option<String> = None;
    let mut usage = GatewayTokenUsage::default();
    let mut saw_completed = false;

    for line in trimmed.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    delta_text.push_str(d);
                }
            }
            "response.output_text.done" => {
                if delta_text.is_empty()
                    && let Some(t) = ev.get("text").and_then(Value::as_str)
                {
                    delta_text.push_str(t);
                }
            }
            "response.completed" => {
                let resp = ev
                    .get("response")
                    .ok_or_else(|| anyhow!("/v1/responses response.completed event missing `response` object"))?;
                check_responses_object_status(resp, "/v1/responses stream")?;
                saw_completed = true;
                usage = extract_responses_usage(resp.get("usage"));
                if completed_text.is_none() {
                    completed_text = extract_responses_object_text(resp);
                }
            }
            "response.incomplete" => {
                let reason = ev
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                bail!("/v1/responses stream was incomplete/truncated (reason: {reason})");
            }
            "error" | "response.failed" => {
                let msg = ev
                    .get("error")
                    .or_else(|| ev.get("response").and_then(|r| r.get("error")))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("responses stream failed");
                bail!("/v1/responses stream error: {}", redact_text(msg));
            }
            _ => {}
        }
    }

    if !saw_completed {
        bail!(
            "/v1/responses SSE stream ended without terminal response.completed event (incomplete stream)"
        );
    }

    let final_text = if !delta_text.trim().is_empty() {
        delta_text
    } else if let Some(ct) = completed_text {
        ct
    } else {
        bail!("/v1/responses SSE stream produced no output text");
    };
    Ok((final_text, usage))
}

fn extract_responses_object_text(resp: &Value) -> Option<String> {
    if let Some(t) = resp.get("output_text").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        return Some(t.to_string());
    }
    let mut buf = String::new();
    if let Some(output) = resp.get("output").and_then(Value::as_array) {
        for item in output {
            if !matches!(item.get("type").and_then(Value::as_str), Some("message") | None) {
                continue;
            }
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    if matches!(part.get("type").and_then(Value::as_str), Some("output_text" | "text"))
                        && let Some(t) = part.get("text").and_then(Value::as_str)
                    {
                        buf.push_str(t);
                    }
                }
            }
        }
    }
    (!buf.trim().is_empty()).then_some(buf)
}

fn extract_responses_usage(u: Option<&Value>) -> GatewayTokenUsage {
    GatewayTokenUsage {
        input_tokens: u.and_then(|x| x.get("input_tokens")).and_then(Value::as_u64).unwrap_or(0),
        cached_tokens: u
            .and_then(|x| x.get("input_tokens_details"))
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: u.and_then(|x| x.get("output_tokens")).and_then(Value::as_u64).unwrap_or(0),
    }
}

fn extract_openai_chat_usage(u: Option<&Value>) -> GatewayTokenUsage {
    GatewayTokenUsage {
        input_tokens: u.and_then(|x| x.get("prompt_tokens")).and_then(Value::as_u64).unwrap_or(0),
        cached_tokens: u
            .and_then(|x| x.get("prompt_tokens_details"))
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: u
            .and_then(|x| x.get("completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

pub fn parse_openai_chat_response(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse /v1/chat/completions JSON")?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("chat completions error");
        bail!("/v1/chat/completions error: {}", redact_text(msg));
    }
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| anyhow!("/v1/chat/completions response has no choices[0]"))?;
    if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
        bail!("/v1/chat/completions response was truncated (finish_reason == \"length\")");
    }
    let content = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("/v1/chat/completions response has no choices[0].message.content"))?;
    let usage = extract_openai_chat_usage(v.get("usage"));
    Ok((content.to_string(), usage))
}

// ---------------------------------------------------------------------------
// Unified Multi-Turn Tool-Calling API (openai_responses / anthropic_messages / openai_chat)
// ---------------------------------------------------------------------------

struct ToolTurnBodyParams<'a> {
    model: &'a str,
    system_prompt: &'a str,
    messages: &'a [GatewayTurnMessage],
    tools: &'a [GatewayToolDef],
    max_output_tokens: u64,
    reasoning_effort: Option<&'a str>,
    disable_thinking: bool,
}

fn value_to_arguments_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

fn parse_tool_arguments_object(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v @ Value::Object(_)) => v,
        Ok(other) => json!({ "value": other }),
        Err(_) => json!({ "_raw_arguments": raw }),
    }
}

fn build_openai_responses_tool_body(p: &ToolTurnBodyParams<'_>) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for msg in p.messages {
        match msg {
            GatewayTurnMessage::User(content) => {
                input.push(json!({ "role": "user", "content": content }));
            }
            GatewayTurnMessage::Assistant {
                text,
                tool_calls,
                raw_output_items,
            } => {
                if !text.trim().is_empty() {
                    input.push(json!({ "role": "assistant", "content": text }));
                }
                for tc in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tc.call_id,
                        "name": tc.name,
                        "arguments": tc.arguments
                    }));
                }
                if text.trim().is_empty() && tool_calls.is_empty() {
                    input.extend(raw_output_items.iter().cloned());
                }
            }
            GatewayTurnMessage::ToolResult { call_id, output, .. } => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output
                }));
            }
        }
    }

    let mut body = json!({
        "model": p.model,
        "max_output_tokens": p.max_output_tokens,
        "instructions": p.system_prompt,
        "input": input,
        "stream": true
    });

    if let Some(obj) = body.as_object_mut() {
        if !p.tools.is_empty() {
            let tools_json: Vec<Value> = p
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools_json));
            obj.insert("tool_choice".to_string(), json!("auto"));
            obj.insert("parallel_tool_calls".to_string(), json!(true));
        }
        if let Some(effort) =
            resolve_openai_responses_reasoning_effort(p.disable_thinking, p.reasoning_effort)
        {
            obj.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
    }
    body
}

fn extract_responses_function_calls(resp: &Value) -> Result<Vec<GatewayToolCall>> {
    let mut calls = Vec::new();
    let Some(output) = resp.get("output").and_then(Value::as_array) else {
        return Ok(calls);
    };
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let call_id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("/v1/responses function_call item missing `call_id`"))?;
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("/v1/responses function_call item missing `name`"))?;
        let arguments = value_to_arguments_string(item.get("arguments"));
        calls.push(GatewayToolCall {
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments,
        });
    }
    Ok(calls)
}

#[derive(Default)]
struct StreamedFunctionCall {
    item_id: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
}

/// Parse an OpenAI `/v1/responses` SSE stream (or non-streaming JSON fallback) for a multi-turn tool call.
pub fn parse_openai_responses_tool_body(raw: &str) -> Result<GatewayToolTurnResult> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).context("parse /v1/responses JSON")?;
        let status = check_responses_object_status(&v, "/v1/responses output")?;
        let text = extract_responses_object_text(&v).unwrap_or_default();
        let tool_calls = extract_responses_function_calls(&v)?;
        if text.trim().is_empty() && tool_calls.is_empty() {
            bail!("/v1/responses JSON contained neither output text nor function_call items");
        }
        let raw_output_items = v
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return Ok(GatewayToolTurnResult {
            text,
            tool_calls,
            raw_output_items,
            usage: extract_responses_usage(v.get("usage")),
            duration_ms: 0,
            stop_reason: status.or_else(|| Some("completed".to_string())),
        });
    }

    let mut delta_text = String::new();
    let mut completed_text: Option<String> = None;
    let mut completed_calls: Vec<GatewayToolCall> = Vec::new();
    let mut streamed_calls: BTreeMap<u64, StreamedFunctionCall> = BTreeMap::new();
    let mut raw_output_items: Vec<Value> = Vec::new();
    let mut usage = GatewayTokenUsage::default();
    let mut stop_reason: Option<String> = None;
    let mut saw_completed = false;

    for line in trimmed.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    delta_text.push_str(d);
                }
            }
            "response.output_text.done" => {
                if delta_text.is_empty()
                    && let Some(t) = ev.get("text").and_then(Value::as_str)
                {
                    delta_text.push_str(t);
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = ev.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item.get("id").and_then(Value::as_str);
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let idx = ev
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            streamed_calls.iter().find_map(|(&k, existing)| {
                                let id_match = item_id.is_some()
                                    && existing.item_id.as_deref() == item_id;
                                let cid_match = call_id.is_some()
                                    && !existing.call_id.is_empty()
                                    && Some(existing.call_id.as_str()) == call_id;
                                (id_match || cid_match).then_some(k)
                            })
                        })
                        .unwrap_or(streamed_calls.len() as u64);
                    let entry = streamed_calls.entry(idx).or_default();
                    if let Some(id) = item_id {
                        entry.item_id = Some(id.to_string());
                    }
                    if let Some(cid) = call_id {
                        entry.call_id = cid.to_string();
                    }
                    if let Some(name) = item.get("name").and_then(Value::as_str)
                        && !name.trim().is_empty()
                    {
                        entry.name = name.trim().to_string();
                    }
                    if let Some(args) = item.get("arguments")
                        && !args.is_null()
                    {
                        let rendered = value_to_arguments_string(Some(args));
                        if !rendered.is_empty() {
                            entry.arguments = rendered;
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                    let target = if let Some(idx) = ev.get("output_index").and_then(Value::as_u64) {
                        Some(streamed_calls.entry(idx).or_default())
                    } else if let Some(item_id) = ev.get("item_id").and_then(Value::as_str) {
                        streamed_calls
                            .values_mut()
                            .find(|c| c.item_id.as_deref() == Some(item_id))
                    } else {
                        None
                    };
                    if let Some(entry) = target {
                        entry.arguments.push_str(delta);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(args) = ev.get("arguments").and_then(Value::as_str) {
                    let target = if let Some(idx) = ev.get("output_index").and_then(Value::as_u64) {
                        Some(streamed_calls.entry(idx).or_default())
                    } else if let Some(item_id) = ev.get("item_id").and_then(Value::as_str) {
                        streamed_calls
                            .values_mut()
                            .find(|c| c.item_id.as_deref() == Some(item_id))
                    } else {
                        None
                    };
                    if let Some(entry) = target {
                        entry.arguments = args.to_string();
                    }
                }
            }
            "response.completed" => {
                let resp = ev
                    .get("response")
                    .ok_or_else(|| anyhow!("/v1/responses response.completed event missing `response` object"))?;
                let status = check_responses_object_status(resp, "/v1/responses stream")?;
                saw_completed = true;
                stop_reason = status.or_else(|| Some("completed".to_string()));
                usage = extract_responses_usage(resp.get("usage"));
                completed_text = extract_responses_object_text(resp);
                completed_calls = extract_responses_function_calls(resp)?;
                if let Some(items) = resp.get("output").and_then(Value::as_array) {
                    raw_output_items = items.clone();
                }
            }
            "response.incomplete" => {
                let reason = ev
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                bail!("/v1/responses stream was incomplete/truncated (reason: {reason})");
            }
            "error" | "response.failed" => {
                let msg = ev
                    .get("error")
                    .or_else(|| ev.get("response").and_then(|r| r.get("error")))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("responses stream failed");
                bail!("/v1/responses stream error: {}", redact_text(msg));
            }
            _ => {}
        }
    }

    if !saw_completed {
        bail!(
            "/v1/responses SSE stream ended without terminal response.completed event (incomplete stream)"
        );
    }

    let tool_calls = if !completed_calls.is_empty() {
        completed_calls
    } else {
        streamed_calls
            .into_values()
            .filter(|c| !c.call_id.is_empty() && !c.name.is_empty())
            .map(|c| GatewayToolCall {
                call_id: c.call_id,
                name: c.name,
                arguments: if c.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    c.arguments
                },
            })
            .collect()
    };

    let text = match completed_text {
        Some(ct) if !ct.trim().is_empty() => ct,
        _ => delta_text,
    };

    if text.trim().is_empty() && tool_calls.is_empty() {
        bail!("/v1/responses SSE stream completed with neither output text nor function_call items");
    }

    Ok(GatewayToolTurnResult {
        text,
        tool_calls,
        raw_output_items,
        usage,
        duration_ms: 0,
        stop_reason,
    })
}

fn append_anthropic_user_block(out_messages: &mut Vec<Value>, block: Value) {
    if let Some(last) = out_messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
    {
        match last.get_mut("content") {
            Some(Value::Array(arr)) => {
                arr.push(block);
                return;
            }
            Some(Value::String(existing)) => {
                let prev = std::mem::take(existing);
                last["content"] = Value::Array(vec![
                    json!({ "type": "text", "text": prev }),
                    block,
                ]);
                return;
            }
            _ => {}
        }
    }
    out_messages.push(json!({
        "role": "user",
        "content": [block]
    }));
}

fn build_anthropic_messages_tool_body(p: &ToolTurnBodyParams<'_>) -> Value {
    let mut out_messages: Vec<Value> = Vec::new();
    for msg in p.messages {
        match msg {
            GatewayTurnMessage::User(text) => {
                if let Some(last) = out_messages.last()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                {
                    append_anthropic_user_block(
                        &mut out_messages,
                        json!({ "type": "text", "text": text }),
                    );
                } else {
                    out_messages.push(json!({ "role": "user", "content": text }));
                }
            }
            GatewayTurnMessage::Assistant {
                text,
                tool_calls,
                raw_output_items,
            } => {
                let mut blocks: Vec<Value> = Vec::new();
                for item in raw_output_items {
                    if matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    ) {
                        blocks.push(item.clone());
                    }
                }
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for tc in tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.call_id,
                        "name": tc.name,
                        "input": parse_tool_arguments_object(&tc.arguments)
                    }));
                }
                if !blocks.is_empty() {
                    out_messages.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            GatewayTurnMessage::ToolResult { call_id, output, .. } => {
                append_anthropic_user_block(
                    &mut out_messages,
                    json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": output
                    }),
                );
            }
        }
    }

    let mut body = json!({
        "model": p.model,
        "max_tokens": p.max_output_tokens,
        "system": p.system_prompt,
        "messages": out_messages
    });

    if let Some(obj) = body.as_object_mut() {
        if !p.tools.is_empty() {
            let tools_json: Vec<Value> = p
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools_json));
        }
        apply_anthropic_thinking(obj, p.max_output_tokens, p.disable_thinking, p.reasoning_effort);
    }
    body
}

/// Parse an Anthropic `/v1/messages` JSON response for a multi-turn tool call.
pub fn parse_anthropic_messages_tool_response(raw: &str) -> Result<GatewayToolTurnResult> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse Anthropic /v1/messages JSON")?;
    if v.get("type").and_then(Value::as_str) == Some("error") {
        let msg = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Anthropic /v1/messages error");
        bail!("Anthropic /v1/messages error: {}", redact_text(msg));
    }
    let stop_reason = v.get("stop_reason").and_then(Value::as_str).map(str::to_string);
    if stop_reason.as_deref() == Some("max_tokens") {
        bail!("Anthropic /v1/messages response was truncated (stop_reason == \"max_tokens\")");
    }

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut raw_output_items = Vec::new();
    if let Some(blocks) = v.get("content").and_then(Value::as_array) {
        raw_output_items = blocks.clone();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let call_id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| anyhow!("Anthropic tool_use block missing `id`"))?;
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| anyhow!("Anthropic tool_use block missing `name`"))?;
                    let arguments = value_to_arguments_string(block.get("input"));
                    tool_calls.push(GatewayToolCall {
                        call_id: call_id.to_string(),
                        name: name.to_string(),
                        arguments,
                    });
                }
                _ => {}
            }
        }
    }

    if text.trim().is_empty() && tool_calls.is_empty() {
        bail!("Anthropic /v1/messages response contained neither text nor tool_use blocks");
    }

    Ok(GatewayToolTurnResult {
        text,
        tool_calls,
        raw_output_items,
        usage: extract_anthropic_usage(v.get("usage")),
        duration_ms: 0,
        stop_reason,
    })
}

fn build_openai_chat_tool_body(
    p: &ToolTurnBodyParams<'_>,
    include_reasoning_effort: bool,
    include_parallel_tool_calls: bool,
) -> Value {
    let mut out_messages: Vec<Value> = Vec::new();
    if !p.system_prompt.is_empty() {
        out_messages.push(json!({ "role": "system", "content": p.system_prompt }));
    }
    for msg in p.messages {
        match msg {
            GatewayTurnMessage::User(content) => {
                out_messages.push(json!({ "role": "user", "content": content }));
            }
            GatewayTurnMessage::Assistant {
                text,
                tool_calls,
                raw_output_items,
            } => {
                let mut m = serde_json::Map::new();
                m.insert("role".to_string(), json!("assistant"));
                if text.is_empty() && !tool_calls.is_empty() {
                    m.insert("content".to_string(), Value::Null);
                } else {
                    m.insert("content".to_string(), json!(text));
                }
                if !tool_calls.is_empty() {
                    let tcs: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.call_id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments
                                }
                            })
                        })
                        .collect();
                    m.insert("tool_calls".to_string(), Value::Array(tcs));
                }
                if let Some(rc) = raw_output_items
                    .iter()
                    .find_map(|item| item.get("reasoning_content").and_then(Value::as_str))
                {
                    m.insert("reasoning_content".to_string(), json!(rc));
                }
                out_messages.push(Value::Object(m));
            }
            GatewayTurnMessage::ToolResult { call_id, output, .. } => {
                out_messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": output
                }));
            }
        }
    }

    let mut body = json!({
        "model": p.model,
        "max_tokens": p.max_output_tokens,
        "stream": false,
        "messages": out_messages
    });

    if let Some(obj) = body.as_object_mut() {
        if !p.tools.is_empty() {
            let tools_json: Vec<Value> = p
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters
                        }
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools_json));
            obj.insert("tool_choice".to_string(), json!("auto"));
            if include_parallel_tool_calls {
                obj.insert("parallel_tool_calls".to_string(), json!(true));
            }
        }
        if include_reasoning_effort
            && !p.disable_thinking
            && let Some(effort) = p.reasoning_effort.and_then(normalize_reasoning_effort)
        {
            obj.insert("reasoning_effort".to_string(), json!(effort));
        }
    }
    body
}

/// Parse an OpenAI `/v1/chat/completions` JSON response for a multi-turn tool call.
pub fn parse_openai_chat_tool_response(raw: &str) -> Result<GatewayToolTurnResult> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse /v1/chat/completions JSON")?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("chat completions error");
        bail!("/v1/chat/completions error: {}", redact_text(msg));
    }
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| anyhow!("/v1/chat/completions response has no choices[0]"))?;
    let stop_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    if stop_reason.as_deref() == Some("length") {
        bail!("/v1/chat/completions response was truncated (finish_reason == \"length\")");
    }
    let message = choice
        .get("message")
        .ok_or_else(|| anyhow!("/v1/chat/completions response has no choices[0].message"))?;
    let text = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("/v1/chat/completions tool_call missing `id`"))?;
            let func = tc
                .get("function")
                .ok_or_else(|| anyhow!("/v1/chat/completions tool_call missing `function`"))?;
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("/v1/chat/completions tool_call missing `function.name`"))?;
            let arguments = value_to_arguments_string(func.get("arguments"));
            tool_calls.push(GatewayToolCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments,
            });
        }
    }
    if text.trim().is_empty() && tool_calls.is_empty() {
        bail!("/v1/chat/completions response contained neither message.content nor tool_calls");
    }
    Ok(GatewayToolTurnResult {
        text,
        tool_calls,
        raw_output_items: vec![message.clone()],
        usage: extract_openai_chat_usage(v.get("usage")),
        duration_ms: 0,
        stop_reason,
    })
}

/// Execute one turn of a multi-turn tool-calling conversation across any supported gateway
/// protocol (`openai_responses`, `anthropic_messages`, `openai_chat`).
pub fn call_gateway_tool_turn(
    cfg: &GatewayCallConfig,
    system_prompt: &str,
    messages: &[GatewayTurnMessage],
    tools: &[GatewayToolDef],
    max_output_tokens: u32,
    reasoning_effort: Option<&str>,
    disable_thinking: bool,
) -> Result<GatewayToolTurnResult> {
    let start = Instant::now();
    let base = normalize_gateway_base(&cfg.endpoint)?;
    let model = cfg.model.trim();
    if model.is_empty() {
        bail!("gateway model is empty; connect to your gateway and select a model first");
    }
    let protocol = normalize_phase1_protocol(&cfg.protocol)
        .ok_or_else(|| anyhow!("unsupported gateway protocol: {:?}", cfg.protocol))?;
    let api_key = resolve_api_key(cfg.api_key_env.as_deref(), &base)?;
    let loopback = is_loopback_url(&base);
    let timeout_secs = cfg.timeout_secs.unwrap_or(PHASE2_TIMEOUT_SECS);
    let params = ToolTurnBodyParams {
        model,
        system_prompt,
        messages,
        tools,
        max_output_tokens: u64::from(max_output_tokens),
        reasoning_effort,
        disable_thinking,
    };

    let mut result = match protocol {
        PROTOCOL_OPENAI_RESPONSES => {
            let body = build_openai_responses_tool_body(&params);
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            let payload = serde_json::to_vec(&body)?;
            let (code, resp) = curl_http_with_retry(
                "POST",
                &format!("{base}/v1/responses"),
                &headers,
                Some(&payload),
                timeout_secs,
                loopback,
            )?;
            ensure_http_ok("POST /v1/responses", code, &resp, &api_key)?;
            parse_openai_responses_tool_body(&resp)?
        }
        PROTOCOL_ANTHROPIC_MESSAGES => {
            let body = build_anthropic_messages_tool_body(&params);
            let mut headers = vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ];
            if !api_key.is_empty() {
                headers.push(("x-api-key".to_string(), api_key.clone()));
            }
            let payload = serde_json::to_vec(&body)?;
            let (code, resp) = curl_http_with_retry(
                "POST",
                &format!("{base}/v1/messages"),
                &headers,
                Some(&payload),
                timeout_secs,
                loopback,
            )?;
            ensure_http_ok("POST /v1/messages", code, &resp, &api_key)?;
            parse_anthropic_messages_tool_response(&resp)?
        }
        PROTOCOL_OPENAI_CHAT => {
            let mut use_reasoning = !disable_thinking
                && reasoning_effort.and_then(normalize_reasoning_effort).is_some();
            let mut use_parallel = !tools.is_empty();
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            let url = format!("{base}/v1/chat/completions");
            let (code, resp) = loop {
                let body = build_openai_chat_tool_body(&params, use_reasoning, use_parallel);
                let payload = serde_json::to_vec(&body)?;
                let (code, resp) = curl_http_with_retry(
                    "POST",
                    &url,
                    &headers,
                    Some(&payload),
                    timeout_secs,
                    loopback,
                )?;
                let fallback = detect_openai_chat_compat_fallback(
                    code,
                    &resp,
                    false,
                    use_reasoning,
                    use_parallel,
                );
                if !fallback.any() {
                    break (code, resp);
                }
                if fallback.drop_reasoning_effort {
                    use_reasoning = false;
                }
                if fallback.drop_parallel_tool_calls {
                    use_parallel = false;
                }
            };
            ensure_http_ok("POST /v1/chat/completions", code, &resp, &api_key)?;
            parse_openai_chat_tool_response(&resp)?
        }
        _ => bail!("unsupported protocol: {protocol}"),
    };
    result.duration_ms = start.elapsed().as_millis() as u64;
    Ok(result)
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_unique_private_file(prefix: &str, ext: &str) -> Result<(TempFileGuard, fs::File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{seq}.{ext}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(file) => return Ok((TempFileGuard(path), file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("create private temp file {}", path.display()));
            }
        }
    }
    bail!("failed to allocate unique private temporary file for {prefix}")
}

fn strip_header_crlf(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

fn create_private_curl_config(headers: &[(String, String)]) -> Result<Option<TempFileGuard>> {
    if headers.is_empty() {
        return Ok(None);
    }
    let (guard, mut file) = create_unique_private_file("agy-memory-curl", "cfg")?;
    for (k, v) in headers {
        let clean_k = strip_header_crlf(k).trim().to_string();
        if clean_k.is_empty() {
            continue;
        }
        let clean_v = strip_header_crlf(v);
        let escaped = clean_v.replace('\\', "\\\\").replace('"', "\\\"");
        writeln!(file, "header = \"{clean_k}: {escaped}\"")?;
    }
    file.flush()?;
    Ok(Some(guard))
}

fn create_private_request_body_file(bytes: &[u8]) -> Result<TempFileGuard> {
    let (guard, mut file) = create_unique_private_file("agy-memory-body", "json")?;
    file.write_all(bytes)
        .with_context(|| format!("write request body temp file {}", guard.0.display()))?;
    file.flush()
        .with_context(|| format!("flush request body temp file {}", guard.0.display()))?;
    Ok(guard)
}

fn is_retryable_http_status(code: u16) -> bool {
    matches!(code, 429 | 500 | 502 | 503 | 504)
}

fn is_retryable_curl_exit(code: Option<i32>) -> bool {
    matches!(code, Some(28 | 52 | 56))
}

fn parse_retry_after_secs(headers_raw: &str) -> Option<u64> {
    let mut found = None;
    for line in headers_raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("retry-after")
            && let Ok(secs) = val.trim().parse::<u64>()
        {
            found = Some(secs.min(MAX_RETRY_AFTER_SECS));
        }
    }
    found
}

fn compute_retry_delay(attempt: usize, retry_after_secs: Option<u64>) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS));
    }
    let mult = 1u64.checked_shl(attempt.min(6) as u32).unwrap_or(64);
    Duration::from_millis((BASE_RETRY_BACKOFF_MS.saturating_mul(mult)).min(MAX_RETRY_AFTER_SECS * 1000))
}

fn curl_http_with_retry(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    bypass_proxy: bool,
) -> Result<(u16, String)> {
    for attempt in 0..=MAX_GATEWAY_RETRIES {
        match curl_http_once(method, url, headers, body, timeout_secs, bypass_proxy) {
            Ok((code, resp_body, retry_after)) => {
                if is_retryable_http_status(code) && attempt < MAX_GATEWAY_RETRIES {
                    std::thread::sleep(compute_retry_delay(attempt, retry_after));
                    continue;
                }
                return Ok((code, resp_body));
            }
            Err((exit_code, err)) => {
                if is_retryable_curl_exit(exit_code) && attempt < MAX_GATEWAY_RETRIES {
                    std::thread::sleep(compute_retry_delay(attempt, None));
                    continue;
                }
                return Err(err);
            }
        }
    }
    unreachable!("retry loop always returns on attempt == MAX_GATEWAY_RETRIES")
}

fn curl_http(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    bypass_proxy: bool,
) -> Result<(u16, String)> {
    curl_http_once(method, url, headers, body, timeout_secs, bypass_proxy)
        .map(|(code, body, _)| (code, body))
        .map_err(|(_, err)| err)
}

type CurlOnceResult = std::result::Result<(u16, String, Option<u64>), (Option<i32>, anyhow::Error)>;

fn curl_http_once(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    bypass_proxy: bool,
) -> CurlOnceResult {
    let header_cfg = create_private_curl_config(headers).map_err(|e| (None, e))?;
    let body_guard = match body {
        Some(bytes) => Some(create_private_request_body_file(bytes).map_err(|e| (None, e))?),
        None => None,
    };
    let (dump_guard, _dump_file) = create_unique_private_file("agy-memory-hdr", "txt").map_err(|e| (None, e))?;
    drop(_dump_file);
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--connect-timeout",
        "5",
        "--max-time",
        &timeout_secs.to_string(),
    ]);
    cmd.arg("-D").arg(&dump_guard.0);
    cmd.args(["-X", method, "-w", "\n%{http_code}"]);
    if bypass_proxy {
        cmd.args(["--noproxy", "*"]);
    }
    if let Some(cfg) = &header_cfg {
        cmd.arg("-K").arg(&cfg.0);
    }
    if let Some(bg) = &body_guard {
        let mut arg = OsString::from("@");
        arg.push(&bg.0);
        cmd.arg("--data-binary").arg(arg);
    }
    cmd.arg(url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd.output().context("spawn and wait for curl").map_err(|e| (None, e))?;
    if !output.status.success() {
        let exit_code = output.status.code();
        let stderr = redact_text(String::from_utf8_lossy(&output.stderr).trim());
        return Err((exit_code, anyhow!("curl failed (exit {}): {stderr}", output.status)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (resp_body, status_str) = stdout
        .rsplit_once('\n')
        .ok_or_else(|| (None, anyhow!("unexpected curl output format")))?;
    let code: u16 = status_str
        .trim()
        .parse()
        .with_context(|| format!("parse HTTP status code {status_str:?}"))
        .map_err(|e| (None, e))?;
    let retry_after = fs::read_to_string(&dump_guard.0)
        .ok()
        .and_then(|raw| parse_retry_after_secs(&raw));
    Ok((code, resp_body.to_string(), retry_after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_gateway_base_and_detects_loopback() {
        assert_eq!(normalize_gateway_base("http://127.0.0.1:8241/v1/").unwrap(), "http://127.0.0.1:8241");
        assert_eq!(normalize_gateway_base("http://localhost:8241").unwrap(), "http://localhost:8241");
        assert_eq!(normalize_gateway_base("https://api.example.com/v1").unwrap(), "https://api.example.com");
        assert!(normalize_gateway_base("ftp://bad").is_err());
        assert!(normalize_gateway_base("http://127.0.0.1:8241 bad").is_err());

        assert!(is_loopback_url("http://127.0.0.1:8241"));
        assert!(is_loopback_url("http://localhost:11434"));
        assert!(is_loopback_url("http://[::1]:8241"));
        assert!(!is_loopback_url("https://api.openai.com"));
    }

    #[test]
    fn parses_codex_mixin_and_standard_models_catalog_verbatim() {
        let mixin_raw = r#"{
            "object": "list",
            "data": [
                {
                    "id": "deepseek-flash-example",
                    "display_name": "DeepSeek Flash Example (0.1x)",
                    "owned_by": "example-gateway",
                    "protocol": "anthropic_messages",
                    "api_path": "/v1/messages",
                    "ratio": "0.1x",
                    "context_window": 1024000,
                    "supports_thinking": true
                },
                {
                    "id": "gpt-example-model",
                    "protocol": "open_ai_responses",
                    "api_path": "/v1/responses",
                    "ratio": "0.3x"
                }
            ]
        }"#;
        let models = parse_models_catalog(mixin_raw).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "deepseek-flash-example");
        assert_eq!(models[0].suggested_protocol, PROTOCOL_ANTHROPIC_MESSAGES);
        assert_eq!(models[0].ratio.as_deref(), Some("0.1x"));
        assert_eq!(models[1].id, "gpt-example-model");
        assert_eq!(models[1].suggested_protocol, PROTOCOL_OPENAI_RESPONSES);

        let minimal_raw = r#"{"data": [{"id": "qwen2.5:14b"}]}"#;
        let minimal = parse_models_catalog(minimal_raw).unwrap();
        assert_eq!(minimal.len(), 1);
        assert_eq!(minimal[0].id, "qwen2.5:14b");
        assert_eq!(minimal[0].suggested_protocol, PROTOCOL_OPENAI_CHAT);
    }

    #[test]
    fn parses_all_three_wire_protocols() {
        let anth = r#"{
            "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "{\"rollout_slug\":\"s\",\"rollout_summary\":\"sum\",\"raw_memory\":\"\"}"}
            ],
            "usage": {"input_tokens": 1200, "cache_read_input_tokens": 300, "output_tokens": 90}
        }"#;
        let (t, u) = parse_anthropic_messages_response(anth).unwrap();
        assert!(t.contains("\"rollout_slug\":\"s\""));
        assert_eq!((u.input_tokens, u.cached_tokens, u.output_tokens), (1200, 300, 90));

        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"rollout_slug\\\":\\\"x\\\",\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\\\"rollout_summary\\\":\\\"y\\\",\\\"raw_memory\\\":\\\"\\\"}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":500,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens\":40}}}\n\n"
        );
        let (t2, u2) = parse_openai_responses_body(sse).unwrap();
        assert!(t2.contains("\"rollout_summary\":\"y\""));
        assert_eq!((u2.input_tokens, u2.cached_tokens, u2.output_tokens), (500, 100, 40));

        let chat = r#"{
            "choices": [{"message": {"content": "```json\n{\"rollout_slug\":\"c\",\"rollout_summary\":\"ok\",\"raw_memory\":\"\"}\n```"}}],
            "usage": {"prompt_tokens": 800, "prompt_tokens_details": {"cached_tokens": 200}, "completion_tokens": 55}
        }"#;
        let (t3, u3) = parse_openai_chat_response(chat).unwrap();
        assert!(t3.contains("\"rollout_slug\":\"c\""));
        assert_eq!((u3.input_tokens, u3.cached_tokens, u3.output_tokens), (800, 200, 55));
    }

    #[test]
    fn rejects_truncated_responses_and_parses_retry_after() {
        let anth_trunc = r#"{"stop_reason":"max_tokens","content":[{"type":"text","text":"{\"a\":1"}]}"#;
        assert!(parse_anthropic_messages_response(anth_trunc).unwrap_err().to_string().contains("truncated"));

        let chat_trunc = r#"{"choices":[{"finish_reason":"length","message":{"content":"{\"a\":"}}]}"#;
        assert!(parse_openai_chat_response(chat_trunc).unwrap_err().to_string().contains("truncated"));

        let resp_trunc = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output_text":"{}"}"#;
        assert!(parse_openai_responses_body(resp_trunc).unwrap_err().to_string().contains("incomplete"));

        let resp_sse_trunc = "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n";
        assert!(parse_openai_responses_body(resp_sse_trunc).unwrap_err().to_string().contains("incomplete"));

        assert_eq!(parse_retry_after_secs("HTTP/1.1 429 Too Many\r\nRetry-After: 4\r\n\r\n"), Some(4));
        assert_eq!(parse_retry_after_secs("retry-after: 999\r\n"), Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(parse_retry_after_secs("HTTP/1.1 500 Err\r\n\r\n"), None);

        assert!(is_retryable_http_status(429));
        assert!(is_retryable_http_status(503));
        assert!(!is_retryable_http_status(400));
        assert!(is_retryable_curl_exit(Some(28)));
        assert!(is_retryable_curl_exit(Some(52)));
        assert!(is_retryable_curl_exit(Some(56)));
        assert!(!is_retryable_curl_exit(Some(7)));

        let cfg = create_private_curl_config(&[("X-Test\r\nInjected".into(), "a\r\nb\"c".into())]).unwrap().unwrap();
        let content = fs::read_to_string(&cfg.0).unwrap();
        assert_eq!(content.lines().count(), 1);
        assert!(content.contains("X-TestInjected: ab\\\"c"), "{content}");
    }

    #[test]
    fn openai_responses_reasoning_effort_and_disable_thinking() {
        let base_req = |disable_thinking: bool, reasoning_effort: Option<&'static str>| GatewayExtractRequest {
            endpoint: "http://127.0.0.1:8241",
            protocol: PROTOCOL_OPENAI_RESPONSES,
            model: "mock-model",
            api_key_env: None,
            disable_thinking,
            reasoning_effort,
            max_output_tokens: None,
            timeout_secs: None,
            system_prompt: "sys",
            user_input: "usr",
        };
        // disable_thinking=true with None sends effort="low" instead of omitting reasoning
        let b_dis_none = build_openai_responses_body("mock-model", 1024, &base_req(true, None), "s", json!({}));
        assert_eq!(b_dis_none["reasoning"]["effort"], "low");

        // Explicit reasoning_effort is honored even when disable_thinking=true
        let b_dis_low = build_openai_responses_body("mock-model", 1024, &base_req(true, Some("low")), "s", json!({}));
        assert_eq!(b_dis_low["reasoning"]["effort"], "low");
        let b_dis_high = build_openai_responses_body("mock-model", 1024, &base_req(true, Some("high")), "s", json!({}));
        assert_eq!(b_dis_high["reasoning"]["effort"], "high");

        let b_med = build_openai_responses_body("mock-model", 1024, &base_req(false, Some("medium")), "s", json!({}));
        assert_eq!(b_med["reasoning"]["effort"], "medium");

        let b_none = build_openai_responses_body("mock-model", 1024, &base_req(false, None), "s", json!({}));
        assert!(b_none.get("reasoning").is_none());
    }

    #[test]
    fn phase1_char_budget_from_context_window_bounds_and_lookup() {
        // Fallback 128k -> 70% = 89_600 tokens * 3 = 268_800
        assert_eq!(phase1_char_budget_from_context_window(None), 268_800);
        assert_eq!(phase1_char_budget_from_context_window(Some(0)), 268_800);
        // Small context window clamps to min 48_000
        assert_eq!(phase1_char_budget_from_context_window(Some(8_192)), PHASE1_CHAR_BUDGET_MIN);
        assert_eq!(phase1_char_budget_from_context_window(Some(16_000)), PHASE1_CHAR_BUDGET_MIN);
        // Mid-size scales proportionally: 32_000 * 70% * 3 = 67_200, 64_000 * 70% * 3 = 134_400
        assert_eq!(phase1_char_budget_from_context_window(Some(32_000)), 67_200);
        assert_eq!(phase1_char_budget_from_context_window(Some(64_000)), 134_400);
        // Large context window clamps to max 320_000 without overflowing
        assert_eq!(phase1_char_budget_from_context_window(Some(200_000)), PHASE1_CHAR_BUDGET_MAX);
        assert_eq!(phase1_char_budget_from_context_window(Some(1_024_000)), PHASE1_CHAR_BUDGET_MAX);
        assert_eq!(phase1_char_budget_from_context_window(Some(u64::MAX)), PHASE1_CHAR_BUDGET_MAX);

        let catalog = parse_models_catalog(
            r#"{"data":[
                {"id":"model-a","context_window":200000},
                {"id":"model-b","context_length":65536},
                {"id":"model-zero","context_window":0}
            ]}"#,
        )
        .unwrap();
        assert_eq!(find_model_context_window(&catalog, "model-a"), Some(200_000));
        assert_eq!(find_model_context_window(&catalog, "model-b"), Some(65_536));
        assert_eq!(find_model_context_window(&catalog, "model-zero"), None);
        assert_eq!(find_model_context_window(&catalog, "missing"), None);
    }

    #[test]
    fn openai_responses_sse_requires_terminal_completed_event() {
        // Delta-only stream that drops before response.completed MUST fail closed
        let truncated_sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"rollout_slug\\\":\\\"partial\\\"}\"}\n\n"
        );
        let err = parse_openai_responses_body(truncated_sse).unwrap_err().to_string();
        assert!(err.contains("response.completed") || err.contains("incomplete"), "{err}");

        // response.completed with status=incomplete fails with reason
        let completed_incomplete = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
        );
        let err2 = parse_openai_responses_body(completed_incomplete).unwrap_err().to_string();
        assert!(err2.contains("max_output_tokens"), "{err2}");

        // response.failed fails cleanly with redacted error
        let failed_sse = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream failure sk-secret12345678901234567890\"}}}\n\n";
        let err3 = parse_openai_responses_body(failed_sse).unwrap_err().to_string();
        assert!(err3.contains("upstream failure"), "{err3}");
        assert!(!err3.contains("sk-secret12345678901234567890"), "{err3}");

        // Completed stream with output[] only (no deltas) succeeds and skips reasoning items
        let output_only = concat!(
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
            "{\"type\":\"reasoning\",\"content\":[{\"type\":\"text\",\"text\":\"internal thought\"}]},",
            "{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"ok\\\":true}\"}]}",
            "],\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n"
        );
        let (text, usage) = parse_openai_responses_body(output_only).unwrap();
        assert_eq!(text, "{\"ok\":true}");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
    }

    #[test]
    fn anthropic_and_openai_chat_reasoning_and_schema_builders() {
        let make_req = |disable_thinking: bool, reasoning_effort: Option<&'static str>| GatewayExtractRequest {
            endpoint: "http://127.0.0.1:8241",
            protocol: PROTOCOL_ANTHROPIC_MESSAGES,
            model: "claude-test",
            api_key_env: None,
            disable_thinking,
            reasoning_effort,
            max_output_tokens: None,
            timeout_secs: None,
            system_prompt: "sys",
            user_input: "usr",
        };

        let a_dis = build_anthropic_messages_body("claude-test", 32_768, &make_req(true, Some("high")));
        assert_eq!(a_dis["thinking"]["type"], "disabled");

        let a_low = build_anthropic_messages_body("claude-test", 32_768, &make_req(false, Some("low")));
        assert_eq!(a_low["thinking"]["type"], "enabled");
        assert_eq!(a_low["thinking"]["budget_tokens"], 2_048);

        let a_med = build_anthropic_messages_body("claude-test", 32_768, &make_req(false, Some("medium")));
        assert_eq!(a_med["thinking"]["budget_tokens"], 8_192);

        let a_high = build_anthropic_messages_body("claude-test", 32_768, &make_req(false, Some("high")));
        assert_eq!(a_high["thinking"]["budget_tokens"], 16_384);

        // Budget clamps strictly below max_tokens and omits when max_tokens <= 1024
        let a_clamped = build_anthropic_messages_body("claude-test", 4_096, &make_req(false, Some("high")));
        assert_eq!(a_clamped["thinking"]["budget_tokens"], 3_072);
        let a_tiny = build_anthropic_messages_body("claude-test", 1_024, &make_req(false, Some("low")));
        assert!(a_tiny.get("thinking").is_none());

        // OpenAI chat strict json_schema + reasoning_effort
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"], "additionalProperties": false});
        let c_strict = build_openai_chat_body(
            "gpt-test",
            8_192,
            &make_req(false, Some("medium")),
            Some("phase1_output"),
            Some(&schema),
            true,
        );
        assert_eq!(c_strict["response_format"]["type"], "json_schema");
        assert_eq!(c_strict["response_format"]["json_schema"]["name"], "phase1_output");
        assert_eq!(c_strict["response_format"]["json_schema"]["strict"], true);
        assert_eq!(c_strict["reasoning_effort"], "medium");

        let c_fallback = build_openai_chat_body(
            "gpt-test",
            8_192,
            &make_req(true, Some("high")),
            None,
            None,
            true,
        );
        assert_eq!(c_fallback["response_format"]["type"], "json_object");
        assert!(c_fallback.get("reasoning_effort").is_none());

        // Fallback detection distinguishes unsupported schema/effort from context/auth errors
        let fb_schema = detect_openai_chat_compat_fallback(
            400,
            r#"{"error":{"message":"response_format json_schema is not supported"}}"#,
            true,
            true,
            false,
        );
        assert!(fb_schema.drop_json_schema);
        assert!(!fb_schema.drop_reasoning_effort);

        let fb_effort = detect_openai_chat_compat_fallback(
            422,
            r#"{"error":{"message":"unknown parameter reasoning_effort"}}"#,
            true,
            true,
            false,
        );
        assert!(fb_effort.drop_reasoning_effort);

        let fb_ctx = detect_openai_chat_compat_fallback(
            400,
            r#"{"error":{"message":"context_length_exceeded"}}"#,
            true,
            true,
            true,
        );
        assert!(!fb_ctx.any());
    }

    #[test]
    fn builds_and_parses_openai_responses_tool_turns() {
        let tools = vec![GatewayToolDef {
            name: "memory_read".to_string(),
            description: "Read a memory file".to_string(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        }];
        let messages = vec![
            GatewayTurnMessage::User("Consolidate workspace".to_string()),
            GatewayTurnMessage::Assistant {
                text: "Let me inspect two files.".to_string(),
                tool_calls: vec![
                    GatewayToolCall {
                        call_id: "call_1".to_string(),
                        name: "memory_read".to_string(),
                        arguments: r#"{"path":"global/memory_summary.md"}"#.to_string(),
                    },
                    GatewayToolCall {
                        call_id: "call_2".to_string(),
                        name: "memory_read".to_string(),
                        arguments: r#"{"path":"projects/demo/memory_summary.md"}"#.to_string(),
                    },
                ],
                raw_output_items: vec![],
            },
            GatewayTurnMessage::ToolResult {
                call_id: "call_1".to_string(),
                name: "memory_read".to_string(),
                output: "global content".to_string(),
            },
            GatewayTurnMessage::ToolResult {
                call_id: "call_2".to_string(),
                name: "memory_read".to_string(),
                output: "project content".to_string(),
            },
        ];

        let body = build_openai_responses_tool_body(&ToolTurnBodyParams {
            model: "deepseek-v4.1-flash",
            system_prompt: "You are consolidator",
            messages: &messages,
            tools: &tools,
            max_output_tokens: 16_384,
            reasoning_effort: None,
            disable_thinking: true,
        });
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "memory_read");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 6);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_2");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["call_id"], "call_1");
        assert_eq!(input[5]["type"], "function_call_output");
        assert_eq!(input[5]["call_id"], "call_2");

        // Parse SSE with parallel function_call items in response.completed
        let sse_parallel = concat!(
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
            "{\"type\":\"reasoning\",\"summary\":[]},",
            "{\"type\":\"function_call\",\"call_id\":\"fc_a\",\"name\":\"memory_list\",\"arguments\":\"{}\"},",
            "{\"type\":\"function_call\",\"call_id\":\"fc_b\",\"name\":\"memory_read\",\"arguments\":\"{\\\"path\\\":\\\"a.md\\\"}\"}",
            "],\"usage\":{\"input_tokens\":400,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens\":80}}}\n\n"
        );
        let parsed = parse_openai_responses_tool_body(sse_parallel).unwrap();
        assert_eq!(parsed.text, "");
        assert_eq!(parsed.tool_calls.len(), 2);
        assert_eq!(parsed.tool_calls[0].call_id, "fc_a");
        assert_eq!(parsed.tool_calls[0].name, "memory_list");
        assert_eq!(parsed.tool_calls[1].call_id, "fc_b");
        assert_eq!(parsed.tool_calls[1].parse_arguments().unwrap()["path"], "a.md");
        assert_eq!(parsed.raw_output_items.len(), 3);
        assert_eq!(parsed.stop_reason.as_deref(), Some("completed"));
        assert_eq!(parsed.usage, GatewayUsage { input_tokens: 400, cached_tokens: 100, output_tokens: 80 });

        // Parse SSE when function_call arrives only via streamed item + argument delta events
        let sse_streamed = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_s1\",\"name\":\"memory_search\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"item_1\",\"delta\":\"{\\\"query\\\":\\\"foo\\\"}\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":50,\"output_tokens\":12}}}\n\n"
        );
        let streamed = parse_openai_responses_tool_body(sse_streamed).unwrap();
        assert_eq!(streamed.tool_calls.len(), 1);
        assert_eq!(streamed.tool_calls[0].call_id, "call_s1");
        assert_eq!(streamed.tool_calls[0].arguments, "{\"query\":\"foo\"}");

        // Reject incomplete max_output_tokens and missing response.completed
        let sse_incomplete = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[]}}\n\n";
        assert!(parse_openai_responses_tool_body(sse_incomplete).unwrap_err().to_string().contains("max_output_tokens"));

        let sse_eof = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        assert!(parse_openai_responses_tool_body(sse_eof).unwrap_err().to_string().contains("response.completed"));
    }

    #[test]
    fn builds_and_parses_anthropic_tool_turns_with_coalescing() {
        let tools = vec![GatewayToolDef {
            name: "memory_read".to_string(),
            description: "Read file".to_string(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let messages = vec![
            GatewayTurnMessage::User("Start".to_string()),
            GatewayTurnMessage::Assistant {
                text: "Checking both.".to_string(),
                tool_calls: vec![
                    GatewayToolCall {
                        call_id: "toolu_1".to_string(),
                        name: "memory_read".to_string(),
                        arguments: r#"{"path":"a.md"}"#.to_string(),
                    },
                    GatewayToolCall {
                        call_id: "toolu_2".to_string(),
                        name: "memory_read".to_string(),
                        arguments: r#"{"path":"b.md"}"#.to_string(),
                    },
                ],
                raw_output_items: vec![json!({"type": "thinking", "thinking": "plan", "signature": "sig123"})],
            },
            GatewayTurnMessage::ToolResult {
                call_id: "toolu_1".to_string(),
                name: "memory_read".to_string(),
                output: "content a".to_string(),
            },
            GatewayTurnMessage::ToolResult {
                call_id: "toolu_2".to_string(),
                name: "memory_read".to_string(),
                output: "content b".to_string(),
            },
        ];

        let body = build_anthropic_messages_tool_body(&ToolTurnBodyParams {
            model: "claude-sonnet",
            system_prompt: "sys",
            messages: &messages,
            tools: &tools,
            max_output_tokens: 32_768,
            reasoning_effort: Some("medium"),
            disable_thinking: false,
        });
        assert_eq!(body["tools"][0]["name"], "memory_read");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8_192);

        let msgs = body["messages"].as_array().unwrap();
        // User, Assistant, ONE coalesced User message holding both tool_results
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "assistant");
        let assistant_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["signature"], "sig123");
        assert_eq!(assistant_blocks[1]["type"], "text");
        assert_eq!(assistant_blocks[2]["type"], "tool_use");
        assert_eq!(assistant_blocks[2]["input"]["path"], "a.md");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
        assert_eq!(msgs[2]["role"], "user");
        let tool_results = msgs[2]["content"].as_array().unwrap();
        assert_eq!(tool_results.len(), 2);
        assert_eq!(tool_results[0]["type"], "tool_result");
        assert_eq!(tool_results[0]["tool_use_id"], "toolu_1");
        assert_eq!(tool_results[1]["tool_use_id"], "toolu_2");

        // Parse Anthropic tool_use response
        let raw_resp = r#"{
            "stop_reason": "tool_use",
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig9"},
                {"type": "text", "text": "Reading summary."},
                {"type": "tool_use", "id": "toolu_9", "name": "memory_read", "input": {"path": "x.md"}}
            ],
            "usage": {"input_tokens": 900, "cache_read_input_tokens": 250, "output_tokens": 60}
        }"#;
        let parsed = parse_anthropic_messages_tool_response(raw_resp).unwrap();
        assert_eq!(parsed.text, "Reading summary.");
        assert_eq!(parsed.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].call_id, "toolu_9");
        assert_eq!(parsed.tool_calls[0].parse_arguments().unwrap()["path"], "x.md");
        assert_eq!(parsed.raw_output_items.len(), 3);
        assert_eq!(parsed.usage, GatewayUsage { input_tokens: 900, cached_tokens: 250, output_tokens: 60 });

        let trunc = r#"{"stop_reason":"max_tokens","content":[{"type":"text","text":"cut"}]}"#;
        assert!(parse_anthropic_messages_tool_response(trunc).unwrap_err().to_string().contains("max_tokens"));
    }

    #[test]
    fn builds_and_parses_openai_chat_tool_turns() {
        let tools = vec![GatewayToolDef {
            name: "write_memory_summary".to_string(),
            description: "Write summary".to_string(),
            parameters: json!({"type": "object", "properties": {"scope": {"type": "string"}}}),
        }];
        let messages = vec![
            GatewayTurnMessage::User("Update summaries".to_string()),
            GatewayTurnMessage::Assistant {
                text: String::new(),
                tool_calls: vec![GatewayToolCall {
                    call_id: "call_c1".to_string(),
                    name: "write_memory_summary".to_string(),
                    arguments: r#"{"scope":"global"}"#.to_string(),
                }],
                raw_output_items: vec![json!({"role": "assistant", "reasoning_content": "step by step"})],
            },
            GatewayTurnMessage::ToolResult {
                call_id: "call_c1".to_string(),
                name: "write_memory_summary".to_string(),
                output: r#"{"ok":true}"#.to_string(),
            },
        ];

        let body = build_openai_chat_tool_body(
            &ToolTurnBodyParams {
                model: "gpt-chat-test",
                system_prompt: "sys",
                messages: &messages,
                tools: &tools,
                max_output_tokens: 16_384,
                reasoning_effort: Some("high"),
                disable_thinking: false,
            },
            true,
            true,
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "write_memory_summary");
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["reasoning_effort"], "high");

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["role"], "assistant");
        assert!(msgs[2]["content"].is_null());
        assert_eq!(msgs[2]["reasoning_content"], "step by step");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_c1");
        assert_eq!(msgs[2]["tool_calls"][0]["function"]["name"], "write_memory_summary");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_c1");

        // Parse Chat tool_calls response
        let raw_resp = r#"{
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "thinking trace",
                    "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "a", "arguments": "{\"x\":1}"}},
                        {"id": "call_2", "type": "function", "function": {"name": "b", "arguments": "{\"y\":2}"}}
                    ]
                }
            }],
            "usage": {"prompt_tokens": 300, "prompt_tokens_details": {"cached_tokens": 50}, "completion_tokens": 45}
        }"#;
        let parsed = parse_openai_chat_tool_response(raw_resp).unwrap();
        assert_eq!(parsed.text, "");
        assert_eq!(parsed.stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(parsed.tool_calls.len(), 2);
        assert_eq!(parsed.tool_calls[0].call_id, "call_1");
        assert_eq!(parsed.tool_calls[1].name, "b");
        assert_eq!(parsed.raw_output_items[0]["reasoning_content"], "thinking trace");
        assert_eq!(parsed.usage, GatewayUsage { input_tokens: 300, cached_tokens: 50, output_tokens: 45 });

        let trunc = r#"{"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}"#;
        assert!(parse_openai_chat_tool_response(trunc).unwrap_err().to_string().contains("length"));
    }

    #[test]
    fn request_body_temp_file_handles_large_payloads_and_cleans_up_on_drop() {
        // >128 KB payload (exceeds 64 KB Linux pipe buffer)
        let large_payload = vec![b'x'; 140 * 1024];
        let path = {
            let guard = create_private_request_body_file(&large_payload).unwrap();
            let p = guard.0.clone();
            assert!(p.exists());
            let written = fs::read(&p).unwrap();
            assert_eq!(written.len(), large_payload.len());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            p
        };
        assert!(!path.exists(), "TempFileGuard must delete body temp file on drop");
    }

    #[test]
    fn redacts_secrets_in_gateway_errors() {
        let secret = "my-super-secret-gateway-token-9999";
        let raw = format!("Authorization: Bearer {secret} and key sk-ant-api03-abcdefghijklmnopqrstuv");
        let redacted = redact_gateway_error(&raw, secret);
        assert!(!redacted.contains(secret), "{redacted}");
        assert!(!redacted.contains("sk-ant-api03-abcdefghijklmnopqrstuv"), "{redacted}");
        assert!(redacted.contains(REDACTED_SECRET), "{redacted}");
    }

    fn spawn_test_http_server<F>(
        max_requests: usize,
        handler: F,
    ) -> (String, std::thread::JoinHandle<()>)
    where
        F: Fn(&str, &str, &[u8]) -> Option<(u16, &'static str, String)> + Send + 'static,
    {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
        let addr = listener.local_addr().unwrap();
        let url = format!("http://127.0.0.1:{}", addr.port());
        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                let Some(end) = header_end else { continue };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let body = &buf[end..(end + content_len).min(buf.len())];
                if let Some((status, content_type, resp_body)) = handler(method, path, body) {
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });
        (url, handle)
    }

    #[test]
    fn loopback_roundtrip_large_payload_cache_and_all_three_tool_protocols() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        // 1. Large (>128 KB) body roundtrip via temp file without pipe deadlock / broken-pipe masking
        let seen_len = Arc::new(AtomicUsize::new(0));
        let seen_len_srv = Arc::clone(&seen_len);
        let (large_url, large_handle) = spawn_test_http_server(1, move |_m, _p, body| {
            seen_len_srv.store(body.len(), Ordering::SeqCst);
            Some((200, "application/json", r#"{"ok":true}"#.to_string()))
        });
        let big_body = vec![b'a'; 150 * 1024];
        let (code, resp) = curl_http_with_retry(
            "POST",
            &format!("{large_url}/large"),
            &[("Content-Type".into(), "application/octet-stream".into())],
            Some(&big_body),
            10,
            true,
        )
        .unwrap();
        large_handle.join().unwrap();
        assert_eq!(code, 200);
        assert_eq!(resp, r#"{"ok":true}"#);
        assert_eq!(seen_len.load(Ordering::SeqCst), big_body.len());

        // 2. resolve_model_context_window caches /v1/models lookup
        let models_hits = Arc::new(AtomicUsize::new(0));
        let models_hits_srv = Arc::clone(&models_hits);
        let (models_url, models_handle) = spawn_test_http_server(2, move |_m, path, _body| {
            if path == "/healthz" {
                return Some((200, "text/plain", "ok".to_string()));
            }
            if path == "/v1/models" {
                models_hits_srv.fetch_add(1, Ordering::SeqCst);
                return Some((
                    200,
                    "application/json",
                    r#"{"data":[{"id":"ctx-model","context_window":256000}]}"#.to_string(),
                ));
            }
            Some((404, "text/plain", "not found".to_string()))
        });
        assert_eq!(resolve_model_context_window(&models_url, None, "ctx-model"), Some(256_000));
        // Second call must hit cache (0 additional network calls)
        assert_eq!(resolve_model_context_window(&models_url, None, "ctx-model"), Some(256_000));
        models_handle.join().unwrap();
        assert_eq!(models_hits.load(Ordering::SeqCst), 1);

        // 3. call_gateway_tool_turn end-to-end across all 3 protocols (including openai_chat 400 fallback)
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let chat_calls_srv = Arc::clone(&chat_calls);
        let (tool_url, tool_handle) = spawn_test_http_server(4, move |_m, path, body| {
            let req_json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            match path {
                "/v1/responses" => {
                    assert_eq!(req_json["stream"], true);
                    assert_eq!(req_json["reasoning"]["effort"], "low");
                    let sse = concat!(
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
                        "{\"type\":\"function_call\",\"call_id\":\"r1\",\"name\":\"memory_list\",\"arguments\":\"{}\"}",
                        "],\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n"
                    );
                    Some((200, "text/event-stream", sse.to_string()))
                }
                "/v1/messages" => {
                    assert_eq!(req_json["thinking"]["type"], "enabled");
                    let resp = r#"{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"a1","name":"memory_list","input":{}}],"usage":{"input_tokens":20,"output_tokens":6}}"#;
                    Some((200, "application/json", resp.to_string()))
                }
                "/v1/chat/completions" => {
                    let n = chat_calls_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        assert_eq!(req_json["reasoning_effort"], "medium");
                        return Some((
                            400,
                            "application/json",
                            r#"{"error":{"message":"unknown field reasoning_effort"}}"#.to_string(),
                        ));
                    }
                    assert!(req_json.get("reasoning_effort").is_none());
                    let resp = r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"memory_list","arguments":"{}"}}]}}],"usage":{"prompt_tokens":30,"completion_tokens":8}}"#;
                    Some((200, "application/json", resp.to_string()))
                }
                _ => Some((404, "text/plain", "not found".to_string())),
            }
        });

        let tools = vec![GatewayToolDef {
            name: "memory_list".into(),
            description: "List memories".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }];
        let msgs = vec![GatewayTurnMessage::User("list all".into())];

        let r_resp = call_gateway_tool_turn(
            &GatewayCallConfig {
                endpoint: tool_url.clone(),
                protocol: PROTOCOL_OPENAI_RESPONSES.into(),
                model: "m1".into(),
                api_key_env: None,
                timeout_secs: Some(10),
            },
            "sys",
            &msgs,
            &tools,
            4096,
            None,
            true,
        )
        .unwrap();
        assert_eq!(r_resp.tool_calls[0].call_id, "r1");

        let r_anth = call_gateway_tool_turn(
            &GatewayCallConfig {
                endpoint: tool_url.clone(),
                protocol: PROTOCOL_ANTHROPIC_MESSAGES.into(),
                model: "m2".into(),
                api_key_env: None,
                timeout_secs: Some(10),
            },
            "sys",
            &msgs,
            &tools,
            8192,
            Some("low"),
            false,
        )
        .unwrap();
        assert_eq!(r_anth.tool_calls[0].call_id, "a1");

        let r_chat = call_gateway_tool_turn(
            &GatewayCallConfig {
                endpoint: tool_url,
                protocol: PROTOCOL_OPENAI_CHAT.into(),
                model: "m3".into(),
                api_key_env: None,
                timeout_secs: Some(10),
            },
            "sys",
            &msgs,
            &tools,
            4096,
            Some("medium"),
            false,
        )
        .unwrap();
        tool_handle.join().unwrap();
        assert_eq!(r_chat.tool_calls[0].call_id, "c1");
        assert_eq!(chat_calls.load(Ordering::SeqCst), 2);
    }
}
