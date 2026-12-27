use crate::config::{StaticGateCheckConfig, StaticGatesConfig};
use crate::git::{self, ChangedFile};
use crate::repro::{self, SandboxMode};
use crate::stage_cache::{StageCache, StageCacheKeyInput, compute_cache_key};
use crate::types::{BlockingFinding, FindingProof, StaticCheckResult, StaticGateReport};
use crate::worktree_pool::{self, WorktreeLease};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STATIC_GATE_CACHE_TTL_SECS: u64 = 1800;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedStaticGate {
    cached_at_unix_secs: u64,
    result: StaticCheckResult,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct StaticGatesOutcome {
    pub report: StaticGateReport,
    pub blocking_findings: Vec<BlockingFinding>,
    pub infra_error: bool,
}

enum GateCheckout {
    Pooled(WorktreeLease),
    SelfContained(SelfContainedGuard),
}

impl GateCheckout {
    fn path(&self) -> &Path {
        match self {
            GateCheckout::Pooled(lease) => lease.path(),
            GateCheckout::SelfContained(guard) => &guard.path,
        }
    }
}

struct SelfContainedGuard {
    path: PathBuf,
}

impl Drop for SelfContainedGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Creates a self-contained detached git checkout for container execution so git commands
/// work inside Docker without mounting or exposing the host repository's .git directory.
fn create_self_contained_checkout(
    repo: &Path,
    path: &Path,
    sha: &str,
) -> Result<SelfContainedGuard> {
    std::fs::create_dir_all(path).context("create container checkout dir")?;
    let guard = SelfContainedGuard {
        path: path.to_path_buf(),
    };
    let run_git = |args: &[&str]| -> Result<()> {
        let mut cmd = Command::new("git");
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_PREFIX",
        ] {
            cmd.env_remove(var);
        }
        let out = cmd
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .with_context(|| format!("spawn git {:?}", args))?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    run_git(&["init", "-q"])?;
    let repo_str = repo.to_string_lossy();
    run_git(&["fetch", "-q", "--no-tags", "--depth=1", &repo_str, sha])?;
    run_git(&[
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "filter.lfs.required=false",
        "checkout",
        "-q",
        "--detach",
        "FETCH_HEAD",
    ])?;
    Ok(guard)
}

struct ContainerGuard(String);
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.0])
            .output();
    }
}

pub fn matching_changed_files<'a>(
    check: &StaticGateCheckConfig,
    changed_files: &'a [ChangedFile],
) -> Vec<&'a str> {
    if check.paths.is_empty() {
        return changed_files.iter().map(|f| f.path.as_str()).collect();
    }
    changed_files
        .iter()
        .filter(|f| {
            check.paths.iter().any(|pat| {
                git::glob_match(pat, &f.path)
                    || f.old_path
                        .as_deref()
                        .is_some_and(|old| git::glob_match(pat, old))
            })
        })
        .map(|f| f.path.as_str())
        .collect()
}

fn static_gate_cache_key(
    head_sha: &str,
    check: &StaticGateCheckConfig,
    effective_sandbox: SandboxMode,
    sandbox_image: &str,
) -> String {
    let sandbox_label = match effective_sandbox {
        SandboxMode::Container => format!("container:{sandbox_image}"),
        SandboxMode::Worktree | SandboxMode::Auto => {
            let path_env = std::env::var("PATH").unwrap_or_default();
            format!("worktree:{path_env}")
        }
    };
    let payload = format!("cmd={}\nsandbox={sandbox_label}", check.command);
    let stage_name = format!("static_gate:{}", check.name);
    compute_cache_key(&StageCacheKeyInput {
        base_sha: "",
        head_sha,
        stage_name: &stage_name,
        payload: &payload,
        backend: "",
        model: "",
        effort: "",
        service_tier: "",
        pr_context: "",
    })
}

#[allow(clippy::too_many_arguments)]
pub fn run_static_gates(
    repo: &Path,
    head_sha: &str,
    changed_files: &[ChangedFile],
    config: &StaticGatesConfig,
    skip: bool,
    sandbox: SandboxMode,
    sandbox_image: &str,
    deadline: Instant,
    cache: &StageCache,
) -> StaticGatesOutcome {
    if skip {
        return StaticGatesOutcome {
            report: StaticGateReport {
                status: "skipped".to_string(),
                checks: Vec::new(),
            },
            blocking_findings: Vec::new(),
            infra_error: false,
        };
    }
    if config.checks.is_empty() {
        return StaticGatesOutcome {
            report: StaticGateReport {
                status: "not_configured".to_string(),
                checks: Vec::new(),
            },
            blocking_findings: Vec::new(),
            infra_error: false,
        };
    }

    let matched: Vec<(&StaticGateCheckConfig, Vec<&str>)> = config
        .checks
        .iter()
        .filter_map(|c| {
            let files = matching_changed_files(c, changed_files);
            if files.is_empty() {
                None
            } else {
                Some((c, files))
            }
        })
        .collect();

    if matched.is_empty() {
        return StaticGatesOutcome {
            report: StaticGateReport {
                status: "skipped".to_string(),
                checks: Vec::new(),
            },
            blocking_findings: Vec::new(),
            infra_error: false,
        };
    }

    let is_ci = std::env::var("CI").is_ok_and(|v| v == "true" || v == "1");
    let effective_sandbox = repro::resolve_effective_sandbox(sandbox, is_ci);

    let now_secs = now_unix_secs();
    let mut cached_results: Vec<Option<StaticCheckResult>> = Vec::with_capacity(matched.len());
    let mut cache_keys: Vec<String> = Vec::with_capacity(matched.len());
    let mut uncached_count = 0usize;
    for (check, _) in &matched {
        let key = static_gate_cache_key(head_sha, check, effective_sandbox, sandbox_image);
        let hit = cache
            .get(&key)
            .and_then(|raw| serde_json::from_str::<CachedStaticGate>(&raw).ok())
            .filter(|entry| {
                now_secs.saturating_sub(entry.cached_at_unix_secs) <= STATIC_GATE_CACHE_TTL_SECS
                    && entry.result.passed
                    && entry.result.name == check.name
                    && entry.result.command == check.command
            })
            .map(|entry| entry.result);
        if hit.is_none() {
            uncached_count += 1;
        }
        cache_keys.push(key);
        cached_results.push(hit);
    }

    if uncached_count == 0 {
        return StaticGatesOutcome {
            report: StaticGateReport {
                status: "passed".to_string(),
                checks: cached_results.into_iter().flatten().collect(),
            },
            blocking_findings: Vec::new(),
            infra_error: false,
        };
    }

    let repo_canon = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let checkout = match if effective_sandbox == SandboxMode::Container {
        let wt_root = repo_canon.join(".worktrees");
        if let Err(e) = std::fs::create_dir_all(&wt_root) {
            return StaticGatesOutcome {
                report: StaticGateReport {
                    status: "failed".to_string(),
                    checks: vec![StaticCheckResult {
                        name: "static_gates_setup".to_string(),
                        command: "create .worktrees".to_string(),
                        passed: false,
                        exit_code: 1,
                        output_excerpt: format!("create .worktrees dir failed: {e}"),
                    }],
                },
                blocking_findings: Vec::new(),
                infra_error: true,
            };
        }
        let wt_path = wt_root.join(format!("kantei-gates-{run_id}"));
        create_self_contained_checkout(&repo_canon, &wt_path, head_sha)
            .map(GateCheckout::SelfContained)
    } else {
        worktree_pool::acquire_slot(&repo_canon, "gates", head_sha).map(GateCheckout::Pooled)
    } {
        Ok(g) => g,
        Err(e) => {
            return StaticGatesOutcome {
                report: StaticGateReport {
                    status: "failed".to_string(),
                    checks: vec![StaticCheckResult {
                        name: "static_gates_setup".to_string(),
                        command: format!("git worktree add --detach {head_sha}"),
                        passed: false,
                        exit_code: 1,
                        output_excerpt: format!("create head worktree failed: {e}"),
                    }],
                },
                blocking_findings: Vec::new(),
                infra_error: true,
            };
        }
    };

    let mut results = Vec::with_capacity(matched.len());
    let mut blocking_findings = Vec::new();
    let mut any_failed = false;
    let mut infra_error = false;

    for (idx, ((check, matched_files), cached_opt)) in
        matched.into_iter().zip(cached_results).enumerate()
    {
        if let Some(cached) = cached_opt {
            results.push(cached);
            continue;
        }
        let rem_secs = deadline.saturating_duration_since(Instant::now()).as_secs();
        if rem_secs < 2 {
            infra_error = true;
            any_failed = true;
            results.push(StaticCheckResult {
                name: check.name.clone(),
                command: check.command.clone(),
                passed: false,
                exit_code: 124,
                output_excerpt: "static gate skipped: static gates deadline exhausted".to_string(),
            });
            continue;
        }
        let timeout = Duration::from_secs(check.timeout_secs.min(rem_secs).max(1));
        let secs_str = timeout.as_secs().to_string();
        let mut oom_killed = false;
        let out = match effective_sandbox {
            SandboxMode::Container => {
                let cname = format!("kantei-gate-{run_id}-{idx}");
                let _cguard = ContainerGuard(cname.clone());
                let mut dcmd = Command::new("docker");
                dcmd.args([
                    "run",
                    "--name",
                    &cname,
                    "--network",
                    "none",
                    "--cap-drop",
                    "ALL",
                    "--security-opt",
                    "no-new-privileges",
                    "--pids-limit",
                    "512",
                    "--memory",
                    "4g",
                    "-e",
                    "HOME=/tmp",
                    "--entrypoint",
                    "",
                ]);
                #[cfg(unix)]
                if let Ok(meta) = std::fs::metadata(checkout.path()) {
                    dcmd.args(["--user", &format!("{}:{}", meta.uid(), meta.gid())]);
                }
                let res = dcmd
                    .args([
                        "-v",
                        &format!("{}:/work:rw", checkout.path().display()),
                        "-w",
                        "/work",
                        sandbox_image,
                        "timeout",
                        "--kill-after=5",
                        &secs_str,
                        "sh",
                        "-c",
                        &check.command,
                    ])
                    .output();
                if let Ok(insp) = Command::new("docker")
                    .args(["inspect", "--format", "{{.State.OOMKilled}}", &cname])
                    .output()
                {
                    oom_killed = String::from_utf8_lossy(&insp.stdout).trim() == "true";
                }
                res
            }
            SandboxMode::Auto | SandboxMode::Worktree => Command::new("timeout")
                .args(["--kill-after=5", &secs_str, "sh", "-c", &check.command])
                .current_dir(checkout.path())
                .output(),
        };

        let (passed, exit_code, excerpt, check_infra_err) = match out {
            Ok(o) => {
                let code = o.status.code().unwrap_or(1);
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let mut ex = combined
                    .lines()
                    .rev()
                    .take(40)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                if ex.len() > 4096 {
                    let mut cut = 4096;
                    while cut > 0 && !ex.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    ex.truncate(cut);
                }
                let is_infra = oom_killed || matches!(code, 124 | 125 | 126 | 127 | 137);
                (o.status.success(), code, ex, is_infra)
            }
            Err(e) => (false, 127, format!("spawn static gate failed: {e}"), true),
        };

        if !passed {
            any_failed = true;
            if check_infra_err {
                infra_error = true;
            } else if check.blocking {
                let target_file = matched_files
                    .first()
                    .copied()
                    .unwrap_or(".kantei.toml")
                    .to_string();
                blocking_findings.push(BlockingFinding {
                    id: String::new(), // Assigned deterministically in pipeline
                    channel: "ci_build_or_config".to_string(),
                    category: "correctness".to_string(),
                    severity: "P0".to_string(),
                    file: target_file,
                    lines: [1, 1],
                    summary: format!("Static gate '{}' failed (exit {})", check.name, exit_code),
                    proof: FindingProof {
                        proof_type: "static_gate".to_string(),
                        verified: true,
                        evidence: format!(
                            "cmd: {}\nexit: {}\n{}",
                            check.command, exit_code, excerpt
                        ),
                    },
                    falsifier_notes:
                        "Deterministic static gate failure in isolated head_sha worktree"
                            .to_string(),
                });
            }
        }

        let result = StaticCheckResult {
            name: check.name.clone(),
            command: check.command.clone(),
            passed,
            exit_code,
            output_excerpt: excerpt,
        };
        if passed {
            let wrapped = CachedStaticGate {
                cached_at_unix_secs: now_unix_secs(),
                result: result.clone(),
            };
            if let Ok(serialized) = serde_json::to_string(&wrapped) {
                cache.put(
                    &cache_keys[idx],
                    &format!("static_gate:{}", check.name),
                    &serialized,
                );
            }
        }
        results.push(result);
    }

    drop(checkout);

    StaticGatesOutcome {
        report: StaticGateReport {
            status: if any_failed {
                "failed".to_string()
            } else {
                "passed".to_string()
            },
            checks: results,
        },
        blocking_findings,
        infra_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_git_repo() -> (PathBuf, String) {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("kantei-sg-test-{}-{uniq}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".gitignore"), ".worktrees/\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        let sha = run(&["rev-parse", "HEAD"]);
        (dir, sha)
    }

    #[test]
    fn test_static_gates_skip_and_not_configured() {
        let changed = vec![ChangedFile {
            path: "src/main.rs".to_string(),
            old_path: None,
            status: "M".to_string(),
            is_test: false,
            added: 1,
            deleted: 0,
        }];
        let empty_cfg = StaticGatesConfig::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        let no_cache = StageCache::new(false);

        let skipped = run_static_gates(
            Path::new("."),
            "HEAD",
            &changed,
            &empty_cfg,
            true,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            deadline,
            &no_cache,
        );
        assert_eq!(skipped.report.status, "skipped");
        assert!(skipped.blocking_findings.is_empty());

        let not_cfg = run_static_gates(
            Path::new("."),
            "HEAD",
            &changed,
            &empty_cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            deadline,
            &no_cache,
        );
        assert_eq!(not_cfg.report.status, "not_configured");
        assert!(not_cfg.blocking_findings.is_empty());
    }

    #[test]
    fn test_static_gates_executes_in_worktree_and_promotes_blocking() {
        let (repo, head_sha) = make_temp_git_repo();
        let changed = vec![ChangedFile {
            path: "src/main.rs".to_string(),
            old_path: None,
            status: "M".to_string(),
            is_test: false,
            added: 2,
            deleted: 0,
        }];
        let cfg = StaticGatesConfig {
            checks: vec![
                StaticGateCheckConfig {
                    name: "docs-only".to_string(),
                    command: "exit 1".to_string(),
                    paths: vec!["docs/**".to_string()],
                    timeout_secs: 10,
                    blocking: true,
                },
                StaticGateCheckConfig {
                    name: "pass-check".to_string(),
                    command: "test -f src/main.rs".to_string(),
                    paths: vec!["src/**".to_string()],
                    timeout_secs: 10,
                    blocking: true,
                },
                StaticGateCheckConfig {
                    name: "nonblocking-fail".to_string(),
                    command: "echo warn >&2; exit 1".to_string(),
                    paths: vec!["src/**".to_string()],
                    timeout_secs: 10,
                    blocking: false,
                },
                StaticGateCheckConfig {
                    name: "blocking-fail".to_string(),
                    command: "echo boom >&2; exit 2".to_string(),
                    paths: vec!["src/**".to_string()],
                    timeout_secs: 10,
                    blocking: true,
                },
            ],
        };
        let no_cache = StageCache::new(false);
        let outcome = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &no_cache,
        );
        assert_eq!(outcome.report.status, "failed");
        assert!(!outcome.infra_error);
        assert_eq!(outcome.report.checks.len(), 3);
        assert!(outcome.report.checks[0].passed);
        assert!(!outcome.report.checks[1].passed);
        assert!(!outcome.report.checks[2].passed);
        assert_eq!(outcome.blocking_findings.len(), 1);
        let bf = &outcome.blocking_findings[0];
        assert_eq!(bf.channel, "ci_build_or_config");
        assert_eq!(bf.proof.proof_type, "static_gate");
        assert!(bf.proof.verified);
        assert!(bf.proof.evidence.contains("boom"));
        assert!(
            !repo
                .join(".worktrees/kantei-gates-slot-0")
                .try_exists()
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_static_gates_cache_reuses_passing_checks_and_reruns_failed() {
        let (repo, head_sha) = make_temp_git_repo();
        let cache_dir = repo.join(".test-stage-cache");
        let cache = StageCache::with_dir(cache_dir);
        let pass_marker = repo.join(".pass-runs");
        let fail_flag = repo.join(".allow-second");
        let changed = vec![ChangedFile {
            path: "src/main.rs".to_string(),
            old_path: None,
            status: "M".to_string(),
            is_test: false,
            added: 1,
            deleted: 0,
        }];
        let cfg = StaticGatesConfig {
            checks: vec![
                StaticGateCheckConfig {
                    name: "always-pass".to_string(),
                    command: format!("echo run >> '{}'", pass_marker.display()),
                    paths: vec!["src/**".to_string()],
                    timeout_secs: 10,
                    blocking: true,
                },
                StaticGateCheckConfig {
                    name: "flaky-until-flag".to_string(),
                    command: format!("test -f '{}'", fail_flag.display()),
                    paths: vec!["src/**".to_string()],
                    timeout_secs: 10,
                    blocking: true,
                },
            ],
        };

        // First run: first check passes (cached), second fails (NOT cached).
        let first = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &cache,
        );
        assert_eq!(first.report.status, "failed");
        assert!(first.report.checks[0].passed);
        assert!(!first.report.checks[1].passed);
        assert_eq!(
            std::fs::read_to_string(&pass_marker)
                .unwrap()
                .lines()
                .count(),
            1
        );

        // Second run on the same head_sha: first check hits cache (not re-executed),
        // second check re-runs and now passes.
        std::fs::write(&fail_flag, "ok").unwrap();
        let second = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &cache,
        );
        assert_eq!(second.report.status, "passed");
        assert!(second.report.checks[0].passed);
        assert!(second.report.checks[1].passed);
        assert_eq!(
            std::fs::read_to_string(&pass_marker)
                .unwrap()
                .lines()
                .count(),
            1,
            "already-passing check must be served from StageCache on retry"
        );

        // Third run: all checks hit cache and return immediately without re-running.
        std::fs::remove_file(&fail_flag).unwrap();
        let third = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &cache,
        );
        assert_eq!(third.report.status, "passed");
        assert_eq!(third.report.checks.len(), 2);

        // Expired cached entries must miss and re-execute the gate.
        let key = static_gate_cache_key(
            &head_sha,
            &cfg.checks[0],
            SandboxMode::Worktree,
            "ubuntu:24.04",
        );
        let stale = CachedStaticGate {
            cached_at_unix_secs: now_unix_secs().saturating_sub(STATIC_GATE_CACHE_TTL_SECS + 10),
            result: third.report.checks[0].clone(),
        };
        cache.put(
            &key,
            "static_gate:always-pass",
            &serde_json::to_string(&stale).unwrap(),
        );
        let fourth = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &cache,
        );
        assert_eq!(fourth.report.status, "passed");
        assert_eq!(
            std::fs::read_to_string(&pass_marker)
                .unwrap()
                .lines()
                .count(),
            2,
            "expired static-gate cache entry must be re-executed"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_static_gate_timeout_sets_infra_error_without_verified_finding() {
        let (repo, head_sha) = make_temp_git_repo();
        let changed = vec![ChangedFile {
            path: "src/main.rs".to_string(),
            old_path: None,
            status: "M".to_string(),
            is_test: false,
            added: 1,
            deleted: 0,
        }];
        let cfg = StaticGatesConfig {
            checks: vec![StaticGateCheckConfig {
                name: "slow-check".to_string(),
                command: "sleep 10".to_string(),
                paths: vec!["src/**".to_string()],
                timeout_secs: 1,
                blocking: true,
            }],
        };
        let no_cache = StageCache::new(false);
        let outcome = run_static_gates(
            &repo,
            &head_sha,
            &changed,
            &cfg,
            false,
            SandboxMode::Worktree,
            "ubuntu:24.04",
            Instant::now() + Duration::from_secs(30),
            &no_cache,
        );
        assert_eq!(outcome.report.status, "failed");
        assert!(outcome.infra_error);
        assert!(outcome.blocking_findings.is_empty());
        assert_eq!(outcome.report.checks[0].exit_code, 124);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_static_gate_matches_rename_old_path() {
        let check = StaticGateCheckConfig {
            name: "core-check".to_string(),
            command: "true".to_string(),
            paths: vec!["packages/core/**".to_string()],
            timeout_secs: 10,
            blocking: true,
        };
        let renamed = vec![ChangedFile {
            path: "packages/shared/src/format.ts".to_string(),
            old_path: Some("packages/core/src/format.ts".to_string()),
            status: "R100".to_string(),
            is_test: false,
            added: 0,
            deleted: 0,
        }];
        let matched = matching_changed_files(&check, &renamed);
        assert_eq!(matched, vec!["packages/shared/src/format.ts"]);
    }

    #[test]
    fn test_self_contained_checkout_has_own_git_dir_and_exact_head() {
        let (repo, head_sha) = make_temp_git_repo();
        let checkout_dir = repo.join(".worktrees").join("self-contained-test");
        let guard = create_self_contained_checkout(&repo, &checkout_dir, &head_sha).unwrap();
        assert!(guard.path.join(".git").is_dir());
        let out = Command::new("git")
            .arg("-C")
            .arg(&guard.path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), head_sha);
        drop(guard);
        assert!(!checkout_dir.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
