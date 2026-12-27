use crate::auth::{self, ServiceTier};
use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::Deserialize;
use std::path::Path;

pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const OPENAI_DEFAULT_THINKING_EFFORT: &str = "medium";
pub const OPENAI_ALLOWED_THINKING_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

pub const CLAUDE_DEFAULT_MODEL: &str = "opus";
pub const CLAUDE_DEFAULT_THINKING_EFFORT: &str = "high";
pub const CLAUDE_ALLOWED_THINKING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// OpenAI Agents SDK (defaults to ${CODEX_HOME:-~/.codex}/config.toml .model or gpt-6.3-astra, medium effort, fast tier)
    Openai,
    /// Anthropic Claude Agent SDK (defaults to ${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json .model or opus, high effort, default tier)
    Claude,
}

#[derive(Debug, Deserialize)]
struct HarnessModelConfig {
    model: Option<String>,
}

fn read_codex_default_model(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: HarnessModelConfig = toml::from_str(&raw).ok()?;
    parsed
        .model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

fn read_claude_default_model(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: HarnessModelConfig = serde_json::from_str(&raw).ok()?;
    parsed
        .model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Openai => "openai",
            Backend::Claude => "claude",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Backend::Openai => OPENAI_DEFAULT_MODEL,
            Backend::Claude => CLAUDE_DEFAULT_MODEL,
        }
    }

    /// Reads the default model from the corresponding CLI harness config
    /// (`${CODEX_HOME:-~/.codex}/config.toml` `.model` for OpenAI,
    /// `${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json` `.model` for Claude).
    pub fn harness_default_model(self) -> Option<String> {
        match self {
            Backend::Openai => auth::codex_config_path()
                .as_deref()
                .and_then(read_codex_default_model),
            Backend::Claude => auth::claude_settings_path()
                .as_deref()
                .and_then(read_claude_default_model),
        }
    }

    /// Returns the harness-configured default model, falling back to the built-in default.
    pub fn resolved_default_model(self) -> String {
        self.harness_default_model()
            .unwrap_or_else(|| self.default_model().to_string())
    }

    /// Returns the default reasoning effort for a model when --thinking-effort is omitted.
    /// On OpenAI, defaults to medium; on Claude, defaults to high.
    pub fn default_effort_for_model(self, _model: &str) -> &'static str {
        match self {
            Backend::Openai => OPENAI_DEFAULT_THINKING_EFFORT,
            Backend::Claude => CLAUDE_DEFAULT_THINKING_EFFORT,
        }
    }

    pub fn allowed_thinking_efforts(self) -> &'static [&'static str] {
        match self {
            Backend::Openai => OPENAI_ALLOWED_THINKING_EFFORTS,
            Backend::Claude => CLAUDE_ALLOWED_THINKING_EFFORTS,
        }
    }

    pub fn validate_thinking_effort(self, effort: &str) -> Result<String> {
        let normalized = effort.trim().to_ascii_lowercase();
        let allowed = self.allowed_thinking_efforts();
        if allowed.contains(&normalized.as_str()) {
            Ok(normalized)
        } else {
            bail!(
                "unsupported --thinking-effort '{}' for backend '{}' (supported: {})",
                effort,
                self.as_str(),
                allowed.join(", ")
            )
        }
    }

    pub fn default_service_tier(self) -> ServiceTier {
        match self {
            Backend::Openai => ServiceTier::Fast,
            Backend::Claude => ServiceTier::Default,
        }
    }

    pub fn validate_service_tier(self, tier: ServiceTier) -> Result<ServiceTier> {
        if self == Backend::Claude && tier == ServiceTier::Flex {
            bail!(
                "unsupported --service-tier 'flex' for backend 'claude' (supported: default, fast)"
            );
        }
        Ok(tier)
    }
}

pub fn resolve_run_settings(
    backend: Backend,
    model: Option<String>,
    thinking_effort: Option<String>,
    service_tier: Option<ServiceTier>,
) -> anyhow::Result<(String, Option<String>, ServiceTier)> {
    resolve_run_settings_with_default(backend, model, thinking_effort, service_tier, || {
        backend.resolved_default_model()
    })
}

pub(crate) fn resolve_run_settings_with_default<F>(
    backend: Backend,
    model: Option<String>,
    thinking_effort: Option<String>,
    service_tier: Option<ServiceTier>,
    default_model_fn: F,
) -> anyhow::Result<(String, Option<String>, ServiceTier)>
where
    F: FnOnce() -> String,
{
    let resolved_model = model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(default_model_fn);
    let resolved_effort = match thinking_effort {
        Some(eff) => Some(backend.validate_thinking_effort(&eff)?),
        None => None,
    };
    let resolved_tier = backend
        .validate_service_tier(service_tier.unwrap_or_else(|| backend.default_service_tier()))?;
    Ok((resolved_model, resolved_effort, resolved_tier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "kantei-backend-test-{}-{}-{}",
            std::process::id(),
            nanos,
            name
        ))
    }

    #[test]
    fn test_backend_defaults_table() {
        assert_eq!(Backend::Openai.default_model(), "gpt-6.3-astra");
        assert_eq!(
            Backend::Openai.default_effort_for_model("gpt-6.3-astra"),
            "medium"
        );
        assert_eq!(Backend::Openai.default_effort_for_model("gpt-5"), "medium");
        assert_eq!(Backend::Openai.default_service_tier(), ServiceTier::Fast);

        assert_eq!(Backend::Claude.default_model(), "opus");
        assert_eq!(Backend::Claude.default_effort_for_model("opus"), "high");
        assert_eq!(Backend::Claude.default_effort_for_model("sonnet"), "high");
        assert_eq!(Backend::Claude.default_service_tier(), ServiceTier::Default);
    }

    #[test]
    fn test_read_codex_default_model() {
        let path = unique_temp_path("codex-config.toml");
        assert_eq!(read_codex_default_model(&path), None);

        std::fs::write(&path, "model = \" gpt-6.4-custom \"\nother = true\n").unwrap();
        assert_eq!(
            read_codex_default_model(&path).as_deref(),
            Some("gpt-6.4-custom")
        );

        std::fs::write(&path, "model = \"   \"\n").unwrap();
        assert_eq!(read_codex_default_model(&path), None);

        std::fs::write(&path, "other = \"value\"\n").unwrap();
        assert_eq!(read_codex_default_model(&path), None);

        std::fs::write(&path, "not valid toml = [[[\n").unwrap();
        assert_eq!(read_codex_default_model(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_claude_default_model() {
        let path = unique_temp_path("claude-settings.json");
        assert_eq!(read_claude_default_model(&path), None);

        std::fs::write(&path, r#"{"model": " sonnet ", "effortLevel": "high"}"#).unwrap();
        assert_eq!(read_claude_default_model(&path).as_deref(), Some("sonnet"));

        std::fs::write(&path, r#"{"model": "   "}"#).unwrap();
        assert_eq!(read_claude_default_model(&path), None);

        std::fs::write(&path, r#"{"effortLevel": "high"}"#).unwrap();
        assert_eq!(read_claude_default_model(&path), None);

        std::fs::write(&path, "{not valid json").unwrap();
        assert_eq!(read_claude_default_model(&path), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_resolve_run_settings_falls_back_to_default_fn() {
        let (model, effort, tier) =
            resolve_run_settings_with_default(Backend::Openai, None, None, None, || {
                "gpt-6.4-harness".to_string()
            })
            .unwrap();
        assert_eq!(model, "gpt-6.4-harness");
        assert_eq!(effort, None);
        assert_eq!(tier, ServiceTier::Fast);

        let (explicit_model, _, _) = resolve_run_settings_with_default(
            Backend::Openai,
            Some("gpt-6.3-astra".to_string()),
            None,
            None,
            || "gpt-6.4-harness".to_string(),
        )
        .unwrap();
        assert_eq!(explicit_model, "gpt-6.3-astra");
    }

    #[test]
    fn test_backend_thinking_effort_validation() {
        for eff in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            assert_eq!(Backend::Openai.validate_thinking_effort(eff).unwrap(), eff);
        }
        assert!(Backend::Openai.validate_thinking_effort("ultra").is_err());

        for eff in ["low", "medium", "high", "xhigh", "max"] {
            assert_eq!(Backend::Claude.validate_thinking_effort(eff).unwrap(), eff);
        }
        assert!(Backend::Claude.validate_thinking_effort("none").is_err());
        assert!(Backend::Claude.validate_thinking_effort("minimal").is_err());
    }

    #[test]
    fn test_backend_service_tier_validation() {
        assert_eq!(
            Backend::Openai
                .validate_service_tier(ServiceTier::Flex)
                .unwrap(),
            ServiceTier::Flex
        );
        assert_eq!(
            Backend::Claude
                .validate_service_tier(ServiceTier::Default)
                .unwrap(),
            ServiceTier::Default
        );
        assert_eq!(
            Backend::Claude
                .validate_service_tier(ServiceTier::Fast)
                .unwrap(),
            ServiceTier::Fast
        );
        assert!(
            Backend::Claude
                .validate_service_tier(ServiceTier::Flex)
                .is_err()
        );
    }
}
