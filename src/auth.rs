use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::PathBuf;

pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_MODEL: &str = "gpt-6.1-terra";
pub const DEFAULT_THINKING_EFFORT: &str = "xhigh";
pub const FALLBACK_THINKING_EFFORT: &str = "medium";

/// Returns the default reasoning effort for a model when --thinking-effort is omitted.
/// Terra and newer GPT-5.2+/GPT-6 models support xhigh; older models like gpt-5 default to medium.
pub fn default_effort_for_model(model: &str) -> &'static str {
    let m = model.trim().to_ascii_lowercase();
    if m == DEFAULT_MODEL
        || m.contains("terra")
        || m.starts_with("gpt-6")
        || m.starts_with("gpt-5.2")
        || m.starts_with("gpt-5.3")
        || m.starts_with("gpt-5.4")
    {
        DEFAULT_THINKING_EFFORT
    } else {
        FALLBACK_THINKING_EFFORT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTier {
    Fast,
    Default,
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
pub struct ResolvedAuth {
    pub api_key: String,
    pub auth_account_id: String,
    pub base_url: String,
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

pub fn resolve_auth(base_url_override: Option<&str>) -> Result<ResolvedAuth> {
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
            return Ok(ResolvedAuth {
                api_key: access_token,
                auth_account_id: tokens.account_id.unwrap_or_default(),
                base_url: base_url_override
                    .map(str::to_string)
                    .unwrap_or_else(|| DEFAULT_CHATGPT_BASE_URL.to_string()),
            });
        }
        if let Some(key) = parsed.openai_api_key.filter(|s| !s.trim().is_empty()) {
            return Ok(ResolvedAuth {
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
        let env_base = std::env::var("OPENAI_BASE_URL").ok().filter(|s| !s.trim().is_empty());
        return Ok(ResolvedAuth {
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

fn codex_auth_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex").join("auth.json"))
}
