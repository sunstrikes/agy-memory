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
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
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
        (os, arch) => bail!("unsupported platform for prebuilt agy-memory update: {os}/{arch}"),
    }
}

pub fn engram_asset_os_arch() -> Result<(&'static str, &'static str)> {
    let os = match env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        other => bail!("unsupported OS for engram update: {other}"),
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => bail!("unsupported arch for engram update: {other}"),
    };
    Ok((os, arch))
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

fn api_base() -> String {
    env::var(ENV_UPDATE_API_BASE)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

fn curl_get_string(url: &str) -> Result<String> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: agy-memory-updater",
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .context("spawn curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("HTTP fetch failed for {url}: {stderr}");
    }
    String::from_utf8(output.stdout).context("invalid UTF-8 response")
}

fn curl_download(url: &str, dest: &Path) -> Result<()> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            "-H",
            "User-Agent: agy-memory-updater",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .context("spawn curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("download failed for {url}: {stderr}");
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ReleaseAsset {
    name: String,
    download_url: String,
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

fn fetch_latest_release_from(base: &str, repo_slug: &str, channel: &str) -> Result<ReleaseInfo> {
    if channel == "beta" {
        let url = format!("{base}/repos/{repo_slug}/releases?per_page=10");
        let raw = curl_get_string(&url)?;
        let list: Value = serde_json::from_str(&raw).context("parse GitHub releases JSON")?;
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
        let url = format!("{base}/repos/{repo_slug}/releases/latest");
        let raw = curl_get_string(&url)?;
        let obj: Value = serde_json::from_str(&raw).context("parse GitHub release JSON")?;
        parse_release(&obj).ok_or_else(|| anyhow!("no valid release found at {url}"))
    }
}

fn fetch_latest_release(repo_slug: &str, channel: &str) -> Result<ReleaseInfo> {
    fetch_latest_release_from(&api_base(), repo_slug, channel)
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
    let channel = resolve_channel(ctx, channel_override);
    let checked_at = now_rfc3339(ctx.now);
    let mut state = load_update_state(ctx);
    state.last_check_at = Some(checked_at.clone());

    let agy_info = match fetch_latest_release(&ctx.update_repo, &channel) {
        Ok(rel) => {
            let update_available = is_newer_version(current_version(), &rel.version);
            state.latest_version = Some(rel.version.clone());
            state.latest_tag = Some(rel.tag.clone());
            state.latest_release_url = rel.html_url.clone();
            state.latest_notes = rel.notes.clone();
            state.last_status = Some(if update_available { "update_available" } else { "up_to_date" }.to_string());
            state.last_error = None;
            ComponentUpdateInfo {
                current_version: Some(current_version().to_string()),
                latest_version: Some(rel.version),
                latest_tag: Some(rel.tag),
                update_available,
                release_url: rel.html_url,
                release_notes: rel.notes,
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
        match fetch_latest_release(DEFAULT_ENGRAM_REPO, "stable") {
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

fn target_self_bin() -> Result<PathBuf> {
    if let Ok(raw) = env::var(ENV_SELF_BIN)
        && !raw.trim().is_empty()
    {
        return Ok(PathBuf::from(raw.trim()));
    }
    env::current_exe().context("resolve current agy-memory executable path")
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
    if executable {
        let mut perms = fs::metadata(&tmp)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tmp, perms)?;
    }
    fs::rename(&tmp, dst).with_context(|| format!("rename {} -> {}", tmp.display(), dst.display()))?;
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

/// Install a verified extracted `agy-memory` tarball into `target_bin` and `plugin_dir`
/// with full backup and automatic rollback if the post-install smoke check fails.
pub fn install_agy_memory_from_tarball(
    tarball: &Path,
    expected_sha256: &str,
    target_bin: &Path,
    plugin_dir: Option<&Path>,
    smoke_args: &[&str],
) -> Result<String> {
    verify_file_sha256(tarball, expected_sha256)?;

    let stage = ScratchDir::new("agy-memory-stage")?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(stage.path())
        .status()
        .context("spawn tar")?;
    if !status.success() {
        bail!("tar extraction failed for {}", tarball.display());
    }

    let staged_bin = find_extracted_file(stage.path(), "bin/agy-memory", "agy-memory")
        .ok_or_else(|| anyhow!("release tarball missing bin/agy-memory"))?;
    let mut perms = fs::metadata(&staged_bin)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&staged_bin, perms)?;

    // Pre-install smoke check on staged binary.
    let pre = Command::new(&staged_bin).args(smoke_args).output().context("run staged binary smoke check")?;
    if !pre.status.success() {
        bail!(
            "staged binary smoke check failed: {}",
            String::from_utf8_lossy(&pre.stderr).trim()
        );
    }

    let backup_dir = ScratchDir::new("agy-memory-backup")?;
    let bin_backup = target_bin.is_file().then(|| {
        let b = backup_dir.path().join("agy-memory.bak");
        fs::copy(target_bin, &b).ok().map(|_| b)
    }).flatten();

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

    copy_file_atomic_exec(&staged_bin, target_bin, true)?;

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
        let post = Command::new(target_bin).args(smoke_args).output().context("run post-install smoke check")?;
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
                let _ = copy_file_atomic_exec(&bak, target_bin, true);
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
            Err(err)
        }
    }
}

pub fn apply_agy_memory_update(ctx: &Ctx, channel_override: Option<&str>, force: bool) -> Result<UpdateApplyResult> {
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
    let rel = fetch_latest_release(&ctx.update_repo, &channel)?;
    state.last_check_at = Some(now_rfc3339(ctx.now));
    state.latest_version = Some(rel.version.clone());
    state.latest_tag = Some(rel.tag.clone());
    state.latest_release_url = rel.html_url.clone();
    state.latest_notes = rel.notes.clone();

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
    curl_download(&sums_asset.download_url, &sums_path)?;
    curl_download(&tarball_asset.download_url, &tarball_path)?;
    let sums_text = fs::read_to_string(&sums_path)?;
    let sums = parse_sha256sums(&sums_text);
    let expected_sha = sums
        .get(asset_name)
        .ok_or_else(|| anyhow!("SHA256SUMS.txt missing entry for `{asset_name}`"))?;

    let target_bin = target_self_bin()?;
    let plugin_dir = target_plugin_dir(ctx);
    let pdir_opt = plugin_dir.is_dir().then_some(plugin_dir.as_path());

    match install_agy_memory_from_tarball(&tarball_path, expected_sha, &target_bin, pdir_opt, &["--version"]) {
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
        Err(err) => {
            let msg = format!("{err:#}");
            state.last_status = Some("update_failed".into());
            state.last_error = Some(msg.clone());
            let _ = save_update_state(ctx, &state);
            Ok(UpdateApplyResult {
                ok: false,
                target: "agy_memory".into(),
                updated: false,
                previous_version: Some(current_version().into()),
                installed_version: Some(current_version().into()),
                tag: Some(rel.tag),
                rolled_back: true,
                message: format!("更新失败并已自动回滚：{msg}"),
            })
        }
    }
}

pub fn apply_engram_update(ctx: &Ctx, force: bool) -> Result<UpdateApplyResult> {
    apply_engram_update_with_api_base(ctx, force, &api_base())
}

fn apply_engram_update_with_api_base(ctx: &Ctx, force: bool, base: &str) -> Result<UpdateApplyResult> {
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
    let rel = fetch_latest_release_from(base, DEFAULT_ENGRAM_REPO, "stable")?;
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

    let (os, arch) = engram_asset_os_arch()?;
    let suffix = format!("{os}_{arch}.tar.gz");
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
    curl_download(&sums_asset.download_url, &sums_path)?;
    curl_download(&tarball_asset.download_url, &tarball_path)?;
    let sums = parse_sha256sums(&fs::read_to_string(&sums_path)?);
    let expected = sums
        .get(&tarball_asset.name)
        .ok_or_else(|| anyhow!("checksums.txt missing entry for `{}`", tarball_asset.name))?;
    verify_file_sha256(&tarball_path, expected)?;

    let stage = ScratchDir::new("engram-stage")?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&tarball_path)
        .arg("-C")
        .arg(stage.path())
        .status()
        .context("spawn tar")?;
    if !status.success() {
        bail!("failed extracting {}", tarball_path.display());
    }
    let staged_bin = find_extracted_file(stage.path(), "engram", "engram")
        .ok_or_else(|| anyhow!("engram archive missing `engram` binary"))?;
    let mut perms = fs::metadata(&staged_bin)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&staged_bin, perms)?;

    let pre = Command::new(&staged_bin)
        .arg("version")
        .env("ENGRAM_NO_UPDATE_CHECK", "1")
        .output()
        .context("verify staged engram version")?;
    if !pre.status.success() {
        bail!("staged engram smoke check failed");
    }

    let target_bin = ctx
        .engram_bin()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ENGRAM_BIN));
    let backup_dir = ScratchDir::new("engram-backup")?;
    let backup = target_bin.is_file().then(|| {
        let b = backup_dir.path().join("engram.bak");
        fs::copy(&target_bin, &b).ok().map(|_| b)
    }).flatten();

    copy_file_atomic_exec(&staged_bin, &target_bin, true)?;
    let post = Command::new(&target_bin)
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
}
