use crate::types::DiffMetrics;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    pub is_test: bool,
    pub added: usize,
    pub deleted: usize,
}

pub fn git_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("run git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    Ok(git_stdout(repo, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?
        .trim()
        .to_string())
}

pub fn default_base_ref(repo: &Path) -> String {
    if let Ok(s) = git_stdout(repo, &["symbolic-ref", "refs/remotes/origin/HEAD"])
        && let Some(branch) = s.trim().strip_prefix("refs/remotes/origin/")
    {
        if rev_parse(repo, branch).is_ok() {
            return branch.to_string();
        }
        let remote = format!("origin/{branch}");
        if rev_parse(repo, &remote).is_ok() {
            return remote;
        }
    }
    for cand in ["main", "origin/main", "master", "origin/master"] {
        if rev_parse(repo, cand).is_ok() {
            return cand.to_string();
        }
    }
    "HEAD~1".to_string()
}

pub fn is_test_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("/tests/")
        || p.starts_with("tests/")
        || p.contains("/__tests__/")
        || p.ends_with("_test.go")
        || p.ends_with("_test.rs")
        || p.ends_with("_tests.rs")
        || p.ends_with(".test.ts")
        || p.ends_with(".test.tsx")
        || p.ends_with(".test.js")
        || p.ends_with(".test.jsx")
        || p.ends_with(".spec.ts")
        || p.ends_with(".spec.tsx")
        || p.ends_with(".spec.js")
        || p.ends_with(".spec.jsx")
        || p.ends_with("_test.py")
        || p.starts_with("test_")
}

pub fn changed_files(repo: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<ChangedFile>> {
    let range = format!("{base_sha}..{head_sha}");
    let status_out = git_stdout(repo, &["diff", "--name-status", "-z", &range])?;
    let numstat_out = git_stdout(repo, &["diff", "--numstat", "-z", &range])?;

    let mut statuses = std::collections::HashMap::new();
    let mut st_tokens = status_out.split('\0').filter(|s| !s.is_empty());
    while let Some(code) = st_tokens.next() {
        let is_rename_or_copy = code.starts_with('R') || code.starts_with('C');
        if is_rename_or_copy {
            let _old = st_tokens.next();
            if let Some(new_path) = st_tokens.next() {
                statuses.insert(new_path.to_string(), code.to_string());
            }
        } else if let Some(path) = st_tokens.next() {
            statuses.insert(path.to_string(), code.to_string());
        }
    }

    let mut files = Vec::new();
    let mut ns_tokens = numstat_out.split('\0');
    while let Some(entry) = ns_tokens.next() {
        if entry.is_empty() {
            continue;
        }
        let parts: Vec<&str> = entry.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added = parts[0].parse::<usize>().unwrap_or(0);
        let deleted = parts[1].parse::<usize>().unwrap_or(0);
        let path = if parts[2].is_empty() {
            let _old = ns_tokens.next();
            match ns_tokens.next() {
                Some(new_p) => new_p.to_string(),
                None => continue,
            }
        } else {
            parts[2].to_string()
        };
        let status = statuses.get(&path).cloned().unwrap_or_else(|| "M".to_string());
        files.push(ChangedFile {
            is_test: is_test_path(&path),
            path,
            status,
            added,
            deleted,
        });
    }
    Ok(files)
}

pub fn file_exists_at_ref(repo: &Path, git_ref: &str, path: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-e", &format!("{git_ref}:{path}")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn diff_text(repo: &Path, base_sha: &str, head_sha: &str, path: Option<&str>, max_bytes: usize) -> Result<String> {
    let range = format!("{base_sha}..{head_sha}");
    let mut args = vec!["diff", "--unified=3", &range];
    if let Some(p) = path {
        args.push("--");
        args.push(p);
    }
    let mut out = git_stdout(repo, &args)?;
    if out.len() > max_bytes {
        let mut cut = max_bytes;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("
... [diff truncated; use tools.git_diff({ path }) for specific files] ...
");
    }
    Ok(out)
}

pub fn compute_metrics(repo: &Path, base_sha: &str, head_sha: &str, files: &[ChangedFile]) -> Result<DiffMetrics> {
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
        }
    }
    m.prod_net_loc_delta = m.prod_lines_added as isize - m.prod_lines_deleted as isize;

    let raw_diff = git_stdout(repo, &["diff", "--unified=0", &format!("{base_sha}..{head_sha}")])?;
    let mut current_is_test = false;
    let mut branch_delta: isize = 0;
    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_is_test = is_test_path(rest);
            continue;
        }
        if current_is_test || line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
            continue;
        }
        if let Some(code) = line.strip_prefix('+') {
            branch_delta += count_branches(code) as isize;
        } else if let Some(code) = line.strip_prefix('-') {
            branch_delta -= count_branches(code) as isize;
        }
    }
    m.branch_delta = branch_delta;
    Ok(m)
}

pub fn count_branches(line: &str) -> usize {
    let trimmed = line.trim();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return 0;
    }
    let mut count = 0;
    for kw in ["if ", "if(", "else if", "match ", "switch ", "case ", "catch ", "catch("] {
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

pub fn read_file_at_ref(repo: &Path, git_ref: &str, path: &str, start_line: usize, end_line: usize) -> Result<String> {
    let spec = format!("{git_ref}:{path}");
    let content = git_stdout(repo, &["show", &spec])?;
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Ok(String::new());
    }
    let start = start_line.saturating_sub(1).min(lines.len());
    let end = end_line.min(lines.len()).max(start);
    let max_span = (start + 300).min(end);
    let mut buf = String::new();
    for (idx, line) in lines[start..max_span].iter().enumerate() {
        buf.push_str(&format!("{}: {}
", start + idx + 1, line));
    }
    if max_span < end {
        buf.push_str("... [truncated to 300 lines] ...
");
    }
    Ok(buf)
}

pub fn git_grep_at_ref(repo: &Path, git_ref: &str, pattern: &str, path_glob: Option<&str>, max_matches: usize) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["grep", "-n", "-I", "--max-count=20", "-E", pattern, git_ref]);
    if let Some(glob) = path_glob
        && !glob.trim().is_empty()
    {
        cmd.arg("--").arg(glob);
    }
    let out = cmd.output().context("run git grep")?;
    if !out.status.success() {
        // exit code 1 means no matches
        if out.status.code() == Some(1) {
            return Ok(String::new());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git grep failed: {}", stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let limit = max_matches.clamp(1, 100);
    let collected: Vec<&str> = stdout.lines().take(limit).collect();
    Ok(collected.join("
"))
}

pub fn list_files_at_ref(repo: &Path, git_ref: &str, prefix: Option<&str>, limit: usize) -> Result<Vec<String>> {
    let mut args = vec!["ls-tree", "-r", "--name-only", git_ref];
    if let Some(p) = prefix
        && !p.trim().is_empty()
    {
        args.push("--");
        args.push(p);
    }
    let out = git_stdout(repo, &args)?;
    Ok(out.lines().take(limit.clamp(1, 500)).map(str::to_string).collect())
}
