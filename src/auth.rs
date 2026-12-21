use crate::backend::Backend;
use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

const CLAUDE_SETTINGS_EXTRA_ENV_ALLOWLIST: &[&str] = &[
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "API_TIMEOUT_MS",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    /// Priority low-latency tier (mapped to OpenAI priority)
    Fast,
    /// Standard provider tier
    Default,
    /// Lower-cost flex tier
    Flex,
}

impl ServiceTier {
    pub fn as_cli_str(self) -> &'static str {
        match self {
            ServiceTier::Fast => "fast",
            ServiceTier::Default => "default",
            ServiceTier::Flex => "flex",
        }
    }

    /// Maps CLI service tier to the OpenAI Responses API service_tier field.
    pub fn as_openai_api_str(self) -> &'static str {
        match self {
            ServiceTier::Fast => "priority",
            ServiceTier::Default => "default",
            ServiceTier::Flex => "flex",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ResolvedAuth {
    Openai {
        api_key: String,
        auth_account_id: String,
        base_url: String,
    },
    Claude {
        claude_executable: PathBuf,
        api_key: Option<String>,
        auth_token: Option<String>,
        base_url: Option<String>,
        provider_env: BTreeMap<String, String>,
        auth_source: String,
    },
}

impl ResolvedAuth {
    pub fn backend(&self) -> Backend {
        match self {
            ResolvedAuth::Openai { .. } => Backend::Openai,
            ResolvedAuth::Claude { .. } => Backend::Claude,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CodexAuthFile {
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    tokens: Option<CodexTokens>,
}

#[derive(Debug, Deserialize)]
struct CodexTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ClaudeUserSettings {
    #[serde(default)]
    env: BTreeMap<String, String>,
}

pub fn resolve_auth(
    backend: Backend,
    base_url_override: Option<&str>,
    claude_bin_override: Option<&str>,
) -> Result<ResolvedAuth> {
    match backend {
        Backend::Openai => resolve_openai_auth(base_url_override),
        Backend::Claude => resolve_claude_auth(base_url_override, claude_bin_override),
    }
}

pub fn resolve_openai_auth(base_url_override: Option<&str>) -> Result<ResolvedAuth> {
    let custom_non_codex = base_url_override
        .is_some_and(|u| !u.starts_with("https://chatgpt.com"));

    if let Some(auth_path) = codex_auth_path()
        && auth_path.exists()
    {
        let raw = std::fs::read_to_string(&auth_path)
            .with_context(|| format!("read {}", auth_path.display()))?;
        let parsed: CodexAuthFile = serde_json::from_str(&raw)
            .with_context(|| format!("parse {}", auth_path.display()))?;
        if !custom_non_codex
            && let Some(tokens) = parsed.tokens
            && let Some(access_token) = tokens.access_token.filter(|s| !s.trim().is_empty())
        {
            return Ok(ResolvedAuth::Openai {
                api_key: access_token,
                auth_account_id: tokens.account_id.unwrap_or_default(),
                base_url: base_url_override
                    .map(str::to_string)
                    .unwrap_or_else(|| DEFAULT_CHATGPT_BASE_URL.to_string()),
            });
        }
        if let Some(key) = parsed.openai_api_key.filter(|s| !s.trim().is_empty()) {
            return Ok(ResolvedAuth::Openai {
                api_key: key,
                auth_account_id: String::new(),
                base_url: base_url_override
                    .map(str::to_string)
                    .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string()),
            });
        }
    }

    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.trim().is_empty()
    {
        let env_base = std::env::var("OPENAI_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        return Ok(ResolvedAuth::Openai {
            api_key: key,
            auth_account_id: String::new(),
            base_url: base_url_override
                .map(str::to_string)
                .or(env_base)
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string()),
        });
    }

    bail!("missing ~/.codex/auth.json tokens and OPENAI_API_KEY")
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn absolutize_preserve_symlinks(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()
        .context("resolve current directory for claude executable path")?
        .join(path))
}

pub fn resolve_claude_executable(claude_bin_override: Option<&str>) -> Result<PathBuf> {
    if let Some(explicit) = claude_bin_override.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        if is_executable_file(&p) {
            return absolutize_preserve_symlinks(&p);
        }
        bail!(
            "--claude-bin path '{}' does not exist or is not executable",
            p.display()
        );
    }

    if let Ok(env_bin) = std::env::var("CLAUDE_CODE_EXECUTABLE")
        && !env_bin.trim().is_empty()
    {
        let p = PathBuf::from(env_bin.trim());
        if is_executable_file(&p) {
            return absolutize_preserve_symlinks(&p);
        }
        bail!(
            "CLAUDE_CODE_EXECUTABLE path '{}' does not exist or is not executable",
            p.display()
        );
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        let bin_name = if cfg!(windows) { "claude.exe" } else { "claude" };
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return absolutize_preserve_symlinks(&candidate);
            }
        }
    }

    bail!(
        "claude CLI executable not found on PATH (pass --claude-bin, set CLAUDE_CODE_EXECUTABLE, or install Claude Code)"
    )
}

pub fn resolve_claude_auth(
    base_url_override: Option<&str>,
    claude_bin_override: Option<&str>,
) -> Result<ResolvedAuth> {
    let claude_executable = resolve_claude_executable(claude_bin_override)?;
    detect_claude_auth_for_executable(claude_executable, base_url_override)
}

fn read_claude_user_settings_env() -> BTreeMap<String, String> {
    let Some(path) = claude_settings_path() else {
        return BTreeMap::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<ClaudeUserSettings>(&raw)
        .map(|s| s.env)
        .unwrap_or_default()
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn detect_claude_auth_for_executable(
    claude_executable: PathBuf,
    base_url_override: Option<&str>,
) -> Result<ResolvedAuth> {
    let settings_env = read_claude_user_settings_env();

    let mut provider_env = BTreeMap::new();
    for key in CLAUDE_SETTINGS_EXTRA_ENV_ALLOWLIST {
        if non_empty_env(key).is_none()
            && let Some(val) = settings_env.get(*key).map(|s| s.trim()).filter(|s| !s.is_empty())
        {
            provider_env.insert((*key).to_string(), val.to_string());
        }
    }

    let base_url = base_url_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| non_empty_env("ANTHROPIC_BASE_URL"))
        .or_else(|| {
            settings_env
                .get("ANTHROPIC_BASE_URL")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    if let Some(key) = non_empty_env("ANTHROPIC_API_KEY") {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: Some(key),
            auth_token: None,
            base_url,
            provider_env,
            auth_source: "ANTHROPIC_API_KEY".to_string(),
        });
    }

    if let Some(token) = non_empty_env("ANTHROPIC_AUTH_TOKEN") {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: None,
            auth_token: Some(token),
            base_url,
            provider_env,
            auth_source: "ANTHROPIC_AUTH_TOKEN".to_string(),
        });
    }

    let cloud_provider = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"]
        .iter()
        .any(|var| {
            std::env::var(var).ok().as_deref() == Some("1")
                || provider_env.get(*var).map(String::as_str) == Some("1")
        });
    if cloud_provider {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: None,
            auth_token: None,
            base_url,
            provider_env,
            auth_source: "cloud_provider".to_string(),
        });
    }

    if let Some(key) = settings_env
        .get("ANTHROPIC_API_KEY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: Some(key),
            auth_token: None,
            base_url,
            provider_env,
            auth_source: "claude_settings".to_string(),
        });
    }

    if let Some(token) = settings_env
        .get("ANTHROPIC_AUTH_TOKEN")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: None,
            auth_token: Some(token),
            base_url,
            provider_env,
            auth_source: "claude_settings".to_string(),
        });
    }

    check_claude_oauth_status(&claude_executable)?;
    Ok(ResolvedAuth::Claude {
        claude_executable,
        api_key: None,
        auth_token: None,
        base_url,
        provider_env,
        auth_source: "claude_oauth".to_string(),
    })
}

fn check_claude_oauth_status(claude_executable: &Path) -> Result<()> {
    let mut child = Command::new(claude_executable)
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {} auth status", claude_executable.display()))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = std::io::Read::read_to_string(pipe, &mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = std::io::Read::read_to_string(pipe, &mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    bail!(
                        "timed out waiting for 'claude auth status'. Run 'claude auth login' or export ANTHROPIC_API_KEY"
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(e).context("wait for claude auth status");
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    if !status.success() {
        bail!(
            "Claude CLI is not authenticated (claude auth status exited with {}: {}). Run 'claude auth login' or export ANTHROPIC_API_KEY",
            status,
            stderr.trim()
        );
    }

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stdout)
        && parsed.get("loggedIn").and_then(serde_json::Value::as_bool) != Some(true)
    {
        bail!(
            "Claude CLI is not logged in. Run 'claude auth login' or export ANTHROPIC_API_KEY"
        );
    }

    Ok(())
}

pub(crate) fn codex_config_dir() -> Option<PathBuf> {
    codex_config_dir_from(
        std::env::var_os("CODEX_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub(crate) fn codex_config_path() -> Option<PathBuf> {
    codex_config_dir().map(|d| d.join("config.toml"))
}

fn codex_auth_path() -> Option<PathBuf> {
    codex_config_dir().map(|d| d.join("auth.json"))
}

pub(crate) fn claude_config_dir() -> Option<PathBuf> {
    claude_config_dir_from(
        std::env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

pub(crate) fn claude_settings_path() -> Option<PathBuf> {
    claude_config_dir().map(|d| d.join("settings.json"))
}

fn non_empty_os_dir(dir: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    dir.filter(|d| !d.is_empty() && d.to_str().is_none_or(|s| !s.trim().is_empty()))
        .map(PathBuf::from)
}

fn codex_config_dir_from(
    codex_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = non_empty_os_dir(codex_home) {
        return Some(dir);
    }
    non_empty_os_dir(home).map(|h| h.join(".codex"))
}

fn claude_config_dir_from(
    claude_config_dir: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = non_empty_os_dir(claude_config_dir) {
        return Some(dir);
    }
    non_empty_os_dir(home).map(|h| h.join(".claude"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn test_absolutize_preserve_symlinks_resolves_relative_paths() {
        let rel = Path::new("./bin/claude");
        let abs = absolutize_preserve_symlinks(rel).unwrap();
        assert!(abs.is_absolute());
        assert!(abs.ends_with("bin/claude"));

        let already = Path::new("/usr/local/bin/claude");
        assert_eq!(absolutize_preserve_symlinks(already).unwrap(), already);
    }

    #[test]
    fn test_harness_config_dir_resolution() {
        let home = Some(OsStr::new("/home/alice"));
        assert_eq!(
            codex_config_dir_from(Some(OsStr::new("/custom/codex")), home),
            Some(PathBuf::from("/custom/codex"))
        );
        assert_eq!(
            codex_config_dir_from(Some(OsStr::new("")), home),
            Some(PathBuf::from("/home/alice/.codex"))
        );
        assert_eq!(
            codex_config_dir_from(Some(OsStr::new("   ")), home),
            Some(PathBuf::from("/home/alice/.codex"))
        );
        assert_eq!(
            codex_config_dir_from(None, home),
            Some(PathBuf::from("/home/alice/.codex"))
        );
        assert_eq!(codex_config_dir_from(None, None), None);

        assert_eq!(
            claude_config_dir_from(Some(OsStr::new("/custom/claude")), home),
            Some(PathBuf::from("/custom/claude"))
        );
        assert_eq!(
            claude_config_dir_from(Some(OsStr::new("")), home),
            Some(PathBuf::from("/home/alice/.claude"))
        );
        assert_eq!(
            claude_config_dir_from(None, home),
            Some(PathBuf::from("/home/alice/.claude"))
        );
        assert_eq!(claude_config_dir_from(None, None), None);
    }
}
