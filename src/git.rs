use crate::types::DiffMetrics;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EphemeralHeadMode {
    Staged,
    WorkingTree,
}

struct TempFileGuard(std::path::PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// Partial clones otherwise fetch missing objects even during read-only probes.
pub fn local_command(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        // Git before 2.45 ignores GIT_NO_LAZY_FETCH. Deny transport too.
        .env("GIT_ALLOW_PROTOCOL", "");
    cmd
}

fn checked_output(args: &[&str], out: std::process::Output) -> Result<Vec<u8>> {
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(out.stdout)
}

fn run_git_env(repo: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let out = local_command(repo)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .with_context(|| format!("run git {:?}", args))?;
    Ok(String::from_utf8(checked_output(args, out)?)?)
}

fn run_git_env_stdin(
    repo: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    input: &[u8],
) -> Result<String> {
    let mut child = local_command(repo)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git {:?}", args))?;
    if let Some(mut stdin) = child.stdin.take() {
        // Ignore BrokenPipe if git exits early (e.g. invalid input); wait_with_output reports stderr.
        if let Err(err) = stdin.write_all(input)
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err).with_context(|| format!("write stdin to git {:?}", args));
        }
    }
    let out = child
        .wait_with_output()
        .with_context(|| format!("wait for git {:?}", args))?;
    Ok(String::from_utf8(checked_output(args, out)?)?)
}

fn next_temp_index_path(prefix: &str) -> std::path::PathBuf {
    static TEMP_INDEX_SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()))
}

/// Returns true when patch input contains no diff (empty/whitespace or mchanges empty-result text).
pub fn is_empty_patch_input(patch: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(patch) else {
        return false;
    };
    let trimmed = s.trim();
    trimmed.is_empty() || trimmed == "No captured changes." || trimmed == "No matching changes."
}

/// Applies a unified diff/patch onto `commit_sha` in a temporary git index without
/// mutating the repository's index, refs, or working tree, returning an unreferenced
/// ephemeral commit SHA. When `reverse` is true, applies the patch in reverse (`-R`).
pub fn apply_patch_to_commit(
    repo: &Path,
    commit_sha: &str,
    patch: &[u8],
    reverse: bool,
) -> Result<String> {
    let temp_index = next_temp_index_path("kantei-patch-index");
    let _guard = TempFileGuard(temp_index.clone());
    let temp_path = temp_index.to_string_lossy();
    let env = [("GIT_INDEX_FILE", temp_path.as_ref())];

    run_git_env(repo, &["read-tree", commit_sha], &env)
        .with_context(|| format!("initialize temp index from {commit_sha}"))?;

    let apply_args: &[&str] = if reverse {
        &["apply", "--cached", "--unidiff-zero", "--reverse"]
    } else {
        &["apply", "--cached", "--unidiff-zero"]
    };
    // git apply rejects patches missing a trailing newline as corrupt.
    let mut normalized;
    let payload: &[u8] = if patch.ends_with(b"\n") {
        patch
    } else {
        normalized = Vec::with_capacity(patch.len() + 1);
        normalized.extend_from_slice(patch);
        normalized.push(b'\n');
        &normalized
    };
    run_git_env_stdin(repo, apply_args, &env, payload)?;

    let tree_oid = run_git_env(repo, &["write-tree"], &env)
        .context("write-tree from temporary patch index")?;
    let msg = if reverse {
        "kantei ephemeral reverse-patch base snapshot"
    } else {
        "kantei ephemeral patch snapshot"
    };
    let out_sha = run_git_env(
        repo,
        &["commit-tree", tree_oid.trim(), "-p", commit_sha, "-m", msg],
        &[
            ("GIT_AUTHOR_NAME", "kantei"),
            ("GIT_AUTHOR_EMAIL", "kantei@local"),
            ("GIT_COMMITTER_NAME", "kantei"),
            ("GIT_COMMITTER_EMAIL", "kantei@local"),
        ],
    )
    .context("create ephemeral commit-tree patch snapshot")?;
    Ok(out_sha.trim().to_string())
}

/// Materializes an unreferenced ephemeral git commit representing either the current
/// staged index (Staged) or the full working tree including untracked non-ignored files
/// (WorkingTree), without mutating the repository's index, refs, or checkout.
pub fn materialize_ephemeral_commit(repo: &Path, mode: EphemeralHeadMode) -> Result<String> {
    let parent_sha =
        rev_parse(repo, "HEAD")?.context("resolve HEAD parent for ephemeral snapshot")?;

    // Even write-tree can refresh the index's cache-tree extension.
    let temp_index = next_temp_index_path("kantei-wt-index");
    let _guard = TempFileGuard(temp_index.clone());
    let index_path =
        git_stdout(repo, &["rev-parse", "--git-path", "index"]).context("locate git index path")?;
    let real_index = repo.join(index_path.trim());
    let temp_path = temp_index.to_string_lossy();
    let env = [("GIT_INDEX_FILE", temp_path.as_ref())];
    if real_index.try_exists()? {
        std::fs::copy(&real_index, &temp_index)
            .with_context(|| format!("copy git index {}", real_index.display()))?;
    } else if mode == EphemeralHeadMode::WorkingTree {
        run_git_env(repo, &["read-tree", &parent_sha], &env)
            .context("initialize temp index from HEAD")?;
    }
    if mode == EphemeralHeadMode::WorkingTree {
        run_git_env(repo, &["add", "-A"], &env)
            .context("stage working tree into temporary index")?;
    }
    let tree_oid =
        run_git_env(repo, &["write-tree"], &env).context("write-tree from temporary index")?;

    let msg = match mode {
        EphemeralHeadMode::Staged => "kantei ephemeral staged snapshot",
        EphemeralHeadMode::WorkingTree => "kantei ephemeral working-tree snapshot",
    };
    let commit_sha = run_git_env(
        repo,
        &["commit-tree", tree_oid.trim(), "-p", &parent_sha, "-m", msg],
        &[
            ("GIT_AUTHOR_NAME", "kantei"),
            ("GIT_AUTHOR_EMAIL", "kantei@local"),
            ("GIT_COMMITTER_NAME", "kantei"),
            ("GIT_COMMITTER_EMAIL", "kantei@local"),
        ],
    )
    .context("create ephemeral commit-tree snapshot")?;
    Ok(commit_sha.trim().to_string())
}

#[derive(Debug, Clone)]
pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub is_test: bool,
    pub added: usize,
    pub deleted: usize,
}

pub fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = local_command(repo)
        .args(args)
        .output()
        .with_context(|| format!("run git {:?}", args))?;
    checked_output(args, out)
}

pub fn git_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes(repo, args)?)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()))
}

pub fn toplevel(repo: &Path) -> Result<std::path::PathBuf> {
    let root = String::from_utf8(git_bytes(repo, &["rev-parse", "--show-toplevel"])?)?;
    Ok(root.trim_end_matches('\n').into())
}

pub fn rev_parse(repo: &Path, rev: &str) -> Result<Option<String>> {
    let spec = format!("{rev}^{{commit}}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &spec,
    ];
    let out = local_command(repo)
        .args(args)
        .output()
        .context("run git rev-parse")?;
    // --quiet distinguishes invalid revisions from Git infrastructure failures.
    if out.status.code() == Some(1) {
        return Ok(None);
    }
    let sha = String::from_utf8(checked_output(&args, out)?)?;
    Ok(Some(sha.trim().to_string()))
}

pub fn default_base_ref(repo: &Path) -> Result<String> {
    if let Ok(s) = git_stdout(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"])
        && let Some(branch) = s.trim().strip_prefix("refs/remotes/origin/")
    {
        if rev_parse(repo, branch)?.is_some() {
            return Ok(branch.to_string());
        }
        let remote = format!("origin/{branch}");
        if rev_parse(repo, &remote)?.is_some() {
            return Ok(remote);
        }
    }
    for cand in ["main", "origin/main", "master", "origin/master"] {
        if rev_parse(repo, cand)?.is_some() {
            return Ok(cand.to_string());
        }
    }
    Ok("HEAD~1".to_string())
}

pub fn is_test_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("/test/")
        || p.starts_with("test/")
        || p.contains("/tests/")
        || p.starts_with("tests/")
        || p.contains("/__tests__/")
        || p.starts_with("__tests__/")
        || p.contains("/testdata/")
        || p.starts_with("testdata/")
        || p.contains("/__snapshots__/")
        || p.starts_with("__snapshots__/")
        || p.contains("/snapshots/")
        || p.starts_with("snapshots/")
        || p.ends_with(".snap")
        || p.ends_with("_test.go")
        || p.ends_with("_test.rs")
        || p.ends_with("_tests.rs")
        || p.ends_with(".test.ts")
        || p.ends_with(".test.tsx")
        || p.ends_with(".test.js")
        || p.ends_with(".test.jsx")
        || p.ends_with(".test.mjs")
        || p.ends_with(".test.cjs")
        || p.ends_with(".spec.ts")
        || p.ends_with(".spec.tsx")
        || p.ends_with(".spec.js")
        || p.ends_with(".spec.jsx")
        || p.ends_with(".spec.mjs")
        || p.ends_with(".spec.cjs")
        || p.ends_with("_test.py")
        || (p.ends_with(".py") && p.rsplit('/').next().is_some_and(|s| s.starts_with("test_")))
        || p.starts_with("test_")
}

/// Matches a path against a glob pattern supporting `*`, `**`, and `?`.
/// If the pattern contains no `/` and no `**`, it matches against either the
/// full normalized path or its file basename.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().replace('\\', "/");
    let pat = pat.strip_prefix("./").unwrap_or(&pat);
    let pat = pat.strip_prefix('/').unwrap_or(pat);
    if pat.is_empty() {
        return false;
    }
    let norm = path.replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    let norm = norm.strip_prefix('/').unwrap_or(norm);

    if !pat.contains('/') && !pat.contains("**") {
        let base = norm.rsplit('/').next().unwrap_or(norm);
        return glob_match_segments(&[pat], &[norm]) || glob_match_segment(pat, base);
    }
    let pat_segs: Vec<&str> = pat.split('/').collect();
    let path_segs: Vec<&str> = norm.split('/').collect();
    glob_match_segments(&pat_segs, &path_segs)
}

fn glob_match_segments(pat: &[&str], path: &[&str]) -> bool {
    let mut dp = vec![vec![false; path.len() + 1]; pat.len() + 1];
    dp[0][0] = true;
    for i in 1..=pat.len() {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=path.len() {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=path.len() {
                if dp[i - 1][j - 1] && glob_match_segment(pat[i - 1], path[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[pat.len()][path.len()]
}

fn glob_match_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=t.len() {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=t.len() {
                if dp[i - 1][j - 1] && (p[i - 1] == '?' || p[i - 1] == t[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[p.len()][t.len()]
}

pub fn is_generated_or_artifact(path: &str, extra_globs: &[String]) -> bool {
    let norm = path.replace('\\', "/");
    let norm = norm.strip_prefix("./").unwrap_or(&norm);
    let norm = norm.strip_prefix('/').unwrap_or(norm);
    let lower = norm.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);

    let builtin = lower.ends_with(".lock")
        || base == "cargo.lock"
        || base == "package-lock.json"
        || base == "pnpm-lock.yaml"
        || base == "yarn.lock"
        || base == "go.sum"
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower == "dist/runtime.mjs"
        || lower.ends_with("/dist/runtime.mjs")
        || lower == "dist/ui_probe.mjs"
        || lower.ends_with("/dist/ui_probe.mjs")
        || lower.ends_with(".zst")
        || lower.ends_with(".pb.go")
        || base.contains(".generated.")
        || lower.contains("/schema/json/")
        || lower.starts_with("schema/json/")
        || lower.contains("/schema/typescript/")
        || lower.starts_with("schema/typescript/")
        || lower.contains("/schema/precomputed/")
        || lower.starts_with("schema/precomputed/");

    if builtin {
        return true;
    }
    extra_globs.iter().any(|g| glob_match(g, norm))
}

// Status, counts and patches must agree on moves. Use Git's standard
// rename limit and treat copies as additions regardless of local settings.
fn diff_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut command = vec![
        "--literal-pathspecs",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.noprefix=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "diff",
        "--find-renames",
        "-l1000",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ];
    command.extend_from_slice(args);
    command
}

fn diff_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    git_stdout(repo, &diff_args(args))
}

/// A move across the test boundary must count as changes on both sides.
pub fn changed_paths(repo: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    let paths = diff_stdout(repo, &["--no-renames", "--name-only", "-z", from, to, "--"])?;
    Ok(paths.split_terminator('\0').map(str::to_owned).collect())
}

pub fn diff_by_file(repo: &Path, base_sha: &str, head_sha: &str) -> Result<PinnedDiff> {
    let range = format!("{base_sha}..{head_sha}");
    Ok(PinnedDiff::parse(diff_stdout(
        repo,
        &["--unified=3", &range],
    )?))
}

// Each file is a view into the original bytes. Repository-wide cursors
// use that same text, including the order and generated sections from Git.
#[derive(Debug, Default)]
pub struct PinnedDiff {
    text: String,
    sections: HashMap<String, std::ops::Range<usize>>,
}

impl PinnedDiff {
    pub fn parse(text: String) -> Self {
        let mut sections = HashMap::new();
        let mut headers = text
            .match_indices("diff --git ")
            .map(|(offset, _)| offset)
            .filter(|&offset| offset == 0 || text.as_bytes()[offset - 1] == b'\n')
            .peekable();
        while let Some(start) = headers.next() {
            let end = headers.peek().copied().unwrap_or(text.len());
            if let Some(path) = extract_diff_section_path(&text[start..end]) {
                sections.insert(path, start..end);
            }
        }
        Self { text, sections }
    }

    pub fn get(&self, path: &str) -> Option<&str> {
        self.sections
            .get(path)
            .map(|range| &self.text[range.clone()])
    }

    pub fn added_lines(&self, path: &str) -> impl Iterator<Item = &str> {
        self.get(path)
            .unwrap_or_default()
            .lines()
            .skip_while(|line| !line.starts_with("@@ "))
            .filter_map(|line| line.strip_prefix('+'))
    }

    pub fn unified(&self) -> &str {
        &self.text
    }
}

fn extract_diff_section_path(section: &str) -> Option<String> {
    let mut minus_path: Option<String> = None;
    let mut rename_to: Option<String> = None;
    let mut header_line: Option<&str> = None;

    for line in section.lines() {
        if header_line.is_none() && line.starts_with("diff --git ") {
            header_line = Some(line);
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let cleaned = strip_diff_prefix(rest, "b/");
            if cleaned != "/dev/null" && !cleaned.is_empty() {
                return Some(cleaned);
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let cleaned = strip_diff_prefix(rest, "a/");
            if cleaned != "/dev/null" && !cleaned.is_empty() {
                minus_path = Some(cleaned);
            }
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            rename_to = Some(unquote_git_path(rest.trim()));
        } else if line.starts_with("@@ ") {
            break;
        }
    }

    if let Some(r) = rename_to {
        return Some(r);
    }
    if let Some(m) = minus_path {
        return Some(m);
    }
    header_line.and_then(parse_diff_git_header_b_path)
}

fn strip_diff_prefix(raw: &str, prefix: &str) -> String {
    // Strip optional trailing tab + timestamp on git diff header lines
    let trimmed = raw.split('\t').next().unwrap_or(raw).trim();
    let unquoted = unquote_git_path(trimmed);
    unquoted
        .strip_prefix(prefix)
        .unwrap_or(&unquoted)
        .to_string()
}

fn unquote_git_path(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn parse_diff_git_header_b_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if let Some(idx) = rest.rfind(" b/") {
        return Some(rest[idx + 3..].trim().to_string());
    }
    if let Some(idx) = rest.rfind(" \"b/") {
        let quoted = &rest[idx + 1..];
        let unquoted = unquote_git_path(quoted.trim());
        return Some(unquoted.strip_prefix("b/").unwrap_or(&unquoted).to_string());
    }
    None
}

pub fn changed_files(repo: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<ChangedFile>> {
    let range = format!("{base_sha}..{head_sha}");
    let status_out = diff_stdout(repo, &["--name-status", "-z", &range])?;
    let numstat_out = diff_stdout(repo, &["--numstat", "-z", &range])?;

    let mut statuses = HashMap::new();
    let mut st_tokens = status_out.split('\0').filter(|s| !s.is_empty());
    while let Some(code) = st_tokens.next() {
        if code.starts_with('R') {
            st_tokens.next(); // numstat supplies the old path alongside the counts
        }
        if let Some(path) = st_tokens.next() {
            statuses.insert(path, code);
        }
    }

    let mut files = Vec::new();
    let mut ns_tokens = numstat_out.split('\0');
    while let Some(entry) = ns_tokens.next() {
        if entry.is_empty() {
            continue;
        }
        let parts: Vec<&str> = entry.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added = parts[0].parse::<usize>().unwrap_or(0);
        let deleted = parts[1].parse::<usize>().unwrap_or(0);
        let (old_path, path) = if parts[2].is_empty() {
            let (Some(old), Some(new)) = (ns_tokens.next(), ns_tokens.next()) else {
                continue;
            };
            (Some(old.to_string()), new)
        } else {
            (None, parts[2])
        };
        files.push(ChangedFile {
            is_test: is_test_path(path),
            path: path.to_string(),
            old_path,
            status: statuses.get(path).copied().unwrap_or("M").to_string(),
            added,
            deleted,
        });
    }
    Ok(files)
}

// Tree metadata remains available even when a partial clone lacks the blob.
pub fn tree_entry(repo: &Path, git_ref: &str, path: &str) -> Result<String> {
    git_stdout(
        repo,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "--full-tree",
            git_ref,
            "--",
            path,
        ],
    )
}

pub fn file_exists_at_ref(repo: &Path, git_ref: &str, path: &str) -> bool {
    tree_entry(repo, git_ref, path)
        .is_ok_and(|entry| entry.split_ascii_whitespace().nth(1) == Some("blob"))
}

pub async fn diff_text(repo: &Path, base_sha: &str, head_sha: &str, path: &str) -> Result<String> {
    let range = format!("{base_sha}..{head_sha}");
    let args = diff_args(&["--unified=3", &range, "--", path]);
    tool_stdout(repo, &args, usize::MAX).await
}

/// Keep the same byte cursor for prompt previews and read-only tool pages.
/// Prefer whole lines, but make progress even on a single very long line.
pub fn append_diff_page(out: &mut String, text: &str, offset: usize, budget: usize) {
    let remaining = &text[offset..];
    if remaining.len() <= budget {
        out.push_str(remaining);
        return;
    }
    const BEFORE: &str = "\n... [diff truncated; next offset_bytes=";
    const AFTER: &str = "] ...\n";
    let available = budget - BEFORE.len() - AFTER.len();
    let digits = (offset + available).ilog10() as usize + 1;
    let end = remaining.floor_char_boundary(available - digits);
    let cut = remaining[..end]
        .rfind('\n')
        .map(|i| i + 1)
        .filter(|&i| i >= end / 2)
        .unwrap_or(end);
    out.push_str(&remaining[..cut]);
    out.push_str(&format!("{BEFORE}{}{AFTER}", offset + cut));
}

pub fn compute_metrics(files: &[ChangedFile], diffs: &PinnedDiff) -> DiffMetrics {
    let mut m = DiffMetrics {
        files_changed: files.len(),
        ..Default::default()
    };
    for f in files {
        if f.is_test {
            m.test_lines_added += f.added;
            m.test_lines_deleted += f.deleted;
        } else {
            m.prod_lines_added += f.added;
            m.prod_lines_deleted += f.deleted;
            if let Some(diff) = diffs.get(&f.path) {
                // Only hunk bodies contain code. A deleted file has no +++ path.
                for line in diff.lines().skip_while(|line| !line.starts_with("@@ ")) {
                    if let Some(code) = line.strip_prefix('+') {
                        m.branch_delta += count_branches(code) as isize;
                    } else if let Some(code) = line.strip_prefix('-') {
                        m.branch_delta -= count_branches(code) as isize;
                    }
                }
            }
        }
    }
    m.prod_net_loc_delta = m.prod_lines_added as isize - m.prod_lines_deleted as isize;
    m
}

pub fn count_branches(line: &str) -> usize {
    let trimmed = line.trim();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return 0;
    }
    let mut count = 0;
    for kw in [
        "if ", "if(", "else if", "match ", "switch ", "case ", "catch ", "catch(",
    ] {
        if trimmed.contains(kw) {
            count += 1;
        }
    }
    count += trimmed.matches("&&").count();
    count += trimmed.matches("||").count();
    count
}

pub fn commit_subjects(repo: &Path, base_sha: &str, head_sha: &str, limit: usize) -> Vec<String> {
    let range = format!("{base_sha}..{head_sha}");
    git_stdout(repo, &["log", "--format=%s", &range])
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(limit)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub async fn read_file_at_ref(
    repo: &Path,
    git_ref: &str,
    path: &str,
    start_line: usize,
    end_line: usize,
) -> Result<String> {
    let spec = format!("{git_ref}:{path}");
    let limit = end_line.min(start_line.saturating_add(300)).max(1);
    let content = tool_stdout(repo, &["show", &spec], limit).await?;
    Ok(numbered_lines(&content, start_line, end_line))
}

pub fn numbered_lines(content: &str, start_line: usize, end_line: usize) -> String {
    let start = start_line.saturating_sub(1);
    let mut buf = String::new();
    for (i, line) in content.lines().take(end_line).enumerate().skip(start) {
        if i - start == 300 {
            buf.push_str("... [truncated to 300 lines] ...\n");
            break;
        }
        buf.push_str(&format!("{}: {}\n", i + 1, line));
    }
    buf
}

// The runtime only consumes a prefix. A broad grep can otherwise buffer
// megabytes per call and keep scanning after the JavaScript turn ends.
async fn tool_stdout(repo: &Path, args: &[&str], limit: usize) -> Result<String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut child = tokio::process::Command::from(local_command(repo))
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git {args:?}"))?;
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    let mut data = Vec::new();
    let mut error = Vec::new();
    let read = async {
        for _ in 0..limit {
            if stdout.read_until(b'\n', &mut data).await? == 0 {
                return child.wait().await.map(Some);
            }
        }
        child.kill().await?;
        Ok(None)
    };
    let (status, _) = tokio::try_join!(read, stderr.read_to_end(&mut error))?;
    if let Some(status) = status
        && !status.success()
        && !(args[0] == "grep" && status.code() == Some(1))
    {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&error).trim()
        );
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub async fn git_grep_at_ref(
    repo: &Path,
    git_ref: &str,
    pattern: &str,
    path_glob: Option<&str>,
    max_matches: usize,
) -> Result<String> {
    let mut args = vec![
        "grep",
        "--threads=1",
        "-n",
        "-I",
        "--max-count=20",
        "-E",
        "-e",
        pattern,
        git_ref,
    ];
    if let Some(glob) = path_glob.filter(|g| !g.trim().is_empty()) {
        args.extend(["--", glob]);
    }
    let text = tool_stdout(repo, &args, max_matches.clamp(1, 100)).await?;
    Ok(text.lines().collect::<Vec<_>>().join("\n"))
}

pub async fn list_files_at_ref(
    repo: &Path,
    git_ref: &str,
    prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<String>> {
    let mut args = vec!["ls-tree", "-r", "--name-only", git_ref];
    if let Some(p) = prefix.filter(|p| !p.trim().is_empty()) {
        args.extend(["--", p]);
    }
    let text = tool_stdout(repo, &args, limit.clamp(1, 500)).await?;
    Ok(text.lines().map(str::to_string).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_test_path_extended() {
        assert!(is_test_path("runtime/foo.test.mjs"));
        assert!(is_test_path("runtime/foo.spec.mjs"));
        assert!(is_test_path("pkg/bar.test.cjs"));
        assert!(is_test_path("pkg/bar.spec.cjs"));
        assert!(is_test_path("server/testdata/fixture.json"));
        assert!(is_test_path("testdata/input.txt"));
        assert!(is_test_path("web/src/__snapshots__/app.snap"));
        assert!(is_test_path("crates/core/snapshots/foo.txt"));
        assert!(is_test_path("crates/core/foo.snap"));
        assert!(!is_test_path("crates/core/src/snapshot_manager.rs"));
    }

    #[test]
    fn test_is_generated_or_artifact() {
        let extra = vec!["docs/generated/**".to_string(), "*.golden".to_string()];
        assert!(is_generated_or_artifact("Cargo.lock", &[]));
        assert!(is_generated_or_artifact("web/package-lock.json", &[]));
        assert!(is_generated_or_artifact("pnpm-lock.yaml", &[]));
        assert!(is_generated_or_artifact("yarn.lock", &[]));
        assert!(is_generated_or_artifact("server/go.sum", &[]));
        assert!(is_generated_or_artifact("web/static/app.min.js", &[]));
        assert!(is_generated_or_artifact("web/static/app.min.css", &[]));
        assert!(is_generated_or_artifact("src/dist/runtime.mjs", &[]));
        assert!(is_generated_or_artifact("src/dist/ui_probe.mjs", &[]));
        assert!(is_generated_or_artifact("assets/model.zst", &[]));
        assert!(is_generated_or_artifact("proto/api.pb.go", &[]));
        assert!(is_generated_or_artifact("web/src/api.generated.ts", &[]));
        assert!(is_generated_or_artifact(
            "codex-rs/protocol/schema/json/v2.json",
            &[]
        ));
        assert!(is_generated_or_artifact(
            "codex-rs/protocol/schema/typescript/v2.ts",
            &[]
        ));
        assert!(is_generated_or_artifact(
            "schema/precomputed/index.json",
            &[]
        ));
        assert!(is_generated_or_artifact("docs/generated/api/v1.md", &extra));
        assert!(is_generated_or_artifact("fixtures/foo.golden", &extra));
        assert!(!is_generated_or_artifact("src/pipeline.rs", &extra));
        assert!(!is_generated_or_artifact("server/go.mod", &extra));
    }

    #[test]
    fn test_parse_diff_by_file_modified_deleted_and_binary() {
        let raw = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 111..222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -1,2 +1,2 @@\n",
            "-old\n",
            "+new\n",
            "diff --git a/src/deleted.rs b/src/deleted.rs\n",
            "deleted file mode 100644\n",
            "--- a/src/deleted.rs\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-bye\n",
            "diff --git a/assets/logo.png b/assets/logo.png\n",
            "Binary files a/assets/logo.png and b/assets/logo.png differ\n",
        );
        let map = PinnedDiff::parse(raw.into());
        assert_eq!(map.sections.len(), 3);
        assert!(map.get("src/a.rs").unwrap().contains("+new"));
        assert!(map.get("src/deleted.rs").unwrap().contains("-bye"));
        assert!(map.get("assets/logo.png").unwrap().contains("Binary files"));
    }

    #[test]
    fn test_materialize_ephemeral_commit_staged_and_working_tree_without_mutating_index() {
        let dir =
            std::env::temp_dir().join(format!("kantei-ephemeral-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |args: &[&str]| {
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
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@local"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(dir.join("src/a_test.rs"), "fn test() {}\n").unwrap();
        std::fs::write(dir.join("src/deleted.rs"), "if ok && ready {}\n").unwrap();
        std::fs::write(dir.join("src/z_test.rs"), "if ok {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let head_before = rev_parse(&dir, "HEAD").unwrap().unwrap();

        // Stage one change, leave another unstaged + add an untracked file
        std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
        git(&["add", "src/lib.rs"]);
        std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 { 3 }\n").unwrap();
        std::fs::write(dir.join("src/new\tfile.rs"), "pub fn b() -> i32 { 4 }\n").unwrap();
        std::fs::write(dir.join("src/a_test.rs"), "if other {}\n").unwrap();
        std::fs::remove_file(dir.join("src/deleted.rs")).unwrap();
        std::fs::remove_file(dir.join("src/z_test.rs")).unwrap();
        let status_before = git(&["status", "--porcelain"]);

        let index = dir.join(".git/index");
        let index_before = std::fs::read(&index).unwrap();
        let staged_sha = materialize_ephemeral_commit(&dir, EphemeralHeadMode::Staged).unwrap();
        assert_eq!(std::fs::read(&index).unwrap(), index_before);
        let staged_files = changed_files(&dir, &head_before, &staged_sha).unwrap();
        assert_eq!(staged_files.len(), 1);
        assert_eq!(staged_files[0].path, "src/lib.rs");
        let staged_content =
            git_stdout(&dir, &["show", &format!("{staged_sha}:src/lib.rs")]).unwrap();
        assert!(
            staged_content.contains("{ 2 }"),
            "staged snapshot must have staged version"
        );

        let wt_sha = materialize_ephemeral_commit(&dir, EphemeralHeadMode::WorkingTree).unwrap();
        assert_eq!(std::fs::read(&index).unwrap(), index_before);
        let wt_files = changed_files(&dir, &head_before, &wt_sha).unwrap();
        let wt_paths: Vec<&str> = wt_files.iter().map(|f| f.path.as_str()).collect();
        assert!(wt_paths.contains(&"src/lib.rs"), "wt_paths={wt_paths:?}");
        assert!(
            wt_paths.contains(&"src/new\tfile.rs"),
            "wt_paths={wt_paths:?}"
        );
        git(&["config", "diff.external", "false"]);
        let diffs = diff_by_file(&dir, &head_before, &wt_sha).unwrap();
        assert!(
            diffs
                .get("src/new\tfile.rs")
                .unwrap()
                .contains("+pub fn b()")
        );
        // The deleted production file follows a test, and the deleted test
        // follows production. Neither inherits its predecessor's classification.
        assert_eq!(compute_metrics(&wt_files, &diffs).branch_delta, -2);
        let wt_content = git_stdout(&dir, &["show", &format!("{wt_sha}:src/lib.rs")]).unwrap();
        assert!(
            wt_content.contains("{ 3 }"),
            "working-tree snapshot must have working-tree version"
        );

        // Verify HEAD and git status (index + working tree) were NOT mutated
        assert_eq!(rev_parse(&dir, "HEAD").unwrap(), Some(head_before));
        assert_eq!(git(&["status", "--porcelain"]), status_before);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
