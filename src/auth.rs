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

    // Only non-credential routing inputs belong in the checkpoint key.
    // Claude aliases and cloud selection can come from both a profile
    // and the inherited environment of the sidecar.
    pub fn checkpoint_provider(&self) -> String {
        match self {
            Self::Openai { base_url, .. } => format!("openai:{base_url}"),
            Self::Claude {
                claude_executable,
                base_url,
                provider_env,
                ..
            } => {
                let mut routing = provider_env.clone();
                for &key in CLAUDE_SETTINGS_EXTRA_ENV_ALLOWLIST {
                    // buildClaudeQueryOptions fills only missing or empty values.
                    if let Ok(value) = std::env::var(key)
                        && !value.is_empty()
                    {
                        routing.insert(key.to_owned(), value);
                    }
                }
                format!("claude:{claude_executable:?}:{base_url:?}:{routing:?}")
            }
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
    model: Option<String>,
    #[serde(default, rename = "effortLevel")]
    effort_level: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct CodexProfileConfig {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    model_reasoning_effort: Option<String>,
    #[serde(default)]
    service_tier: Option<ServiceTier>,
    #[serde(default)]
    model_provider: Option<String>,
    #[serde(default)]
    model_providers: BTreeMap<String, CodexModelProvider>,
}

#[derive(Debug, Default, Deserialize)]
struct CodexModelProvider {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    experimental_bearer_token: Option<String>,
    #[serde(default)]
    env_key: Option<String>,
    #[serde(default)]
    auth: Option<CodexProviderAuth>,
    #[serde(default)]
    requires_openai_auth: bool,
}

#[derive(Debug, Deserialize)]
struct CodexProviderAuth {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessProfileDefaults {
    pub model: Option<String>,
    pub thinking_effort: Option<String>,
    pub service_tier: Option<ServiceTier>,
    pub uses_custom_provider: bool,
}

pub fn validate_profile_name(profile: &str) -> Result<&str> {
    if profile.is_empty()
        || profile == "."
        || profile == ".."
        || profile.starts_with('-')
        || profile.contains('/')
        || profile.contains('\\')
        || profile.chars().any(char::is_whitespace)
    {
        bail!("invalid profile name '{profile}'");
    }
    Ok(profile)
}

fn trim_non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn read_codex_profile_file(path: &Path, profile: &str) -> Result<CodexProfileConfig> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "unknown openai profile '{}' (expected {})",
            profile,
            path.display()
        )
    })?;
    toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

fn read_claude_profile_file(path: &Path, profile: &str) -> Result<ClaudeUserSettings> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "unknown claude profile '{}' (expected {})",
            profile,
            path.display()
        )
    })?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

pub fn load_harness_profile_defaults(
    backend: Backend,
    profile: &str,
) -> Result<HarnessProfileDefaults> {
    let profile = validate_profile_name(profile)?;
    match backend {
        Backend::Openai => {
            let path = codex_profile_config_path(profile)?;
            load_codex_profile_defaults_from(&path, profile)
        }
        Backend::Claude => {
            let path = claude_profile_settings_path(profile)?;
            load_claude_profile_defaults_from(&path, profile)
        }
    }
}

fn load_codex_profile_defaults_from(path: &Path, profile: &str) -> Result<HarnessProfileDefaults> {
    let parsed = read_codex_profile_file(path, profile)?;
    let uses_custom_provider = parsed
        .model_provider
        .as_deref()
        .map(str::trim)
        .is_some_and(|p| !p.is_empty() && p != "openai");
    Ok(HarnessProfileDefaults {
        model: trim_non_empty(parsed.model.as_deref()),
        thinking_effort: trim_non_empty(parsed.model_reasoning_effort.as_deref()),
        service_tier: parsed.service_tier,
        uses_custom_provider,
    })
}

fn load_claude_profile_defaults_from(path: &Path, profile: &str) -> Result<HarnessProfileDefaults> {
    let parsed = read_claude_profile_file(path, profile)?;
    let model = trim_non_empty(parsed.model.as_deref())
        .or_else(|| trim_non_empty(parsed.env.get("ANTHROPIC_MODEL").map(String::as_str)));
    let thinking_effort = trim_non_empty(parsed.effort_level.as_deref());
    let uses_custom_provider = parsed
        .env
        .get("ANTHROPIC_BASE_URL")
        .is_some_and(|s| !s.trim().is_empty());
    Ok(HarnessProfileDefaults {
        model,
        thinking_effort,
        service_tier: None,
        uses_custom_provider,
    })
}

fn run_provider_auth_command(
    auth: &CodexProviderAuth,
    profile: &str,
    provider: &str,
) -> Result<String> {
    let timeout = Duration::from_millis(auth.timeout_ms.unwrap_or(15_000).max(100));
    let mut child = Command::new(&auth.command)
        .args(&auth.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "spawn auth command '{}' for profile '{}' provider '{}'",
                auth.command, profile, provider
            )
        })?;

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

    let deadline = Instant::now() + timeout;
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
                        "auth command '{}' timed out after {}ms for profile '{}' provider '{}'",
                        auth.command,
                        timeout.as_millis(),
                        profile,
                        provider
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(e).context("wait for provider auth command");
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "auth command '{}' exited with {} for profile '{}' provider '{}': {}",
            auth.command,
            status,
            profile,
            provider,
            stderr.trim()
        );
    }
    let token = stdout.trim().to_string();
    if token.is_empty() {
        bail!(
            "auth command '{}' returned empty token for profile '{}' provider '{}'",
            auth.command,
            profile,
            provider
        );
    }
    Ok(token)
}

pub fn resolve_auth(
    backend: Backend,
    base_url_override: Option<&str>,
    claude_bin_override: Option<&str>,
    profile: Option<&str>,
) -> Result<ResolvedAuth> {
    match backend {
        Backend::Openai => resolve_openai_auth_with_profile(base_url_override, profile),
        Backend::Claude => {
            resolve_claude_auth_with_profile(base_url_override, claude_bin_override, profile)
        }
    }
}

pub fn resolve_openai_auth_with_profile(
    base_url_override: Option<&str>,
    profile: Option<&str>,
) -> Result<ResolvedAuth> {
    let Some(profile) = profile else {
        return resolve_openai_auth(base_url_override);
    };
    let profile = validate_profile_name(profile)?;
    let path = codex_profile_config_path(profile)?;
    resolve_openai_auth_from_profile_path(&path, profile, base_url_override)
}

fn resolve_openai_auth_from_profile_path(
    path: &Path,
    profile: &str,
    base_url_override: Option<&str>,
) -> Result<ResolvedAuth> {
    let parsed = read_codex_profile_file(path, profile)?;
    let Some(provider_name) =
        trim_non_empty(parsed.model_provider.as_deref()).filter(|p| p != "openai")
    else {
        return resolve_openai_auth(base_url_override);
    };

    let provider = parsed.model_providers.get(&provider_name).ok_or_else(|| {
        anyhow::anyhow!(
            "openai profile '{}' selects model_provider '{}', but [model_providers.{}] is missing in {}",
            profile,
            provider_name,
            provider_name,
            path.display()
        )
    })?;

    let base_url = trim_non_empty(base_url_override)
        .or_else(|| trim_non_empty(provider.base_url.as_deref()))
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string());

    if let Some(token) = trim_non_empty(provider.experimental_bearer_token.as_deref()) {
        return Ok(ResolvedAuth::Openai {
            api_key: token,
            auth_account_id: String::new(),
            base_url,
        });
    }

    if let Some(auth_cmd) = &provider.auth {
        let token = run_provider_auth_command(auth_cmd, profile, &provider_name)?;
        return Ok(ResolvedAuth::Openai {
            api_key: token,
            auth_account_id: String::new(),
            base_url,
        });
    }

    if let Some(env_key) = trim_non_empty(provider.env_key.as_deref()) {
        if let Some(token) = non_empty_env(&env_key) {
            return Ok(ResolvedAuth::Openai {
                api_key: token,
                auth_account_id: String::new(),
                base_url,
            });
        }
        bail!(
            "openai profile '{}' provider '{}' requires env var '{}'",
            profile,
            provider_name,
            env_key
        );
    }

    if provider.requires_openai_auth {
        return resolve_openai_auth(Some(&base_url));
    }

    bail!(
        "openai profile '{}' provider '{}' has no credentials (set experimental_bearer_token, auth.command, or env_key in {})",
        profile,
        provider_name,
        path.display()
    )
}

pub fn resolve_openai_auth(base_url_override: Option<&str>) -> Result<ResolvedAuth> {
    let custom_non_codex = base_url_override.is_some_and(|u| !u.starts_with("https://chatgpt.com"));

    if let Some(auth_path) = codex_auth_path()
        && auth_path.exists()
    {
        let raw = std::fs::read_to_string(&auth_path)
            .with_context(|| format!("read {}", auth_path.display()))?;
        let parsed: CodexAuthFile =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", auth_path.display()))?;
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
        let bin_name = if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        };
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

pub fn resolve_claude_auth_with_profile(
    base_url_override: Option<&str>,
    claude_bin_override: Option<&str>,
    profile: Option<&str>,
) -> Result<ResolvedAuth> {
    let claude_executable = resolve_claude_executable(claude_bin_override)?;
    detect_claude_auth_for_executable(claude_executable, base_url_override, profile)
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
    profile: Option<&str>,
) -> Result<ResolvedAuth> {
    let (settings_env, profile_name) = match profile {
        Some(name) => {
            let name = validate_profile_name(name)?;
            let path = claude_profile_settings_path(name)?;
            let parsed = read_claude_profile_file(&path, name)?;
            (parsed.env, Some(name))
        }
        None => (read_claude_user_settings_env(), None),
    };
    detect_claude_auth_with_settings(
        claude_executable,
        base_url_override,
        &settings_env,
        profile_name,
    )
}

fn detect_claude_auth_with_settings(
    claude_executable: PathBuf,
    base_url_override: Option<&str>,
    settings_env: &BTreeMap<String, String>,
    profile_name: Option<&str>,
) -> Result<ResolvedAuth> {
    let mut provider_env = BTreeMap::new();
    for key in CLAUDE_SETTINGS_EXTRA_ENV_ALLOWLIST {
        if let Some(val) = settings_env
            .get(*key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            && (profile_name.is_some() || non_empty_env(key).is_none())
        {
            provider_env.insert((*key).to_string(), val.to_string());
        }
    }

    let settings_base_url = settings_env
        .get("ANTHROPIC_BASE_URL")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = if profile_name.is_some() {
        trim_non_empty(base_url_override)
            .or(settings_base_url)
            .or_else(|| non_empty_env("ANTHROPIC_BASE_URL"))
    } else {
        trim_non_empty(base_url_override)
            .or_else(|| non_empty_env("ANTHROPIC_BASE_URL"))
            .or(settings_base_url)
    };

    // Explicit profile credentials take precedence over ambient environment variables.
    if let Some(name) = profile_name {
        if let Some(key) = trim_non_empty(settings_env.get("ANTHROPIC_API_KEY").map(String::as_str))
        {
            return Ok(ResolvedAuth::Claude {
                claude_executable,
                api_key: Some(key),
                auth_token: None,
                base_url,
                provider_env,
                auth_source: format!("claude_profile:{name}"),
            });
        }
        if let Some(token) =
            trim_non_empty(settings_env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str))
        {
            return Ok(ResolvedAuth::Claude {
                claude_executable,
                api_key: None,
                auth_token: Some(token),
                base_url,
                provider_env,
                auth_source: format!("claude_profile:{name}"),
            });
        }
    }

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

    let cloud_provider = [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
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

    if let Some(key) = trim_non_empty(settings_env.get("ANTHROPIC_API_KEY").map(String::as_str)) {
        return Ok(ResolvedAuth::Claude {
            claude_executable,
            api_key: Some(key),
            auth_token: None,
            base_url,
            provider_env,
            auth_source: "claude_settings".to_string(),
        });
    }

    if let Some(token) =
        trim_non_empty(settings_env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str))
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
        bail!("Claude CLI is not logged in. Run 'claude auth login' or export ANTHROPIC_API_KEY");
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

pub(crate) fn codex_profile_config_path(profile: &str) -> Result<PathBuf> {
    let dir = codex_config_dir().ok_or_else(|| {
        anyhow::anyhow!("cannot locate Codex config directory (CODEX_HOME and HOME unset)")
    })?;
    Ok(dir.join(format!("{profile}.config.toml")))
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

pub(crate) fn claude_profile_settings_path(profile: &str) -> Result<PathBuf> {
    let dir = claude_config_dir().ok_or_else(|| {
        anyhow::anyhow!("cannot locate Claude config directory (CLAUDE_CONFIG_DIR and HOME unset)")
    })?;
    Ok(dir.join(format!("{profile}.settings.json")))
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

    #[test]
    fn test_validate_profile_name() {
        for valid in ["gemini-web", "packyapi", "rightcode-ds", "work_2"] {
            assert_eq!(validate_profile_name(valid).unwrap(), valid);
        }
        for invalid in ["", ".", "..", "../evil", "a/b", "a\\b", "-flag", "bad name"] {
            assert!(
                validate_profile_name(invalid).is_err(),
                "should reject {invalid:?}"
            );
        }
    }

    #[test]
    fn test_codex_profile_defaults_and_auth_resolution() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kantei-profile-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let bearer_path = dir.join("gemini-web.config.toml");
        std::fs::write(
            &bearer_path,
            r#"
model_provider = "gemini-web"
model = "gemini-4-neon-task"
model_reasoning_effort = "high"

[model_providers.gemini-web]
name = "gemini-web"
base_url = "http://127.0.0.1:8007/v1"
wire_api = "responses"
requires_openai_auth = false
experimental_bearer_token = "tok-bearer-123"
"#,
        )
        .unwrap();

        let defaults = load_codex_profile_defaults_from(&bearer_path, "gemini-web").unwrap();
        assert_eq!(defaults.model.as_deref(), Some("gemini-4-neon-task"));
        assert_eq!(defaults.thinking_effort.as_deref(), Some("high"));
        assert_eq!(defaults.service_tier, None);
        assert!(defaults.uses_custom_provider);

        let auth = resolve_openai_auth_from_profile_path(&bearer_path, "gemini-web", None).unwrap();
        match auth {
            ResolvedAuth::Openai {
                api_key,
                auth_account_id,
                base_url,
            } => {
                assert_eq!(api_key, "tok-bearer-123");
                assert!(auth_account_id.is_empty());
                assert_eq!(base_url, "http://127.0.0.1:8007/v1");
            }
            _ => panic!("expected openai auth"),
        }

        // Explicit --base-url overrides profile base_url
        let overridden = resolve_openai_auth_from_profile_path(
            &bearer_path,
            "gemini-web",
            Some("http://override.local/v1"),
        )
        .unwrap();
        match overridden {
            ResolvedAuth::Openai { base_url, .. } => {
                assert_eq!(base_url, "http://override.local/v1");
            }
            _ => panic!("expected openai auth"),
        }

        // Command-backed auth
        #[cfg(unix)]
        {
            let cmd_path = dir.join("cmd.config.toml");
            std::fs::write(
                &cmd_path,
                r#"
model_provider = "cmdprov"
[model_providers.cmdprov]
base_url = "https://gateway.example/v1"
requires_openai_auth = false
auth = { command = "/bin/sh", args = ["-c", "printf '  cmd-secret-token\n'"], timeout_ms = 5000 }
"#,
            )
            .unwrap();
            let auth = resolve_openai_auth_from_profile_path(&cmd_path, "cmd", None).unwrap();
            match auth {
                ResolvedAuth::Openai {
                    api_key, base_url, ..
                } => {
                    assert_eq!(api_key, "cmd-secret-token");
                    assert_eq!(base_url, "https://gateway.example/v1");
                }
                _ => panic!("expected openai auth"),
            }
        }

        // Missing provider table fails clearly
        let broken_path = dir.join("broken.config.toml");
        std::fs::write(&broken_path, "model_provider = \"missing\"\n").unwrap();
        assert!(resolve_openai_auth_from_profile_path(&broken_path, "broken", None).is_err());

        // Missing file fails clearly
        assert!(load_codex_profile_defaults_from(&dir.join("nope.config.toml"), "nope").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_claude_profile_defaults_and_auth_resolution() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kantei-claude-profile-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("gemini-web.settings.json");
        std::fs::write(
            &path,
            r#"{
  "effortLevel": "high",
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8007",
    "ANTHROPIC_AUTH_TOKEN": "gemini-web2api",
    "ANTHROPIC_MODEL": "gemini-4-neon-task",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "gemini-auto",
    "API_TIMEOUT_MS": "3000000"
  }
}"#,
        )
        .unwrap();

        let defaults = load_claude_profile_defaults_from(&path, "gemini-web").unwrap();
        assert_eq!(defaults.model.as_deref(), Some("gemini-4-neon-task"));
        assert_eq!(defaults.thinking_effort.as_deref(), Some("high"));
        assert!(defaults.uses_custom_provider);

        let parsed = read_claude_profile_file(&path, "gemini-web").unwrap();
        let auth = detect_claude_auth_with_settings(
            PathBuf::from("/usr/bin/claude"),
            None,
            &parsed.env,
            Some("gemini-web"),
        )
        .unwrap();
        match auth {
            ResolvedAuth::Claude {
                api_key,
                auth_token,
                base_url,
                provider_env,
                auth_source,
                ..
            } => {
                assert_eq!(api_key, None);
                assert_eq!(auth_token.as_deref(), Some("gemini-web2api"));
                assert_eq!(base_url.as_deref(), Some("http://127.0.0.1:8007"));
                assert_eq!(
                    provider_env
                        .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
                        .map(String::as_str),
                    Some("gemini-auto")
                );
                assert_eq!(
                    provider_env.get("API_TIMEOUT_MS").map(String::as_str),
                    Some("3000000")
                );
                assert_eq!(auth_source, "claude_profile:gemini-web");
            }
            _ => panic!("expected claude auth"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
