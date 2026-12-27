use crate::kagami::{KagamiIndex, TargetSymbolNewness};
use crate::process::group_output;
use crate::worktree_pool;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    Auto,
    Worktree,
    Container,
}

pub fn resolve_effective_sandbox(mode: SandboxMode, is_ci: bool) -> SandboxMode {
    match mode {
        SandboxMode::Auto => {
            if is_ci {
                SandboxMode::Container
            } else {
                SandboxMode::Worktree
            }
        }
        other => other,
    }
}

#[derive(Debug, Clone)]
pub struct ReproProposal {
    pub finding_id: String,
    pub target_file: String,
    pub target_lines: [usize; 2],
    pub base_target_file: Option<String>,
    pub test_patch: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReproFailureKind {
    #[default]
    Other,
    PatchApply,
    CompileError,
    Timeout,
    OomKilled,
    NoTestsExecuted,
    RunnerInfra,
}

#[derive(Debug, Clone)]
pub struct ReproOutcome {
    pub verified: bool,
    pub infra_error: bool,
    pub failure_kind: ReproFailureKind,
    pub evidence: String,
    pub failure_reason: Option<String>,
}

struct ContainerGuard(String);
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = group_output(
            Command::new("docker").args(["rm", "--force", &self.0]),
            Some(Instant::now() + Duration::from_secs(5)),
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn verify_repro(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
    proposal: &ReproProposal,
    sandbox: SandboxMode,
    sandbox_image: &str,
    timeout: Duration,
    kagami: Option<&KagamiIndex>,
) -> ReproOutcome {
    if proposal.test_patch.trim().is_empty() {
        return ReproOutcome {
            verified: false,
            infra_error: false,
            failure_kind: ReproFailureKind::Other,
            evidence: String::new(),
            failure_reason: Some("empty test_patch".into()),
        };
    }
    const MIN_CMD_TIMEOUT: Duration = Duration::from_secs(5);
    let repro_deadline = Instant::now() + timeout;
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let repo = repo.as_path();
    let is_ci = std::env::var("CI").is_ok_and(|v| v == "true" || v == "1");
    let effective_sandbox = resolve_effective_sandbox(sandbox, is_ci);
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let checkout = |side: &str, sha: &str| {
        let kind = format!("repro-{side}");
        if effective_sandbox == SandboxMode::Container {
            worktree_pool::acquire_ephemeral_in(
                repo,
                &repo.join(".worktrees"),
                &kind,
                sha,
                Some(repro_deadline),
            )
        } else {
            worktree_pool::acquire_slot_until(repo, &kind, sha, Some(repro_deadline))
        }
    };
    let head_guard = match checkout("head", head_sha) {
        Ok(g) => g,
        Err(e) => {
            return ReproOutcome {
                verified: false,
                infra_error: true,
                failure_kind: ReproFailureKind::RunnerInfra,
                evidence: String::new(),
                failure_reason: Some(format!("create head worktree: {e}")),
            };
        }
    };
    let uninit_head_submodules =
        try_hydrate_submodules_offline(repo, head_guard.path(), repro_deadline);
    if !uninit_head_submodules.is_empty() {
        return ReproOutcome {
            verified: false,
            infra_error: false,
            failure_kind: ReproFailureKind::Other,
            evidence: String::new(),
            failure_reason: Some(format!(
                "repro skipped: uninitialized submodule(s) in head worktree ({}); run `git submodule update --init` in the repository",
                uninit_head_submodules.join(", ")
            )),
        };
    }
    if let Err(e) = apply_patch(head_guard.path(), &proposal.test_patch) {
        return ReproOutcome {
            verified: false,
            infra_error: false,
            failure_kind: ReproFailureKind::PatchApply,
            evidence: String::new(),
            failure_reason: Some(format!("apply repro patch on head: {e}")),
        };
    }
    // Security: always use host-discovered test command, never an arbitrary model-supplied shell command
    let patch_targets = extract_patch_test_targets(&proposal.test_patch);
    let Some((cmd_str, narrowed_to_patch)) = discover_targeted_test_cmd_for_patch(
        head_guard.path(),
        &proposal.target_file,
        &patch_targets,
    ) else {
        return ReproOutcome {
            verified: false,
            infra_error: true,
            failure_kind: ReproFailureKind::RunnerInfra,
            evidence: String::new(),
            failure_reason: Some("could not discover targeted test command".into()),
        };
    };
    let head_budget = repro_deadline.saturating_duration_since(Instant::now());
    if head_budget.is_zero() || (timeout >= MIN_CMD_TIMEOUT && head_budget < MIN_CMD_TIMEOUT) {
        return ReproOutcome {
            verified: false,
            infra_error: true,
            failure_kind: ReproFailureKind::Timeout,
            evidence: String::new(),
            failure_reason: Some("repro timeout budget exhausted before head verification".into()),
        };
    }
    let head_container = container_name(run_id, &proposal.finding_id, "head");
    let head_res = run_test_command(
        head_guard.path(),
        head_guard.build_cache(),
        &cmd_str,
        effective_sandbox,
        sandbox_image,
        head_budget,
        &head_container,
    );
    if head_res.infra_or_compile_error {
        let reason = match head_res.failure_kind {
            ReproFailureKind::CompileError => {
                format!(
                    "repro failed to compile on head (exit {})",
                    head_res.exit_code
                )
            }
            ReproFailureKind::Timeout => format!(
                "repro timed out after {}s on head (exit {})",
                head_budget.as_secs().max(5),
                head_res.exit_code
            ),
            ReproFailureKind::OomKilled => {
                format!(
                    "repro killed by OOM/SIGKILL on head (exit {})",
                    head_res.exit_code
                )
            }
            ReproFailureKind::NoTestsExecuted => {
                format!(
                    "repro executed no tests on head (exit {})",
                    head_res.exit_code
                )
            }
            ReproFailureKind::RunnerInfra
            | ReproFailureKind::Other
            | ReproFailureKind::PatchApply => {
                format!(
                    "repro test runner infra error on head (exit {})",
                    head_res.exit_code
                )
            }
        };
        return ReproOutcome {
            verified: false,
            infra_error: head_res.infra_error,
            failure_kind: head_res.failure_kind,
            evidence: head_res.excerpt,
            failure_reason: Some(reason),
        };
    }
    if head_res.exit_code == 0 {
        return ReproOutcome {
            verified: false,
            infra_error: false,
            failure_kind: ReproFailureKind::Other,
            evidence: head_res.excerpt,
            failure_reason: Some("repro test passed on head (bug not reproduced)".into()),
        };
    }
    let base_remaining = repro_deadline.saturating_duration_since(Instant::now());
    if base_remaining.is_zero() {
        return ReproOutcome {
            verified: false,
            infra_error: true,
            failure_kind: ReproFailureKind::Timeout,
            evidence: head_res.excerpt,
            failure_reason: Some("repro timeout budget exhausted before base verification".into()),
        };
    }
    // Differential check on base: fail closed if base worktree cannot be created (F-003)
    let base_guard = match checkout("base", base_sha) {
        Ok(g) => g,
        Err(e) => {
            return ReproOutcome {
                verified: false,
                infra_error: true,
                failure_kind: ReproFailureKind::RunnerInfra,
                evidence: head_res.excerpt,
                failure_reason: Some(format!("create base worktree failed: {e}")),
            };
        }
    };
    let uninit_base_submodules =
        try_hydrate_submodules_offline(repo, base_guard.path(), repro_deadline);
    if !uninit_base_submodules.is_empty() {
        return ReproOutcome {
            verified: false,
            infra_error: false,
            failure_kind: ReproFailureKind::Other,
            evidence: head_res.excerpt,
            failure_reason: Some(format!(
                "repro skipped on base: uninitialized submodule(s) in base worktree ({}); run `git submodule update --init` in the repository",
                uninit_base_submodules.join(", ")
            )),
        };
    }
    let mut used_inapplicable_new_code = false;
    let base_status = if let Err(apply_err) = apply_patch(base_guard.path(), &proposal.test_patch) {
        if let Some(status) = classify_base_inapplicability(
            repo,
            base_sha,
            proposal,
            kagami,
            "repro patch does not apply on base",
        ) {
            if repro_deadline
                .saturating_duration_since(Instant::now())
                .is_zero()
            {
                return ReproOutcome {
                    verified: false,
                    infra_error: true,
                    failure_kind: ReproFailureKind::Timeout,
                    evidence: head_res.excerpt,
                    failure_reason: Some(
                        "repro timeout budget exhausted during base applicability check".into(),
                    ),
                };
            }
            used_inapplicable_new_code = true;
            status
        } else {
            return ReproOutcome {
                verified: false,
                infra_error: false,
                failure_kind: ReproFailureKind::PatchApply,
                evidence: head_res.excerpt,
                failure_reason: Some(format!(
                    "repro patch did not apply on base where target symbol exists: {apply_err}"
                )),
            };
        }
    } else {
        let base_cmd_budget = repro_deadline.saturating_duration_since(Instant::now());
        if base_cmd_budget.is_zero()
            || (timeout >= MIN_CMD_TIMEOUT && base_cmd_budget < MIN_CMD_TIMEOUT)
        {
            return ReproOutcome {
                verified: false,
                infra_error: true,
                failure_kind: ReproFailureKind::Timeout,
                evidence: head_res.excerpt,
                failure_reason: Some(
                    "repro timeout budget exhausted before base verification".into(),
                ),
            };
        }
        let base_container = container_name(run_id, &proposal.finding_id, "base");
        let base_res = run_test_command(
            base_guard.path(),
            base_guard.build_cache(),
            &cmd_str,
            effective_sandbox,
            sandbox_image,
            base_cmd_budget,
            &base_container,
        );
        if base_res.exit_code == 0 && !base_res.infra_or_compile_error {
            "passed on base".to_string()
        } else if base_res.failure_kind == ReproFailureKind::CompileError
            && let Some(status) = classify_base_inapplicability(
                repo,
                base_sha,
                proposal,
                kagami,
                "standalone repro failed to compile on base",
            )
        {
            used_inapplicable_new_code = true;
            status
        } else {
            return ReproOutcome {
                verified: false,
                infra_error: base_res.infra_error,
                failure_kind: base_res.failure_kind,
                evidence: base_res.excerpt,
                failure_reason: Some(
                    "repro test also failed on base (pre-existing or invalid test)".into(),
                ),
            };
        }
    };
    // When relying on inapplicable_new_code without narrowing the test command to the patched
    // test file/function, verify unpatched head passes the same suite so an unrelated pre-existing
    // test failure cannot forge a blocker.
    if used_inapplicable_new_code && !narrowed_to_patch {
        for args in [&["checkout", "--", "."][..], &["clean", "-fd"]] {
            if !group_output(
                worktree_pool::git_cmd(head_guard.path()).args(args),
                Some(repro_deadline),
            )
            .is_ok_and(|out| out.status.success())
            {
                return ReproOutcome {
                    verified: false,
                    infra_error: true,
                    failure_kind: ReproFailureKind::RunnerInfra,
                    evidence: head_res.excerpt,
                    failure_reason: Some("failed to restore unpatched head".into()),
                };
            }
        }
        let remaining = repro_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || (timeout >= MIN_CMD_TIMEOUT && remaining < MIN_CMD_TIMEOUT) {
            return ReproOutcome {
                verified: false,
                infra_error: true,
                failure_kind: ReproFailureKind::Timeout,
                evidence: head_res.excerpt,
                failure_reason: Some(
                    "repro timeout budget exhausted before clean-head verification".into(),
                ),
            };
        }
        let unpatched_container = container_name(run_id, &proposal.finding_id, "head-clean");
        let unpatched_res = run_test_command(
            head_guard.path(),
            head_guard.build_cache(),
            &cmd_str,
            effective_sandbox,
            sandbox_image,
            remaining,
            &unpatched_container,
        );
        if unpatched_res.exit_code != 0 || unpatched_res.infra_or_compile_error {
            return ReproOutcome {
                verified: false,
                infra_error: unpatched_res.infra_error,
                failure_kind: unpatched_res.failure_kind,
                evidence: unpatched_res.excerpt,
                failure_reason: Some(
                    "suite already failed on unpatched head; cannot confirm repro test caused the failure".into(),
                ),
            };
        }
    }
    ReproOutcome {
        verified: true,
        infra_error: false,
        failure_kind: ReproFailureKind::Other,
        evidence: format!(
            "cmd: {cmd_str}\nhead: FAILED (exit {})\nbase: {base_status}\nexcerpt:\n{}",
            head_res.exit_code, head_res.excerpt
        ),
        failure_reason: None,
    }
}

pub(crate) fn classify_base_inapplicability(
    repo: &Path,
    base_sha: &str,
    proposal: &ReproProposal,
    kagami: Option<&KagamiIndex>,
    context_label: &str,
) -> Option<String> {
    let base_check_file = proposal
        .base_target_file
        .as_deref()
        .unwrap_or(&proposal.target_file);
    // A successful empty lookup means absence; a failed lookup proves nothing.
    if crate::git::tree_entry(repo, base_sha, base_check_file)
        .ok()?
        .is_empty()
    {
        return Some(format!(
            "inapplicable_new_code (target file absent on base; {context_label})"
        ));
    }
    let kagami = kagami?;
    match kagami.classify_target_symbol_newness(
        &proposal.target_file,
        proposal.target_lines,
        proposal.base_target_file.as_deref(),
    ) {
        TargetSymbolNewness::NewInHead { symbols } => Some(format!(
            "inapplicable_new_code (target symbol(s) {} absent on base; {context_label})",
            symbols.join(", ")
        )),
        TargetSymbolNewness::ExistedOnBase { .. } | TargetSymbolNewness::Unknown => None,
    }
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

pub fn container_name(run_id: u128, finding_id: &str, side: &str) -> String {
    format!("kantei-{run_id}-{}-{side}", sanitize_id(finding_id))
}

/// Detects uninitialized git submodules / gitlinks in `repo_or_wt`.
/// Combines `git submodule status` (lines prefixed with `-`) and gitlink index entries
/// (mode `160000`) whose checkout directory is missing or empty.
pub(crate) fn detect_uninitialized_submodules(repo_or_wt: &Path) -> Vec<String> {
    let mut uninit: Vec<String> = Vec::new();

    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_or_wt)
        .args(["submodule", "status"])
        .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(rest) = line.strip_prefix('-') {
                let mut parts = rest.split_whitespace();
                let _sha = parts.next();
                if let Some(sub_path) = parts.next()
                    && !sub_path.is_empty()
                {
                    uninit.push(sub_path.to_string());
                }
            }
        }
    }

    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_or_wt)
        .args(["ls-files", "--stage"])
        .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(rest) = line.strip_prefix("160000 ")
                && let Some((_, path)) = rest.split_once('\t')
            {
                let sub_dir = repo_or_wt.join(path);
                let is_empty = std::fs::read_dir(&sub_dir)
                    .map(|mut rd| rd.next().is_none())
                    .unwrap_or(true);
                if is_empty {
                    uninit.push(path.to_string());
                }
            }
        }
    }

    uninit.sort();
    uninit.dedup();
    uninit
}

fn submodule_name_for_path(worktree: &Path, sub_path: &str) -> String {
    if let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args([
            "config",
            "--file",
            ".gitmodules",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ])
        .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((key, val)) = line.split_once(' ')
                && val.trim() == sub_path
                && let Some(name) = key
                    .strip_prefix("submodule.")
                    .and_then(|s| s.strip_suffix(".path"))
            {
                return name.to_string();
            }
        }
    }
    sub_path.to_string()
}

/// Attempts to populate uninitialized submodules in `worktree` strictly offline from
/// already-initialized checkouts in `parent_repo`. Returns any submodule paths that
/// remain uninitialized after the offline attempt.
pub(crate) fn try_hydrate_submodules_offline(
    parent_repo: &Path,
    worktree: &Path,
    deadline: Instant,
) -> Vec<String> {
    let uninit = detect_uninitialized_submodules(worktree);
    if uninit.is_empty() {
        return Vec::new();
    }
    for sub_path in &uninit {
        let parent_sub = parent_repo.join(sub_path);
        let parent_has_checkout = parent_sub.join(".git").exists()
            && std::fs::read_dir(&parent_sub)
                .map(|mut rd| rd.next().is_some())
                .unwrap_or(false);
        if !parent_has_checkout {
            continue;
        }
        let sub_name = submodule_name_for_path(worktree, sub_path);
        let url_override = format!("submodule.{sub_name}.url={}", parent_sub.display());
        let mut git = worktree_pool::git_cmd(worktree);
        git.args([
            "-c",
            "protocol.file.allow=always",
            "-c",
            &url_override,
            "submodule",
            "update",
            "--init",
            "--",
        ])
        .arg(sub_path);
        let _ = group_output(&mut git, Some(deadline));
    }
    detect_uninitialized_submodules(worktree)
}

fn apply_patch(worktree: &Path, patch: &str) -> Result<()> {
    use std::io::Write;
    let mut git = Command::new("git");
    git.arg("-C")
        .arg(worktree)
        .args(["apply", "--whitespace=nowarn"]);
    // Count generated hunk lines locally. For multi-file unified diffs without
    // diff --git headers, --recount can swallow the next file's ---/+++ lines.
    if patch
        .lines()
        .filter(|line| line.starts_with("+++ "))
        .count()
        == 1
    {
        git.arg("--recount");
    }
    let mut child = git
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn git apply")?;
    let stdin = child
        .stdin
        .as_mut()
        .context("pipe repro patch to git apply")?;
    let sent = writeln!(stdin, "{}", patch.strip_suffix('\n').unwrap_or(patch));
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    sent.context("write repro patch")
}

#[derive(Debug, Default)]
struct PatchTestTargets {
    new_test_files: Vec<String>,
    modified_test_files: Vec<String>,
    rust_fns: Vec<String>,
    rust_files: Vec<String>,
    go_fns: Vec<String>,
    py_fns: Vec<String>,
}

fn is_safe_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_rel_path(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && !s.contains("..")
        && !s.contains('\n')
        && !s.contains('\r')
}

fn is_runnable_test_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let base = Path::new(&lower)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base.is_empty() {
        return false;
    }
    let js_ts_test = [
        ".test.ts",
        ".test.tsx",
        ".test.js",
        ".test.jsx",
        ".test.mjs",
        ".test.cjs",
        "_test.ts",
        "_test.tsx",
        "_test.js",
        "_test.jsx",
        "_test.mjs",
        "_test.cjs",
        ".spec.ts",
        ".spec.tsx",
        ".spec.js",
        ".spec.jsx",
        ".spec.mjs",
        ".spec.cjs",
        "_spec.ts",
        "_spec.tsx",
        "_spec.js",
        "_spec.jsx",
        "_spec.mjs",
        "_spec.cjs",
    ]
    .iter()
    .any(|suf| base.ends_with(suf));
    js_ts_test
        || base.ends_with("_test.py")
        || (base.starts_with("test_") && base.ends_with(".py"))
        || base.ends_with("_test.go")
        || (base.ends_with(".rs")
            && (lower.starts_with("tests/") || lower.contains("/tests/"))
            && base != "mod.rs"
            && base != "common.rs")
}

fn extract_patch_test_targets(patch: &str) -> PatchTestTargets {
    let mut targets = PatchTestTargets::default();
    let mut prev_minus_dev_null = false;
    let mut saw_rust_test_attr = false;
    for line in patch.lines() {
        if line.starts_with("--- ") {
            prev_minus_dev_null = line.trim() == "--- /dev/null";
            saw_rust_test_attr = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let p = rest
                .split('\t')
                .next()
                .unwrap_or(rest)
                .trim()
                .trim_matches('"');
            let rel = p.strip_prefix("b/").unwrap_or(p);
            if is_safe_rel_path(rel) && rel.ends_with(".rs") {
                targets.rust_files.push(rel.to_string());
            }
            if rel != "/dev/null" && is_safe_rel_path(rel) && is_runnable_test_file(rel) {
                if prev_minus_dev_null {
                    targets.new_test_files.push(rel.to_string());
                } else {
                    targets.modified_test_files.push(rel.to_string());
                }
            }
            prev_minus_dev_null = false;
            saw_rust_test_attr = false;
            continue;
        }
        if line.starts_with("@@ ") || line.starts_with("diff --git ") {
            saw_rust_test_attr = false;
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        let t = added.trim();
        if t.contains("#[test]") || t.contains("#[tokio::test") || t.contains("#[actix_rt::test") {
            saw_rust_test_attr = true;
            continue;
        }
        if saw_rust_test_attr && t.starts_with("#[") {
            continue;
        }
        if let Some(after_fn) = t
            .strip_prefix("fn ")
            .or_else(|| t.strip_prefix("async fn "))
            .or_else(|| t.strip_prefix("pub fn "))
            .or_else(|| t.strip_prefix("pub async fn "))
        {
            let name: String = after_fn
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if is_safe_ident(&name) && (saw_rust_test_attr || name.starts_with("test_")) {
                targets.rust_fns.push(name);
            }
            saw_rust_test_attr = false;
            continue;
        }
        if !t.is_empty() && !t.starts_with("//") {
            saw_rust_test_attr = false;
        }
        if let Some(after_func) = t.strip_prefix("func ") {
            let name: String = after_func
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.starts_with("Test") && is_safe_ident(&name) {
                targets.go_fns.push(name);
            }
        }
        if let Some(after_def) = t
            .strip_prefix("def ")
            .or_else(|| t.strip_prefix("async def "))
        {
            let name: String = after_def
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.starts_with("test_") && is_safe_ident(&name) {
                targets.py_fns.push(name);
            }
        }
    }
    targets.rust_fns.sort();
    targets.rust_fns.dedup();
    targets.go_fns.sort();
    targets.go_fns.dedup();
    targets.py_fns.sort();
    targets.py_fns.dedup();
    targets
}

fn discover_targeted_test_cmd_for_patch(
    worktree: &Path,
    target_file: &str,
    targets: &PatchTestTargets,
) -> Option<(String, bool)> {
    // A consumer may exercise a defect in a different package. Run its
    // test there, not in the package containing the reported line.
    let runner_file = match (
        targets.new_test_files.as_slice(),
        targets.modified_test_files.as_slice(),
        targets.rust_files.as_slice(),
    ) {
        ([file], [], _) | ([], [file], _) => file.as_str(),
        ([], [], [file]) if !targets.rust_fns.is_empty() => file.as_str(),
        _ => target_file,
    };
    let full = worktree.join(runner_file);
    let ext = full.extension()?.to_str()?;
    let mut cur = full.parent()?;
    while cur.starts_with(worktree) {
        if ext == "rs" && cur.join("Cargo.toml").exists() {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let cd_prefix = if rel_mod.as_os_str().is_empty() {
                String::new()
            } else {
                format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy()))
            };
            let manifest = std::fs::read_to_string(cur.join("Cargo.toml"))
                .ok()?
                .parse::<toml::Table>()
                .ok()?;
            let pkg_flag = manifest
                .get("package")
                .and_then(|p| p.get("name")?.as_str())
                .map(|pkg| format!(" -p {}", shell_quote(pkg)))
                .unwrap_or_default();
            // A function filter alone still builds every test target in the package.
            let mut selector = String::new();
            if let [file] = targets.rust_files.as_slice()
                && let Ok(rel) = worktree.join(file).strip_prefix(cur)
            {
                let library_module = rel.starts_with("src")
                    && cur.join("src/lib.rs").is_file()
                    && !cur.join("src/main.rs").exists()
                    && !cur.join("src/bin").exists()
                    && !manifest.contains_key("bin");
                if rel == Path::new("src/lib.rs") || library_module {
                    selector = " --lib".into();
                } else if let Ok(test) = rel.strip_prefix("tests") {
                    let name = match (test.parent(), test.file_name()?.to_str()?) {
                        (Some(parent), _) if parent == Path::new("") => test.file_stem(),
                        (Some(parent), "main.rs") if parent.components().count() == 1 => {
                            parent.file_name()
                        }
                        _ => None,
                    };
                    if let Some(name) = name.and_then(|n| n.to_str())
                        && !name.starts_with('-')
                        && is_safe_ident(&name.replace('-', "_"))
                    {
                        selector = format!(" --test {name}");
                    }
                }
            }
            let mut narrowed =
                selector.starts_with(" --test ") && targets.new_test_files.len() == 1;
            if let [name] = targets.rust_fns.as_slice() {
                selector.push(' ');
                selector.push_str(name);
                narrowed = true;
            }
            return Some((
                format!("{cd_prefix}cargo test{pkg_flag}{selector} -- --nocapture"),
                narrowed,
            ));
        }
        if ext == "go" && cur.join("go.mod").exists() {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let rel_dir = full.parent()?.strip_prefix(cur).ok()?;
            let pkg_path = if rel_dir.as_os_str().is_empty() {
                ".".to_string()
            } else {
                shell_quote(&format!("./{}", rel_dir.to_string_lossy()))
            };
            let cd_prefix = if rel_mod.as_os_str().is_empty() {
                String::new()
            } else {
                format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy()))
            };
            if !targets.go_fns.is_empty() {
                let pat = format!("^({})$", targets.go_fns.join("|"));
                return Some((
                    format!(
                        "{cd_prefix}go test -race -count=1 -run {} {pkg_path}",
                        shell_quote(&pat)
                    ),
                    true,
                ));
            }
            return Some((
                format!("{cd_prefix}go test -race -count=1 {pkg_path}"),
                false,
            ));
        }
        if matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs")
            && cur.join("package.json").exists()
        {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let cd_prefix = if rel_mod.as_os_str().is_empty() {
                String::new()
            } else {
                format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy()))
            };
            let rel_new_tests: Vec<String> = targets
                .new_test_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let rel_mod_tests: Vec<String> = targets
                .modified_test_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let mut all_tests = rel_new_tests.clone();
            all_tests.extend(rel_mod_tests.iter().cloned());
            // Narrowed only when every targeted test file is brand new (no pre-existing tests inside)
            let narrowed = !rel_new_tests.is_empty() && rel_mod_tests.is_empty();
            let file_args = if !all_tests.is_empty() {
                format!(" {}", all_tests.join(" "))
            } else {
                String::new()
            };
            if cur.join("node_modules/.bin/vitest").exists() {
                return Some((
                    format!("{cd_prefix}./node_modules/.bin/vitest run{file_args}"),
                    narrowed,
                ));
            }
            return Some((format!("{cd_prefix}bun test{file_args}"), narrowed));
        }
        if ext == "py" && (cur.join("pyproject.toml").exists() || cur.join("pytest.ini").exists()) {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let cd_prefix = if rel_mod.as_os_str().is_empty() {
                String::new()
            } else {
                format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy()))
            };
            let bin = if cur.join(".venv/bin/pytest").exists() {
                ".venv/bin/pytest"
            } else {
                "pytest"
            };
            let rel_new_tests: Vec<String> = targets
                .new_test_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let rel_mod_tests: Vec<String> = targets
                .modified_test_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let mut all_tests = rel_new_tests.clone();
            all_tests.extend(rel_mod_tests.iter().cloned());
            let mut extra = String::new();
            if !all_tests.is_empty() {
                extra.push(' ');
                extra.push_str(&all_tests.join(" "));
            }
            if !targets.py_fns.is_empty() {
                let expr = targets.py_fns.join(" or ");
                extra.push_str(&format!(" -k {}", shell_quote(&expr)));
            }
            let narrowed = !targets.py_fns.is_empty()
                || (!rel_new_tests.is_empty() && rel_mod_tests.is_empty());
            return Some((format!("{cd_prefix}{bin} -q{extra}"), narrowed));
        }
        if cur == worktree {
            break;
        }
        cur = cur.parent()?;
    }
    None
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

struct CmdRunResult {
    exit_code: i32,
    excerpt: String,
    infra_or_compile_error: bool,
    infra_error: bool,
    failure_kind: ReproFailureKind,
}

fn has_nonzero_cargo_running(lower: &str) -> bool {
    lower.lines().any(|line| {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("running ") else {
            return false;
        };
        let mut parts = rest.split_whitespace();
        let Some(num_str) = parts.next() else {
            return false;
        };
        let Some(unit) = parts.next() else {
            return false;
        };
        num_str.parse::<usize>().is_ok_and(|n| n > 0) && (unit == "test" || unit == "tests")
    })
}

fn run_test_command(
    worktree: &Path,
    cargo_target: Option<PathBuf>,
    cmd_str: &str,
    sandbox: SandboxMode,
    sandbox_image: &str,
    timeout: Duration,
    container_name: &str,
) -> CmdRunResult {
    let effective_secs = timeout.as_secs().max(5);
    let effective_timeout = Duration::from_secs(effective_secs);
    let secs = effective_secs.to_string();
    let mut oom_killed = false;
    let cmd_start = Instant::now();
    let output = match sandbox {
        SandboxMode::Container => {
            let _guard = ContainerGuard(container_name.to_string());
            let mut docker = Command::new("docker");
            docker.args([
                "run",
                "--name",
                container_name,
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
                "--entrypoint",
                "",
                "-v",
                &format!("{}:/work:rw", worktree.display()),
                "-w",
                "/work",
                sandbox_image,
                "timeout",
                &secs,
                "sh",
                "-c",
                cmd_str,
            ]);
            let out = group_output(&mut docker, Some(cmd_start + effective_timeout));
            if let Ok(insp) = group_output(
                Command::new("docker").args([
                    "inspect",
                    "--format",
                    "{{.State.OOMKilled}}",
                    container_name,
                ]),
                Some(Instant::now() + Duration::from_secs(5)),
            ) {
                oom_killed = String::from_utf8_lossy(&insp.stdout).trim() == "true";
            }
            out
        }
        SandboxMode::Auto | SandboxMode::Worktree => {
            let mut cmd = Command::new("timeout");
            if cmd_str.contains("cargo test")
                && let Some(target) = cargo_target
            {
                cmd.env("CARGO_TARGET_DIR", target);
            }
            cmd.args(["--kill-after=5", &secs, "sh", "-c", cmd_str])
                .current_dir(worktree);
            group_output(&mut cmd, None)
        }
    };
    let elapsed = cmd_start.elapsed();
    match output {
        Ok(out) => {
            let signal: Option<i32> = {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    out.status.signal()
                }
                #[cfg(not(unix))]
                {
                    None
                }
            };
            let code = out
                .status
                .code()
                .unwrap_or_else(|| signal.map(|s| 128 + s).unwrap_or(1));
            let killed_by_term_or_kill = matches!(signal, Some(9 | 15));
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let excerpt = combined
                .lines()
                .rev()
                .take(40)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            let lower = combined.to_ascii_lowercase();
            let is_go_test = cmd_str
                .split("&&")
                .any(|part| part.trim_start().starts_with("go test "));
            let compile_error = lower.contains("could not compile")
                || (is_go_test && lower.contains("[setup failed]"))
                || lower.contains("build failed")
                || lower.contains("syntaxerror:")
                || lower.contains("cannot find module")
                || lower.contains("error: cannot find package")
                || lower.contains("importerror:")
                || lower.contains("modulenotfounderror:");
            let is_pytest = cmd_str.contains("pytest");
            // Pytest exits 2 on collection-time ImportError/SyntaxError; keep those classified as
            // compile_error (not infra_error) so base inapplicable_new_code checks still run,
            // while rejecting interrupts, usage errors (3-4), and zero-tests-collected (5).
            let pytest_non_assertion_exit =
                is_pytest && (matches!(code, 3..=5) || (code == 2 && !compile_error));
            let is_cargo_test = cmd_str.contains("cargo test");
            let cargo_cli_or_manifest_error = lower.contains("could not find `cargo.toml`")
                || lower.contains("failed to parse manifest")
                || lower.contains("did not match any packages")
                || lower.contains("no test target named")
                || lower.contains("no integration test target named")
                || lower.contains("no bin target named")
                || lower.contains("no library targets found")
                || lower.contains("error: manifest path");
            let cargo_has_test_failure_evidence = lower.contains("test result: failed")
                || (has_nonzero_cargo_running(&lower)
                    && (lower.contains("... failed")
                        || lower.contains("failures:")
                        || lower.contains("panicked at")
                        || lower.contains("process didn't exit successfully")
                        || lower.contains("error: test failed")));
            let cargo_non_test_failure =
                is_cargo_test && code != 0 && !compile_error && !cargo_has_test_failure_evidence;
            let no_tests_executed = (is_go_test
                && (lower.contains("[no tests to run]") || lower.contains("[no test files]")))
                || (is_cargo_test && code == 0 && !has_nonzero_cargo_running(&lower))
                || lower.contains("no tests ran")
                || lower.contains("collected 0 items")
                || lower.contains("ran 0 tests")
                || lower.contains("no test files found");
            let go_test_failed =
                is_go_test && combined.lines().any(|l| l.starts_with("--- FAIL: "));
            // Go's PathError with an empty path is an invalid application
            // argument, not a file missing from the checkout.
            let missing_file = lower.lines().any(|line| {
                line.contains("no such file or directory")
                    && !(go_test_failed && line.ends_with("open : no such file or directory"))
            });
            let infra_error = oom_killed
                || killed_by_term_or_kill
                || code == 124
                || code == 126
                || code == 127
                || code == 137
                || pytest_non_assertion_exit
                || cargo_cli_or_manifest_error
                || cargo_non_test_failure
                || no_tests_executed
                || lower.contains("command not found")
                || missing_file;
            let failure_kind = if oom_killed {
                ReproFailureKind::OomKilled
            } else if code == 124
                || ((code == 137 || killed_by_term_or_kill)
                    && elapsed >= effective_timeout.saturating_sub(Duration::from_millis(500)))
            {
                ReproFailureKind::Timeout
            } else if code == 137 || signal == Some(9) {
                ReproFailureKind::OomKilled
            } else if compile_error && !infra_error {
                ReproFailureKind::CompileError
            } else if no_tests_executed {
                ReproFailureKind::NoTestsExecuted
            } else if infra_error {
                ReproFailureKind::RunnerInfra
            } else {
                ReproFailureKind::Other
            };
            CmdRunResult {
                exit_code: code,
                excerpt,
                infra_or_compile_error: infra_error || compile_error,
                infra_error,
                failure_kind,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => CmdRunResult {
            exit_code: 124,
            excerpt: e.to_string(),
            infra_or_compile_error: true,
            infra_error: true,
            failure_kind: ReproFailureKind::Timeout,
        },
        Err(e) => CmdRunResult {
            exit_code: 127,
            excerpt: format!("spawn test runner failed: {e}"),
            infra_or_compile_error: true,
            infra_error: true,
            failure_kind: ReproFailureKind::RunnerInfra,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_container_name_includes_sanitized_finding_id() {
        let a = container_name(1700000000, "F-001", "head");
        let b = container_name(1700000000, "F-002", "head");
        let c = container_name(1700000000, "F-001", "base");
        assert_eq!(a, "kantei-1700000000-F_001-head");
        assert_eq!(b, "kantei-1700000000-F_002-head");
        assert_eq!(c, "kantei-1700000000-F_001-base");
        assert_ne!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn test_verify_repro_inapplicable_new_code_for_new_symbol_in_existing_file() {
        use crate::kagami::{DEFAULT_KAGAMI_TIMEOUT, KagamiAnalysisOptions, KagamiDiffScope};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static REPRO_TEST_SEQ: AtomicUsize = AtomicUsize::new(0);
        let seq = REPRO_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kantei-repro-new-sym-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("create temp repo");
        std::fs::write(dir.join(".gitignore"), ".worktrees/\n").expect("write .gitignore");

        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git(&["init", "-q"]);
        git(&["config", "user.name", "Kantei Test"]);
        git(&["config", "user.email", "test@kantei.local"]);
        git(&["config", "commit.gpgsign", "false"]);

        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"repro-demo","type":"module"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("src/math.js"),
            "export function existingAdd(a, b) {\n  return a + b;\n}\n",
        )
        .unwrap();
        // Pre-existing unrelated failing test in the same package must NOT forge a blocker
        std::fs::write(
            dir.join("src/unrelated_broken.test.js"),
            "import { test, expect } from \"bun:test\";\ntest(\"unrelated broken\", () => { expect(1).toBe(2); });\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        let base_sha = git(&["rev-parse", "HEAD"]);

        // Add a brand-new buggy symbol inside the SAME existing file src/math.js
        std::fs::write(
            dir.join("src/math.js"),
            "export function existingAdd(a, b) {\n  return a + b;\n}\n\nexport function newSub(a, b) {\n  return a + b;\n}\n",
        )
        .unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "head"]);
        let head_sha = git(&["rev-parse", "HEAD"]);

        let scope = KagamiDiffScope::from_paths(&["src/math.js".to_string()]);
        let (kagami, _pf) = KagamiIndex::build(
            dir.clone(),
            head_sha.clone(),
            base_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        // Standalone repro test imports newSub: fails assertion on head, fails import/compile on base
        let patch = r#"diff --git a/src/repro_new_sub.test.js b/src/repro_new_sub.test.js
new file mode 100644
--- /dev/null
+++ b/src/repro_new_sub.test.js
@@ -0,0 +1,6 @@
+import { test, expect } from "bun:test";
+import { newSub } from "./math.js";
+
+test("newSub subtracts", () => {
+  expect(newSub(5, 2)).toBe(3);
+});
"#;

        let new_sym_proposal = ReproProposal {
            finding_id: "C-001".to_string(),
            target_file: "src/math.js".to_string(),
            target_lines: [5, 7],
            base_target_file: Some("src/math.js".to_string()),
            // Model-generated patches may miscount lines and omit the last LF.
            test_patch: patch.trim_end().replace("+1,6 @@", "+1,5 @@"),
        };
        let outcome = verify_repro(
            &dir,
            &base_sha,
            &head_sha,
            &new_sym_proposal,
            SandboxMode::Worktree,
            "",
            Duration::from_secs(30),
            Some(&kagami),
        );
        assert!(
            outcome.verified,
            "new symbol in existing file should qualify as inapplicable_new_code: {:?}",
            outcome
        );
        assert!(
            outcome.evidence.contains("inapplicable_new_code")
                && outcome.evidence.contains("newSub"),
            "evidence={}",
            outcome.evidence
        );

        assert!(
            classify_base_inapplicability(
                &dir,
                "nonexistent-revision",
                &new_sym_proposal,
                Some(&kagami),
                "base lookup",
            )
            .is_none(),
            "failed Git lookup must not count as new code"
        );

        let missing_package = ReproProposal {
            test_patch: patch.replace("./math.js", "missing-fixture-dependency"),
            ..new_sym_proposal
        };
        let setup = verify_repro(
            &dir,
            &base_sha,
            &head_sha,
            &missing_package,
            SandboxMode::Worktree,
            "",
            Duration::from_secs(30),
            Some(&kagami),
        );
        assert!(!setup.verified, "{setup:?}");
        assert_eq!(
            setup.failure_kind,
            ReproFailureKind::CompileError,
            "{setup:?}"
        );

        // Contrast: targeting an EXISTING symbol (lines 1-3: existingAdd) must NOT bypass base check
        let existing_sym_proposal = ReproProposal {
            finding_id: "C-002".to_string(),
            target_file: "src/math.js".to_string(),
            target_lines: [1, 3],
            base_target_file: Some("src/math.js".to_string()),
            test_patch: patch.to_string(),
        };
        let existing_outcome = verify_repro(
            &dir,
            &base_sha,
            &head_sha,
            &existing_sym_proposal,
            SandboxMode::Worktree,
            "",
            Duration::from_secs(30),
            Some(&kagami),
        );
        assert!(
            !existing_outcome.verified,
            "existing symbol must NOT qualify as inapplicable_new_code: {:?}",
            existing_outcome
        );

        // The import fails on base, before the assertion. The repair turn and
        // rejection note need this diagnostic, not the expected head failure.
        assert_eq!(
            existing_outcome.failure_kind,
            ReproFailureKind::CompileError
        );
        assert!(existing_outcome.evidence.contains("newSub"));
        assert!(!existing_outcome.evidence.contains("newSub subtracts"));

        // Passing repro test for newSub must NOT be verified even when an unrelated test fails
        let passing_patch = r#"diff --git a/src/repro_passing.test.js b/src/repro_passing.test.js
new file mode 100644
--- /dev/null
+++ b/src/repro_passing.test.js
@@ -0,0 +1,6 @@
+import { test, expect } from "bun:test";
+import { newSub } from "./math.js";
+
+test("newSub returns sum", () => {
+  expect(newSub(5, 2)).toBe(7);
+});
"#;
        let passing_proposal = ReproProposal {
            finding_id: "C-003".to_string(),
            target_file: "src/math.js".to_string(),
            target_lines: [5, 7],
            base_target_file: Some("src/math.js".to_string()),
            test_patch: passing_patch.to_string(),
        };
        let passing_outcome = verify_repro(
            &dir,
            &base_sha,
            &head_sha,
            &passing_proposal,
            SandboxMode::Worktree,
            "",
            Duration::from_secs(30),
            Some(&kagami),
        );
        assert!(
            !passing_outcome.verified,
            "passing repro test must NOT verify even when unrelated suite test fails: {:?}",
            passing_outcome
        );

        let worktrees = git(&["worktree", "list", "--porcelain"]);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        for side in ["head", "base"] {
            let slot = dir.join(format!(".worktrees/kantei-repro-{side}-slot-0"));
            assert!(
                !slot.try_exists().unwrap(),
                "left behind: {}",
                slot.display()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_discover_targeted_test_cmd_ignores_fixture_files_and_targets_modified_test_suites() {
        let dir = std::env::temp_dir().join(format!(
            "kantei-repro-fixture-target-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("py/tests/fixtures")).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"name":"demo"}"#).unwrap();
        std::fs::write(
            dir.join("py/pyproject.toml"),
            "[project]\nname = \"pydemo\"\n",
        )
        .unwrap();

        // A co-located manifest must not redirect another runner to its full suite.
        for root in [&dir, &dir.join("py"), &dir.join("app")] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        }
        // JS patch: adds a new fixture AND edits an existing test file
        let js_patch = concat!(
            "diff --git a/src/fixtures/repro-input.ts b/src/fixtures/repro-input.ts\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/src/fixtures/repro-input.ts\n",
            "@@ -0,0 +1 @@\n",
            "+export const sample = 1;\n",
            "diff --git a/src/parser.test.ts b/src/parser.test.ts\n",
            "--- a/src/parser.test.ts\n",
            "+++ b/src/parser.test.ts\n",
            "@@ -1,1 +1,2 @@\n",
            "+test('repro', () => {});\n",
        );
        let js_targets = extract_patch_test_targets(js_patch);
        assert!(js_targets.new_test_files.is_empty());
        assert_eq!(js_targets.modified_test_files, vec!["src/parser.test.ts"]);
        let (js_cmd, js_narrowed) =
            discover_targeted_test_cmd_for_patch(&dir, "src/parser.ts", &js_targets).unwrap();
        assert!(js_cmd.contains("src/parser.test.ts"), "js_cmd={js_cmd}");
        assert!(
            !js_cmd.contains("repro-input.ts"),
            "fixture must not be targeted: {js_cmd}"
        );
        assert!(
            !js_narrowed,
            "modified existing test suite must keep clean-head guard enabled"
        );

        // Python patch: adds a fixture inside tests/fixtures/ AND edits tests/test_api.py
        let py_patch = concat!(
            "diff --git a/py/tests/fixtures/data.py b/py/tests/fixtures/data.py\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/py/tests/fixtures/data.py\n",
            "@@ -0,0 +1 @@\n",
            "+DATA = 1\n",
            "diff --git a/py/tests/test_api.py b/py/tests/test_api.py\n",
            "--- a/py/tests/test_api.py\n",
            "+++ b/py/tests/test_api.py\n",
            "@@ -1,1 +1,2 @@\n",
            "+def test_repro_bug():\n",
            "+    assert False\n",
        );
        let py_targets = extract_patch_test_targets(py_patch);
        assert!(py_targets.new_test_files.is_empty());
        assert_eq!(py_targets.modified_test_files, vec!["py/tests/test_api.py"]);
        let (py_cmd, py_narrowed) =
            discover_targeted_test_cmd_for_patch(&dir, "py/api.py", &py_targets).unwrap();
        assert!(
            py_cmd.contains("pytest -q 'tests/test_api.py'"),
            "py_cmd={py_cmd}"
        );
        assert!(
            !py_cmd.contains("fixtures/data.py"),
            "fixture must not be targeted: {py_cmd}"
        );
        assert!(py_cmd.contains("test_repro_bug"), "py_cmd={py_cmd}");
        assert!(py_narrowed);

        std::fs::create_dir_all(dir.join("app/cli")).unwrap();
        std::fs::write(dir.join("app/go.mod"), "module demo\n").unwrap();
        let go = extract_patch_test_targets(
            "--- /dev/null\n+++ b/app/cli/main_test.go\n+func TestOutput(t *testing.T) {}\n",
        );
        let (cmd, narrowed) =
            discover_targeted_test_cmd_for_patch(&dir, "app/output.go", &go).unwrap();
        assert!(narrowed);
        assert_eq!(
            cmd,
            "cd 'app' && go test -race -count=1 -run '^(TestOutput)$' './cli'"
        );

        // Bun underscore test naming (`parser_test.ts`, `parser_spec.ts`) is recognized & narrowed
        let bun_underscore_patch = concat!(
            "diff --git a/src/parser_test.ts b/src/parser_test.ts\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/src/parser_test.ts\n",
            "@@ -0,0 +1 @@\n",
            "+test('underscore', () => {});\n",
        );
        let bun_u_targets = extract_patch_test_targets(bun_underscore_patch);
        assert_eq!(bun_u_targets.new_test_files, vec!["src/parser_test.ts"]);
        let (bun_u_cmd, bun_u_narrowed) =
            discover_targeted_test_cmd_for_patch(&dir, "src/parser.ts", &bun_u_targets).unwrap();
        assert!(
            bun_u_cmd.contains("src/parser_test.ts"),
            "bun_u_cmd={bun_u_cmd}"
        );
        assert!(bun_u_narrowed);
        assert!(is_runnable_test_file("src/parser_spec.ts"));

        // Pytest exit 2 with ImportError is a compile_error (NOT infra_error) so base new-code checks run,
        // while pytest exit 5 (no tests collected) is an infra_error.
        let py_import_err = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"ImportError: cannot import name parse_json\" >&2; exit 2' # pytest",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-py-import",
        );
        assert!(py_import_err.infra_or_compile_error);
        assert!(
            !py_import_err.infra_error,
            "pytest collection ImportError must stay eligible for base new-code check"
        );

        let py_empty = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"no tests ran in 0.01s\"; exit 5' # pytest",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-py-empty",
        );
        assert!(py_empty.infra_or_compile_error);
        assert!(
            py_empty.infra_error,
            "pytest exit 5 must be rejected as infra_error"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_discover_targeted_test_cmd_nested_cargo_workspace() {
        let dir =
            std::env::temp_dir().join(format!("kantei-repro-nested-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("codex-rs/core/src")).unwrap();
        std::fs::create_dir_all(dir.join("codex-rs/producer/src")).unwrap();
        std::fs::write(
            dir.join("codex-rs/producer/Cargo.toml"),
            "[package]\nname = \"producer\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("codex-rs/Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"producer\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("codex-rs/core/Cargo.toml"),
            "[package]\nname = \"codex-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();

        let patch = concat!(
            "diff --git a/codex-rs/core/src/lib.rs b/codex-rs/core/src/lib.rs\n",
            "--- a/codex-rs/core/src/lib.rs\n",
            "+++ b/codex-rs/core/src/lib.rs\n",
            "@@ -1,1 +1,5 @@\n",
            "+#[test]\n",
            "+fn repro_oversized_line() {\n",
            "+    assert_eq!(1, 2);\n",
            "+}\n",
        );
        let targets = extract_patch_test_targets(patch);
        assert_eq!(targets.rust_fns, vec!["repro_oversized_line"]);
        let (cmd, narrowed) =
            discover_targeted_test_cmd_for_patch(&dir, "codex-rs/core/src/lib.rs", &targets)
                .expect("should discover nested cargo command");
        assert!(narrowed);
        assert_eq!(
            cmd,
            "cd 'codex-rs/core' && cargo test -p 'codex-core' --lib repro_oversized_line -- --nocapture"
        );

        for (path, selector) in [
            ("tests/edge-case.rs", "--test edge-case "),
            ("tests/suite/main.rs", "--test suite "),
            ("tests/suite/helper.rs", ""),
            ("src/helper.rs", ""),
            ("src/parser/tests.rs", "--lib "),
        ] {
            if path == "src/parser/tests.rs" {
                std::fs::write(dir.join("codex-rs/core/src/lib.rs"), "mod parser;").unwrap();
            }
            let patch =
                format!("--- /dev/null\n+++ b/codex-rs/core/{path}\n+#[test]\n+fn repro() {{}}\n");
            let (cmd, targeted) = discover_targeted_test_cmd_for_patch(
                &dir,
                "codex-rs/producer/src/lib.rs",
                &extract_patch_test_targets(&patch),
            )
            .unwrap();
            assert!(targeted);
            assert_eq!(
                cmd,
                format!(
                    "cd 'codex-rs/core' && cargo test -p 'codex-core' {selector}repro -- --nocapture"
                )
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cargo_runner_errors_classified_as_infra_error() {
        let dir = std::env::temp_dir().join(format!(
            "kantei-repro-cargo-classify-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing Cargo.toml exit 101 must be infra_error (never verified=true)
        let missing = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"error: could not find Cargo.toml in /work or any parent directory\" >&2; exit 101' # cargo test -p codex-core foo",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-cargo-missing",
        );
        assert!(
            missing.infra_error,
            "missing Cargo.toml must set infra_error"
        );
        assert!(missing.infra_or_compile_error);

        // Unknown package exit 101 must be infra_error
        let bad_pkg = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"error: package ID specification nope did not match any packages\" >&2; exit 101' # cargo test -p nope foo",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-cargo-bad-pkg",
        );
        assert!(bad_pkg.infra_error, "unknown package must set infra_error");
        assert!(bad_pkg.infra_or_compile_error);

        // Generic exit 101 without test failure evidence must be infra_error
        let no_evidence = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"error: failed to resolve workspace\" >&2; exit 101' # cargo test -p demo foo",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-cargo-no-evidence",
        );
        assert!(
            no_evidence.infra_error,
            "exit 101 without test output must set infra_error"
        );

        // Compile error exit 101 stays compile_error (NOT infra_error) for base inapplicable_new_code
        let compile_err = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"error: could not compile demo (lib test) due to 1 previous error\" >&2; exit 101' # cargo test -p demo foo",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-cargo-compile",
        );
        assert!(compile_err.infra_or_compile_error);
        assert!(
            !compile_err.infra_error,
            "cargo compile error must not be infra_error"
        );

        for (stdout, expected) in [
            ("running 0 tests", ReproFailureKind::NoTestsExecuted),
            ("running 0 tests\\nrunning 1 test", ReproFailureKind::Other),
        ] {
            let result = run_test_command(
                &dir,
                None,
                &format!("printf '{stdout}' # cargo test -p demo repro"),
                SandboxMode::Worktree,
                "",
                Duration::from_secs(10),
                "cargo-filter",
            );
            assert_eq!(result.failure_kind, expected);
        }

        // Genuine failing cargo test exit 101 is NOT infra_error and NOT compile_error
        let real_fail = run_test_command(
            &dir,
            None,
            "sh -c 'printf \"running 1 test\\ntest repro_bug ... FAILED\\ntest result: FAILED. 0 passed; 1 failed\\n\"; exit 101' # cargo test -p demo repro_bug",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-cargo-real-fail",
        );
        assert!(
            !real_fail.infra_error,
            "real failing cargo test must not be infra_error"
        );
        assert!(
            !real_fail.infra_or_compile_error,
            "real failing cargo test must not be compile_error"
        );
        assert_eq!(real_fail.exit_code, 101);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_submodule_detection_offline_hydration_and_repro_guard() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("kantei-submodule-test-{uniq}"));
        let sub_src = root.join("wiki-origin");
        let parent = root.join("parent");
        let uninit_clone = root.join("parent-uninit");
        std::fs::create_dir_all(&sub_src).unwrap();
        std::fs::create_dir_all(&parent).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} in {} failed: {}",
                args,
                dir.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // 1. Create a local submodule repo
        run_git(&sub_src, &["init", "-q"]);
        run_git(&sub_src, &["config", "user.name", "Test"]);
        run_git(&sub_src, &["config", "user.email", "test@kantei.local"]);
        run_git(&sub_src, &["config", "commit.gpgsign", "false"]);
        std::fs::write(sub_src.join("guide.md"), "# Wiki\n").unwrap();
        run_git(&sub_src, &["add", "."]);
        run_git(&sub_src, &["commit", "-q", "-m", "init wiki"]);

        // 2. Create parent repo with initialized submodule wiki
        run_git(&parent, &["init", "-q"]);
        run_git(&parent, &["config", "user.name", "Test"]);
        run_git(&parent, &["config", "user.email", "test@kantei.local"]);
        run_git(&parent, &["config", "commit.gpgsign", "false"]);
        std::fs::write(parent.join("README.md"), "hello\n").unwrap();
        run_git(&parent, &["add", "."]);
        run_git(&parent, &["commit", "-q", "-m", "base"]);
        let sub_url = sub_src.to_string_lossy().to_string();
        run_git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &sub_url,
                "wiki",
            ],
        );
        run_git(&parent, &["commit", "-q", "-m", "add wiki submodule"]);
        assert!(detect_uninitialized_submodules(&parent).is_empty());

        // 3. Detached worktree starts with uninitialized wiki, then hydrates offline from parent
        let head_sha = String::from_utf8_lossy(
            &Command::new("git")
                .arg("-C")
                .arg(&parent)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        let wt =
            worktree_pool::acquire_ephemeral_in(&parent, &root, "test", &head_sha, None).unwrap();
        assert_eq!(
            detect_uninitialized_submodules(wt.path()),
            vec!["wiki".to_string()]
        );
        let remaining = try_hydrate_submodules_offline(
            &parent,
            wt.path(),
            Instant::now() + Duration::from_secs(30),
        );
        assert!(
            remaining.is_empty(),
            "expected offline hydration to populate wiki, remaining={remaining:?}"
        );
        assert!(wt.path().join("wiki/guide.md").exists());
        drop(wt);

        // 4. Clone without initializing submodules -> verify_repro skips cleanly without infra_error
        let clone_out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["clone", "-q"])
            .arg(&parent)
            .arg(&uninit_clone)
            .output()
            .unwrap();
        assert!(clone_out.status.success());
        assert_eq!(
            detect_uninitialized_submodules(&uninit_clone),
            vec!["wiki".to_string()]
        );

        let proposal = ReproProposal {
            finding_id: "F-SUB".to_string(),
            target_file: "README.md".to_string(),
            target_lines: [1, 1],
            base_target_file: None,
            test_patch: "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-hello\n+world\n".to_string(),
        };
        let outcome = verify_repro(
            &uninit_clone,
            &head_sha,
            &head_sha,
            &proposal,
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            None,
        );
        assert!(!outcome.verified);
        assert!(
            !outcome.infra_error,
            "uninitialized submodule must not fail-closed as infra_error"
        );
        let reason = outcome.failure_reason.unwrap_or_default();
        assert!(
            reason.contains("uninitialized submodule(s)"),
            "reason={reason}"
        );
        assert!(reason.contains("wiki"), "reason={reason}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_run_test_command_and_verify_repro_classify_failures_specifically() {
        let dir = std::env::temp_dir().join(format!(
            "kantei-repro-classify-kinds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let compile = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"FAIL demo/pkg [build failed]\" >&2; exit 2'",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-classify-compile",
        );
        assert_eq!(compile.failure_kind, ReproFailureKind::CompileError);
        assert!(compile.infra_or_compile_error);
        assert!(!compile.infra_error);

        let timed_out = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"still running\"; exit 124'",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-classify-timeout",
        );
        assert_eq!(timed_out.failure_kind, ReproFailureKind::Timeout);
        assert!(timed_out.infra_or_compile_error);
        assert!(timed_out.infra_error);

        let oom = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"fatal error: runtime: out of memory\"; exit 137'",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-classify-oom",
        );
        assert_eq!(oom.failure_kind, ReproFailureKind::OomKilled);
        assert!(oom.infra_or_compile_error);
        assert!(oom.infra_error);

        let empty = run_test_command(
            &dir,
            None,
            "sh -c 'echo \"testing: warning: no tests to run\nno tests ran\"'",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(10),
            "test-classify-empty",
        );
        assert_eq!(empty.failure_kind, ReproFailureKind::NoTestsExecuted);
        assert!(empty.infra_or_compile_error);
        assert!(empty.infra_error);

        // End-to-end verify_repro returns specific compile failure reason & preserves excerpt
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {:?} failed", args);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Kantei Test"]);
        git(&["config", "user.email", "test@kantei.local"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join(".gitignore"), ".worktrees/\n").unwrap();
        std::fs::write(repo.join("go.mod"), "module example.com/demo\n\ngo 1.22\n").unwrap();
        std::fs::write(
            repo.join("src/math.go"),
            "package src\nfunc Add(a, b int) int { return a + b }\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base_sha = git(&["rev-parse", "HEAD"]);
        std::fs::write(
            repo.join("src/math.go"),
            "package src\nfunc Add(a, b int) int { return a + b + 1 }\n",
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "head"]);
        let head_sha = git(&["rev-parse", "HEAD"]);

        let bad_compile_patch = concat!(
            "diff --git a/src/math_test.go b/src/math_test.go\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/src/math_test.go\n",
            "@@ -0,0 +1,3 @@\n",
            "+package src\n",
            "+import \"testing\"\n",
            "+func TestReproCompileErr(t *testing.T) { undefinedSymbol() }\n",
        );
        for (test_patch, expected) in [
            (bad_compile_patch.to_string(), ReproFailureKind::CompileError),
            (bad_compile_patch.replace("undefinedSymbol() }", ""), ReproFailureKind::CompileError),
            (bad_compile_patch.replace(
                "undefinedSymbol()",
                r#"t.Fatal("open testdata/input: no such file or directory")"#,
            ), ReproFailureKind::RunnerInfra),
            (bad_compile_patch.replace(
                "undefinedSymbol()",
                r#"if Add(1, 2) != 3 { go func() { panic("worker failed") }(); select {} }"#,
            ), ReproFailureKind::Other),
            (bad_compile_patch.replace(
                "undefinedSymbol()",
                r#"if Add(1, 2) != 3 { t.Fatal("open metrics: open : no such file or directory") }"#,
            ), ReproFailureKind::Other),
        ] {
            let outcome = verify_repro(
                &repo,
                &base_sha,
                &head_sha,
                &ReproProposal {
                    finding_id: "C-001".to_string(),
                    target_file: "src/math.go".to_string(),
                    target_lines: [2, 2],
                    base_target_file: None,
                    test_patch,
                },
                SandboxMode::Worktree,
                "",
                Duration::from_secs(30),
                None,
            );
            assert_eq!(outcome.failure_kind, expected, "{:?}", outcome.failure_reason);
            assert_eq!(outcome.verified, expected == ReproFailureKind::Other);
            assert_eq!(outcome.infra_error, expected == ReproFailureKind::RunnerInfra);
            if expected != ReproFailureKind::CompileError {
                continue;
            }
            let reason = outcome.failure_reason.unwrap_or_default();
            assert!(reason.starts_with("repro failed to compile on head"), "reason={reason}");
            assert!(!outcome.evidence.is_empty(), "compile excerpt must be preserved");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn forced_sigkill_after_timeout_is_not_an_oom() {
        // Real GNU timeout --kill-after=5 killing a SIGTERM-ignoring process via SIGKILL
        let forced = run_test_command(
            &std::env::temp_dir(),
            None,
            "trap \"\" TERM; while true; do sleep 1; done",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(5),
            "test-forced-sigkill",
        );
        assert_eq!(forced.failure_kind, ReproFailureKind::Timeout);
        assert!(forced.infra_error);
        assert!(forced.infra_or_compile_error);
        assert_eq!(forced.exit_code, 137);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_reaps_grandchildren_holding_pipes_open() {
        // Grandchild trapping SIGTERM must also be reaped after `timeout` exits 124 (no pipe hang)
        let nested_forced = run_test_command(
            &std::env::temp_dir(),
            None,
            // An explicit wait keeps the outer shell from exec'ing the child.
            "sh -c 'trap \"\" TERM; while true; do sleep 1; done' & wait",
            SandboxMode::Worktree,
            "",
            Duration::from_secs(5),
            "test-nested-sigkill",
        );
        assert_eq!(nested_forced.failure_kind, ReproFailureKind::Timeout);
        assert!(nested_forced.infra_error);
        assert!(nested_forced.infra_or_compile_error);
        assert_eq!(nested_forced.exit_code, 124);
    }

    #[cfg(unix)]
    #[test]
    fn verify_repro_checks_base_applicability_before_charging_command_budget() {
        let dir = std::env::temp_dir().join(format!(
            "kantei-repro-forced-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // verify_repro aborts before starting base when head consumes the deadline budget
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {:?} failed", args);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Kantei Test"]);
        git(&["config", "user.email", "test@kantei.local"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join(".gitignore"), ".worktrees/\n").unwrap();
        // Use the interpreter so a cold Go race build can't consume the
        // deadline before the test even starts.
        std::fs::write(repo.join("package.json"), "{}").unwrap();
        std::fs::write(repo.join("src/math.js"), "export const ok = true;\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base_sha = git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("src/math.js"), "export const ok = false;\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "head"]);
        let head_sha = git(&["rev-parse", "HEAD"]);

        let slow_fail_patch = concat!(
            "--- /dev/null\n",
            "+++ b/src/math.test.js\n",
            "@@ -0,0 +1,3 @@\n",
            "+import { expect, test } from 'bun:test';\n",
            "+import { ok } from './math.js';\n",
            "+test('result', async () => { await Bun.sleep(1100); expect(ok).toBe(true); });\n",
        );
        // Head leaves <5s for base, too little to start a second command.
        let outcome = verify_repro(
            &repo,
            &base_sha,
            &head_sha,
            &ReproProposal {
                finding_id: "C-DEADLINE".to_string(),
                target_file: "src/math.js".to_string(),
                target_lines: [1, 1],
                base_target_file: None,
                test_patch: slow_fail_patch.to_string(),
            },
            SandboxMode::Worktree,
            "",
            Duration::from_secs(6),
            None,
        );
        assert!(!outcome.verified);
        assert!(outcome.infra_error);
        assert_eq!(outcome.failure_kind, ReproFailureKind::Timeout);
        let reason = outcome.failure_reason.unwrap_or_default();
        assert!(
            reason.contains("before base verification"),
            "reason={reason}"
        );

        // New-code repro with <5s remaining still succeeds via base patch non-applicability
        std::fs::write(repo.join("src/new_only.js"), "export const ok = false;\n").unwrap();
        std::fs::write(repo.join("src/cases.json"), "[]\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "add new_only"]);
        let head_new_sha = git(&["rev-parse", "HEAD"]);
        let new_only_patch = concat!(
            "--- a/src/cases.json\n",
            "+++ b/src/cases.json\n",
            "@@ -1 +1 @@\n",
            "-[]\n",
            "+[true]\n",
            "--- /dev/null\n",
            "+++ b/src/new_only.test.js\n",
            "@@ -0,0 +1,4 @@\n",
            "+import { expect, test } from 'bun:test';\n",
            "+import { ok } from './new_only.js';\n",
            "+import cases from './cases.json';\n",
            "+test('result', async () => { await Bun.sleep(1100); expect(ok).toBe(cases[0]); });\n",
        );
        let new_code_outcome = verify_repro(
            &repo,
            &base_sha,
            &head_new_sha,
            &ReproProposal {
                finding_id: "C-NEWCODE".to_string(),
                target_file: "src/new_only.js".to_string(),
                target_lines: [1, 1],
                base_target_file: None,
                test_patch: new_only_patch.to_string(),
            },
            SandboxMode::Worktree,
            "",
            Duration::from_secs(6),
            None,
        );
        assert!(
            new_code_outcome.verified,
            "new-code repro should not prematurely time out before checking base applicability: {:?}",
            new_code_outcome.failure_reason
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
