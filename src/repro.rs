use crate::kagami::{KagamiIndex, TargetSymbolNewness};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode { Auto, Worktree, Container }

pub fn resolve_effective_sandbox(mode: SandboxMode, is_ci: bool) -> SandboxMode {
    match mode {
        SandboxMode::Auto => if is_ci { SandboxMode::Container } else { SandboxMode::Worktree },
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

#[derive(Debug, Clone)]
pub struct ReproOutcome {
    pub verified: bool,
    pub infra_error: bool,
    pub evidence: String,
    pub failure_reason: Option<String>,
}

struct WorktreeGuard { repo: PathBuf, path: PathBuf }
impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let _ = Command::new("git").arg("-C").arg(&self.repo).args(["worktree", "remove", "--force"]).arg(&self.path).output();
        if self.path.exists() { let _ = std::fs::remove_dir_all(&self.path); }
    }
}

struct ContainerGuard(String);
impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "--force", &self.0]).output();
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
        return ReproOutcome { verified: false, infra_error: false, evidence: String::new(), failure_reason: Some("empty test_patch".into()) };
    }
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let repo = repo.as_path();
    let is_ci = std::env::var("CI").is_ok_and(|v| v == "true" || v == "1");
    let effective_sandbox = resolve_effective_sandbox(sandbox, is_ci);
    let run_id = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let wt_root = repo.join(".worktrees");
    if let Err(e) = std::fs::create_dir_all(&wt_root) {
        return ReproOutcome { verified: false, infra_error: true, evidence: String::new(), failure_reason: Some(format!("create .worktrees dir: {e}")) };
    }
    let head_wt_path = wt_root.join(format!("kantei-{run_id}-{}-head", sanitize_id(&proposal.finding_id)));
    let head_guard = match create_detached_worktree(repo, &head_wt_path, head_sha) {
        Ok(g) => g,
        Err(e) => return ReproOutcome { verified: false, infra_error: true, evidence: String::new(), failure_reason: Some(format!("create head worktree: {e}")) },
    };
    if let Err(e) = apply_patch(&head_guard.path, &proposal.test_patch) {
        return ReproOutcome { verified: false, infra_error: false, evidence: String::new(), failure_reason: Some(format!("apply repro patch on head: {e}")) };
    }
    // Security: always use host-discovered test command, never an arbitrary model-supplied shell command
    let patch_targets = extract_patch_test_targets(&proposal.test_patch);
    let Some((cmd_str, narrowed_to_patch)) =
        discover_targeted_test_cmd_for_patch(&head_guard.path, &proposal.target_file, &patch_targets)
    else {
        return ReproOutcome { verified: false, infra_error: true, evidence: String::new(), failure_reason: Some("could not discover targeted test command".into()) };
    };
    let head_container = container_name(run_id, &proposal.finding_id, "head");
    let head_res = run_test_command(&head_guard.path, &cmd_str, effective_sandbox, sandbox_image, timeout, &head_container);
    if head_res.infra_or_compile_error {
        return ReproOutcome { verified: false, infra_error: head_res.infra_error, evidence: head_res.excerpt, failure_reason: Some("repro failed to compile or hit infra/timeout/OOM error on head".into()) };
    }
    if head_res.exit_code == 0 {
        return ReproOutcome { verified: false, infra_error: false, evidence: head_res.excerpt, failure_reason: Some("repro test passed on head (bug not reproduced)".into()) };
    }
    // Differential check on base: fail closed if base worktree cannot be created (F-003)
    let base_wt_path = wt_root.join(format!("kantei-{run_id}-{}-base", sanitize_id(&proposal.finding_id)));
    let base_guard = match create_detached_worktree(repo, &base_wt_path, base_sha) {
        Ok(g) => g,
        Err(e) => return ReproOutcome { verified: false, infra_error: true, evidence: head_res.excerpt, failure_reason: Some(format!("create base worktree failed: {e}")) },
    };
    let mut used_inapplicable_new_code = false;
    let base_status = if let Err(apply_err) = apply_patch(&base_guard.path, &proposal.test_patch) {
        if let Some(status) = classify_base_inapplicability(
            repo,
            base_sha,
            proposal,
            kagami,
            "repro patch does not apply on base",
        ) {
            used_inapplicable_new_code = true;
            status
        } else {
            return ReproOutcome {
                verified: false,
                infra_error: false,
                evidence: head_res.excerpt,
                failure_reason: Some(format!("repro patch did not apply on base where target symbol exists: {apply_err}")),
            };
        }
    } else {
        let base_container = container_name(run_id, &proposal.finding_id, "base");
        let base_res = run_test_command(&base_guard.path, &cmd_str, effective_sandbox, sandbox_image, timeout, &base_container);
        if base_res.exit_code == 0 {
            "passed on base".to_string()
        } else if base_res.infra_or_compile_error && !base_res.infra_error {
            if let Some(status) = classify_base_inapplicability(
                repo,
                base_sha,
                proposal,
                kagami,
                "standalone repro failed to compile on base",
            ) {
                used_inapplicable_new_code = true;
                status
            } else {
                return ReproOutcome {
                    verified: false,
                    infra_error: base_res.infra_error,
                    evidence: format!("HEAD:\n{}\nBASE:\n{}", head_res.excerpt, base_res.excerpt),
                    failure_reason: Some("repro test also failed on base (pre-existing or invalid test)".into()),
                };
            }
        } else {
            return ReproOutcome {
                verified: false,
                infra_error: base_res.infra_error,
                evidence: format!("HEAD:\n{}\nBASE:\n{}", head_res.excerpt, base_res.excerpt),
                failure_reason: Some("repro test also failed on base (pre-existing or invalid test)".into()),
            };
        }
    };
    // When relying on inapplicable_new_code without narrowing the test command to the patched
    // test file/function, verify unpatched head passes the same suite so an unrelated pre-existing
    // test failure cannot forge a blocker.
    if used_inapplicable_new_code && !narrowed_to_patch {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&head_guard.path)
            .args(["checkout", "--", "."])
            .output();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&head_guard.path)
            .args(["clean", "-fd"])
            .output();
        let unpatched_container = container_name(run_id, &proposal.finding_id, "head-clean");
        let unpatched_res = run_test_command(
            &head_guard.path,
            &cmd_str,
            effective_sandbox,
            sandbox_image,
            timeout,
            &unpatched_container,
        );
        if unpatched_res.exit_code != 0 {
            return ReproOutcome {
                verified: false,
                infra_error: unpatched_res.infra_error,
                evidence: format!("PATCHED HEAD:\n{}\nUNPATCHED HEAD:\n{}", head_res.excerpt, unpatched_res.excerpt),
                failure_reason: Some(
                    "suite already failed on unpatched head; cannot confirm repro test caused the failure".into(),
                ),
            };
        }
    }
    ReproOutcome {
        verified: true,
        infra_error: false,
        evidence: format!("cmd: {cmd_str}\nhead: FAILED (exit {})\nbase: {base_status}\nexcerpt:\n{}", head_res.exit_code, head_res.excerpt),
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
    if !file_exists_at_ref(repo, base_sha, base_check_file) {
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

fn file_exists_at_ref(repo: &Path, git_ref: &str, path: &str) -> bool {
    Command::new("git").arg("-C").arg(repo).args(["cat-file", "-e", &format!("{git_ref}:{path}")]).status().map(|s| s.success()).unwrap_or(false)
}

fn sanitize_id(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

pub fn container_name(run_id: u128, finding_id: &str, side: &str) -> String {
    format!("kantei-{run_id}-{}-{side}", sanitize_id(finding_id))
}

fn create_detached_worktree(repo: &Path, path: &Path, sha: &str) -> Result<WorktreeGuard> {
    let out = Command::new("git").arg("-C").arg(repo).args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--detach"]).arg(path).arg(sha).output().context("spawn git worktree add")?;
    if !out.status.success() { bail!("{}", String::from_utf8_lossy(&out.stderr).trim()); }
    Ok(WorktreeGuard { repo: repo.to_path_buf(), path: path.to_path_buf() })
}

fn apply_patch(worktree: &Path, patch: &str) -> Result<()> {
    let mut child = Command::new("git").arg("-C").arg(worktree).args(["apply", "--whitespace=nowarn", "-"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().context("spawn git apply")?;
    use std::io::Write;
    if let Some(mut stdin) = child.stdin.take() { stdin.write_all(patch.as_bytes())?; }
    let out = child.wait_with_output()?;
    if !out.status.success() { bail!("{}", String::from_utf8_lossy(&out.stderr).trim()); }
    Ok(())
}

#[derive(Debug, Default)]
struct PatchTestTargets {
    new_files: Vec<String>,
    rust_fns: Vec<String>,
    go_fns: Vec<String>,
    py_fns: Vec<String>,
}

fn is_safe_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_rel_path(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('/')
        && !s.contains("..")
        && !s.contains('\n')
        && !s.contains('\r')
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
            if prev_minus_dev_null && rel != "/dev/null" && is_safe_rel_path(rel) {
                targets.new_files.push(rel.to_string());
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
    let full = worktree.join(target_file);
    let mut cur = full.parent()?;
    while cur.starts_with(worktree) {
        if cur.join("Cargo.toml").exists() {
            let pkg_flag = parse_cargo_pkg_name(&cur.join("Cargo.toml"))
                .map(|pkg| format!(" -p {pkg}"))
                .unwrap_or_default();
            if targets.rust_fns.len() == 1 {
                return Some((
                    format!("cargo test{pkg_flag} {} -- --nocapture", targets.rust_fns[0]),
                    true,
                ));
            }
            if targets.new_files.len() == 1 {
                let nf = worktree.join(&targets.new_files[0]);
                if let Ok(rel) = nf.strip_prefix(cur)
                    && rel.starts_with("tests")
                    && let Some(stem) = rel.file_stem().and_then(|s| s.to_str())
                    && is_safe_ident(stem)
                {
                    return Some((
                        format!("cargo test{pkg_flag} --test {stem} -- --nocapture"),
                        true,
                    ));
                }
            }
            return Some((format!("cargo test{pkg_flag} -- --nocapture"), false));
        }
        if cur.join("go.mod").exists() {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let rel_dir = full.parent()?.strip_prefix(cur).ok()?;
            let pkg_path = if rel_dir.as_os_str().is_empty() { ".".to_string() } else { format!("./{}", rel_dir.to_string_lossy()) };
            let cd_prefix = if rel_mod.as_os_str().is_empty() { String::new() } else { format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy())) };
            if !targets.go_fns.is_empty() {
                let pat = format!("^({})$", targets.go_fns.join("|"));
                return Some((
                    format!("{cd_prefix}go test -race -count=1 -run {} {pkg_path}", shell_quote(&pat)),
                    true,
                ));
            }
            return Some((format!("{cd_prefix}go test -race -count=1 {pkg_path}"), false));
        }
        if cur.join("package.json").exists() {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let cd_prefix = if rel_mod.as_os_str().is_empty() { String::new() } else { format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy())) };
            let rel_new_tests: Vec<String> = targets
                .new_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let narrowed = !rel_new_tests.is_empty();
            let file_args = if narrowed {
                format!(" {}", rel_new_tests.join(" "))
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
        if cur.join("pyproject.toml").exists() || cur.join("pytest.ini").exists() {
            let rel_mod = cur.strip_prefix(worktree).ok()?;
            let cd_prefix = if rel_mod.as_os_str().is_empty() { String::new() } else { format!("cd {} && ", shell_quote(&rel_mod.to_string_lossy())) };
            let bin = if cur.join(".venv/bin/pytest").exists() {
                ".venv/bin/pytest"
            } else {
                "pytest"
            };
            let rel_new_tests: Vec<String> = targets
                .new_files
                .iter()
                .filter_map(|f| {
                    let rel = worktree.join(f).strip_prefix(cur).ok()?.to_path_buf();
                    Some(shell_quote(&rel.to_string_lossy()))
                })
                .collect();
            let mut extra = String::new();
            let mut narrowed = false;
            if !rel_new_tests.is_empty() {
                extra.push(' ');
                extra.push_str(&rel_new_tests.join(" "));
                narrowed = true;
            }
            if !targets.py_fns.is_empty() {
                let expr = targets.py_fns.join(" or ");
                extra.push_str(&format!(" -k {}", shell_quote(&expr)));
                narrowed = true;
            }
            return Some((format!("{cd_prefix}{bin} -q{extra}"), narrowed));
        }
        if cur == worktree { break; }
        cur = cur.parent()?;
    }
    None
}

fn parse_cargo_pkg_name(cargo_toml: &Path) -> Option<String> {
    let text = std::fs::read_to_string(cargo_toml).ok()?;
    let mut in_pkg = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') { in_pkg = t == "[package]"; continue; }
        if in_pkg && let Some(rest) = t.strip_prefix("name") && let Some((_, val)) = rest.split_once('=') {
            return Some(val.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn shell_quote(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }

struct CmdRunResult { exit_code: i32, excerpt: String, infra_or_compile_error: bool, infra_error: bool }

fn run_test_command(worktree: &Path, cmd_str: &str, sandbox: SandboxMode, sandbox_image: &str, timeout: Duration, container_name: &str) -> CmdRunResult {
    let secs = timeout.as_secs().max(5).to_string();
    let mut oom_killed = false;
    let output = match sandbox {
        SandboxMode::Container => {
            let _guard = ContainerGuard(container_name.to_string());
            let out = Command::new("docker").args([
                "run", "--name", container_name, "--network", "none", "--cap-drop", "ALL",
                "--security-opt", "no-new-privileges", "--pids-limit", "512", "--memory", "4g",
                "--entrypoint", "",
                "-v", &format!("{}:/work:rw", worktree.display()), "-w", "/work",
                sandbox_image, "timeout", &secs, "sh", "-c", cmd_str,
            ]).output();
            if let Ok(insp) = Command::new("docker").args(["inspect", "--format", "{{.State.OOMKilled}}", container_name]).output() {
                oom_killed = String::from_utf8_lossy(&insp.stdout).trim() == "true";
            }
            out
        }
        SandboxMode::Auto | SandboxMode::Worktree => Command::new("timeout").args(["--kill-after=5", &secs, "sh", "-c", cmd_str]).current_dir(worktree).output(),
    };
    match output {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let excerpt = combined.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            let lower = combined.to_ascii_lowercase();
            let infra_error = oom_killed || code == 124 || code == 126 || code == 127 || code == 137 || lower.contains("command not found") || lower.contains("no such file or directory");
            let compile_error = lower.contains("could not compile")
                || lower.contains("build failed")
                || lower.contains("syntaxerror:")
                || lower.contains("cannot find module")
                || lower.contains("importerror:")
                || lower.contains("modulenotfounderror:");
            CmdRunResult { exit_code: code, excerpt, infra_or_compile_error: infra_error || compile_error, infra_error }
        }
        Err(e) => CmdRunResult { exit_code: 127, excerpt: format!("spawn test runner failed: {e}"), infra_or_compile_error: true, infra_error: true },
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
        let dir = std::env::temp_dir().join(format!(
            "kantei-repro-new-sym-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("create temp repo");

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
            test_patch: patch.to_string(),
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
