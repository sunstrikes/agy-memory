//! Direct stateless HTTP gateway client for Phase 1 memory extraction (Codex P1-B parity).
//!
//! Zero external HTTP/TLS Rust crates: invokes `curl` (matching `updater.rs`),
//! passes JSON bodies via stdin (`--data-binary @-`) and headers via a private
//! `0600` temporary config file removed on drop so no credentials ever appear
//! in process argv.
//!
//! Design invariant: **NO model ID aliasing or prefix remapping**. Callers fetch
//! the exact model catalog from `GET <endpoint>/v1/models` and send the user's
//! chosen model ID verbatim.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use codex_memory_core::patch::{ScopedPhase2Output, scoped_phase2_output_schema};
use codex_memory_core::phase1_output::{Phase1Output, phase1_output_schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{
    PROTOCOL_ANTHROPIC_MESSAGES, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES,
    normalize_phase1_protocol, normalize_reasoning_effort,
};

const HEALTH_TIMEOUT_SECS: u64 = 3;
const MODELS_TIMEOUT_SECS: u64 = 10;
const EXTRACT_TIMEOUT_SECS: u64 = 90;
const EXTRACT_MAX_OUTPUT_TOKENS: u64 = 8_192;
pub const EXTRACT_RETRY_MAX_OUTPUT_TOKENS: u64 = 12_288;
pub const PHASE2_TIMEOUT_SECS: u64 = 180;
/// OpenAI `/v1/responses` counts reasoning tokens inside `max_output_tokens`; 32k leaves
/// comfortable headroom for `reasoning.effort = medium` plus structured JSON patches.
pub const PHASE2_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const MAX_GATEWAY_RETRIES: usize = 3;
const MAX_RETRY_AFTER_SECS: u64 = 10;
const BASE_RETRY_BACKOFF_MS: u64 = 500;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GatewayTokenUsage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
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
            context_window: item.get("context_window").and_then(Value::as_u64),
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
        headers.push(("x-api-key".to_string(), api_key));
    }

    let models_url = format!("{base}/v1/models");
    match curl_http("GET", &models_url, &headers, None, MODELS_TIMEOUT_SECS, is_loopback_url(&base)) {
        Ok((code, body)) if (200..300).contains(&code) => match parse_models_catalog(&body) {
            Ok(models) => GatewayProbeResult {
                ok: true,
                endpoint: base,
                healthy: health_ok || !models.is_empty(),
                latency_ms: start.elapsed().as_millis() as u64,
                models,
                error: None,
            },
            Err(err) => GatewayProbeResult {
                ok: false,
                endpoint: base,
                healthy: health_ok,
                latency_ms: start.elapsed().as_millis() as u64,
                models: Vec::new(),
                error: Some(format!("failed to parse {models_url}: {err:#}")),
            },
        },
        Ok((code, body)) => {
            let snippet: String = body.trim().chars().take(240).collect();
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
            error: Some(format!("cannot reach {models_url}: {err:#}")),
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
                "raw_memory": { "type": "string" },
                "global_raw_memory": { "type": "string" }
            }),
        );
        obj.insert(
            "required".to_string(),
            json!(["rollout_summary", "rollout_slug", "raw_memory", "global_raw_memory"]),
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
            let mut body = json!({
                "model": model,
                "max_tokens": max_output_tokens,
                "system": req.system_prompt,
                "messages": [{ "role": "user", "content": req.user_input }],
            });
            if req.disable_thinking
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("thinking".to_string(), json!({ "type": "disabled" }));
            }
            let mut headers = vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ];
            if !api_key.is_empty() {
                headers.push(("x-api-key".to_string(), api_key));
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
            ensure_http_ok("POST /v1/messages", code, &resp)?;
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
            ensure_http_ok("POST /v1/responses", code, &resp)?;
            parse_openai_responses_body(&resp)
        }
        PROTOCOL_OPENAI_CHAT => {
            let body = json!({
                "model": model,
                "max_tokens": max_output_tokens,
                "stream": false,
                "response_format": { "type": "json_object" },
                "messages": [
                    { "role": "system", "content": req.system_prompt },
                    { "role": "user", "content": req.user_input }
                ]
            });
            let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
            if !api_key.is_empty() {
                headers.push(("Authorization".to_string(), format!("Bearer {api_key}")));
            }
            let payload = serde_json::to_vec(&body)?;
            let (code, resp) = curl_http_with_retry(
                "POST",
                &format!("{base}/v1/chat/completions"),
                &headers,
                Some(&payload),
                timeout_secs,
                loopback,
            )?;
            ensure_http_ok("POST /v1/chat/completions", code, &resp)?;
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
    if let Some(obj) = body.as_object_mut() {
        if req.disable_thinking {
            obj.insert("reasoning".to_string(), json!({ "effort": "low" }));
        } else if let Some(effort) = req.reasoning_effort.and_then(normalize_reasoning_effort) {
            obj.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
    }
    body
}

fn ensure_http_ok(label: &str, code: u16, body: &str) -> Result<()> {
    if (200..300).contains(&code) {
        return Ok(());
    }
    let snippet: String = body.trim().chars().take(320).collect();
    bail!("{label} returned HTTP {code}: {snippet}");
}

pub fn parse_anthropic_messages_response(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse Anthropic /v1/messages JSON")?;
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
    let usage = GatewayTokenUsage {
        input_tokens: u.and_then(|x| x.get("input_tokens")).and_then(Value::as_u64).unwrap_or(0),
        cached_tokens: u
            .and_then(|x| x.get("cache_read_input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: u.and_then(|x| x.get("output_tokens")).and_then(Value::as_u64).unwrap_or(0),
    };
    Ok((text, usage))
}

pub fn parse_openai_responses_body(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let trimmed = raw.trim();
    // Handle non-streaming JSON fallback if a gateway returns a plain JSON object.
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).context("parse /v1/responses JSON")?;
        if v.get("status").and_then(Value::as_str) == Some("incomplete") {
            let reason = v
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            bail!("/v1/responses output was incomplete/truncated (reason: {reason})");
        }
        let text = extract_responses_object_text(&v)
            .ok_or_else(|| anyhow!("/v1/responses JSON contained no output text"))?;
        let usage = extract_responses_usage(v.get("usage"));
        return Ok((text, usage));
    }

    let mut delta_text = String::new();
    let mut completed_text: Option<String> = None;
    let mut usage = GatewayTokenUsage::default();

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
                if let Some(resp) = ev.get("response") {
                    if resp.get("status").and_then(Value::as_str) == Some("incomplete") {
                        let reason = resp
                            .get("incomplete_details")
                            .and_then(|d| d.get("reason"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        bail!("/v1/responses stream ended incomplete/truncated (reason: {reason})");
                    }
                    usage = extract_responses_usage(resp.get("usage"));
                    if completed_text.is_none() {
                        completed_text = extract_responses_object_text(resp);
                    }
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
                bail!("/v1/responses stream error: {msg}");
            }
            _ => {}
        }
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

pub fn parse_openai_chat_response(raw: &str) -> Result<(String, GatewayTokenUsage)> {
    let v: Value = serde_json::from_str(raw.trim()).context("parse /v1/chat/completions JSON")?;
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
    let u = v.get("usage");
    let usage = GatewayTokenUsage {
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
    };
    Ok((content.to_string(), usage))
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
    Ok(Some(guard))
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
    let (dump_guard, _dump_file) = create_unique_private_file("agy-memory-hdr", "txt").map_err(|e| (None, e))?;
    drop(_dump_file);
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--connect-timeout",
        "5",
        "--max-time",
        &timeout_secs.to_string(),
        "-D",
        &dump_guard.0.to_string_lossy(),
        "-X",
        method,
        "-w",
        "\n%{http_code}",
    ]);
    if bypass_proxy {
        cmd.args(["--noproxy", "*"]);
    }
    if let Some(cfg) = &header_cfg {
        cmd.arg("-K").arg(&cfg.0);
    }
    if body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    cmd.arg(url);
    cmd.stdin(if body.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("spawn curl").map_err(|e| (None, e))?;
    if let Some(bytes) = body {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| (None, anyhow!("missing curl stdin pipe")))?;
        stdin
            .write_all(bytes)
            .context("write request body to curl stdin")
            .map_err(|e| (None, e))?;
    }
    let output = child.wait_with_output().context("wait for curl").map_err(|e| (None, e))?;
    if !output.status.success() {
        let exit_code = output.status.code();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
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
    fn openai_responses_disable_thinking_overrides_reasoning_effort() {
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
        let b_dis = build_openai_responses_body("mock-model", 1024, &base_req(true, Some("high")), "s", json!({}));
        assert_eq!(b_dis["reasoning"]["effort"], "low");

        let b_med = build_openai_responses_body("mock-model", 1024, &base_req(false, Some("medium")), "s", json!({}));
        assert_eq!(b_med["reasoning"]["effort"], "medium");

        let b_none = build_openai_responses_body("mock-model", 1024, &base_req(false, None), "s", json!({}));
        assert!(b_none.get("reasoning").is_none());
    }
}
