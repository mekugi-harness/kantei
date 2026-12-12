use crate::stage_cache;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_POOL_SLOTS: usize = 16;

const GIT_LOCAL_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanMode {
    /// Remove untracked non-ignored files (`git clean -fd`), retaining gitignored
    /// caches such as `node_modules/`, `target/`, and `.venv/`.
    KeepIgnored,
    /// Remove all untracked and ignored files (`git clean -fdx`) while keeping the
    /// worktree slot path stable for external path-keyed caches.
    RemoveIgnored,
}

impl CleanMode {
    fn clean_flag(self) -> &'static str {
        match self {
            CleanMode::KeepIgnored => "-fd",
            CleanMode::RemoveIgnored => "-fdx",
        }
    }
}

struct SlotLock(File);

impl Drop for SlotLock {
    fn drop(&mut self) {
        // A concurrent fork can hold a copy of the descriptor until exec.
        // Closing our copy alone would leave the slot locked in the meantime.
        let _ = self.0.unlock();
    }
}

pub struct WorktreeLease {
    repo: PathBuf,
    path: PathBuf,
    clean_mode: CleanMode,
    lock: Option<SlotLock>,
}

impl WorktreeLease {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorktreeLease {
    fn drop(&mut self) {
        let is_symlink = self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_symlink {
            let _ = std::fs::remove_file(&self.path);
            return;
        }
        let points_to_repo = self
            .path
            .canonicalize()
            .ok()
            .zip(self.repo.canonicalize().ok())
            .is_some_and(|(a, b)| a == b);
        if points_to_repo {
            return;
        }
        if self.lock.is_none() {
            let _ = git_cmd(&self.repo)
                .args(["worktree", "remove", "--force"])
                .arg(&self.path)
                .output();
            if self.path.exists() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        } else if self.path.exists() {
            // Leave the slot spotless for the next run according to its clean policy.
            let _ = git_cmd(&self.path).args(["reset", "--hard", "HEAD"]).output();
            let _ = git_cmd(&self.path)
                .args(["clean", self.clean_mode.clean_flag()])
                .output();
        }
        // The slot lock drops after cleanup, including on early returns.
    }
}

fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for var in GIT_LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.arg("-C").arg(dir);
    cmd
}

fn is_worktrees_dir_gitignored(repo: &Path) -> bool {
    // Check a probe path inside `.worktrees/` so directory-only gitignore rules
    // (like `/.worktrees/`) match even before `.worktrees/` exists on disk.
    git_cmd(repo)
        .args(["check-ignore", "-q", ".worktrees/probe"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn resolve_pool_root(repo: &Path) -> Option<PathBuf> {
    if is_worktrees_dir_gitignored(repo) {
        return Some(repo.join(".worktrees"));
    }
    let cache_root = stage_cache::kantei_cache_root()?;
    let repo_hash = stage_cache::hash_str(&repo.to_string_lossy());
    Some(cache_root.join("worktrees").join(repo_hash))
}

fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let out = git_cmd(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(p.canonicalize().unwrap_or(p))
}

fn is_valid_worktree_of(repo: &Path, slot_path: &Path) -> bool {
    let Ok(meta) = slot_path.symlink_metadata() else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    if slot_path
        .canonicalize()
        .ok()
        .zip(repo.canonicalize().ok())
        .is_some_and(|(a, b)| a == b)
    {
        return false;
    }
    if !slot_path.join(".git").exists() {
        return false;
    }
    let Some(repo_common) = git_common_dir(repo) else {
        return false;
    };
    let Some(slot_common) = git_common_dir(slot_path) else {
        return false;
    };
    repo_common == slot_common
}

fn reset_worktree_to_sha(slot_path: &Path, sha: &str, clean_mode: CleanMode) -> Result<()> {
    let checkout = git_cmd(slot_path)
        .args(["-c", "core.hooksPath=/dev/null", "checkout", "--force", "--detach", sha])
        .output()
        .context("spawn git checkout --detach in reusable worktree")?;
    if !checkout.status.success() {
        bail!("{}", String::from_utf8_lossy(&checkout.stderr).trim());
    }
    let reset = git_cmd(slot_path)
        .args(["reset", "--hard", sha])
        .output()
        .context("spawn git reset --hard in reusable worktree")?;
    if !reset.status.success() {
        bail!("{}", String::from_utf8_lossy(&reset.stderr).trim());
    }
    let clean = git_cmd(slot_path)
        .args(["clean", clean_mode.clean_flag()])
        .output()
        .context("spawn git clean in reusable worktree")?;
    if !clean.status.success() {
        bail!("{}", String::from_utf8_lossy(&clean.stderr).trim());
    }
    Ok(())
}

fn create_detached_worktree_at(repo: &Path, wt_path: &Path, sha: &str) -> Result<()> {
    let out = git_cmd(repo)
        .args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--detach"])
        .arg(wt_path)
        .arg(sha)
        .output()
        .context("spawn git worktree add")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn prepare_reusable_worktree(
    repo: &Path,
    slot_path: &Path,
    sha: &str,
    clean_mode: CleanMode,
) -> Result<()> {
    if is_valid_worktree_of(repo, slot_path)
        && reset_worktree_to_sha(slot_path, sha, clean_mode).is_ok()
    {
        return Ok(());
    }
    if let Ok(meta) = slot_path.symlink_metadata() {
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(slot_path);
        } else {
            let _ = git_cmd(repo)
                .args(["worktree", "remove", "--force"])
                .arg(slot_path)
                .output();
            if slot_path.exists() {
                let _ = std::fs::remove_dir_all(slot_path);
            }
        }
    }
    let _ = git_cmd(repo).args(["worktree", "prune"]).output();
    create_detached_worktree_at(repo, slot_path, sha)
}

/// Acquires a locked, reusable detached worktree checked out at `sha`.
///
/// Uses `<repo>/.worktrees` when `.worktrees` is gitignored, otherwise places
/// pooled slots under `$XDG_CACHE_HOME/kantei/worktrees/<repo_hash>` so the
/// repository working tree stays untouched. Falls back to an ephemeral worktree
/// removed on drop if all pool slots are simultaneously locked or no cache dir
/// is available.
pub fn acquire_slot(
    repo: &Path,
    kind: &str,
    sha: &str,
    clean_mode: CleanMode,
) -> Result<WorktreeLease> {
    let repo_canon = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    if let Some(pool_root) = resolve_pool_root(&repo_canon) {
        return acquire_slot_in(&repo_canon, &pool_root, kind, sha, clean_mode);
    }
    let wt_root = repo_canon.join(".worktrees");
    acquire_ephemeral_in(&repo_canon, &wt_root, kind, sha, clean_mode)
}

pub fn acquire_slot_in(
    repo: &Path,
    pool_root: &Path,
    kind: &str,
    sha: &str,
    clean_mode: CleanMode,
) -> Result<WorktreeLease> {
    let repo_canon = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    std::fs::create_dir_all(pool_root)
        .with_context(|| format!("create worktree pool dir {}", pool_root.display()))?;

    for slot in 0..MAX_POOL_SLOTS {
        let lock_path = pool_root.join(format!(".kantei-{kind}-slot-{slot}.lock"));
        let Ok(file) = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            continue;
        };
        match file.try_lock() {
            Ok(()) => {
                let lock = SlotLock(file);
                let slot_path = pool_root.join(format!("kantei-{kind}-slot-{slot}"));
                prepare_reusable_worktree(&repo_canon, &slot_path, sha, clean_mode)?;
                return Ok(WorktreeLease {
                    repo: repo_canon,
                    path: slot_path,
                    clean_mode,
                    lock: Some(lock),
                });
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(_)) => continue,
        }
    }

    acquire_ephemeral_in(&repo_canon, pool_root, kind, sha, clean_mode)
}

fn acquire_ephemeral_in(
    repo_canon: &Path,
    wt_root: &Path,
    kind: &str,
    sha: &str,
    clean_mode: CleanMode,
) -> Result<WorktreeLease> {
    std::fs::create_dir_all(wt_root)
        .with_context(|| format!("create {}", wt_root.display()))?;
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let wt_path = wt_root.join(format!("kantei-{kind}-tmp-{}-{run_id}", std::process::id()));
    create_detached_worktree_at(repo_canon, &wt_path, sha)?;
    Ok(WorktreeLease {
        repo: repo_canon.to_path_buf(),
        path: wt_path,
        clean_mode,
        lock: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_repo(label: &str) -> (PathBuf, String, String) {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "kantei-wt-pool-{label}-{}-{uniq}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".gitignore"), ".worktrees/\n.cache-dir/\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        let run = |args: &[&str]| {
            let out = git_cmd(&dir)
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
        run(&["commit", "-m", "v1"]);
        let sha1 = run(&["rev-parse", "HEAD"]);

        std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "v2"]);
        let sha2 = run(&["rev-parse", "HEAD"]);
        (dir, sha1, sha2)
    }

    #[test]
    fn test_reusable_slot_preserves_ignored_caches_and_cleans_untracked() {
        let (repo, sha1, sha2) = make_temp_repo("reuse");
        let pool_root = repo.join(".worktrees");

        let first_path = {
            let lease =
                acquire_slot_in(&repo, &pool_root, "gates", &sha1, CleanMode::KeepIgnored).unwrap();
            assert!(lease.path().ends_with("kantei-gates-slot-0"));
            assert!(
                std::fs::read_to_string(lease.path().join("src/lib.rs"))
                    .unwrap()
                    .contains("{ 1 }")
            );
            // Simulate a gitignored build cache and a non-ignored untracked file + tracked edit.
            std::fs::create_dir_all(lease.path().join(".cache-dir")).unwrap();
            std::fs::write(lease.path().join(".cache-dir/warm.bin"), "cached").unwrap();
            std::fs::write(lease.path().join("stray.txt"), "remove me").unwrap();
            std::fs::write(lease.path().join("src/lib.rs"), "dirty").unwrap();
            lease.path().to_path_buf()
        };

        // After drop, stray untracked files and dirty tracked edits are cleaned while the slot stays warm.
        assert!(first_path.exists());
        assert!(!first_path.join("stray.txt").exists());
        assert!(first_path.join(".cache-dir/warm.bin").exists());
        assert!(
            std::fs::read_to_string(first_path.join("src/lib.rs"))
                .unwrap()
                .contains("{ 1 }")
        );

        // Second acquire for sha2 reuses the exact same slot path and preserves the ignored cache.
        let lease2 =
            acquire_slot_in(&repo, &pool_root, "gates", &sha2, CleanMode::KeepIgnored).unwrap();
        assert_eq!(lease2.path(), first_path.as_path());
        assert!(
            std::fs::read_to_string(lease2.path().join("src/lib.rs"))
                .unwrap()
                .contains("{ 2 }")
        );
        assert_eq!(
            std::fs::read_to_string(lease2.path().join(".cache-dir/warm.bin")).unwrap(),
            "cached"
        );
        drop(lease2);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_remove_ignored_mode_wipes_ignored_files_while_reusing_slot_path() {
        let (repo, sha1, sha2) = make_temp_repo("remove-ignored");
        let pool_root = repo.join(".worktrees");

        let first_path = pool_root.join("kantei-repro-head-slot-0");
        let cache = first_path.join(".cache-dir");
        let stale = cache.join("stale-runner");

        let lease = acquire_slot_in(
            &repo,
            &pool_root,
            "repro-head",
            &sha1,
            CleanMode::RemoveIgnored,
        )
        .unwrap();
        assert_eq!(lease.path(), first_path);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&stale, "old").unwrap();

        // Model a concurrent fork holding the same open file until exec.
        let inherited = lease.lock.as_ref().unwrap().0.try_clone().unwrap();
        drop(lease);
        assert!(!stale.try_exists().unwrap());

        // Also exercise cleanup on acquisition if a previous run left files behind.
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&stale, "left behind").unwrap();
        let lease2 = acquire_slot_in(
            &repo,
            &pool_root,
            "repro-head",
            &sha2,
            CleanMode::RemoveIgnored,
        )
        .unwrap();
        assert_eq!(lease2.path(), first_path.as_path());
        assert!(!stale.try_exists().unwrap());
        drop(inherited);
        drop(lease2);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_concurrent_leases_use_distinct_slots_and_release() {
        let (repo, sha1, sha2) = make_temp_repo("concurrent");
        let pool_root = repo.join(".worktrees");

        let lease0 =
            acquire_slot_in(&repo, &pool_root, "gates", &sha1, CleanMode::KeepIgnored).unwrap();
        let lease1 =
            acquire_slot_in(&repo, &pool_root, "gates", &sha2, CleanMode::KeepIgnored).unwrap();
        assert!(lease0.path().ends_with("kantei-gates-slot-0"));
        assert!(lease1.path().ends_with("kantei-gates-slot-1"));
        assert_ne!(lease0.path(), lease1.path());

        drop(lease0);
        let lease_reused =
            acquire_slot_in(&repo, &pool_root, "gates", &sha2, CleanMode::KeepIgnored).unwrap();
        assert!(lease_reused.path().ends_with("kantei-gates-slot-0"));
        drop(lease_reused);
        drop(lease1);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_corrupted_slot_recovers_automatically() {
        let (repo, sha1, _sha2) = make_temp_repo("corrupt");
        let pool_root = repo.join(".worktrees");
        let corrupt_slot = pool_root.join("kantei-gates-slot-0");
        std::fs::create_dir_all(&corrupt_slot).unwrap();
        std::fs::write(corrupt_slot.join("junk.txt"), "broken").unwrap();

        let lease =
            acquire_slot_in(&repo, &pool_root, "gates", &sha1, CleanMode::KeepIgnored).unwrap();
        assert_eq!(lease.path(), corrupt_slot.as_path());
        assert!(!corrupt_slot.join("junk.txt").exists());
        assert!(corrupt_slot.join("src/lib.rs").exists());
        drop(lease);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_slot_pointing_to_repo_is_unlinked_without_touching_repo() {
        let (repo, sha1, _sha2) = make_temp_repo("symlink");
        let pool_root = repo.join(".worktrees");
        std::fs::create_dir_all(&pool_root).unwrap();
        let slot = pool_root.join("kantei-gates-slot-0");
        std::fs::write(repo.join("untracked-user-work.txt"), "keep me").unwrap();
        std::os::unix::fs::symlink(&repo, &slot).unwrap();

        let lease =
            acquire_slot_in(&repo, &pool_root, "gates", &sha1, CleanMode::KeepIgnored).unwrap();
        assert!(!slot.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(repo.join("untracked-user-work.txt")).unwrap(),
            "keep me",
            "user repo must never be reset or cleaned through a slot symlink"
        );
        drop(lease);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_is_worktrees_dir_gitignored_matches_dir_only_rule_before_dir_exists() {
        let (repo, _sha1, _sha2) = make_temp_repo("ignore-check");
        assert!(!repo.join(".worktrees").exists());
        assert!(
            is_worktrees_dir_gitignored(&repo),
            "/.worktrees/ rule must match before .worktrees directory is created"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }
}
