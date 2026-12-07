use crate::auth::ServiceTier;
use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::Deserialize;

pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6.1-terra";
pub const OPENAI_DEFAULT_THINKING_EFFORT: &str = "xhigh";
pub const OPENAI_FALLBACK_THINKING_EFFORT: &str = "medium";
pub const OPENAI_ALLOWED_THINKING_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

pub const CLAUDE_DEFAULT_MODEL: &str = "opus";
pub const CLAUDE_DEFAULT_THINKING_EFFORT: &str = "high";
pub const CLAUDE_ALLOWED_THINKING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// OpenAI Agents SDK (defaults to gpt-6.1-terra, xhigh effort, fast tier)
    Openai,
    /// Anthropic Claude Agent SDK (defaults to opus, high effort, default tier)
    Claude,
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

    /// Returns the default reasoning effort for a model when --thinking-effort is omitted.
    /// On OpenAI, Terra and newer GPT-5.2+/GPT-6 models support xhigh; older models fall back to medium.
    /// On Claude, defaults to high across models.
    pub fn default_effort_for_model(self, model: &str) -> &'static str {
        match self {
            Backend::Openai => {
                let m = model.trim().to_ascii_lowercase();
                if m == OPENAI_DEFAULT_MODEL
                    || m.contains("terra")
                    || m.starts_with("gpt-6")
                    || m.starts_with("gpt-5.2")
                    || m.starts_with("gpt-5.3")
                    || m.starts_with("gpt-5.4")
                {
                    OPENAI_DEFAULT_THINKING_EFFORT
                } else {
                    OPENAI_FALLBACK_THINKING_EFFORT
                }
            }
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
    let resolved_model = model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| backend.default_model().to_string());
    let resolved_effort = match thinking_effort {
        Some(eff) => Some(backend.validate_thinking_effort(&eff)?),
        None => None,
    };
    let resolved_tier = backend.validate_service_tier(
        service_tier.unwrap_or_else(|| backend.default_service_tier()),
    )?;
    Ok((resolved_model, resolved_effort, resolved_tier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backend_defaults_table() {
        assert_eq!(Backend::Openai.default_model(), "gpt-6.1-terra");
        assert_eq!(Backend::Openai.default_effort_for_model("gpt-6.1-terra"), "xhigh");
        assert_eq!(Backend::Openai.default_effort_for_model("gpt-5"), "medium");
        assert_eq!(Backend::Openai.default_service_tier(), ServiceTier::Fast);

        assert_eq!(Backend::Claude.default_model(), "opus");
        assert_eq!(Backend::Claude.default_effort_for_model("opus"), "high");
        assert_eq!(Backend::Claude.default_effort_for_model("sonnet"), "high");
        assert_eq!(Backend::Claude.default_service_tier(), ServiceTier::Default);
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
        assert_eq!(Backend::Openai.validate_service_tier(ServiceTier::Flex).unwrap(), ServiceTier::Flex);
        assert_eq!(Backend::Claude.validate_service_tier(ServiceTier::Default).unwrap(), ServiceTier::Default);
        assert_eq!(Backend::Claude.validate_service_tier(ServiceTier::Fast).unwrap(), ServiceTier::Fast);
        assert!(Backend::Claude.validate_service_tier(ServiceTier::Flex).is_err());
    }
}
