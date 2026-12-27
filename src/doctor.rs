use crate::auth::{self, ResolvedAuth};
use crate::backend::Backend;
use crate::{togi, ui};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub repo: String,
    pub checks: Vec<DoctorCheck>,
}

pub fn compute_doctor_ok(checks: &[DoctorCheck], backend: Option<Backend>) -> bool {
    match backend {
        Some(_) => checks.iter().all(|c| c.passed),
        None => checks
            .iter()
            .filter(|c| {
                !matches!(
                    c.name.as_str(),
                    "auth_openai" | "claude_bin" | "auth_claude"
                )
            })
            .all(|c| c.passed),
    }
}

pub fn run_doctor(
    repo: &Path,
    backend: Option<Backend>,
    profile: Option<&str>,
    claude_bin: Option<&str>,
) -> DoctorReport {
    let mut checks = vec![check_git(), check_bun()];

    match backend {
        Some(Backend::Openai) => {
            checks.push(check_auth_openai(profile));
        }
        Some(Backend::Claude) => {
            let (bin_check, exe) = check_claude_bin(claude_bin);
            let auth_check = check_auth_claude(exe.as_deref(), profile);
            checks.push(bin_check);
            checks.push(auth_check);
        }
        None => {
            let openai_check = check_auth_openai(profile);
            let (claude_bin_check, exe) = check_claude_bin(claude_bin);
            let claude_auth_check = check_auth_claude(exe.as_deref(), profile);

            let openai_ready = openai_check.passed;
            let claude_ready = claude_bin_check.passed && claude_auth_check.passed;
            let mut ready = Vec::new();
            if openai_ready {
                ready.push("openai");
            }
            if claude_ready {
                ready.push("claude");
            }
            let aggregate = if !ready.is_empty() {
                DoctorCheck {
                    name: "auth".to_string(),
                    passed: true,
                    detail: format!("ready backend(s): {}", ready.join(", ")),
                    remediation: None,
                }
            } else {
                DoctorCheck {
                    name: "auth".to_string(),
                    passed: false,
                    detail: "neither openai nor claude backend is ready".to_string(),
                    remediation: Some(
                        "Run 'codex login' / export OPENAI_API_KEY, or install Claude Code and run 'claude auth login' / export ANTHROPIC_API_KEY"
                            .to_string(),
                    ),
                }
            };

            checks.push(openai_check);
            checks.push(claude_bin_check);
            checks.push(claude_auth_check);
            checks.push(aggregate);
        }
    }

    checks.push(check_docker());

    let browser = ui::preflight_browser(repo);
    for c in browser.checks {
        checks.push(DoctorCheck {
            name: c.name,
            passed: c.passed,
            detail: c.detail,
            remediation: c.remediation,
        });
    }

    // Only repositories that configure togi need it.
    let head = crate::git::rev_parse(repo, "HEAD").ok().flatten();
    let config = head.and_then(|sha| crate::config::load_kantei_config(repo, &sha).ok());
    if config.is_some_and(|c| c.togi.is_some()) {
        let found = togi::version("togi");
        checks.push(DoctorCheck {
            name: "togi".to_string(),
            passed: found.is_ok(),
            remediation: found
                .is_err()
                .then(|| togi::INSTALL_REMEDIATION.to_string()),
            detail: found.unwrap_or_else(|err| format!("{err:#}")),
        });
    }

    let ok = compute_doctor_ok(&checks, backend);
    let repo_display = repo
        .canonicalize()
        .unwrap_or_else(|_| repo.to_path_buf())
        .display()
        .to_string();

    DoctorReport {
        ok,
        repo: repo_display,
        checks,
    }
}

fn check_git() -> DoctorCheck {
    match Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => DoctorCheck {
            name: "git".to_string(),
            passed: true,
            detail: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            remediation: None,
        },
        Ok(out) => DoctorCheck {
            name: "git".to_string(),
            passed: false,
            detail: format!(
                "git exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            remediation: Some("Install git and ensure it is on PATH".to_string()),
        },
        Err(e) => DoctorCheck {
            name: "git".to_string(),
            passed: false,
            detail: format!("git not found: {e}"),
            remediation: Some("Install git and ensure it is on PATH".to_string()),
        },
    }
}

pub fn parse_bun_version(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch_part = parts.next().unwrap_or("0").split('-').next().unwrap_or("0");
    let patch: u32 = patch_part.parse().ok()?;
    Some((major, minor, patch))
}

pub fn bun_version_supported(v: (u32, u32, u32)) -> bool {
    v >= (1, 2, 0)
}

fn check_bun() -> DoctorCheck {
    match Command::new("bun").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let ver_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
            match parse_bun_version(&ver_str) {
                Some(v) if bun_version_supported(v) => DoctorCheck {
                    name: "bun".to_string(),
                    passed: true,
                    detail: format!("{ver_str} (>= 1.2.0 required)"),
                    remediation: None,
                },
                Some(_) => DoctorCheck {
                    name: "bun".to_string(),
                    passed: false,
                    detail: format!("{ver_str} is below minimum required >= 1.2.0"),
                    remediation: Some("Upgrade Bun to >= 1.2.0 (https://bun.sh)".to_string()),
                },
                None => DoctorCheck {
                    name: "bun".to_string(),
                    passed: false,
                    detail: format!("unable to parse bun version '{ver_str}'"),
                    remediation: Some("Install Bun >= 1.2.0 (https://bun.sh)".to_string()),
                },
            }
        }
        Ok(out) => DoctorCheck {
            name: "bun".to_string(),
            passed: false,
            detail: format!(
                "bun --version failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            remediation: Some("Install Bun >= 1.2.0 (https://bun.sh)".to_string()),
        },
        Err(e) => DoctorCheck {
            name: "bun".to_string(),
            passed: false,
            detail: format!("bun not found: {e}"),
            remediation: Some("Install Bun >= 1.2.0 (https://bun.sh)".to_string()),
        },
    }
}

fn sanitize_url_for_display(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, String::new()),
        };
        let host_port = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        return format!("{scheme}://{host_port}{path}");
    }
    without_query.to_string()
}

fn check_auth_openai(profile: Option<&str>) -> DoctorCheck {
    match auth::resolve_openai_auth_with_profile(None, profile) {
        Ok(ResolvedAuth::Openai {
            auth_account_id,
            base_url,
            ..
        }) => {
            let source = if let Some(name) = profile {
                format!("~/.codex/{name}.config.toml")
            } else if !auth_account_id.is_empty() || base_url == auth::DEFAULT_CHATGPT_BASE_URL {
                "~/.codex/auth.json (OAuth)".to_string()
            } else if std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.trim().is_empty()) {
                "OPENAI_API_KEY env".to_string()
            } else {
                "~/.codex/auth.json (API key)".to_string()
            };
            DoctorCheck {
                name: "auth_openai".to_string(),
                passed: true,
                detail: format!(
                    "configured via {source} ({})",
                    sanitize_url_for_display(&base_url)
                ),
                remediation: None,
            }
        }
        Err(e) => DoctorCheck {
            name: "auth_openai".to_string(),
            passed: false,
            detail: e.to_string(),
            remediation: Some(match profile {
                Some(name) => {
                    format!("Check ~/.codex/{name}.config.toml credentials and provider settings")
                }
                None => "Run 'codex login' or export OPENAI_API_KEY".to_string(),
            }),
        },
        Ok(ResolvedAuth::Claude { .. }) => unreachable!(),
    }
}

fn check_claude_bin(claude_bin: Option<&str>) -> (DoctorCheck, Option<PathBuf>) {
    match auth::resolve_claude_executable(claude_bin) {
        Ok(exe) => match Command::new(&exe).arg("--version").output() {
            Ok(out) if out.status.success() => {
                let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                (
                    DoctorCheck {
                        name: "claude_bin".to_string(),
                        passed: true,
                        detail: format!("{ver} ({})", exe.display()),
                        remediation: None,
                    },
                    Some(exe),
                )
            }
            Ok(out) => (
                DoctorCheck {
                    name: "claude_bin".to_string(),
                    passed: false,
                    detail: format!(
                        "{} --version failed: {}",
                        exe.display(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                    remediation: Some(
                        "Reinstall Claude Code CLI or pass --claude-bin <path>".to_string(),
                    ),
                },
                None,
            ),
            Err(e) => (
                DoctorCheck {
                    name: "claude_bin".to_string(),
                    passed: false,
                    detail: format!("failed to execute {}: {e}", exe.display()),
                    remediation: Some(
                        "Install Claude Code CLI or pass --claude-bin <path>".to_string(),
                    ),
                },
                None,
            ),
        },
        Err(e) => (
            DoctorCheck {
                name: "claude_bin".to_string(),
                passed: false,
                detail: e.to_string(),
                remediation: Some(
                    "Install Claude Code CLI on PATH, set CLAUDE_CODE_EXECUTABLE, or pass --claude-bin"
                        .to_string(),
                ),
            },
            None,
        ),
    }
}

fn check_auth_claude(exe: Option<&Path>, profile: Option<&str>) -> DoctorCheck {
    let Some(path) = exe else {
        return DoctorCheck {
            name: "auth_claude".to_string(),
            passed: false,
            detail: "skipped (claude CLI unavailable)".to_string(),
            remediation: Some(
                "Install Claude Code CLI and run 'claude auth login' or export ANTHROPIC_API_KEY"
                    .to_string(),
            ),
        };
    };

    match auth::detect_claude_auth_for_executable(path.to_path_buf(), None, profile) {
        Ok(ResolvedAuth::Claude {
            base_url,
            auth_source,
            ..
        }) => {
            let source_label = if let Some(name) = auth_source.strip_prefix("claude_profile:") {
                format!("~/.claude/{name}.settings.json")
            } else {
                match auth_source.as_str() {
                    "ANTHROPIC_API_KEY" => "ANTHROPIC_API_KEY env".to_string(),
                    "ANTHROPIC_AUTH_TOKEN" => "ANTHROPIC_AUTH_TOKEN env".to_string(),
                    "claude_settings" => "~/.claude/settings.json".to_string(),
                    "cloud_provider" => "cloud provider env".to_string(),
                    "claude_oauth" => "Claude Code OAuth".to_string(),
                    other => other.to_string(),
                }
            };
            let detail = match base_url {
                Some(url) => format!(
                    "configured via {source_label} ({})",
                    sanitize_url_for_display(&url)
                ),
                None => format!("configured via {source_label}"),
            };
            DoctorCheck {
                name: "auth_claude".to_string(),
                passed: true,
                detail,
                remediation: None,
            }
        }
        Err(e) => DoctorCheck {
            name: "auth_claude".to_string(),
            passed: false,
            detail: e.to_string(),
            remediation: Some("Run 'claude auth login' or export ANTHROPIC_API_KEY".to_string()),
        },
        Ok(ResolvedAuth::Openai { .. }) => unreachable!(),
    }
}

fn check_docker() -> DoctorCheck {
    let ver = match Command::new("docker").arg("--version").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Ok(out) => {
            return DoctorCheck {
                name: "docker".to_string(),
                passed: false,
                detail: format!(
                    "docker --version failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                remediation: Some("Install Docker and start the Docker daemon".to_string()),
            };
        }
        Err(e) => {
            return DoctorCheck {
                name: "docker".to_string(),
                passed: false,
                detail: format!("docker not found: {e}"),
                remediation: Some("Install Docker and start the Docker daemon".to_string()),
            };
        }
    };

    let daemon = Command::new("timeout")
        .args(["5", "docker", "info", "--format", "{{.ServerVersion}}"])
        .output()
        .or_else(|_| {
            Command::new("docker")
                .args(["info", "--format", "{{.ServerVersion}}"])
                .output()
        });

    match daemon {
        Ok(out) if out.status.success() => {
            let server = String::from_utf8_lossy(&out.stdout).trim().to_string();
            DoctorCheck {
                name: "docker".to_string(),
                passed: true,
                detail: format!("{ver} (daemon {server})"),
                remediation: None,
            }
        }
        Ok(out) => DoctorCheck {
            name: "docker".to_string(),
            passed: false,
            detail: format!(
                "{ver}, but daemon unavailable: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            remediation: Some(
                "Start the Docker daemon (e.g. 'sudo systemctl start docker')".to_string(),
            ),
        },
        Err(e) => DoctorCheck {
            name: "docker".to_string(),
            passed: false,
            detail: format!("{ver}, failed to query daemon: {e}"),
            remediation: Some(
                "Start the Docker daemon (e.g. 'sudo systemctl start docker')".to_string(),
            ),
        },
    }
}

pub fn render_doctor_markdown(report: &DoctorReport) -> String {
    let mut out = String::new();
    let status = if report.ok { "OK" } else { "FAILED" };
    out.push_str(&format!("# kantei doctor: {status}\n\n"));
    out.push_str(&format!("- Repo: {}\n\n", report.repo));
    for c in &report.checks {
        let badge = if c.passed { "PASS" } else { "FAIL" };
        out.push_str(&format!("- **[{}]** `{}` — {}\n", badge, c.name, c.detail));
        if let Some(rem) = &c.remediation {
            out.push_str(&format!("  - Remediation: `{rem}`\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_check(name: &str, passed: bool) -> DoctorCheck {
        DoctorCheck {
            name: name.to_string(),
            passed,
            detail: String::new(),
            remediation: None,
        }
    }

    #[test]
    fn test_parse_bun_version_threshold() {
        assert!(bun_version_supported(parse_bun_version("1.2.0").unwrap()));
        assert!(bun_version_supported(parse_bun_version("1.4.5").unwrap()));
        assert!(bun_version_supported(
            parse_bun_version("v1.3.1-canary.2").unwrap()
        ));
        assert!(!bun_version_supported(parse_bun_version("1.1.9").unwrap()));
        assert!(!bun_version_supported(parse_bun_version("0.9.5").unwrap()));
        assert!(parse_bun_version("not-a-version").is_none());
    }

    #[test]
    fn test_sanitize_url_strips_userinfo_and_query() {
        assert_eq!(
            sanitize_url_for_display("https://user:secret@proxy.example.com/v1?api_key=xyz"),
            "https://proxy.example.com/v1"
        );
        assert_eq!(
            sanitize_url_for_display("https://chatgpt.com/backend-api/codex"),
            "https://chatgpt.com/backend-api/codex"
        );
    }

    #[test]
    fn test_doctor_backend_readiness_semantics() {
        // Omitted --backend: passes if only OpenAI is ready (auth passes, claude checks failed)
        let only_openai = vec![
            mk_check("git", true),
            mk_check("bun", true),
            mk_check("auth_openai", true),
            mk_check("claude_bin", false),
            mk_check("auth_claude", false),
            mk_check("auth", true),
            mk_check("docker", true),
        ];
        assert!(compute_doctor_ok(&only_openai, None));

        // Omitted --backend: passes if only Claude is ready
        let only_claude = vec![
            mk_check("git", true),
            mk_check("bun", true),
            mk_check("auth_openai", false),
            mk_check("claude_bin", true),
            mk_check("auth_claude", true),
            mk_check("auth", true),
            mk_check("docker", true),
        ];
        assert!(compute_doctor_ok(&only_claude, None));

        // Omitted --backend: fails if neither backend is ready
        let neither = vec![
            mk_check("git", true),
            mk_check("bun", true),
            mk_check("auth_openai", false),
            mk_check("claude_bin", true),
            mk_check("auth_claude", false),
            mk_check("auth", false),
            mk_check("docker", true),
        ];
        assert!(!compute_doctor_ok(&neither, None));

        // Explicit --backend openai fails if auth_openai fails
        let explicit_openai_fail = vec![
            mk_check("git", true),
            mk_check("bun", true),
            mk_check("auth_openai", false),
        ];
        assert!(!compute_doctor_ok(
            &explicit_openai_fail,
            Some(Backend::Openai)
        ));

        // Explicit --backend claude requires both claude_bin and auth_claude
        let explicit_claude_partial = vec![
            mk_check("git", true),
            mk_check("bun", true),
            mk_check("claude_bin", true),
            mk_check("auth_claude", false),
        ];
        assert!(!compute_doctor_ok(
            &explicit_claude_partial,
            Some(Backend::Claude)
        ));
    }

    #[test]
    fn test_doctor_report_json_roundtrip_and_secret_redaction() {
        let report = run_doctor(Path::new("."), None, None, None);
        let json = serde_json::to_string_pretty(&report).expect("serialize doctor report");
        let decoded: DoctorReport = serde_json::from_str(&json).expect("deserialize doctor report");
        assert!(decoded.checks.iter().any(|c| c.name == "git"));
        assert!(decoded.checks.iter().any(|c| c.name == "bun"));
        assert!(decoded.checks.iter().any(|c| c.name == "auth_openai"));
        assert!(decoded.checks.iter().any(|c| c.name == "claude_bin"));
        assert!(decoded.checks.iter().any(|c| c.name == "auth_claude"));
        assert!(decoded.checks.iter().any(|c| c.name == "auth"));
        assert!(!decoded.checks.iter().any(|c| c.name == "kagami"));
        assert!(decoded.checks.iter().any(|c| c.name == "docker"));
        assert!(decoded.checks.iter().any(|c| c.name == "playwright_core"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_binary"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_libs"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_launch"));
        for secret_var in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
        ] {
            if let Ok(key) = std::env::var(secret_var)
                && !key.trim().is_empty()
            {
                assert!(!json.contains(key.trim()), "doctor leaked {secret_var}");
            }
        }
    }

    #[test]
    fn test_doctor_filtered_by_backend() {
        let openai_report = run_doctor(Path::new("."), Some(Backend::Openai), None, None);
        assert!(openai_report.checks.iter().any(|c| c.name == "auth_openai"));
        assert!(!openai_report.checks.iter().any(|c| c.name == "claude_bin"));
        assert!(!openai_report.checks.iter().any(|c| c.name == "auth_claude"));

        let claude_report = run_doctor(Path::new("."), Some(Backend::Claude), None, None);
        assert!(claude_report.checks.iter().any(|c| c.name == "claude_bin"));
        assert!(claude_report.checks.iter().any(|c| c.name == "auth_claude"));
        assert!(!claude_report.checks.iter().any(|c| c.name == "auth_openai"));
    }
}
