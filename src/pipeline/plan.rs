use super::{PreflightError, evaluate_diff_preflight_guard};
use crate::config::{self, KanteiConfig};
use crate::git::{self, EphemeralHeadMode};
use crate::runner;
use crate::shard::{self, ShardPlan};
use crate::types::TargetInfo;
use anyhow::{Context, Result};
use clap::Args;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Args, Debug, Clone)]
pub struct TargetOptions {
    /// Path to the target git repository
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Base git ref (defaults to HEAD for snapshots or the repository default branch)
    #[arg(long)]
    base: Option<String>,
    /// Head git ref for comparison
    #[arg(long, default_value = "HEAD")]
    head: String,
    /// Snapshot staged changes against the base
    #[arg(long, conflicts_with_all = ["working_tree", "patch"])]
    staged: bool,
    /// Snapshot working-tree changes including untracked, non-ignored files
    #[arg(long, conflicts_with_all = ["staged", "patch"])]
    working_tree: bool,
    /// Apply a unified diff/patch file (or '-' to read from stdin) as the review range
    #[arg(long, value_name = "PATH", conflicts_with_all = ["staged", "working_tree"])]
    patch: Option<PathBuf>,
}

#[derive(Args, Debug, Clone)]
pub struct DiffOptions {
    #[command(flatten)]
    pub target: TargetOptions,
    /// Limit truncated production files (overrides [diff].max_truncated_prod_files)
    #[arg(long)]
    max_truncated_files: Option<usize>,
    /// Bypass diff size limits even if some files cannot be assigned to a shard
    #[arg(long)]
    pub allow_oversized_diff: bool,
}

impl DiffOptions {
    pub(super) fn resolve(&self) -> Result<(TargetInfo, KanteiConfig)> {
        let (target, mut config) = self.target.resolve()?;
        config.diff.max_truncated_prod_files = self
            .max_truncated_files
            .or(config.diff.max_truncated_prod_files);
        Ok((target, config))
    }
}

fn read_patch_bytes(path: &Path) -> Result<Vec<u8>> {
    if path == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| PreflightError(format!("read patch from stdin: {e}")))?;
        Ok(buf)
    } else {
        std::fs::read(path)
            .map_err(|e| PreflightError(format!("read patch file {}: {e}", path.display())).into())
    }
}

impl TargetOptions {
    pub(super) fn resolve(&self) -> Result<(TargetInfo, KanteiConfig)> {
        let resolve_ref = |kind: &str, name: &str| -> Result<String> {
            let message = || format!("resolve {kind} ref {name}");
            git::rev_parse(&self.repo, name)
                .with_context(message)?
                .ok_or_else(|| PreflightError(format!("{}: invalid commit", message())).into())
        };
        let (base_ref, base_sha, head_ref, head_sha) = if let Some(patch_path) = &self.patch {
            let patch_bytes = read_patch_bytes(patch_path)?;
            if git::is_empty_patch_input(&patch_bytes) {
                let base_ref = self.base.clone().unwrap_or_else(|| "HEAD".to_string());
                let base_sha = resolve_ref("base", &base_ref)?;
                (base_ref, base_sha.clone(), "PATCH".to_string(), base_sha)
            } else if let Some(explicit_base) = &self.base {
                let base_sha = resolve_ref("base", explicit_base)?;
                let head_sha =
                    git::apply_patch_to_commit(&self.repo, &base_sha, &patch_bytes, false)
                        .map_err(|e| {
                            PreflightError(format!("apply patch onto {explicit_base}: {e}"))
                        })?;
                (
                    explicit_base.clone(),
                    base_sha,
                    "PATCH".to_string(),
                    head_sha,
                )
            } else {
                let head_commit = resolve_ref("base", "HEAD")?;
                match git::apply_patch_to_commit(&self.repo, &head_commit, &patch_bytes, false) {
                    Ok(patched_sha) => (
                        "HEAD".to_string(),
                        head_commit,
                        "PATCH".to_string(),
                        patched_sha,
                    ),
                    Err(forward_err) => {
                        let wt_sha = git::materialize_ephemeral_commit(
                            &self.repo,
                            EphemeralHeadMode::WorkingTree,
                        )?;
                        if wt_sha != head_commit {
                            match git::apply_patch_to_commit(
                                &self.repo,
                                &wt_sha,
                                &patch_bytes,
                                true,
                            ) {
                                Ok(reverse_base_sha) => (
                                    "PATCH_BASE".to_string(),
                                    reverse_base_sha,
                                    "WORKTREE".to_string(),
                                    wt_sha,
                                ),
                                Err(reverse_err) => {
                                    return Err(PreflightError(format!(
                                        "apply patch onto HEAD ({forward_err}) or reverse-apply onto working tree ({reverse_err})"
                                    ))
                                    .into());
                                }
                            }
                        } else {
                            return Err(PreflightError(format!(
                                "apply patch onto HEAD: {forward_err}"
                            ))
                            .into());
                        }
                    }
                }
            }
        } else {
            let base_ref = match &self.base {
                Some(base) => base.clone(),
                None if self.staged || self.working_tree => "HEAD".to_string(),
                None => git::default_base_ref(&self.repo)?,
            };
            let base_sha = resolve_ref("base", &base_ref)?;
            let (head_ref, head_sha) = if self.staged {
                (
                    "STAGED".to_string(),
                    git::materialize_ephemeral_commit(&self.repo, EphemeralHeadMode::Staged)?,
                )
            } else if self.working_tree {
                (
                    "WORKTREE".to_string(),
                    git::materialize_ephemeral_commit(&self.repo, EphemeralHeadMode::WorkingTree)?,
                )
            } else {
                (self.head.clone(), resolve_ref("head", &self.head)?)
            };
            (base_ref, base_sha, head_ref, head_sha)
        };
        let config = config::load_kantei_config(&self.repo, &head_sha)?;
        let target = TargetInfo {
            repo: runner::repo_display(&self.repo),
            base_ref,
            head_ref,
            base_sha,
            head_sha,
        };
        Ok((target, config))
    }
}

#[derive(Serialize)]
#[serde(tag = "status", content = "message", rename_all = "snake_case")]
enum DiffGuard {
    Pass,
    Warning(String),
    Blocked(String),
}

#[derive(Serialize)]
pub struct ReviewPlan {
    target: TargetInfo,
    files_changed: usize,
    deleted_files: BTreeSet<String>,
    coverage_incomplete: bool,
    max_shards: usize,
    max_truncated_prod_files: Option<usize>,
    allow_oversized_diff: bool,
    guard: DiffGuard,
    #[serde(flatten)]
    coverage: ShardPlan,
}

impl ReviewPlan {
    pub fn build(opts: DiffOptions) -> Result<Self> {
        let (target, config) = opts.resolve()?;
        let repo = &opts.target.repo;
        let files = git::changed_files(repo, &target.base_sha, &target.head_sha)?;
        let diffs = git::diff_by_file(repo, &target.base_sha, &target.head_sha)?;
        let coverage = shard::build_shards(repo, &target.head_sha, &files, &diffs, &config.diff);
        let max_truncated_prod_files = config.diff.max_truncated_prod_files;
        let guard = match evaluate_diff_preflight_guard(
            &coverage,
            &files,
            max_truncated_prod_files,
            opts.allow_oversized_diff,
        ) {
            Ok(None) => DiffGuard::Pass,
            Ok(Some(diag)) => DiffGuard::Warning(diag.message),
            Err(err) => DiffGuard::Blocked(err.0),
        };
        Ok(Self {
            target,
            files_changed: files.len(),
            deleted_files: files
                .into_iter()
                .filter(|f| f.status == "D")
                .map(|f| f.path)
                .collect(),
            coverage_incomplete: !coverage.overflow_prod_files.is_empty(),
            max_shards: shard::MAX_SHARDS,
            max_truncated_prod_files,
            allow_oversized_diff: opts.allow_oversized_diff,
            guard,
            coverage,
        })
    }

    pub fn blocked(&self) -> bool {
        matches!(self.guard, DiffGuard::Blocked(_))
    }

    pub fn markdown(&self) -> String {
        let c = &self.coverage;
        let count = |n, noun: &str| format!("{n} {noun}{}", if n == 1 { "" } else { "s" });
        let mut out = format!(
            "# Kantei review plan\n\n{} · {} · {}\n\n\
             - Target `{}..{}`\n\
             - Blocking review would cover {}\n\
             - Up to {} shards, {} bytes per shard, {}\n",
            count(self.files_changed, "file"),
            count(c.shards.len(), "shard"),
            count(c.truncated_prod_files.len(), "truncated file"),
            self.target.base_ref,
            self.target.head_ref,
            count(c.prod_files_included, "production file"),
            self.max_shards,
            c.max_shard_bytes,
            self.max_truncated_prod_files.map_or_else(
                || "no truncation limit".into(),
                |n| count(n, "truncated file"),
            ),
        );
        if self.allow_oversized_diff {
            out.push_str("- Diff size guard bypassed\n");
        }
        match &self.guard {
            DiffGuard::Blocked(msg) => writeln!(out, "\n**Review blocked** · {msg}").unwrap(),
            DiffGuard::Warning(msg) => writeln!(out, "\n**Warning** · {msg}").unwrap(),
            DiffGuard::Pass => {}
        }
        if self.coverage_incomplete {
            out.push_str(
                "\n**Incomplete coverage** · Unassigned files count toward the truncation limit.\n",
            );
        }
        let mut group = |heading: &str, files: &[String]| {
            if files.is_empty() {
                return;
            }
            writeln!(out, "\n## {heading}\n").unwrap();
            for path in files {
                write!(out, "- `{}`", path.escape_debug()).unwrap();
                if self.deleted_files.contains(path) {
                    out.push_str(" (deleted)");
                }
                if c.truncated_prod_files.binary_search(path).is_ok()
                    && c.overflow_prod_files.binary_search(path).is_err()
                {
                    out.push_str(" (truncated)");
                }
                out.push('\n');
            }
        };
        for shard in &c.shards {
            group(
                &format!(
                    "Shard {} · {} · {} bytes",
                    shard.id + 1,
                    shard.label.escape_debug(),
                    shard.bytes
                ),
                &shard.files,
            );
        }
        group("Unassigned production files", &c.overflow_prod_files);
        group("Tests eligible for advisory review", &c.test_files);
        group("Generated or excluded files", &c.generated_files);
        out
    }
}
