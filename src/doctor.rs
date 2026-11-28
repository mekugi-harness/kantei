use crate::auth;
use crate::ui;
use serde::{Deserialize, Serialize};
use std::path::Path;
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

pub fn run_doctor(repo: &Path) -> DoctorReport {
    let mut checks = vec![
        check_git(),
        check_node(),
        check_auth(),
        check_kagami(),
        check_docker(),
    ];

    let browser = ui::preflight_browser(repo);
    for c in browser.checks {
        checks.push(DoctorCheck {
            name: c.name,
            passed: c.passed,
            detail: c.detail,
            remediation: c.remediation,
        });
    }

    let ok = checks.iter().all(|c| c.passed);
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

pub fn parse_node_version(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch_part = parts.next().unwrap_or("0").split('-').next().unwrap_or("0");
    let patch: u32 = patch_part.parse().ok()?;
    Some((major, minor, patch))
}

pub fn node_version_supported(v: (u32, u32, u32)) -> bool {
    v >= (22, 12, 0)
}

fn check_node() -> DoctorCheck {
    match Command::new("node").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let ver_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
            match parse_node_version(&ver_str) {
                Some(v) if node_version_supported(v) => DoctorCheck {
                    name: "node".to_string(),
                    passed: true,
                    detail: format!("{ver_str} (>= 22.12 required)"),
                    remediation: None,
                },
                Some(_) => DoctorCheck {
                    name: "node".to_string(),
                    passed: false,
                    detail: format!("{ver_str} is below minimum required >= 22.12.0"),
                    remediation: Some("Upgrade Node.js to >= 22.12.0".to_string()),
                },
                None => DoctorCheck {
                    name: "node".to_string(),
                    passed: false,
                    detail: format!("unable to parse node version '{ver_str}'"),
                    remediation: Some("Install Node.js >= 22.12.0".to_string()),
                },
            }
        }
        Ok(out) => DoctorCheck {
            name: "node".to_string(),
            passed: false,
            detail: format!(
                "node --version failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            remediation: Some("Install Node.js >= 22.12.0".to_string()),
        },
        Err(e) => DoctorCheck {
            name: "node".to_string(),
            passed: false,
            detail: format!("node not found: {e}"),
            remediation: Some("Install Node.js >= 22.12.0".to_string()),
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
        let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
        return format!("{scheme}://{host_port}{path}");
    }
    without_query.to_string()
}

fn check_auth() -> DoctorCheck {
    match auth::resolve_auth(None) {
        Ok(resolved) => {
            let source = if !resolved.auth_account_id.is_empty()
                || resolved.base_url == auth::DEFAULT_CHATGPT_BASE_URL
            {
                "~/.codex/auth.json (OAuth)"
            } else if std::env::var("OPENAI_API_KEY").is_ok_and(|k| !k.trim().is_empty()) {
                "OPENAI_API_KEY env"
            } else {
                "~/.codex/auth.json (API key)"
            };
            DoctorCheck {
                name: "auth".to_string(),
                passed: true,
                detail: format!(
                    "configured via {source} ({})",
                    sanitize_url_for_display(&resolved.base_url)
                ),
                remediation: None,
            }
        }
        Err(_) => DoctorCheck {
            name: "auth".to_string(),
            passed: false,
            detail: "missing ~/.codex/auth.json tokens and OPENAI_API_KEY".to_string(),
            remediation: Some("Run 'codex login' or export OPENAI_API_KEY".to_string()),
        },
    }
}

fn check_kagami() -> DoctorCheck {
    match Command::new("kagami").arg("--version").output() {
        Ok(out) if out.status.success() => DoctorCheck {
            name: "kagami".to_string(),
            passed: true,
            detail: String::from_utf8_lossy(&out.stdout).trim().to_string(),
            remediation: None,
        },
        Ok(out) => DoctorCheck {
            name: "kagami".to_string(),
            passed: false,
            detail: format!(
                "kagami --version failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            remediation: Some("Reinstall kagami and ensure it is executable on PATH".to_string()),
        },
        Err(e) => DoctorCheck {
            name: "kagami".to_string(),
            passed: false,
            detail: format!("kagami not found: {e}"),
            remediation: Some("Install kagami and ensure it is on PATH".to_string()),
        },
    }
}

fn check_docker() -> DoctorCheck {
    let ver = match Command::new("docker").arg("--version").output() {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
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
            remediation: Some("Start the Docker daemon (e.g. 'sudo systemctl start docker')".to_string()),
        },
        Err(e) => DoctorCheck {
            name: "docker".to_string(),
            passed: false,
            detail: format!("{ver}, failed to query daemon: {e}"),
            remediation: Some("Start the Docker daemon (e.g. 'sudo systemctl start docker')".to_string()),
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

    #[test]
    fn test_parse_node_version_threshold() {
        assert!(node_version_supported(parse_node_version("v22.12.0").unwrap()));
        assert!(node_version_supported(parse_node_version("v26.13.1").unwrap()));
        assert!(!node_version_supported(parse_node_version("v22.11.9").unwrap()));
        assert!(!node_version_supported(parse_node_version("v20.19.0").unwrap()));
        assert!(parse_node_version("not-a-version").is_none());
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
    fn test_doctor_report_json_roundtrip() {
        let report = run_doctor(Path::new("."));
        let json = serde_json::to_string_pretty(&report).expect("serialize doctor report");
        let decoded: DoctorReport = serde_json::from_str(&json).expect("deserialize doctor report");
        assert!(decoded.checks.iter().any(|c| c.name == "git"));
        assert!(decoded.checks.iter().any(|c| c.name == "node"));
        assert!(decoded.checks.iter().any(|c| c.name == "auth"));
        assert!(decoded.checks.iter().any(|c| c.name == "kagami"));
        assert!(decoded.checks.iter().any(|c| c.name == "docker"));
        assert!(decoded.checks.iter().any(|c| c.name == "playwright_core"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_binary"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_libs"));
        assert!(decoded.checks.iter().any(|c| c.name == "chromium_launch"));
        if let Ok(key) = std::env::var("OPENAI_API_KEY")
            && !key.trim().is_empty()
        {
            assert!(!json.contains(key.trim()));
        }
    }
}
