//! Self-updater and `engram` dependency updater for `agy-memory`.
//!
//! Fetches GitHub Releases via `curl` (no extra HTTP/TLS crates), verifies
//! SHA-256 checksums (`SHA256SUMS.txt` / `checksums.txt`), guards against
//! tag re-tagging (`observed_tags`), performs smoke tests (`--version` / `version`),
//! backs up existing binaries/plugin files, and rolls back automatically on failure.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{Ctx, DEFAULT_ENGRAM_BIN, ensure_config_gitignored, normalize_update_channel};
use crate::state_db::{now_rfc3339, parse_utc_timestamp};

pub const UPDATE_STATE_FILENAME: &str = "update-state.json";
pub const UPDATE_STATE_TMP_FILENAME: &str = "update-state.json.tmp";
pub const UPDATE_LOCK_FILENAME: &str = "update.lock";
pub const DEFAULT_ENGRAM_REPO: &str = "Gentleman-Programming/engram";

/// Env override for GitHub API base URL (used by offline tests / mirrors).
pub const ENV_UPDATE_API_BASE: &str = "AGY_MEMORY_UPDATE_API_BASE";
/// Env override for the target `agy-memory` executable (used by tests).
pub const ENV_SELF_BIN: &str = "AGY_MEMORY_SELF_BIN";
/// Env override for the installed plugin directory (used by tests).
pub const ENV_PLUGIN_DIR: &str = "AGY_MEMORY_PLUGIN_DIR";

/// Plugin files updated in place from a release tarball (never overwrites `rules/AGENTS.local.md` or user data).
const PLUGIN_SYNC_FILES: &[&str] = &[
    "plugin.json",
    "hooks.json",
    "mcp_config.json",
    "rules/AGENTS.md",
    "skills/consolidate-memory/SKILL.md",
    "agents/agy-memory-phase1-extractor.md",
    "agents/agy-memory-phase2-consolidator.md",
    "LICENSE",
    "README.md",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateStateFile {
    #[serde(default)]
    pub last_check_at: Option<String>,
    #[serde(default)]
    pub last_update_at: Option<String>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub latest_tag: Option<String>,
    #[serde(default)]
    pub latest_release_url: Option<String>,
    #[serde(default)]
    pub latest_notes: Option<String>,
    #[serde(default)]
    pub observed_tags: BTreeMap<String, String>,
    #[serde(default)]
    pub engram_latest_version: Option<String>,
    #[serde(default)]
    pub engram_latest_tag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ComponentUpdateInfo {
    pub current_version: Option<String>,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub release_notes: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResult {
    pub channel: String,
    pub repo: String,
    pub checked_at: String,
    pub agy_memory: ComponentUpdateInfo,
    pub engram: Option<ComponentUpdateInfo>,
    pub last_update_at: Option<String>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateApplyResult {
    pub ok: bool,
    pub target: String,
    pub updated: bool,
    pub previous_version: Option<String>,
    pub installed_version: Option<String>,
    pub tag: Option<String>,
    pub rolled_back: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Str(String),
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => compare_pre(&self.pre, &other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_pre(a: &[PreIdent], b: &[PreIdent]) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = match (x, y) {
            (PreIdent::Num(nx), PreIdent::Num(ny)) => nx.cmp(ny),
            (PreIdent::Num(_), PreIdent::Str(_)) => std::cmp::Ordering::Less,
            (PreIdent::Str(_), PreIdent::Num(_)) => std::cmp::Ordering::Greater,
            (PreIdent::Str(sx), PreIdent::Str(sy)) => sx.cmp(sy),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let no_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, pre_str) = match no_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (no_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre_str {
        Some(p) if !p.is_empty() => p
            .split('.')
            .map(|id| match id.parse::<u64>() {
                Ok(n) => PreIdent::Num(n),
                Err(_) => PreIdent::Str(id.to_string()),
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(SemVer { major, minor, patch, pre })
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => {
            let c = current.trim().trim_start_matches(['v', 'V']);
            let n = candidate.trim().trim_start_matches(['v', 'V']);
            !n.is_empty() && n != c
        }
    }
}

pub fn platform_asset_name() -> Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => Ok("agy-memory-linux-x86_64.tar.gz"),
        ("macos", "aarch64") => Ok("agy-memory-darwin-arm64.tar.gz"),
        ("windows", "x86_64") => Ok("agy-memory-windows-x86_64.zip"),
        (os, arch) => bail!("unsupported platform for prebuilt agy-memory update: {os}/{arch}"),
    }
}

pub fn engram_asset_os_arch() -> Result<(&'static str, &'static str)> {
    let os = match env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        "windows" => "windows",
        other => bail!("unsupported OS for engram update: {other}"),
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => bail!("unsupported arch for engram update: {other}"),
    };
    Ok((os, arch))
}

fn set_executable_mode(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let is_zip = archive
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    let status = if is_zip {
        #[cfg(windows)]
        {
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Expand-Archive -LiteralPath $args[0] -DestinationPath $args[1] -Force",
                ])
                .arg(archive)
                .arg(dest)
                .status()
                .context("spawn powershell Expand-Archive")?
        }
        #[cfg(not(windows))]
        {
            Command::new("unzip")
                .arg("-oq")
                .arg(archive)
                .arg("-d")
                .arg(dest)
                .status()
                .context("spawn unzip")?
        }
    } else {
        Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status()
            .context("spawn tar")?
    };
    if !status.success() {
        bail!("archive extraction failed for {}", archive.display());
    }
    Ok(())
}

pub fn parse_sha256sums(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(raw_name) = parts.next() else { continue };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let name = raw_name.trim_start_matches('*').trim_start_matches("./");
        let base = Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(name);
        map.insert(base.to_string(), hash.to_ascii_lowercase());
    }
    map
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        bail!(
            "SHA-256 mismatch for {}: expected {}, got {}",
            path.display(),
            &expected[..expected.len().min(12)],
            &actual[..actual.len().min(12)]
        );
    }
    Ok(())
}

/// Anti-retag hijack check: refuses if a previously observed release tag changed its target commitish.
pub fn verify_observed_tag(state: &mut UpdateStateFile, tag: &str, commitish: &str) -> Result<()> {
    let tag = tag.trim();
    let commit = commitish.trim().to_ascii_lowercase();
    if tag.is_empty() || commit.is_empty() {
        return Ok(());
    }
    if let Some(prev) = state.observed_tags.get(tag)
        && prev != &commit
    {
        bail!(
            "security check failed: release tag `{tag}` moved from {} to {} (possible re-tag)",
            &prev[..prev.len().min(12)],
            &commit[..commit.len().min(12)]
        );
    }
    state.observed_tags.insert(tag.to_string(), commit);
    Ok(())
}

pub fn update_state_path(ctx: &Ctx) -> PathBuf {
    ctx.memory_root.join(UPDATE_STATE_FILENAME)
}

pub fn load_update_state(ctx: &Ctx) -> UpdateStateFile {
    let path = update_state_path(ctx);
    let Ok(raw) = fs::read_to_string(path) else {
        return UpdateStateFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_update_state(ctx: &Ctx, state: &UpdateStateFile) -> Result<()> {
    fs::create_dir_all(&ctx.memory_root)?;
    let _ = ensure_config_gitignored(&ctx.memory_root);
    let target = update_state_path(ctx);
    let tmp = ctx.memory_root.join(UPDATE_STATE_TMP_FILENAME);
    let mut payload = serde_json::to_string_pretty(state)?;
    payload.push('\n');
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(payload.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &target).with_context(|| format!("rename {} -> {}", tmp.display(), target.display()))?;
    Ok(())
}

struct UpdateLock {
    _file: File,
}

impl UpdateLock {
    fn try_acquire(ctx: &Ctx) -> Result<Option<Self>> {
        fs::create_dir_all(&ctx.memory_root)?;
        let _ = ensure_config_gitignored(&ctx.memory_root);
        let path = ctx.memory_root.join(UPDATE_LOCK_FILENAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }
}

/// Fast local check (no network) used by `SessionStart`.
pub fn is_background_check_due(ctx: &Ctx) -> bool {
    if !ctx.auto_update.auto_enabled {
        return false;
    }
    let state = load_update_state(ctx);
    let Some(last_str) = state.last_check_at.as_deref() else {
        return true;
    };
    let Some(last) = parse_utc_timestamp(last_str) else {
        return true;
    };
    let interval_hours = ctx.auto_update.check_interval_hours.clamp(1, 24 * 365) as i64;
    ctx.now.signed_duration_since(last) >= Duration::hours(interval_hours)
}

const DEFAULT_API_BASE: &str = "https://api.github.com";
const DEFAULT_WEB_BASE: &str = "https://github.com";
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_ATOM_FEED_BYTES: usize = 512 * 1024;
const API_REQUEST_TIMEOUT_SECS: u64 = 12;
const WEB_REQUEST_TIMEOUT_SECS: u64 = 12;

fn api_base() -> String {
    env::var(ENV_UPDATE_API_BASE)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
}

fn is_official_github_api(base: &str) -> bool {
    base.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(DEFAULT_API_BASE)
}

fn sanitize_github_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    Some(trimmed.to_string())
}

const GH_CLI_TOKEN_TIMEOUT_MS: u64 = 2_000;

fn github_token_from_env() -> Option<String> {
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = env::var(key)
            && let Some(tok) = sanitize_github_token(&val)
        {
            return Some(tok);
        }
    }
    None
}

fn read_token_from_command(program: &std::ffi::OsStr, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut buf = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_string(&mut buf);
                }
                return sanitize_github_token(&buf);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn resolve_github_token() -> Option<String> {
    github_token_from_env().or_else(|| {
        read_token_from_command(
            std::ffi::OsStr::new("gh"),
            &["auth", "token"],
            std::time::Duration::from_millis(GH_CLI_TOKEN_TIMEOUT_MS),
        )
    })
}

fn url_matches_base(url: &str, base: &str) -> bool {
    let trimmed = url.trim();
    let base = base.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || base.is_empty()
        || trimmed.len() <= base.len()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let (prefix, rest) = trimmed.split_at(base.len());
    prefix.eq_ignore_ascii_case(base) && rest.starts_with('/') && !rest.starts_with("//")
}

fn format_curl_auth_config(token: &str) -> String {
    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");
    format!("header = \"Authorization: Bearer {escaped}\"\n")
}

#[derive(Debug, Clone)]
struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

struct HttpRequest<'a> {
    method: &'a str,
    url: &'a str,
    accept: Option<&'a str>,
    extra_headers: &'a [(&'a str, &'a str)],
    token: Option<&'a str>,
    follow_redirects: bool,
    max_time_secs: u64,
    max_body_bytes: usize,
}

fn parse_last_http_header_block(raw: &str) -> Option<(u16, HashMap<String, String>)> {
    let mut last_valid: Option<(u16, HashMap<String, String>)> = None;
    let mut current_status: Option<u16> = None;
    let mut current_headers: HashMap<String, String> = HashMap::new();

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.starts_with("HTTP/") {
            if let Some(code) = current_status.take() {
                last_valid = Some((code, std::mem::take(&mut current_headers)));
            }
            current_headers.clear();
            current_status = line
                .split_whitespace()
                .nth(1)
                .and_then(|tok| tok.parse::<u16>().ok());
            continue;
        }
        if current_status.is_some()
            && let Some((name, val)) = line.split_once(':')
        {
            let key = name.trim().to_ascii_lowercase();
            if !key.is_empty() {
                current_headers.insert(key, val.trim().to_string());
            }
        }
    }
    if let Some(code) = current_status {
        last_valid = Some((code, current_headers));
    }
    last_valid
}

fn curl_request(req: &HttpRequest<'_>) -> Result<HttpResponse> {
    let scratch = ScratchDir::new("agy-memory-http")?;
    let hdr_path = scratch.path().join("headers.txt");

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--retry",
        "0",
        "--connect-timeout",
        "8",
        "--max-time",
        &req.max_time_secs.to_string(),
        "-D",
    ])
    .arg(&hdr_path)
    .args(["-H", "User-Agent: agy-memory-updater"]);

    if let Some(acc) = req.accept {
        cmd.args(["-H", &format!("Accept: {acc}")]);
    }
    for (k, v) in req.extra_headers {
        cmd.args(["-H", &format!("{k}: {v}")]);
    }
    if req.follow_redirects {
        cmd.arg("-L");
    }
    if req.method.eq_ignore_ascii_case("HEAD") {
        let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
        cmd.args(["-I", "-o", null_dev]);
    }
    if req.token.is_some() {
        cmd.args(["-K", "-"]);
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg(req.url).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().context("spawn curl")?;
    if let Some(tok) = req.token
        && let Some(mut stdin) = child.stdin.take()
    {
        let cfg = format_curl_auth_config(tok);
        if let Err(err) = stdin.write_all(cfg.as_bytes())
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err).context("write curl auth config");
        }
    }

    let output = child.wait_with_output().context("wait for curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("HTTP fetch failed for {}: {stderr}", req.url);
    }
    if output.stdout.len() > req.max_body_bytes {
        bail!(
            "HTTP response too large for {} ({} bytes > {} limit)",
            req.url,
            output.stdout.len(),
            req.max_body_bytes
        );
    }

    let hdr_raw = fs::read_to_string(&hdr_path).unwrap_or_default();
    let Some((status, headers)) = parse_last_http_header_block(&hdr_raw) else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            bail!("HTTP fetch failed for {}: missing HTTP response headers", req.url);
        }
        bail!("HTTP fetch failed for {}: {stderr}", req.url);
    };
    let body = if req.method.eq_ignore_ascii_case("HEAD") {
        String::new()
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    Ok(HttpResponse { status, headers, body })
}

fn is_rate_limited_response(resp: &HttpResponse) -> bool {
    if resp.status == 429 {
        return true;
    }
    if resp.status != 403 {
        return false;
    }
    if resp.headers.get("x-ratelimit-remaining").map(String::as_str) == Some("0")
        || resp.headers.contains_key("retry-after")
    {
        return true;
    }
    let lower = resp.body.to_ascii_lowercase();
    lower.contains("rate limit") || lower.contains("abuse detection")
}

fn extract_json_error_message(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    let msg = val.get("message")?.as_str()?.trim();
    if msg.is_empty() {
        return None;
    }
    if msg.chars().count() > 200 {
        let cut: String = msg.chars().take(200).collect();
        Some(format!("{cut}…"))
    } else {
        Some(msg.to_string())
    }
}

fn format_http_error(url: &str, resp: &HttpResponse) -> String {
    let msg = extract_json_error_message(&resp.body);
    let reset_hint = resp
        .headers
        .get("x-ratelimit-reset")
        .and_then(|s| s.parse::<i64>().ok())
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map(|dt| format!("resets at {}", dt.format("%Y-%m-%dT%H:%M:%SZ")));
    let rate_limited = is_rate_limited_response(resp);

    match (msg, rate_limited, reset_hint) {
        (Some(m), true, Some(reset)) => format!("HTTP {} for {url}: {m} ({reset})", resp.status),
        (Some(m), _, _) => format!("HTTP {} for {url}: {m}", resp.status),
        (None, true, Some(reset)) => format!("HTTP {} for {url}: GitHub API rate limit exceeded ({reset})", resp.status),
        (None, true, None) => format!("HTTP {} for {url}: GitHub API rate limit exceeded", resp.status),
        (None, false, _) => format!("HTTP {} for {url}", resp.status),
    }
}

fn curl_download_with_opts(
    url: &str,
    dest: &Path,
    accept: Option<&str>,
    token: Option<&str>,
    disable_retry: bool,
) -> Result<()> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--connect-timeout", "10", "--max-time", "120"]);
    if disable_retry {
        cmd.args(["--retry", "0"]);
    }
    cmd.args(["-H", "User-Agent: agy-memory-updater"]);
    if let Some(acc) = accept {
        cmd.args(["-H", &format!("Accept: {acc}")]);
    }
    if token.is_some() {
        cmd.args(["-K", "-"]);
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg("-o")
        .arg(dest)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("spawn curl")?;
    if let Some(tok) = token
        && let Some(mut stdin) = child.stdin.take()
    {
        let cfg = format_curl_auth_config(tok);
        if let Err(err) = stdin.write_all(cfg.as_bytes())
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err).context("write curl auth config");
        }
    }
    let output = child.wait_with_output().context("wait for curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("download failed for {url}: {stderr}");
    }
    Ok(())
}

/// Download a release asset, preferring authenticated GitHub API/web download when a token is
/// available and the URL belongs to the configured GitHub host, then falling back cleanly to
/// anonymous `browser_download_url` (e.g. if a fine-grained token cannot access a public repo).
fn download_release_asset(
    asset: &ReleaseAsset,
    dest: &Path,
    api_base: &str,
    web_base: Option<&str>,
    token: Option<&str>,
) -> Result<()> {
    if let Some(tok) = token {
        if let Some(api_url) = asset.api_url.as_deref()
            && url_matches_base(api_url, api_base)
        {
            let _ = fs::remove_file(dest);
            if curl_download_with_opts(api_url, dest, Some("application/octet-stream"), Some(tok), true).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(dest);
        }
        if web_base.is_some_and(|wb| url_matches_base(&asset.download_url, wb)) {
            let _ = fs::remove_file(dest);
            if curl_download_with_opts(&asset.download_url, dest, None, Some(tok), true).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(dest);
        }
    }
    curl_download_with_opts(&asset.download_url, dest, None, None, false)
}

#[derive(Debug, Clone)]
struct ReleaseAsset {
    name: String,
    download_url: String,
    api_url: Option<String>,
}

#[derive(Debug, Clone)]
struct ReleaseInfo {
    tag: String,
    version: String,
    html_url: Option<String>,
    notes: Option<String>,
    target_commitish: Option<String>,
    assets: Vec<ReleaseAsset>,
}

fn parse_release(v: &Value) -> Option<ReleaseInfo> {
    if v.get("draft").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let tag = v.get("tag_name").and_then(Value::as_str)?.trim().to_string();
    if tag.is_empty() {
        return None;
    }
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let html_url = v.get("html_url").and_then(Value::as_str).map(str::to_string);
    let notes = v.get("body").and_then(Value::as_str).map(|s| {
        let trimmed = s.trim();
        if trimmed.chars().count() > 600 {
            let cut: String = trimmed.chars().take(600).collect();
            format!("{cut}…")
        } else {
            trimmed.to_string()
        }
    });
    let target_commitish = v
        .get("target_commitish")
        .and_then(Value::as_str)
        .map(str::to_string);
    let assets = v
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(ReleaseAsset {
                        name: a.get("name")?.as_str()?.to_string(),
                        download_url: a.get("browser_download_url")?.as_str()?.to_string(),
                        api_url: a.get("url").and_then(Value::as_str).map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ReleaseInfo {
        tag,
        version,
        html_url,
        notes,
        target_commitish,
        assets,
    })
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn strip_cdata(xml: &str) -> String {
    if !xml.contains("<![CDATA[") {
        return xml.to_string();
    }
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    while pos < xml.len() {
        let Some(rel_start) = xml[pos..].find("<![CDATA[") else {
            out.push_str(&xml[pos..]);
            break;
        };
        let start = pos + rel_start;
        out.push_str(&xml[pos..start]);
        let after_open = start + "<![CDATA[".len();
        let Some(rel_end) = xml[after_open..].find("]]>") else {
            break;
        };
        pos = after_open + rel_end + "]]>".len();
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WebTagTarget {
    Tag(String),
    NoRelease,
}

fn strip_web_base_path<'a>(raw_url: &'a str, web_base: &str) -> Option<&'a str> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
    {
        return None;
    }
    if trimmed.starts_with('/') {
        if trimmed.starts_with("//") {
            return None;
        }
        return Some(trimmed);
    }
    let base = web_base.trim().trim_end_matches('/');
    if trimmed.len() <= base.len() {
        return None;
    }
    let (prefix, rest) = trimmed.split_at(base.len());
    if !prefix.eq_ignore_ascii_case(base) || !rest.starts_with('/') {
        return None;
    }
    Some(rest)
}

fn is_safe_path_token(token: &str) -> bool {
    !token.is_empty()
        && !token.contains('/')
        && !token.contains('\\')
        && !token.contains("..")
        && !token.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn validate_web_tag_location(raw_loc: &str, web_base: &str, repo_slug: &str) -> Option<WebTagTarget> {
    let (owner, repo) = repo_slug.split_once('/')?;
    let path = strip_web_base_path(raw_loc, web_base)?.trim_end_matches('/');
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segs.as_slice() {
        [o, r, "releases"]
            if o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo) =>
        {
            Some(WebTagTarget::NoRelease)
        }
        [o, r, "releases", "tag", enc_tag]
            if o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo) =>
        {
            let tag = percent_decode(enc_tag)?;
            is_safe_path_token(&tag).then_some(WebTagTarget::Tag(tag))
        }
        _ => None,
    }
}

fn extract_href_values_from_tags(markup: &str, tag_name_lower: Option<&str>) -> Vec<String> {
    let mut hrefs = Vec::new();
    let bytes = markup.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(rel_end) = markup[i..].find('>') else {
            break;
        };
        let tag_slice = &markup[i + 1..i + rel_end];
        i += rel_end + 1;

        let trimmed = tag_slice.trim_start();
        if trimmed.starts_with('/') || trimmed.starts_with('!') || trimmed.starts_with('?') {
            continue;
        }
        let name_end = trimmed
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let name = &trimmed[..name_end];
        if let Some(want) = tag_name_lower
            && !name.eq_ignore_ascii_case(want)
        {
            continue;
        }
        let attrs = &trimmed[name_end..];
        let mut cursor = 0;
        let attr_bytes = attrs.as_bytes();
        while cursor < attr_bytes.len() {
            while cursor < attr_bytes.len() && (attr_bytes[cursor].is_ascii_whitespace() || attr_bytes[cursor] == b'/') {
                cursor += 1;
            }
            let key_start = cursor;
            while cursor < attr_bytes.len()
                && !attr_bytes[cursor].is_ascii_whitespace()
                && attr_bytes[cursor] != b'='
                && attr_bytes[cursor] != b'/'
            {
                cursor += 1;
            }
            let key = &attrs[key_start..cursor];
            while cursor < attr_bytes.len() && attr_bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= attr_bytes.len() || attr_bytes[cursor] != b'=' {
                continue;
            }
            cursor += 1;
            while cursor < attr_bytes.len() && attr_bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= attr_bytes.len() {
                break;
            }
            let quote = attr_bytes[cursor];
            let val = if quote == b'"' || quote == b'\'' {
                cursor += 1;
                let val_start = cursor;
                while cursor < attr_bytes.len() && attr_bytes[cursor] != quote {
                    cursor += 1;
                }
                let v = &attrs[val_start..cursor];
                if cursor < attr_bytes.len() {
                    cursor += 1;
                }
                v
            } else {
                let val_start = cursor;
                while cursor < attr_bytes.len() && !attr_bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                &attrs[val_start..cursor]
            };
            if key.eq_ignore_ascii_case("href") && !val.is_empty() {
                hrefs.push(val.to_string());
                break;
            }
        }
    }
    hrefs
}

fn extract_atom_release_tags(xml: &str, web_base: &str, repo_slug: &str) -> Vec<String> {
    let clean = strip_cdata(xml);
    let mut tags = Vec::new();
    for href in extract_href_values_from_tags(&clean, Some("link")) {
        if let Some(WebTagTarget::Tag(tag)) = validate_web_tag_location(&href, web_base, repo_slug) {
            tags.push(tag);
        }
    }
    tags
}

fn extract_expanded_asset_links(html: &str, web_base: &str, repo_slug: &str, tag: &str) -> Vec<ReleaseAsset> {
    let Some((owner, repo)) = repo_slug.split_once('/') else {
        return Vec::new();
    };
    let base = web_base.trim().trim_end_matches('/');
    let enc_tag = percent_encode_path_segment(tag);
    let mut assets = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for href in extract_href_values_from_tags(html, Some("a")) {
        let Some(path) = strip_web_base_path(&href, base) else {
            continue;
        };
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let [o, r, "releases", "download", raw_tag, raw_name] = segs.as_slice() else {
            continue;
        };
        if !o.eq_ignore_ascii_case(owner) || !r.eq_ignore_ascii_case(repo) {
            continue;
        }
        let Some(decoded_tag) = percent_decode(raw_tag) else {
            continue;
        };
        if decoded_tag != tag {
            continue;
        }
        let Some(name) = percent_decode(raw_name) else {
            continue;
        };
        if !is_safe_path_token(&name) || !seen.insert(name.clone()) {
            continue;
        }
        let enc_name = percent_encode_path_segment(&name);
        assets.push(ReleaseAsset {
            name,
            download_url: format!("{base}/{repo_slug}/releases/download/{enc_tag}/{enc_name}"),
            api_url: None,
        });
    }
    assets
}

fn deterministic_web_assets(web_base: &str, repo_slug: &str, tag: &str, version: &str) -> Vec<ReleaseAsset> {
    let base = web_base.trim().trim_end_matches('/');
    let enc_tag = percent_encode_path_segment(tag);
    let mk = |name: String| {
        let enc_name = percent_encode_path_segment(&name);
        ReleaseAsset {
            name,
            download_url: format!("{base}/{repo_slug}/releases/download/{enc_tag}/{enc_name}"),
            api_url: None,
        }
    };

    if repo_slug.eq_ignore_ascii_case(DEFAULT_ENGRAM_REPO) {
        let mut out = Vec::new();
        if let Ok((os, arch)) = engram_asset_os_arch() {
            let ext = if os == "windows" { "zip" } else { "tar.gz" };
            out.push(mk(format!("engram_{version}_{os}_{arch}.{ext}")));
        }
        out.push(mk("checksums.txt".to_string()));
        out
    } else {
        let mut out = Vec::new();
        if let Ok(asset) = platform_asset_name() {
            out.push(mk(asset.to_string()));
        }
        out.push(mk("SHA256SUMS.txt".to_string()));
        out
    }
}

fn fetch_web_release_assets(web_base: &str, repo_slug: &str, tag: &str, version: &str) -> Vec<ReleaseAsset> {
    let base = web_base.trim().trim_end_matches('/');
    let enc_tag = percent_encode_path_segment(tag);
    let url = format!("{base}/{repo_slug}/releases/expanded_assets/{enc_tag}");
    if let Ok(resp) = curl_request(&HttpRequest {
        method: "GET",
        url: &url,
        accept: Some("text/html, */*;q=0.8"),
        extra_headers: &[],
        token: None,
        follow_redirects: false,
        max_time_secs: WEB_REQUEST_TIMEOUT_SECS,
        max_body_bytes: MAX_ATOM_FEED_BYTES,
    }) && resp.status == 200
    {
        let parsed = extract_expanded_asset_links(&resp.body, base, repo_slug, tag);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    deterministic_web_assets(base, repo_slug, tag, version)
}

fn fetch_stable_release_via_web(web_base: &str, repo_slug: &str, need_assets: bool) -> Result<ReleaseInfo> {
    let base = web_base.trim().trim_end_matches('/');
    let url = format!("{base}/{repo_slug}/releases/latest");
    let head = curl_request(&HttpRequest {
        method: "HEAD",
        url: &url,
        accept: None,
        extra_headers: &[],
        token: None,
        follow_redirects: false,
        max_time_secs: WEB_REQUEST_TIMEOUT_SECS,
        max_body_bytes: MAX_ATOM_FEED_BYTES,
    });
    let resp = match head {
        Ok(r) if !matches!(r.status, 405 | 501) => r,
        _ => curl_request(&HttpRequest {
            method: "GET",
            url: &url,
            accept: None,
            extra_headers: &[("Range", "bytes=0-0")],
            token: None,
            follow_redirects: false,
            max_time_secs: WEB_REQUEST_TIMEOUT_SECS,
            max_body_bytes: MAX_ATOM_FEED_BYTES,
        })?,
    };

    if resp.status == 404 {
        bail!("no releases found for {repo_slug} (HTTP 404)");
    }
    if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        bail!("{}", format_http_error(&url, &resp));
    }
    let loc = resp
        .headers
        .get("location")
        .ok_or_else(|| anyhow!("missing Location header from {url}"))?;
    let tag = match validate_web_tag_location(loc, base, repo_slug) {
        Some(WebTagTarget::Tag(t)) => t,
        Some(WebTagTarget::NoRelease) => bail!("no releases found for {repo_slug}"),
        None => bail!("unexpected redirect location from {url}: {loc}"),
    };
    let sem = parse_semver(&tag)
        .ok_or_else(|| anyhow!("unsupported release tag `{tag}` from {url}"))?;
    if !sem.pre.is_empty() {
        bail!("unexpected prerelease tag `{tag}` on stable channel");
    }

    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let enc_tag = percent_encode_path_segment(&tag);
    let assets = if need_assets {
        fetch_web_release_assets(base, repo_slug, &tag, &version)
    } else {
        Vec::new()
    };
    Ok(ReleaseInfo {
        tag,
        version,
        html_url: Some(format!("{base}/{repo_slug}/releases/tag/{enc_tag}")),
        notes: None,
        target_commitish: None,
        assets,
    })
}

fn fetch_beta_release_via_atom(web_base: &str, repo_slug: &str, need_assets: bool) -> Result<ReleaseInfo> {
    let base = web_base.trim().trim_end_matches('/');
    let url = format!("{base}/{repo_slug}/releases.atom");
    let resp = curl_request(&HttpRequest {
        method: "GET",
        url: &url,
        accept: Some("application/atom+xml, application/xml;q=0.9, */*;q=0.8"),
        extra_headers: &[],
        token: None,
        follow_redirects: false,
        max_time_secs: WEB_REQUEST_TIMEOUT_SECS,
        max_body_bytes: MAX_ATOM_FEED_BYTES,
    })?;
    if resp.status == 404 {
        bail!("no releases found for {repo_slug} (HTTP 404)");
    }
    if resp.status != 200 {
        bail!("{}", format_http_error(&url, &resp));
    }

    let mut best_tag: Option<String> = None;
    for tag in extract_atom_release_tags(&resp.body, base, repo_slug) {
        if parse_semver(&tag).is_none() {
            continue;
        }
        let replace = match best_tag.as_deref() {
            None => true,
            Some(cur) => is_newer_version(cur, &tag),
        };
        if replace {
            best_tag = Some(tag);
        }
    }
    let tag = best_tag
        .ok_or_else(|| anyhow!("no releases found in Atom feed for {repo_slug} (channel=beta)"))?;
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    let enc_tag = percent_encode_path_segment(&tag);
    let assets = if need_assets {
        fetch_web_release_assets(base, repo_slug, &tag, &version)
    } else {
        Vec::new()
    };
    Ok(ReleaseInfo {
        tag,
        version,
        html_url: Some(format!("{base}/{repo_slug}/releases/tag/{enc_tag}")),
        notes: None,
        target_commitish: None,
        assets,
    })
}

fn parse_api_release_response(url: &str, repo_slug: &str, channel: &str, body: &str) -> Result<ReleaseInfo> {
    if channel == "beta" {
        let list: Value = serde_json::from_str(body).context("parse GitHub releases JSON")?;
        let arr = list.as_array().ok_or_else(|| anyhow!("expected JSON array from {url}"))?;
        let mut best: Option<ReleaseInfo> = None;
        for entry in arr {
            let Some(rel) = parse_release(entry) else { continue };
            let replace = match &best {
                None => true,
                Some(cur) => is_newer_version(&cur.version, &rel.version),
            };
            if replace {
                best = Some(rel);
            }
        }
        best.ok_or_else(|| anyhow!("no releases found for {repo_slug} (channel={channel})"))
    } else {
        let obj: Value = serde_json::from_str(body).context("parse GitHub release JSON")?;
        parse_release(&obj).ok_or_else(|| anyhow!("no valid release found at {url}"))
    }
}

fn fetch_latest_release_with_bases(
    api_base: &str,
    web_base: Option<&str>,
    repo_slug: &str,
    channel: &str,
    need_assets: bool,
    token: Option<&str>,
) -> Result<ReleaseInfo> {
    let base = api_base.trim().trim_end_matches('/');
    let url = if channel == "beta" {
        format!("{base}/repos/{repo_slug}/releases?per_page=10")
    } else {
        format!("{base}/repos/{repo_slug}/releases/latest")
    };

    let mut resp = curl_request(&HttpRequest {
        method: "GET",
        url: &url,
        accept: Some("application/vnd.github+json"),
        extra_headers: &[],
        token,
        follow_redirects: token.is_none(),
        max_time_secs: API_REQUEST_TIMEOUT_SECS,
        max_body_bytes: MAX_HTTP_BODY_BYTES,
    })?;

    // If an env token is expired/invalid/scoped and rejected with 401/403, retry anonymously before falling back.
    if token.is_some() && matches!(resp.status, 401 | 403) {
        resp = curl_request(&HttpRequest {
            method: "GET",
            url: &url,
            accept: Some("application/vnd.github+json"),
            extra_headers: &[],
            token: None,
            follow_redirects: true,
            max_time_secs: API_REQUEST_TIMEOUT_SECS,
            max_body_bytes: MAX_HTTP_BODY_BYTES,
        })?;
    }

    if resp.status == 200 {
        return parse_api_release_response(&url, repo_slug, channel, &resp.body);
    }

    let api_err = format_http_error(&url, &resp);
    if matches!(resp.status, 403 | 429)
        && let Some(wb) = web_base
    {
        let fallback = if channel == "beta" {
            fetch_beta_release_via_atom(wb, repo_slug, need_assets)
        } else {
            fetch_stable_release_via_web(wb, repo_slug, need_assets)
        };
        return match fallback {
            Ok(rel) => Ok(rel),
            Err(web_err) => bail!("{api_err}; web fallback failed: {web_err:#}"),
        };
    }

    bail!("{api_err}")
}

fn local_engram_version(ctx: &Ctx) -> Option<String> {
    let bin = ctx.engram_bin()?;
    let out = Command::new(bin)
        .arg("version")
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let token = text
        .split_whitespace()
        .find(|t| parse_semver(t).is_some())
        .or_else(|| text.lines().next())?;
    Some(token.trim().trim_start_matches(['v', 'V']).to_string())
}

fn resolve_channel(ctx: &Ctx, override_channel: Option<&str>) -> String {
    override_channel
        .and_then(normalize_update_channel)
        .or_else(|| normalize_update_channel(&ctx.auto_update.channel))
        .unwrap_or("stable")
        .to_string()
}

pub fn check_updates(ctx: &Ctx, channel_override: Option<&str>, include_engram: bool) -> Result<UpdateCheckResult> {
    let base = api_base();
    let official = is_official_github_api(&base);
    let web_base = official.then_some(DEFAULT_WEB_BASE);
    let token = if official { resolve_github_token() } else { None };
    check_updates_with_bases(ctx, channel_override, include_engram, &base, web_base, token.as_deref())
}

fn check_updates_with_bases(
    ctx: &Ctx,
    channel_override: Option<&str>,
    include_engram: bool,
    api_base: &str,
    web_base: Option<&str>,
    token: Option<&str>,
) -> Result<UpdateCheckResult> {
    let channel = resolve_channel(ctx, channel_override);
    let checked_at = now_rfc3339(ctx.now);
    let mut state = load_update_state(ctx);
    state.last_check_at = Some(checked_at.clone());

    let agy_info = match fetch_latest_release_with_bases(api_base, web_base, &ctx.update_repo, &channel, false, token) {
        Ok(rel) => {
            let update_available = is_newer_version(current_version(), &rel.version);
            let same_tag = state.latest_tag.as_deref() == Some(rel.tag.as_str());
            let effective_notes = rel
                .notes
                .or_else(|| if same_tag { state.latest_notes.clone() } else { None });
            state.latest_version = Some(rel.version.clone());
            state.latest_tag = Some(rel.tag.clone());
            state.latest_release_url = rel.html_url.clone();
            state.latest_notes = effective_notes.clone();
            state.last_status = Some(if update_available { "update_available" } else { "up_to_date" }.to_string());
            state.last_error = None;
            ComponentUpdateInfo {
                current_version: Some(current_version().to_string()),
                latest_version: Some(rel.version),
                latest_tag: Some(rel.tag),
                update_available,
                release_url: rel.html_url,
                release_notes: effective_notes,
                error: None,
            }
        }
        Err(err) => {
            let msg = format!("{err:#}");
            state.last_status = Some("check_failed".to_string());
            state.last_error = Some(msg.clone());
            ComponentUpdateInfo {
                current_version: Some(current_version().to_string()),
                latest_version: state.latest_version.clone(),
                latest_tag: state.latest_tag.clone(),
                update_available: false,
                release_url: state.latest_release_url.clone(),
                release_notes: state.latest_notes.clone(),
                error: Some(msg),
            }
        }
    };

    let engram_info = if include_engram {
        let local_ver = local_engram_version(ctx);
        match fetch_latest_release_with_bases(api_base, web_base, DEFAULT_ENGRAM_REPO, "stable", false, token) {
            Ok(rel) => {
                let avail = match local_ver.as_deref() {
                    Some(cur) => is_newer_version(cur, &rel.version),
                    None => true,
                };
                state.engram_latest_version = Some(rel.version.clone());
                state.engram_latest_tag = Some(rel.tag.clone());
                Some(ComponentUpdateInfo {
                    current_version: local_ver,
                    latest_version: Some(rel.version),
                    latest_tag: Some(rel.tag),
                    update_available: avail,
                    release_url: rel.html_url,
                    release_notes: rel.notes,
                    error: None,
                })
            }
            Err(err) => Some(ComponentUpdateInfo {
                current_version: local_ver,
                latest_version: state.engram_latest_version.clone(),
                latest_tag: state.engram_latest_tag.clone(),
                update_available: false,
                release_url: None,
                release_notes: None,
                error: Some(format!("{err:#}")),
            }),
        }
    } else {
        None
    };

    let _ = save_update_state(ctx, &state);
    Ok(UpdateCheckResult {
        channel,
        repo: ctx.update_repo.clone(),
        checked_at,
        agy_memory: agy_info,
        engram: engram_info,
        last_update_at: state.last_update_at,
        last_status: state.last_status,
        last_error: state.last_error,
    })
}

/// Strip Linux's ` (deleted)` suffix from `/proc/self/exe` paths and follow symlinks
/// (including chains and dangling symlinks) so self-update atomically replaces the real
/// user-owned binary (e.g. `~/.local/bin/agy-memory`) instead of writing into a
/// root-owned symlink directory like `/usr/local/bin`.
pub(crate) fn resolve_binary_target(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let initial = match raw.strip_suffix(" (deleted)") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    };
    let mut cur = initial;
    let mut followed = false;
    for _ in 0..40 {
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let Ok(link) = fs::read_link(&cur) else { break };
                followed = true;
                cur = if link.is_absolute() {
                    link
                } else if let Some(parent) = cur.parent() {
                    parent.join(link)
                } else {
                    link
                };
            }
            _ => break,
        }
    }
    if followed {
        if let Ok(canon) = fs::canonicalize(&cur) {
            return canon;
        }
        if let (Some(parent), Some(name)) = (cur.parent(), cur.file_name())
            && let Ok(canon_parent) = fs::canonicalize(parent)
        {
            return canon_parent.join(name);
        }
    }
    cur
}

fn target_self_bin_raw() -> Result<PathBuf> {
    if let Ok(raw) = env::var(ENV_SELF_BIN)
        && !raw.trim().is_empty()
    {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_suffix(" (deleted)").unwrap_or(trimmed);
        return Ok(PathBuf::from(stripped));
    }
    let exe = env::current_exe().context("resolve current agy-memory executable path")?;
    let raw = exe.to_string_lossy();
    Ok(match raw.strip_suffix(" (deleted)") {
        Some(stripped) => PathBuf::from(stripped),
        None => exe,
    })
}

fn shell_quote_path(path: &Path) -> String {
    let s = path.display().to_string();
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
    {
        s
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn probe_dir_writable(dir: &Path, existing_target: Option<&Path>) -> std::io::Result<()> {
    let mut probe_dir = dir;
    while !probe_dir.exists() {
        match probe_dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => probe_dir = p,
            _ => break,
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = probe_dir.join(format!(
        ".agy-memory.permcheck-{}-{nanos}",
        std::process::id()
    ));
    let file = OpenOptions::new().write(true).create_new(true).open(&probe)?;
    #[cfg(unix)]
    let probe_uid = file.metadata().ok().map(|m| m.uid());
    drop(file);
    let _ = fs::remove_file(&probe);

    #[cfg(unix)]
    if probe_dir == dir
        && let Some(target) = existing_target
        && let (Ok(dir_meta), Ok(target_meta), Some(uid)) =
            (fs::metadata(dir), fs::symlink_metadata(target), probe_uid)
        && (dir_meta.mode() & 0o1000 != 0)
        && uid != 0
        && target_meta.uid() != uid
        && dir_meta.uid() != uid
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target file in sticky directory is owned by another user",
        ));
    }
    #[cfg(not(unix))]
    let _ = (dir, existing_target);
    Ok(())
}

fn check_target_bin_writable(
    ctx: &Ctx,
    raw_target: &Path,
    resolved_target: &Path,
    binary_name: &str,
) -> std::result::Result<(), String> {
    let Some(parent) = resolved_target.parent() else {
        return Err(format!("目标路径 {} 缺少父目录", resolved_target.display()));
    };
    match probe_dir_writable(parent, Some(resolved_target)) {
        Ok(()) => Ok(()),
        Err(err) => {
            let user_bin = ctx.home.join(".local/bin").join(binary_name);
            let raw_quoted = shell_quote_path(raw_target);
            let parent_quoted = shell_quote_path(parent);
            let hint = if resolved_target == user_bin {
                format!("请修复目录写权限后重试，例如：chmod u+w {parent_quoted}")
            } else if resolved_target.is_file() {
                format!(
                    "请先将 `{binary_name}` 迁移到用户可写目录 `~/.local/bin` 并在原路径保留软链，之后即可免密一键更新与后台自动更新：\nmkdir -p \"$HOME/.local/bin\" && cp {raw_quoted} \"$HOME/.local/bin/{binary_name}\" && chmod 0755 \"$HOME/.local/bin/{binary_name}\" && sudo ln -sfn \"$HOME/.local/bin/{binary_name}\" {raw_quoted}"
                )
            } else {
                format!(
                    "请先在用户可写目录 `~/.local/bin` 建立软链，之后即可免密一键更新：\nmkdir -p \"$HOME/.local/bin\" && sudo ln -sfn \"$HOME/.local/bin/{binary_name}\" {raw_quoted}"
                )
            };
            Err(format!(
                "目标二进制 {} 所在目录 {} 无写权限（{err}）。{hint}",
                resolved_target.display(),
                parent.display()
            ))
        }
    }
}

fn target_plugin_dir(ctx: &Ctx) -> PathBuf {
    if let Ok(raw) = env::var(ENV_PLUGIN_DIR)
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw.trim());
    }
    ctx.home.join(".gemini/config/plugins/agy-memory")
}

fn find_extracted_file(root: &Path, expected_rel: &str, fallback_name: &str) -> Option<PathBuf> {
    let direct = root.join(expected_rel);
    if direct.is_file() {
        return Some(direct);
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some(fallback_name) {
                return Some(p);
            }
        }
    }
    None
}

fn copy_file_atomic_exec(src: &Path, dst: &Path, executable: bool) -> Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("target path {} has no parent directory", dst.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    fs::copy(src, &tmp).with_context(|| format!("copy {} -> {}", src.display(), tmp.display()))?;
    if executable
        && let Err(err) = set_executable_mode(&tmp)
    {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("rename {} -> {}", tmp.display(), dst.display()));
    }
    Ok(())
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(prefix: &str) -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct InstallFailure {
    err: anyhow::Error,
    rolled_back: bool,
}

/// Install a verified extracted `agy-memory` tarball into `target_bin` and `plugin_dir`
/// with full backup and automatic rollback if the post-install smoke check fails.
///
/// If `target_bin` is a symlink (e.g. `/usr/local/bin/agy-memory -> ~/.local/bin/agy-memory`),
/// the underlying target file is replaced atomically while preserving the symlink itself.
pub fn install_agy_memory_from_tarball(
    tarball: &Path,
    expected_sha256: &str,
    target_bin: &Path,
    plugin_dir: Option<&Path>,
    smoke_args: &[&str],
) -> Result<String> {
    install_agy_memory_from_tarball_detailed(tarball, expected_sha256, target_bin, plugin_dir, smoke_args)
        .map_err(|f| f.err)
}

fn install_agy_memory_from_tarball_detailed(
    tarball: &Path,
    expected_sha256: &str,
    target_bin: &Path,
    plugin_dir: Option<&Path>,
    smoke_args: &[&str],
) -> std::result::Result<String, InstallFailure> {
    let pre_err = |err: anyhow::Error| InstallFailure { err, rolled_back: false };
    verify_file_sha256(tarball, expected_sha256).map_err(pre_err)?;

    let stage = ScratchDir::new("agy-memory-stage").map_err(pre_err)?;
    extract_archive(tarball, stage.path()).map_err(pre_err)?;

    let (preferred_rel, bin_file) = if cfg!(windows) {
        ("bin/agy-memory.exe", "agy-memory.exe")
    } else {
        ("bin/agy-memory", "agy-memory")
    };
    let staged_bin = find_extracted_file(stage.path(), preferred_rel, bin_file)
        .ok_or_else(|| pre_err(anyhow!("release archive missing {preferred_rel}")))?;
    set_executable_mode(&staged_bin).map_err(|e| pre_err(e.into()))?;

    // Pre-install smoke check on staged binary.
    let pre = Command::new(&staged_bin)
        .args(smoke_args)
        .output()
        .context("run staged binary smoke check")
        .map_err(pre_err)?;
    if !pre.status.success() {
        return Err(pre_err(anyhow!(
            "staged binary smoke check failed: {}",
            String::from_utf8_lossy(&pre.stderr).trim()
        )));
    }

    let resolved_bin = resolve_binary_target(target_bin);
    let backup_dir = ScratchDir::new("agy-memory-backup").map_err(pre_err)?;
    let bin_backup = resolved_bin
        .is_file()
        .then(|| {
            let b = backup_dir.path().join("agy-memory.bak");
            fs::copy(&resolved_bin, &b).ok().map(|_| b)
        })
        .flatten();

    let mut plugin_backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let plugin_src_root = stage.path().join("plugin");
    if let Some(pdir) = plugin_dir
        && plugin_src_root.is_dir()
    {
        for rel in PLUGIN_SYNC_FILES {
            let src = plugin_src_root.join(rel);
            if !src.is_file() {
                continue;
            }
            let dst = pdir.join(rel);
            let bak = if dst.is_file() {
                let b = backup_dir.path().join("plugin").join(rel);
                if let Some(parent) = b.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::copy(&dst, &b).ok().map(|_| b)
            } else {
                None
            };
            plugin_backups.push((dst, bak));
        }
    }

    copy_file_atomic_exec(&staged_bin, &resolved_bin, true).map_err(pre_err)?;

    let smoke_bin = if target_bin.exists() {
        target_bin
    } else {
        resolved_bin.as_path()
    };
    let post_check = (|| -> Result<String> {
        if let Some(pdir) = plugin_dir
            && plugin_src_root.is_dir()
        {
            for rel in PLUGIN_SYNC_FILES {
                let src = plugin_src_root.join(rel);
                if src.is_file() {
                    copy_file_atomic_exec(&src, &pdir.join(rel), false)?;
                }
            }
        }
        let post = Command::new(smoke_bin)
            .args(smoke_args)
            .output()
            .context("run post-install smoke check")?;
        if !post.status.success() {
            bail!(
                "post-install smoke check failed: {}",
                String::from_utf8_lossy(&post.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&post.stdout).trim().to_string())
    })();

    match post_check {
        Ok(version_out) => Ok(version_out),
        Err(err) => {
            if let Some(bak) = bin_backup {
                let _ = copy_file_atomic_exec(&bak, &resolved_bin, true);
            }
            for (dst, bak) in plugin_backups {
                match bak {
                    Some(b) => {
                        let _ = copy_file_atomic_exec(&b, &dst, false);
                    }
                    None => {
                        let _ = fs::remove_file(&dst);
                    }
                }
            }
            Err(InstallFailure { err, rolled_back: true })
        }
    }
}

pub fn apply_agy_memory_update(ctx: &Ctx, channel_override: Option<&str>, force: bool) -> Result<UpdateApplyResult> {
    let base = api_base();
    let official = is_official_github_api(&base);
    let web_base = official.then_some(DEFAULT_WEB_BASE);
    let token = if official { resolve_github_token() } else { None };
    apply_agy_memory_update_with_bases(ctx, channel_override, force, &base, web_base, token.as_deref(), None)
}

fn apply_agy_memory_update_with_bases(
    ctx: &Ctx,
    channel_override: Option<&str>,
    force: bool,
    base: &str,
    web_base: Option<&str>,
    token: Option<&str>,
    target_bin_override: Option<&Path>,
) -> Result<UpdateApplyResult> {
    let Some(_lock) = UpdateLock::try_acquire(ctx)? else {
        return Ok(UpdateApplyResult {
            ok: false,
            target: "agy_memory".into(),
            updated: false,
            previous_version: Some(current_version().into()),
            installed_version: Some(current_version().into()),
            tag: None,
            rolled_back: false,
            message: "另一个更新进程正在运行，请稍后重试".into(),
        });
    };

    let channel = resolve_channel(ctx, channel_override);
    let mut state = load_update_state(ctx);
    let rel = fetch_latest_release_with_bases(base, web_base, &ctx.update_repo, &channel, true, token)?;
    let same_tag = state.latest_tag.as_deref() == Some(rel.tag.as_str());
    let effective_notes = rel
        .notes
        .clone()
        .or_else(|| if same_tag { state.latest_notes.clone() } else { None });
    state.last_check_at = Some(now_rfc3339(ctx.now));
    state.latest_version = Some(rel.version.clone());
    state.latest_tag = Some(rel.tag.clone());
    state.latest_release_url = rel.html_url.clone();
    state.latest_notes = effective_notes;

    if !force && !is_newer_version(current_version(), &rel.version) {
        state.last_status = Some("up_to_date".into());
        state.last_error = None;
        let _ = save_update_state(ctx, &state);
        return Ok(UpdateApplyResult {
            ok: true,
            target: "agy_memory".into(),
            updated: false,
            previous_version: Some(current_version().into()),
            installed_version: Some(current_version().into()),
            tag: Some(rel.tag),
            rolled_back: false,
            message: format!("当前已是最新版本 v{}", current_version()),
        });
    }

    if let Some(commitish) = rel.target_commitish.as_deref() {
        verify_observed_tag(&mut state, &rel.tag, commitish)?;
    }

    let raw_target_bin = match target_bin_override {
        Some(p) => p.to_path_buf(),
        None => target_self_bin_raw()?,
    };
    let resolved_target_bin = resolve_binary_target(&raw_target_bin);
    let plugin_dir = target_plugin_dir(ctx);
    let pdir_opt = plugin_dir.is_dir().then_some(plugin_dir.as_path());

    // Fail fast before downloading release artifacts if the resolved target directory is unwritable.
    if let Err(msg) = check_target_bin_writable(ctx, &raw_target_bin, &resolved_target_bin, "agy-memory") {
        state.last_status = Some("permission_denied".into());
        state.last_error = Some(msg.clone());
        let _ = save_update_state(ctx, &state);
        return Ok(UpdateApplyResult {
            ok: false,
            target: "agy_memory".into(),
            updated: false,
            previous_version: Some(current_version().into()),
            installed_version: Some(current_version().into()),
            tag: Some(rel.tag),
            rolled_back: false,
            message: msg,
        });
    }
    if let Some(pdir) = pdir_opt
        && let Err(err) = probe_dir_writable(pdir, None)
    {
        let msg = format!(
            "插件目录 {} 无写权限（{err}），请修复目录写权限后重试。",
            pdir.display()
        );
        state.last_status = Some("permission_denied".into());
        state.last_error = Some(msg.clone());
        let _ = save_update_state(ctx, &state);
        return Ok(UpdateApplyResult {
            ok: false,
            target: "agy_memory".into(),
            updated: false,
            previous_version: Some(current_version().into()),
            installed_version: Some(current_version().into()),
            tag: Some(rel.tag),
            rolled_back: false,
            message: msg,
        });
    }

    let asset_name = platform_asset_name()?;
    let tarball_asset = rel
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| anyhow!("release {} missing asset `{asset_name}`", rel.tag))?;
    let sums_asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt") || a.name.eq_ignore_ascii_case("checksums.txt"))
        .ok_or_else(|| anyhow!("release {} missing SHA256SUMS.txt", rel.tag))?;

    let dl = ScratchDir::new("agy-memory-dl")?;
    let sums_path = dl.path().join("SHA256SUMS.txt");
    let tarball_path = dl.path().join(asset_name);
    download_release_asset(sums_asset, &sums_path, base, web_base, token)?;
    download_release_asset(tarball_asset, &tarball_path, base, web_base, token)?;
    let sums_text = fs::read_to_string(&sums_path)?;
    let sums = parse_sha256sums(&sums_text);
    let expected_sha = sums
        .get(asset_name)
        .ok_or_else(|| anyhow!("SHA256SUMS.txt missing entry for `{asset_name}`"))?;

    match install_agy_memory_from_tarball_detailed(
        &tarball_path,
        expected_sha,
        &raw_target_bin,
        pdir_opt,
        &["--version"],
    ) {
        Ok(ver_out) => {
            state.last_update_at = Some(now_rfc3339(ctx.now));
            state.last_status = Some("updated".into());
            state.last_error = None;
            let _ = save_update_state(ctx, &state);
            Ok(UpdateApplyResult {
                ok: true,
                target: "agy_memory".into(),
                updated: true,
                previous_version: Some(current_version().into()),
                installed_version: Some(rel.version.clone()),
                tag: Some(rel.tag.clone()),
                rolled_back: false,
                message: format!("已更新至 {} ({ver_out})，建议重启 Antigravity 加载新插件清单", rel.tag),
            })
        }
        Err(failure) => {
            let msg = format!("{:#}", failure.err);
            state.last_status = Some("update_failed".into());
            state.last_error = Some(msg.clone());
            let _ = save_update_state(ctx, &state);
            let message = if failure.rolled_back {
                format!("更新失败并已自动回滚：{msg}")
            } else {
                format!("更新失败（现有文件未修改）：{msg}")
            };
            Ok(UpdateApplyResult {
                ok: false,
                target: "agy_memory".into(),
                updated: false,
                previous_version: Some(current_version().into()),
                installed_version: Some(current_version().into()),
                tag: Some(rel.tag),
                rolled_back: failure.rolled_back,
                message,
            })
        }
    }
}

pub fn apply_engram_update(ctx: &Ctx, force: bool) -> Result<UpdateApplyResult> {
    let base = api_base();
    let official = is_official_github_api(&base);
    let web_base = official.then_some(DEFAULT_WEB_BASE);
    let token = if official { resolve_github_token() } else { None };
    apply_engram_update_with_bases(ctx, force, &base, web_base, token.as_deref())
}

#[cfg(test)]
fn apply_engram_update_with_api_base(ctx: &Ctx, force: bool, base: &str) -> Result<UpdateApplyResult> {
    apply_engram_update_with_bases(ctx, force, base, None, None)
}

fn apply_engram_update_with_bases(
    ctx: &Ctx,
    force: bool,
    base: &str,
    web_base: Option<&str>,
    token: Option<&str>,
) -> Result<UpdateApplyResult> {
    let Some(_lock) = UpdateLock::try_acquire(ctx)? else {
        return Ok(UpdateApplyResult {
            ok: false,
            target: "engram".into(),
            updated: false,
            previous_version: local_engram_version(ctx),
            installed_version: local_engram_version(ctx),
            tag: None,
            rolled_back: false,
            message: "另一个更新进程正在运行，请稍后重试".into(),
        });
    };

    let mut state = load_update_state(ctx);
    let current = local_engram_version(ctx);
    let rel = fetch_latest_release_with_bases(base, web_base, DEFAULT_ENGRAM_REPO, "stable", true, token)?;
    state.engram_latest_version = Some(rel.version.clone());
    state.engram_latest_tag = Some(rel.tag.clone());
    if !force
        && let Some(cur) = current.as_deref()
        && !is_newer_version(cur, &rel.version)
    {
        let _ = save_update_state(ctx, &state);
        let message = format!("engram 已是最新版本 v{cur}");
        return Ok(UpdateApplyResult {
            ok: true,
            target: "engram".into(),
            updated: false,
            previous_version: current.clone(),
            installed_version: current,
            tag: Some(rel.tag),
            rolled_back: false,
            message,
        });
    }

    if let Some(commitish) = rel.target_commitish.as_deref() {
        let key = format!("engram:{}", rel.tag.trim());
        verify_observed_tag(&mut state, &key, commitish)?;
    }

    let raw_target_bin = ctx
        .engram_bin()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ENGRAM_BIN));
    let target_bin = resolve_binary_target(&raw_target_bin);
    if let Err(msg) = check_target_bin_writable(ctx, &raw_target_bin, &target_bin, "engram") {
        let _ = save_update_state(ctx, &state);
        return Ok(UpdateApplyResult {
            ok: false,
            target: "engram".into(),
            updated: false,
            previous_version: current.clone(),
            installed_version: current,
            tag: Some(rel.tag),
            rolled_back: false,
            message: msg,
        });
    }

    let (os, arch) = engram_asset_os_arch()?;
    let ext = if os == "windows" { "zip" } else { "tar.gz" };
    let suffix = format!("{os}_{arch}.{ext}");
    let tarball_asset = rel
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(&suffix))
        .ok_or_else(|| anyhow!("engram release {} missing asset ending with `{suffix}`", rel.tag))?;
    let sums_asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("checksums.txt") || a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .ok_or_else(|| anyhow!("engram release {} missing checksums.txt", rel.tag))?;

    let dl = ScratchDir::new("engram-dl")?;
    let sums_path = dl.path().join("checksums.txt");
    let tarball_path = dl.path().join(&tarball_asset.name);
    download_release_asset(sums_asset, &sums_path, base, web_base, token)?;
    download_release_asset(tarball_asset, &tarball_path, base, web_base, token)?;
    let sums = parse_sha256sums(&fs::read_to_string(&sums_path)?);
    let expected = sums
        .get(&tarball_asset.name)
        .ok_or_else(|| anyhow!("checksums.txt missing entry for `{}`", tarball_asset.name))?;
    verify_file_sha256(&tarball_path, expected)?;

    let stage = ScratchDir::new("engram-stage")?;
    extract_archive(&tarball_path, stage.path())?;
    let engram_file = if os == "windows" { "engram.exe" } else { "engram" };
    let staged_bin = find_extracted_file(stage.path(), engram_file, engram_file)
        .ok_or_else(|| anyhow!("engram archive missing `{engram_file}` binary"))?;
    set_executable_mode(&staged_bin)?;

    let pre = Command::new(&staged_bin)
        .arg("version")
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .output()
        .context("verify staged engram version")?;
    if !pre.status.success() {
        bail!("staged engram smoke check failed");
    }

    let backup_dir = ScratchDir::new("engram-backup")?;
    let backup = target_bin
        .is_file()
        .then(|| {
            let b = backup_dir.path().join("engram.bak");
            fs::copy(&target_bin, &b).ok().map(|_| b)
        })
        .flatten();

    if let Err(err) = copy_file_atomic_exec(&staged_bin, &target_bin, true) {
        let _ = save_update_state(ctx, &state);
        return Ok(UpdateApplyResult {
            ok: false,
            target: "engram".into(),
            updated: false,
            previous_version: current.clone(),
            installed_version: current,
            tag: Some(rel.tag),
            rolled_back: false,
            message: format!("engram 更新失败（现有文件未修改）：{err:#}"),
        });
    }
    let smoke_bin = if raw_target_bin.exists() {
        &raw_target_bin
    } else {
        &target_bin
    };
    let post = Command::new(smoke_bin)
        .arg("version")
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .output();
    match post {
        Ok(out) if out.status.success() => {
            let _ = save_update_state(ctx, &state);
            Ok(UpdateApplyResult {
                ok: true,
                target: "engram".into(),
                updated: true,
                previous_version: current,
                installed_version: Some(rel.version.clone()),
                tag: Some(rel.tag.clone()),
                rolled_back: false,
                message: format!("engram 已更新至 {}", rel.tag),
            })
        }
        _ => {
            if let Some(bak) = backup {
                let _ = copy_file_atomic_exec(&bak, &target_bin, true);
            }
            let _ = save_update_state(ctx, &state);
            Ok(UpdateApplyResult {
                ok: false,
                target: "engram".into(),
                updated: false,
                previous_version: current.clone(),
                installed_version: current,
                tag: Some(rel.tag),
                rolled_back: true,
                message: "engram 更新自检失败，已自动回滚".into(),
            })
        }
    }
}

/// Non-blocking silent background update entrypoint (`agy-memory update --background`).
pub fn run_background_update(ctx: &Ctx) {
    if !ctx.auto_update.auto_enabled {
        return;
    }
    if !is_background_check_due(ctx) {
        return;
    }
    if let Err(err) = apply_agy_memory_update(ctx, None, false) {
        let mut state = load_update_state(ctx);
        state.last_check_at = Some(now_rfc3339(ctx.now));
        state.last_status = Some("background_failed".into());
        state.last_error = Some(format!("{err:#}"));
        let _ = save_update_state(ctx, &state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn semver_ordering_handles_stable_and_beta() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("v0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0-beta.1"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0-beta.2"));
        assert!(is_newer_version("0.2.0-beta.2", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-beta.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.3.0", "0.2.9"));
    }

    #[test]
    fn sha256sums_parse_and_verify() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("pkg.tar.gz");
        fs::write(&file, b"hello agy-memory").unwrap();
        let digest = hex::encode(Sha256::digest(b"hello agy-memory"));
        let txt = format!("{digest}  ./pkg.tar.gz\n");
        let parsed = parse_sha256sums(&txt);
        assert_eq!(parsed.get("pkg.tar.gz").map(String::as_str), Some(digest.as_str()));
        assert!(verify_file_sha256(&file, &digest).is_ok());
        assert!(verify_file_sha256(&file, &"0".repeat(64)).is_err());
    }

    #[test]
    fn observed_tag_rejects_retag_hijack() {
        let mut st = UpdateStateFile::default();
        assert!(verify_observed_tag(&mut st, "v0.2.0", "aaaaaaaaaaaaaaaa").is_ok());
        assert!(verify_observed_tag(&mut st, "v0.2.0", "aaaaaaaaaaaaaaaa").is_ok());
        let err = verify_observed_tag(&mut st, "v0.2.0", "bbbbbbbbbbbbbbbb").unwrap_err();
        assert!(err.to_string().contains("moved from"));
        // Namespaced engram tag does not collide with self tag of the same version.
        assert!(verify_observed_tag(&mut st, "engram:v0.2.0", "cccccccccccccccc").is_ok());
        let err2 = verify_observed_tag(&mut st, "engram:v0.2.0", "dddddddddddddddd").unwrap_err();
        assert!(err2.to_string().contains("engram:v0.2.0"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_engram_update_rejects_retagged_release_and_namespaces_tag() {
        use std::net::TcpListener;
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        let fake_engram = tmp.path().join("engram");
        fs::write(&fake_engram, "#!/bin/sh\necho 'engram v1.0.0'\n").unwrap();
        fs::set_permissions(&fake_engram, fs::Permissions::from_mode(0o755)).unwrap();
        ctx.engram_bin_override = Some(fake_engram);

        let mut st = UpdateStateFile::default();
        // Self tag v9.9.9 must not collide with engram:v9.9.9.
        st.observed_tags.insert("v9.9.9".into(), "selfcommit111111".into());
        st.observed_tags.insert("engram:v9.9.9".into(), "engramcommit1111".into());
        save_update_state(&ctx, &st).unwrap();

        let body = serde_json::json!({
            "tag_name": "v9.9.9",
            "target_commitish": "engramcommit2222",
            "assets": []
        })
        .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let err = apply_engram_update_with_api_base(&ctx, false, &format!("http://{addr}")).unwrap_err();
        srv.join().unwrap();
        assert!(err.to_string().contains("engram:v9.9.9"), "{err:#}");
        assert!(err.to_string().contains("moved from"), "{err:#}");
        // Original observed tag remains intact.
        let reloaded = load_update_state(&ctx);
        assert_eq!(reloaded.observed_tags.get("engram:v9.9.9").map(String::as_str), Some("engramcommit1111"));
        assert_eq!(reloaded.observed_tags.get("v9.9.9").map(String::as_str), Some("selfcommit111111"));
    }

    #[cfg(unix)]
    #[test]
    fn mock_tarball_install_and_rollback_on_smoke_failure() {
        let tmp = TempDir::new().unwrap();
        let src_root = tmp.path().join("src");
        fs::create_dir_all(src_root.join("bin")).unwrap();
        fs::create_dir_all(src_root.join("plugin/rules")).unwrap();
        let new_bin = src_root.join("bin/agy-memory");
        fs::write(&new_bin, "#!/bin/sh\necho 'agy-memory 9.9.9'\n").unwrap();
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src_root.join("plugin/plugin.json"), r#"{"name":"agy-memory","version":"9.9.9"}"#).unwrap();
        fs::write(src_root.join("plugin/rules/AGENTS.md"), "new rules\n").unwrap();

        let tarball = tmp.path().join("agy-memory-linux-x86_64.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&tarball)
                .arg("-C")
                .arg(&src_root)
                .args(["bin", "plugin"])
                .status()
                .unwrap()
                .success()
        );
        let sha = hex::encode(Sha256::digest(fs::read(&tarball).unwrap()));

        let target_bin = tmp.path().join("installed/agy-memory");
        fs::create_dir_all(target_bin.parent().unwrap()).unwrap();
        fs::write(&target_bin, "#!/bin/sh\necho 'agy-memory 0.1.0'\n").unwrap();
        fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let plugin_dir = tmp.path().join("plugins/agy-memory");
        fs::create_dir_all(plugin_dir.join("rules")).unwrap();
        fs::write(plugin_dir.join("plugin.json"), r#"{"version":"0.1.0"}"#).unwrap();
        fs::write(plugin_dir.join("rules/AGENTS.md"), "old rules\n").unwrap();
        fs::write(plugin_dir.join("rules/AGENTS.local.md"), "keep local\n").unwrap();

        // Successful install updates binary + plugin manifest and preserves AGENTS.local.md.
        let out = install_agy_memory_from_tarball(&tarball, &sha, &target_bin, Some(&plugin_dir), &["--version"]).unwrap();
        assert_eq!(out, "agy-memory 9.9.9");
        assert!(fs::read_to_string(plugin_dir.join("rules/AGENTS.md")).unwrap().contains("new rules"));
        assert!(fs::read_to_string(plugin_dir.join("rules/AGENTS.local.md")).unwrap().contains("keep local"));

        // Failing smoke check triggers rollback to previous binary + plugin files.
        let bad_bin = src_root.join("bin/agy-memory");
        // Succeeds on first call (pre-check), fails on second call (post-check).
        let marker = tmp.path().join("checked-once");
        fs::write(
            &bad_bin,
            format!(
                "#!/bin/sh\nif [ ! -f \"{}\" ]; then touch \"{}\"; echo ok; exit 0; fi\nexit 1\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bad_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src_root.join("plugin/rules/AGENTS.md"), "broken rules\n").unwrap();
        let bad_tar = tmp.path().join("bad.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&bad_tar)
                .arg("-C")
                .arg(&src_root)
                .args(["bin", "plugin"])
                .status()
                .unwrap()
                .success()
        );
        let bad_sha = hex::encode(Sha256::digest(fs::read(&bad_tar).unwrap()));
        assert!(install_agy_memory_from_tarball(&bad_tar, &bad_sha, &target_bin, Some(&plugin_dir), &["--version"]).is_err());
        let rolled_ver = Command::new(&target_bin).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&rolled_ver.stdout).trim(), "agy-memory 9.9.9");
        assert!(fs::read_to_string(plugin_dir.join("rules/AGENTS.md")).unwrap().contains("new rules"));
    }

    #[test]
    fn save_update_state_and_lock_migrate_legacy_gitignore() {
        let tmp = TempDir::new().unwrap();
        let mem_root = tmp.path().join(".agy-memory");
        fs::create_dir_all(&mem_root).unwrap();
        fs::write(mem_root.join(".gitignore"), "state.db*\n.staging/\nphase2_workspace_diff.md\n").unwrap();

        let ctx = Ctx::for_home(tmp.path());
        save_update_state(&ctx, &UpdateStateFile::default()).unwrap();
        let _lock = UpdateLock::try_acquire(&ctx).unwrap().expect("lock acquired");

        let ignore = fs::read_to_string(mem_root.join(".gitignore")).unwrap();
        assert!(ignore.contains("update-state.json*"));
        assert!(ignore.contains("update.lock"));
        assert!(ignore.contains("*.lock"));
    }

    fn spawn_mock_http_server<F>(max_requests: usize, handler: F) -> (String, std::thread::JoinHandle<Vec<String>>)
    where
        F: Fn(&str, &str, &str) -> String + Send + 'static,
    {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut recorded = Vec::new();
            while recorded.len() < max_requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                recorded.push(req.clone());
                let resp = handler(method, path, &req);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            recorded
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn official_api_and_token_sanitization_guards() {
        assert!(is_official_github_api("https://api.github.com"));
        assert!(is_official_github_api("https://API.GITHUB.COM/"));
        assert!(!is_official_github_api("https://mirror.example.com"));
        assert!(!is_official_github_api("http://127.0.0.1:8080"));
        assert_eq!(sanitize_github_token("  ghp_abc123  ").as_deref(), Some("ghp_abc123"));
        assert_eq!(sanitize_github_token(""), None);
        assert_eq!(sanitize_github_token("tok\ninjected"), None);
        assert_eq!(sanitize_github_token("tok with space"), None);
    }

    #[test]
    fn api_sends_bearer_token_and_retries_anonymously_on_401() {
        let (base, handle) = spawn_mock_http_server(2, |_method, _path, req| {
            let has_auth = req
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("authorization: bearer bad_tok"));
            if has_auth {
                let body = r#"{"message":"Bad credentials"}"#;
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"tag_name":"v0.2.0","body":"Hello release"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            }
        });

        let rel = fetch_latest_release_with_bases(&base, None, "owner/repo", "stable", false, Some("bad_tok")).unwrap();
        let reqs = handle.join().unwrap();
        assert_eq!(rel.tag, "v0.2.0");
        assert_eq!(rel.notes.as_deref(), Some("Hello release"));
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].to_ascii_lowercase().contains("authorization: bearer bad_tok"));
        assert!(!reqs[1].to_ascii_lowercase().contains("authorization:"));
    }

    #[test]
    fn stable_rate_limit_falls_back_to_web_redirect_and_expanded_assets() {
        let (base, handle) = spawn_mock_http_server(4, |method, path, _req| {
            if path == "/repos/owner/repo/releases/latest" {
                let body = r#"{"message":"API rate limit exceeded for 1.2.3.4"}"#;
                return format!(
                    "HTTP/1.1 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 1798170487\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
            if path == "/owner/repo/releases/latest" && method == "HEAD" {
                return "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
            }
            if path == "/owner/repo/releases/latest" && method == "GET" {
                return "HTTP/1.1 302 Found\r\nLocation: /owner/repo/releases/tag/v0.2.5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
            }
            if path == "/owner/repo/releases/expanded_assets/v0.2.5" {
                let html = r#"<ul><li><a href="/owner/repo/releases/download/v0.2.5/agy-memory-linux-x86_64.tar.gz">bin</a></li><li><a href="/owner/repo/releases/download/v0.2.5/SHA256SUMS.txt">sums</a></li><li><a href="https://evil.example/owner/repo/releases/download/v0.2.5/bad.tar.gz">bad</a></li></ul>"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
            }
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });

        let rel = fetch_latest_release_with_bases(&base, Some(&base), "owner/repo", "stable", true, None).unwrap();
        let reqs = handle.join().unwrap();
        assert_eq!(reqs.len(), 4);
        assert_eq!(rel.tag, "v0.2.5");
        assert_eq!(rel.version, "0.2.5");
        assert_eq!(rel.html_url.as_deref(), Some(format!("{base}/owner/repo/releases/tag/v0.2.5").as_str()));
        assert_eq!(rel.assets.len(), 2);
        assert_eq!(rel.assets[0].name, "agy-memory-linux-x86_64.tar.gz");
        assert_eq!(rel.assets[1].name, "SHA256SUMS.txt");
    }

    #[test]
    fn beta_rate_limit_falls_back_to_atom_ignoring_cdata_and_uses_deterministic_assets() {
        let (base, handle) = spawn_mock_http_server(3, |_method, path, _req| {
            if path == "/repos/owner/repo/releases?per_page=10" {
                let body = r#"{"message":"API rate limit exceeded"}"#;
                return format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
            if path == "/owner/repo/releases.atom" {
                let atom = format!(
                    concat!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                        r#"<feed xmlns="http://www.w3.org/2005/Atom">"#,
                        r#"<entry><link rel="alternate" href="{base}/owner/repo/releases/tag/v0.3.0-beta.2"/>"#,
                        r#"<content><![CDATA[<link href="{base}/owner/repo/releases/tag/v99.0.0"/>]]></content></entry>"#,
                        r#"<entry><link rel="alternate" href="{base}/owner/repo/releases/tag/v0.2.9"/></entry>"#,
                        r#"</feed>"#
                    ),
                    base = "https://placeholder"
                );
                // Use relative links matching mock web_base.
                let atom = atom.replace("https://placeholder", "");
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/atom+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    atom.len(),
                    atom
                );
            }
            // expanded_assets returns 404 -> falls back to deterministic asset URLs.
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });

        let rel = fetch_latest_release_with_bases(&base, Some(&base), "owner/repo", "beta", true, None).unwrap();
        let reqs = handle.join().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(rel.tag, "v0.3.0-beta.2");
        assert!(rel.assets.iter().any(|a| a.name == "SHA256SUMS.txt"));
        if let Ok(expected_pkg) = platform_asset_name() {
            assert!(rel.assets.iter().any(|a| a.name == expected_pkg));
        }
    }

    #[test]
    fn web_redirect_validation_rejects_untrusted_locations_and_prereleases() {
        let base = "https://github.com";
        assert_eq!(
            validate_web_tag_location("https://github.com/owner/repo/releases/tag/v1.2.3", base, "owner/repo"),
            Some(WebTagTarget::Tag("v1.2.3".into()))
        );
        assert_eq!(
            validate_web_tag_location("/owner/repo/releases", base, "owner/repo"),
            Some(WebTagTarget::NoRelease)
        );
        assert_eq!(
            validate_web_tag_location("https://evil.example/owner/repo/releases/tag/v1.2.3", base, "owner/repo"),
            None
        );
        assert_eq!(
            validate_web_tag_location("https://github.com/other/repo/releases/tag/v1.2.3", base, "owner/repo"),
            None
        );
        assert_eq!(
            validate_web_tag_location("/owner/repo/releases/tag/v1.2.3?q=1", base, "owner/repo"),
            None
        );
        assert_eq!(
            validate_web_tag_location("/owner/repo/releases/tag/v1.2.3%2F..%2Fbad", base, "owner/repo"),
            None
        );
    }

    #[test]
    fn rate_limit_error_reports_message_and_reset_time_and_preserves_cached_notes() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());
        ctx.update_repo = "owner/repo".into();

        let initial = UpdateStateFile {
            latest_tag: Some("v0.2.0".into()),
            latest_version: Some("0.2.0".into()),
            latest_notes: Some("Cached release notes".into()),
            ..Default::default()
        };
        save_update_state(&ctx, &initial).unwrap();

        // 1. Without web fallback: error clearly explains HTTP 403 + message + reset timestamp.
        let (err_base, err_handle) = spawn_mock_http_server(1, |_m, _p, _r| {
            let body = r#"{"message":"API rate limit exceeded for 10.0.0.1"}"#;
            format!(
                "HTTP/1.1 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 1798170487\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        });
        let failed = check_updates_with_bases(&ctx, Some("stable"), false, &err_base, None, None).unwrap();
        err_handle.join().unwrap();
        let err_msg = failed.agy_memory.error.unwrap();
        assert!(err_msg.contains("HTTP 403"), "{err_msg}");
        assert!(err_msg.contains("API rate limit exceeded"), "{err_msg}");
        assert!(err_msg.contains("resets at 2026-12-25T03:48:07Z"), "{err_msg}");

        // 2. With web fallback returning same tag v0.2.0: cached release_notes are preserved.
        let (ok_base, ok_handle) = spawn_mock_http_server(2, |_m, path, _r| {
            if path == "/repos/owner/repo/releases/latest" {
                let body = r#"{"message":"API rate limit exceeded"}"#;
                format!(
                    "HTTP/1.1 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 302 Found\r\nLocation: /owner/repo/releases/tag/v0.2.0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            }
        });
        let ok = check_updates_with_bases(&ctx, Some("stable"), false, &ok_base, Some(&ok_base), None).unwrap();
        ok_handle.join().unwrap();
        assert!(ok.agy_memory.error.is_none(), "{:?}", ok.agy_memory.error);
        assert_eq!(ok.agy_memory.latest_tag.as_deref(), Some("v0.2.0"));
        assert_eq!(ok.agy_memory.release_notes.as_deref(), Some("Cached release notes"));
    }

    #[test]
    fn download_release_asset_uses_authenticated_api_url_and_blocks_off_host_token_leak() {
        let tmp = TempDir::new().unwrap();
        let (base, handle) = spawn_mock_http_server(2, |_m, path, req| {
            let lower = req.to_ascii_lowercase();
            if path == "/repos/owner/repo/releases/assets/42" {
                if lower.contains("authorization: bearer ghp_dl_ok")
                    && lower.contains("accept: application/octet-stream")
                {
                    let body = "api-authenticated-payload";
                    return format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                }
                return "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
            }
            if path == "/owner/repo/releases/download/v0.2.0/fallback.txt" {
                let body = if lower.contains("authorization:") {
                    "unexpected-token-sent"
                } else {
                    "anon-fallback-payload"
                };
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });

        // 1. Matching api_base receives Bearer token + octet-stream Accept.
        let asset_ok = ReleaseAsset {
            name: "pkg.tar.gz".into(),
            download_url: format!("{base}/owner/repo/releases/download/v0.2.0/pkg.tar.gz"),
            api_url: Some(format!("{base}/repos/owner/repo/releases/assets/42")),
        };
        let dest1 = tmp.path().join("out1.bin");
        download_release_asset(&asset_ok, &dest1, &base, Some(&base), Some("ghp_dl_ok")).unwrap();
        assert_eq!(fs::read_to_string(&dest1).unwrap(), "api-authenticated-payload");

        // 2. Off-host api_url is never contacted with token; when web_base doesn't match download_url
        //    either, download runs anonymously without leaking Authorization.
        assert!(!url_matches_base("https://api.github.com.evil.example/a", "https://api.github.com"));
        assert!(!url_matches_base("https://api.github.com@evil.example/a", "https://api.github.com"));
        let asset_off_host = ReleaseAsset {
            name: "fallback.txt".into(),
            download_url: format!("{base}/owner/repo/releases/download/v0.2.0/fallback.txt"),
            api_url: Some("https://evil.example/repos/owner/repo/releases/assets/99".into()),
        };
        let dest2 = tmp.path().join("out2.txt");
        download_release_asset(&asset_off_host, &dest2, &base, Some("https://github.com"), Some("ghp_dl_ok")).unwrap();
        assert_eq!(fs::read_to_string(&dest2).unwrap(), "anon-fallback-payload");

        let reqs = handle.join().unwrap();
        assert_eq!(reqs.len(), 2);
    }

    #[test]
    fn download_release_asset_falls_back_to_anonymous_download_when_token_rejected() {
        let tmp = TempDir::new().unwrap();
        let (base, handle) = spawn_mock_http_server(3, |_m, path, req| {
            let has_auth = req.to_ascii_lowercase().contains("authorization: bearer ghp_scoped");
            if path == "/repos/owner/repo/releases/assets/7" {
                return "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
            }
            if path == "/owner/repo/releases/download/v3.9.0/checksums.txt" {
                if has_auth {
                    return "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
                }
                let body = "checksums-ok";
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });

        let asset = ReleaseAsset {
            name: "checksums.txt".into(),
            download_url: format!("{base}/owner/repo/releases/download/v3.9.0/checksums.txt"),
            api_url: Some(format!("{base}/repos/owner/repo/releases/assets/7")),
        };
        let dest = tmp.path().join("checksums.txt");
        download_release_asset(&asset, &dest, &base, Some(&base), Some("ghp_scoped")).unwrap();
        let reqs = handle.join().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(fs::read_to_string(&dest).unwrap(), "checksums-ok");
    }

    #[cfg(unix)]
    #[test]
    fn read_token_from_command_handles_valid_error_and_timeout() {
        let tmp = TempDir::new().unwrap();
        let ok_bin = tmp.path().join("fake-gh-ok");
        fs::write(&ok_bin, "#!/bin/sh\necho '  ghp_from_gh_cli  '\n").unwrap();
        fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            read_token_from_command(ok_bin.as_os_str(), &["auth", "token"], std::time::Duration::from_secs(1)).as_deref(),
            Some("ghp_from_gh_cli")
        );

        let fail_bin = tmp.path().join("fake-gh-fail");
        fs::write(&fail_bin, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&fail_bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            read_token_from_command(fail_bin.as_os_str(), &["auth", "token"], std::time::Duration::from_secs(1)),
            None
        );

        let slow_bin = tmp.path().join("fake-gh-slow");
        fs::write(&slow_bin, "#!/bin/sh\nsleep 5\necho ghp_late\n").unwrap();
        fs::set_permissions(&slow_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let t0 = std::time::Instant::now();
        assert_eq!(
            read_token_from_command(slow_bin.as_os_str(), &["auth", "token"], std::time::Duration::from_millis(120)),
            None
        );
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_target_follows_absolute_relative_chained_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("home/.local/bin");
        let sys_dir = tmp.path().join("usr/local/bin");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();

        let real_bin = real_dir.join("agy-memory");
        fs::write(&real_bin, b"bin").unwrap();
        let canon_real = fs::canonicalize(&real_bin).unwrap();

        // Absolute symlink.
        let abs_link = sys_dir.join("agy-abs");
        symlink(&real_bin, &abs_link).unwrap();
        assert_eq!(resolve_binary_target(&abs_link), canon_real);

        // Relative symlink.
        let rel_link = sys_dir.join("agy-rel");
        symlink("../../../home/.local/bin/agy-memory", &rel_link).unwrap();
        assert_eq!(resolve_binary_target(&rel_link), canon_real);

        // Chained symlinks + Linux " (deleted)" suffix.
        let chain_link = sys_dir.join("agy-chain");
        symlink(&abs_link, &chain_link).unwrap();
        let deleted_path = PathBuf::from(format!("{} (deleted)", chain_link.display()));
        assert_eq!(resolve_binary_target(&deleted_path), canon_real);

        // Dangling relative symlink whose parent directory exists.
        let dangling_link = sys_dir.join("engram-dangling");
        symlink("../../../home/.local/bin/engram", &dangling_link).unwrap();
        assert_eq!(
            resolve_binary_target(&dangling_link),
            fs::canonicalize(&real_dir).unwrap().join("engram")
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_agy_memory_from_tarball_preserves_symlink_in_readonly_dir_on_update_and_rollback() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let src_root = tmp.path().join("src");
        fs::create_dir_all(src_root.join("bin")).unwrap();
        fs::create_dir_all(src_root.join("plugin/rules")).unwrap();
        let new_bin = src_root.join("bin/agy-memory");
        fs::write(&new_bin, "#!/bin/sh\necho 'agy-memory 9.9.9'\n").unwrap();
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src_root.join("plugin/plugin.json"), r#"{"name":"agy-memory","version":"9.9.9"}"#).unwrap();
        fs::write(src_root.join("plugin/rules/AGENTS.md"), "new rules\n").unwrap();

        let tarball = tmp.path().join("agy-memory.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&tarball)
                .arg("-C")
                .arg(&src_root)
                .args(["bin", "plugin"])
                .status()
                .unwrap()
                .success()
        );
        let sha = hex::encode(Sha256::digest(fs::read(&tarball).unwrap()));

        let user_dir = tmp.path().join("home/.local/bin");
        let sys_dir = tmp.path().join("usr/local/bin");
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();
        let real_bin = user_dir.join("agy-memory");
        fs::write(&real_bin, "#!/bin/sh\necho 'agy-memory 0.1.5'\n").unwrap();
        fs::set_permissions(&real_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let sys_link = sys_dir.join("agy-memory");
        symlink(&real_bin, &sys_link).unwrap();

        let plugin_dir = tmp.path().join("plugins/agy-memory");
        fs::create_dir_all(plugin_dir.join("rules")).unwrap();
        fs::write(plugin_dir.join("rules/AGENTS.md"), "old rules\n").unwrap();

        // Lock down symlink directory to simulate root-owned `/usr/local/bin`.
        fs::set_permissions(&sys_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let out = install_agy_memory_from_tarball(&tarball, &sha, &sys_link, Some(&plugin_dir), &["--version"]).unwrap();
        assert_eq!(out, "agy-memory 9.9.9");
        assert!(fs::symlink_metadata(&sys_link).unwrap().file_type().is_symlink());
        let link_out = Command::new(&sys_link).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&link_out.stdout).trim(), "agy-memory 9.9.9");

        // Post-install smoke failure rolls back the underlying binary while preserving the symlink.
        let marker = tmp.path().join("checked-once-symlink");
        fs::write(
            &new_bin,
            format!(
                "#!/bin/sh\nif [ ! -f \"{}\" ]; then touch \"{}\"; echo ok; exit 0; fi\nexit 1\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src_root.join("plugin/rules/AGENTS.md"), "broken rules\n").unwrap();
        let bad_tar = tmp.path().join("bad-symlink.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&bad_tar)
                .arg("-C")
                .arg(&src_root)
                .args(["bin", "plugin"])
                .status()
                .unwrap()
                .success()
        );
        let bad_sha = hex::encode(Sha256::digest(fs::read(&bad_tar).unwrap()));
        let fail = install_agy_memory_from_tarball_detailed(
            &bad_tar,
            &bad_sha,
            &sys_link,
            Some(&plugin_dir),
            &["--version"],
        )
        .unwrap_err();
        assert!(fail.rolled_back);
        assert!(fs::symlink_metadata(&sys_link).unwrap().file_type().is_symlink());
        let rolled_out = Command::new(&sys_link).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&rolled_out.stdout).trim(), "agy-memory 9.9.9");
        assert!(fs::read_to_string(plugin_dir.join("rules/AGENTS.md")).unwrap().contains("new rules"));

        fs::set_permissions(&sys_dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn apply_agy_memory_update_preflight_rejects_unwritable_dir_before_download() {
        let tmp = TempDir::new().unwrap();
        if fs::metadata(tmp.path()).map(|m| m.uid() == 0).unwrap_or(false) {
            return;
        }
        let mut ctx = Ctx::for_home(tmp.path());
        ctx.update_repo = "owner/repo".into();

        let ro_dir = tmp.path().join("usr/local/bin");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_bin = ro_dir.join("agy-memory");
        fs::write(&ro_bin, "#!/bin/sh\necho 'agy-memory 0.1.0'\n").unwrap();
        fs::set_permissions(&ro_bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let asset_name = platform_asset_name().unwrap().to_string();
        let (base, handle) = spawn_mock_http_server(1, move |_m, path, _r| {
            if path == "/repos/owner/repo/releases/latest" {
                let body = serde_json::json!({
                    "tag_name": "v9.9.9",
                    "target_commitish": "main",
                    "assets": [
                        {"name": asset_name, "browser_download_url": "http://127.0.0.1:1/never-fetched.tar.gz"},
                        {"name": "SHA256SUMS.txt", "browser_download_url": "http://127.0.0.1:1/never-fetched.txt"}
                    ]
                })
                .to_string();
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });

        let res = apply_agy_memory_update_with_bases(
            &ctx,
            Some("stable"),
            false,
            &base,
            None,
            None,
            Some(&ro_bin),
        )
        .unwrap();
        let reqs = handle.join().unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(reqs.len(), 1, "preflight must fail before downloading assets");
        assert!(!res.ok);
        assert!(!res.updated);
        assert!(!res.rolled_back);
        assert!(res.message.contains("无写权限"), "{}", res.message);
        assert!(res.message.contains("ln -sfn \"$HOME/.local/bin/agy-memory\""), "{}", res.message);
        let state = load_update_state(&ctx);
        assert_eq!(state.last_status.as_deref(), Some("permission_denied"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_engram_update_follows_symlink_and_preflights_unwritable_dir() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let mut ctx = Ctx::for_home(tmp.path());

        let (os, arch) = engram_asset_os_arch().unwrap();
        let asset_name = format!("engram_9.9.9_{os}_{arch}.tar.gz");
        let stage_src = tmp.path().join("engram-src");
        fs::create_dir_all(&stage_src).unwrap();
        let staged_engram = stage_src.join("engram");
        fs::write(&staged_engram, "#!/bin/sh\necho 'engram v9.9.9'\n").unwrap();
        fs::set_permissions(&staged_engram, fs::Permissions::from_mode(0o755)).unwrap();
        let tarball_file = tmp.path().join(&asset_name);
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&tarball_file)
                .arg("-C")
                .arg(&stage_src)
                .arg("engram")
                .status()
                .unwrap()
                .success()
        );
        let tar_bytes = fs::read(&tarball_file).unwrap();
        let sha = hex::encode(Sha256::digest(&tar_bytes));
        let sums_body = format!("{sha}  {asset_name}\n");

        // Part A: symlink inside a read-only directory updates the user-writable target cleanly.
        let user_dir = tmp.path().join("home/.local/bin");
        let sys_dir = tmp.path().join("usr/local/bin");
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();
        let real_engram = user_dir.join("engram");
        fs::write(&real_engram, "#!/bin/sh\necho 'engram v1.0.0'\n").unwrap();
        fs::set_permissions(&real_engram, fs::Permissions::from_mode(0o755)).unwrap();
        let sys_link = sys_dir.join("engram");
        symlink(&real_engram, &sys_link).unwrap();
        fs::set_permissions(&sys_dir, fs::Permissions::from_mode(0o555)).unwrap();
        ctx.engram_bin_override = Some(sys_link.clone());

        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let asset_name_srv = asset_name.clone();
        let base_srv = base.clone();
        let tar_bytes_srv = tar_bytes.clone();
        let sums_srv = sums_body.clone();
        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");
                if path == "/repos/Gentleman-Programming/engram/releases/latest" {
                    let body = serde_json::json!({
                        "tag_name": "v9.9.9",
                        "assets": [
                            {"name": "checksums.txt", "browser_download_url": format!("{base_srv}/checksums.txt")},
                            {"name": asset_name_srv, "browser_download_url": format!("{base_srv}/{asset_name_srv}")}
                        ]
                    })
                    .to_string();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(body.as_bytes());
                } else if path == "/checksums.txt" {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sums_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(sums_srv.as_bytes());
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        tar_bytes_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&tar_bytes_srv);
                }
            }
        });

        let ok_res = apply_engram_update_with_api_base(&ctx, false, &base).unwrap();
        srv.join().unwrap();
        assert!(ok_res.ok && ok_res.updated, "{ok_res:?}");
        assert!(fs::symlink_metadata(&sys_link).unwrap().file_type().is_symlink());
        let ver_out = Command::new(&sys_link).arg("version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ver_out.stdout).trim(), "engram v9.9.9");

        // Part B: direct unwritable file fails preflight before any download request.
        fs::set_permissions(&sys_dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !fs::metadata(tmp.path()).map(|m| m.uid() == 0).unwrap_or(false) {
            let ro_dir = tmp.path().join("ro-engram");
            fs::create_dir_all(&ro_dir).unwrap();
            let ro_engram = ro_dir.join("engram");
            fs::write(&ro_engram, "#!/bin/sh\necho 'engram v1.0.0'\n").unwrap();
            fs::set_permissions(&ro_engram, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            ctx.engram_bin_override = Some(ro_engram);

            let (ro_base, ro_handle) = spawn_mock_http_server(1, move |_m, _p, _r| {
                let body = serde_json::json!({
                    "tag_name": "v9.9.9",
                    "assets": [
                        {"name": "checksums.txt", "browser_download_url": "http://127.0.0.1:1/never.txt"},
                        {"name": asset_name, "browser_download_url": "http://127.0.0.1:1/never.tar.gz"}
                    ]
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            });
            let fail_res = apply_engram_update_with_api_base(&ctx, false, &ro_base).unwrap();
            let reqs = ro_handle.join().unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(!fail_res.ok);
            assert!(!fail_res.rolled_back);
            assert!(fail_res.message.contains("ln -sfn \"$HOME/.local/bin/engram\""), "{}", fail_res.message);
        }
    }
}
