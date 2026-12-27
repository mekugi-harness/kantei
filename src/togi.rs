//! Stage 0 check for visual defects: builds the UI at the base and the head, runs
//! `togi` on both, and reports the defects that only the head has.

use crate::process::group_output;
use crate::types::{TogiMeta, UiFinding};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

pub const INSTALL_REMEDIATION: &str =
    "Install togi from https://github.com/mekugi-harness/togi/releases and put it on PATH";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TogiConfig {
    /// Builds the Storybook or app. Runs in `dir` of a fresh checkout.
    pub command: String,
    /// Build output, relative to `dir`.
    pub build: String,
    /// Source tree that findings are traced to, relative to `dir`.
    pub source: String,
    #[serde(default = "default_dir")]
    pub dir: String,
    /// Routes to render when the build is an app rather than a Storybook.
    #[serde(default)]
    pub routes: Vec<String>,
    /// Budget for building and checking both commits.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_dir() -> String {
    ".".to_string()
}

fn default_timeout_secs() -> u64 {
    300
}

impl TogiConfig {
    pub fn validate(self) -> Result<Self> {
        if self.command.trim().is_empty() {
            bail!("[togi].command in .kantei.toml must not be empty");
        }
        if self.timeout_secs == 0 {
            bail!("[togi].timeout_secs in .kantei.toml must be > 0");
        }
        for (key, path) in [
            ("dir", &self.dir),
            ("build", &self.build),
            ("source", &self.source),
        ] {
            let inside = Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
            if path.trim().is_empty() || !inside {
                bail!(
                    "[togi].{key} in .kantei.toml must be a relative path inside the repository (got '{path}')"
                );
            }
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
struct Report {
    coverage: Coverage,
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
struct Coverage {
    rendered: usize,
    partial: Vec<String>,
    blank: Vec<String>,
    failed: Vec<String>,
}

#[derive(Deserialize)]
struct Finding {
    rule: String,
    element: String,
    message: String,
    /// `path:line` below the source tree, when the class could be traced.
    source: Option<String>,
    state: String,
    width: u32,
    text: String,
    count: usize,
}

/// The installed version, or why togi cannot run.
pub fn version(bin: &str) -> Result<String> {
    let out = Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| format!("cannot run {bin}"))?;
    if !out.status.success() {
        bail!("{bin} --version failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Builds the UI at both commits and returns the defects that only the head has.
pub fn run(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
    cfg: &TogiConfig,
    bin: &str,
) -> Result<(Vec<UiFinding>, TogiMeta)> {
    let deadline = Instant::now() + Duration::from_secs(cfg.timeout_secs);
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    // The head must be checked; the base only filters out what is not new, so it
    // gets the time that is left.
    let head = check(&repo, "togi-head", head_sha, cfg, bin, deadline)?;
    let base = check(&repo, "togi-base", base_sha, cfg, bin, deadline);
    Ok(introduced(base, head, cfg))
}

/// Builds and checks one commit in its own checkout.
fn check(
    repo: &Path,
    slot: &str,
    sha: &str,
    cfg: &TogiConfig,
    bin: &str,
    deadline: Instant,
) -> Result<Report> {
    let lease = crate::worktree_pool::acquire_slot_until(repo, slot, sha, Some(deadline))
        .with_context(|| format!("check out {sha} for togi"))?;
    let dir = lease.path().join(&cfg.dir);
    let built = bounded(&dir, deadline, &["sh", "-c", &cfg.command])?;
    if !built.status.success() {
        bail!(
            "[togi].command failed ({}):\n{}",
            built.status,
            tail(&built)
        );
    }
    let routes = cfg.routes.join(",");
    let mut args = vec![
        bin,
        "check",
        &cfg.build,
        "--source",
        &cfg.source,
        "--format",
        "json",
        "--report-only",
    ];
    if !routes.is_empty() {
        args.extend(["--routes", &routes]);
    }
    let checked = bounded(&dir, deadline, &args)?;
    if !checked.status.success() {
        bail!("togi failed ({}):\n{}", checked.status, tail(&checked));
    }
    let report: Report =
        serde_json::from_slice(&checked.stdout).context("parse togi's JSON report")?;
    if report.coverage.rendered + report.coverage.partial.len() == 0 {
        let why = report
            .coverage
            .failed
            .first()
            .map_or("no state rendered", String::as_str);
        bail!("togi could not render the build: {why}");
    }
    Ok(report)
}

/// Runs a command in `dir`, ending it and its children at the deadline.
fn bounded(dir: &Path, deadline: Instant, command: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(command[0]);
    cmd.args(&command[1..]).current_dir(dir);
    group_output(&mut cmd, Some(deadline)).map_err(|err| match err.kind() {
        ErrorKind::TimedOut => anyhow!(
            "`{}` did not finish within [togi].timeout_secs",
            command.join(" ")
        ),
        _ => anyhow!("run {} in {}: {err}", command[0], dir.display()),
    })
}

fn tail(out: &Output) -> String {
    let text = [&out.stdout, &out.stderr].map(|bytes| String::from_utf8_lossy(bytes));
    let text = text.concat();
    let lines: Vec<&str> = text.lines().collect();
    let last = lines[lines.len().saturating_sub(20)..].join("\n");
    last.chars()
        .skip(last.chars().count().saturating_sub(4000))
        .collect()
}

/// Keeps the head's defects that the base does not have, and counts the rest.
fn introduced(base: Result<Report>, head: Report, cfg: &TogiConfig) -> (Vec<UiFinding>, TogiMeta) {
    let mut meta = TogiMeta {
        status: "ran".to_string(),
        states_rendered: head.coverage.rendered,
        states_partial: head.coverage.partial.len(),
        states_blank: head.coverage.blank.len(),
        states_failed: head.coverage.failed.len(),
        existing_findings: 0,
        base_error: None,
    };
    let existing: HashSet<(String, String)> = match base {
        Ok(report) => report
            .findings
            .into_iter()
            .map(|f| (f.rule, f.element))
            .collect(),
        Err(err) => {
            meta.base_error = Some(format!("{err:#}"));
            HashSet::new()
        }
    };
    // Collecting the components drops the `.` of a default `dir`.
    let root: PathBuf = Path::new(&cfg.dir)
        .join(&cfg.source)
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let mut findings = Vec::new();
    for finding in head.findings {
        let key = (finding.rule, finding.element);
        if existing.contains(&key) {
            meta.existing_findings += 1;
            continue;
        }
        let (rule, element) = key;
        let mut details = format!("seen {}x", finding.count);
        if !finding.text.is_empty() {
            details.push_str(&format!("; near \"{}\"", finding.text));
        }
        findings.push(UiFinding {
            id: String::new(),
            kind: rule,
            severity: "medium".to_string(),
            route: finding.state,
            viewport: format!("{}px", finding.width),
            summary: finding.message,
            selector: Some(element),
            details: Some(details),
            source: finding
                .source
                .map(|place| root.join(place).display().to_string()),
        });
    }
    (findings, meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(raw: &str) -> Result<Option<TogiConfig>> {
        Ok(crate::config::parse_kantei_config(raw)?.togi)
    }

    #[test]
    fn rejects_paths_outside_the_repository_and_unknown_keys() {
        let ok = "[togi]\ncommand = \"x\"\nbuild = \"dist\"\nsource = \"src\"\n";
        let cfg = config(ok).unwrap().unwrap();
        assert_eq!((cfg.dir.as_str(), cfg.timeout_secs), (".", 300));
        assert!(config("").unwrap().is_none());
        for bad in [
            ok.replace("dist", "../dist"),
            ok.replace("\"src\"", "\"/src\""),
            ok.replace("\"x\"", "\" \""),
            format!("{ok}timeout_secs = 0\n"),
            format!("{ok}sources = \"src\"\n"),
        ] {
            assert!(config(&bad).is_err(), "accepted {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn reports_only_defects_the_base_does_not_have() {
        use std::os::unix::fs::PermissionsExt;
        let (repo, base, head) = crate::worktree_pool::tests::make_temp_repo("togi");
        // Reports whatever the build command produced.
        let bin = repo.join("fake-togi");
        std::fs::write(&bin, "#!/bin/sh\ncat \"$2/report.json\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = bin.to_str().unwrap();
        let cfg = |command: &str| TogiConfig {
            command: command.to_string(),
            build: "dist".to_string(),
            source: "src".to_string(),
            dir: ".".to_string(),
            routes: vec![],
            timeout_secs: 30,
        };
        let finding = |element: &str| {
            format!(
                r#"{{"rule":"stray-divider","element":"{element}","message":"m","source":"list.tsx:7","state":"list--default","width":390,"text":"Row","count":2}}"#
            )
        };
        // The second element appears only in the head, whose file returns 2.
        let build = format!(
            r#"mkdir dist; extra=; grep -q '{{ 2 }}' src/lib.rs && extra=',{}'
            echo '{{"coverage":{{"rendered":3,"partial":[],"blank":[],"failed":["b crashed"]}},"findings":[{}'"$extra"']}}' > dist/report.json"#,
            finding("li.new"),
            finding("li.old"),
        );
        let (findings, meta) = run(&repo, &base, &head, &cfg(&build), bin).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].selector.as_deref(), Some("li.new"));
        assert_eq!(findings[0].source.as_deref(), Some("src/list.tsx:7"));
        assert_eq!(
            (
                meta.states_rendered,
                meta.states_failed,
                meta.existing_findings
            ),
            (3, 1, 1)
        );
        assert_eq!(meta.base_error, None);
        assert!(!repo.join("dist").exists());

        // A base that cannot be built leaves nothing to compare with.
        let only_head = format!("grep -q '{{ 2 }}' src/lib.rs || exit 4\n{build}");
        let (findings, meta) = run(&repo, &base, &head, &cfg(&only_head), bin).unwrap();
        assert_eq!((findings.len(), meta.existing_findings), (2, 0));
        assert!(meta.base_error.unwrap().contains("command failed"));

        let error = |cfg| run(&repo, &base, &head, &cfg, bin).unwrap_err().to_string();
        assert!(error(cfg(&build.replace(":3,", ":0,"))).contains("b crashed"));
        assert!(error(cfg("echo broken; exit 4")).contains("broken"));
        let mut slow = cfg("sleep 20");
        slow.timeout_secs = 2;
        assert!(error(slow).contains("timeout_secs"));

        // A slow base must not cost the head its result.
        let mut slow_base = cfg(&format!(
            "grep -q '{{ 2 }}' src/lib.rs || sleep 20\n{build}"
        ));
        slow_base.timeout_secs = 5;
        let (findings, meta) = run(&repo, &base, &head, &slow_base, bin).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(meta.base_error.unwrap().contains("timeout_secs"));
        std::fs::remove_dir_all(repo).unwrap();
    }
}
