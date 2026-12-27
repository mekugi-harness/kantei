use crate::stage_cache;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    lock: Option<SlotLock>,
}

impl WorktreeLease {
    pub fn path(&self) -> &Path {
        &self.path
    }

    // Only stable, locked slots may retain build state. Ephemeral paths
    // would create an unbounded collection of single-use caches.
    pub fn build_cache(&self) -> Option<PathBuf> {
        self.lock.as_ref()?;
        let slot = stage_cache::hash_str(&self.path.to_string_lossy());
        Some(
            stage_cache::kantei_cache_root()?
                .join("repro-targets")
                .join(slot),
        )
    }
}

impl Drop for WorktreeLease {
    fn drop(&mut self) {
        if let Err(err) = remove_checkout(&self.repo, &self.path) {
            eprintln!(
                "kantei: cannot remove worktree {}: {err:#}",
                self.path.display()
            );
        }
        drop(self.lock.take());
    }
}

fn remove_checkout(repo: &Path, path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        std::fs::remove_file(path)?;
        return Ok(());
    }
    if path.canonicalize().is_ok_and(|p| p == repo) {
        bail!("refusing to remove the repository root");
    }
    let out = git_cmd(repo)
        .args(["worktree", "remove", "--force"])
        .arg(path)
        .output()
        .context("spawn git worktree remove")?;
    if !out.status.success() && path.join(".git").exists() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if path.try_exists()? {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

pub(crate) fn git_cmd(dir: &Path) -> Command {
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

fn create_detached_worktree_at(
    repo: &Path,
    wt_path: &Path,
    sha: &str,
    deadline: Option<Instant>,
) -> Result<()> {
    if deadline.is_some_and(|d| d <= Instant::now()) {
        bail!("repro timeout before checkout");
    }
    // Replace a missing checkout's stale registration without pruning other worktrees.
    let mut git = git_cmd(repo);
    git.args([
        "-c",
        "core.hooksPath=/dev/null",
        "worktree",
        "add",
        "--detach",
        "--force",
    ])
    .arg(wt_path)
    .arg(sha);
    let out = match deadline {
        Some(end) => crate::process::group_output(&mut git, Some(end)),
        None => git.output(),
    };
    if out
        .as_ref()
        .is_err_and(|err| err.kind() == std::io::ErrorKind::TimedOut)
    {
        // An interrupted add can leave our checkout locked as "initializing".
        // Only unlock the path we just created, while still holding its lease.
        let _ = git_cmd(repo)
            .args(["worktree", "unlock"])
            .arg(wt_path)
            .output();
        remove_checkout(repo, wt_path)?;
        bail!("repro timed out during checkout");
    }
    let out = out.context("spawn git worktree add")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Acquires a disposable detached worktree at a stable, locked path.
///
/// Uses `<repo>/.worktrees` when `.worktrees` is gitignored, otherwise places
/// pooled slots under `$XDG_CACHE_HOME/kantei/worktrees/<repo_hash>` so the
/// repository working tree stays untouched. Falls back to an ephemeral worktree
/// removed on drop if all pool slots are simultaneously locked or no cache dir
/// is available.
pub fn acquire_slot(repo: &Path, kind: &str, sha: &str) -> Result<WorktreeLease> {
    acquire_slot_until(repo, kind, sha, None)
}

pub fn acquire_slot_until(
    repo: &Path,
    kind: &str,
    sha: &str,
    deadline: Option<Instant>,
) -> Result<WorktreeLease> {
    let repo_canon = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    if let Some(pool_root) = resolve_pool_root(&repo_canon) {
        return acquire_slot_in(&repo_canon, &pool_root, kind, sha, deadline);
    }
    let wt_root = repo_canon.join(".worktrees");
    acquire_ephemeral_in(&repo_canon, &wt_root, kind, sha, deadline)
}

pub fn acquire_slot_in(
    repo: &Path,
    pool_root: &Path,
    kind: &str,
    sha: &str,
    deadline: Option<Instant>,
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
                // Recover a slot retained by older versions or an interrupted run.
                if slot_path.symlink_metadata().is_ok() {
                    remove_checkout(&repo_canon, &slot_path)?;
                }
                create_detached_worktree_at(&repo_canon, &slot_path, sha, deadline)?;
                return Ok(WorktreeLease {
                    repo: repo_canon,
                    path: slot_path,
                    lock: Some(lock),
                });
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(_)) => continue,
        }
    }

    acquire_ephemeral_in(&repo_canon, pool_root, kind, sha, deadline)
}

pub(crate) fn acquire_ephemeral_in(
    repo_canon: &Path,
    wt_root: &Path,
    kind: &str,
    sha: &str,
    deadline: Option<Instant>,
) -> Result<WorktreeLease> {
    std::fs::create_dir_all(wt_root).with_context(|| format!("create {}", wt_root.display()))?;
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let wt_path = wt_root.join(format!("kantei-{kind}-tmp-{}-{run_id}", std::process::id()));
    create_detached_worktree_at(repo_canon, &wt_path, sha, deadline)?;
    Ok(WorktreeLease {
        repo: repo_canon.to_path_buf(),
        path: wt_path,
        lock: None,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn make_temp_repo(label: &str) -> (PathBuf, String, String) {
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
    fn test_disposable_checkout_reuses_slot_path() {
        let (repo, sha1, sha2) = make_temp_repo("remove-ignored");
        let pool_root = repo.join(".worktrees");

        let first_path = pool_root.join("kantei-repro-head-slot-0");
        let cache = first_path.join(".cache-dir");
        let stale = cache.join("stale-runner");

        assert!(acquire_slot_until(&repo, "repro-head", &sha1, Some(Instant::now())).is_err());
        assert!(!first_path.exists());
        let lease = acquire_slot_in(&repo, &pool_root, "repro-head", &sha1, None).unwrap();
        assert_eq!(lease.path(), first_path);
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&stale, "old").unwrap();

        // Model a concurrent fork holding the same open file until exec.
        let inherited = lease.lock.as_ref().unwrap().0.try_clone().unwrap();
        drop(lease);
        assert!(!first_path.try_exists().unwrap());

        // Also exercise cleanup on acquisition if a previous run left files behind.
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&stale, "left behind").unwrap();
        let lease2 = acquire_slot_in(&repo, &pool_root, "repro-head", &sha2, None).unwrap();
        assert_eq!(lease2.path(), first_path.as_path());
        assert!(!stale.try_exists().unwrap());
        drop(inherited);
        drop(lease2);

        // A removed directory can still have a Git registration.
        create_detached_worktree_at(&repo, &first_path, &sha1, None).unwrap();
        std::fs::remove_dir_all(&first_path).unwrap();
        let recovered = acquire_slot_in(&repo, &pool_root, "repro-head", &sha2, None).unwrap();
        assert_eq!(recovered.path(), first_path);
        drop(recovered);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn test_concurrent_leases_use_distinct_slots_and_release() {
        let (repo, sha1, sha2) = make_temp_repo("concurrent");
        let pool_root = repo.join(".worktrees");

        let lease0 = acquire_slot_in(&repo, &pool_root, "gates", &sha1, None).unwrap();
        let lease1 = acquire_slot_in(&repo, &pool_root, "gates", &sha2, None).unwrap();
        assert!(lease0.path().ends_with("kantei-gates-slot-0"));
        assert!(lease1.path().ends_with("kantei-gates-slot-1"));
        assert_ne!(lease0.path(), lease1.path());
        let cache = lease0.build_cache().unwrap();
        assert!(!cache.starts_with(lease0.path()));
        assert_ne!(Some(&cache), lease1.build_cache().as_ref());

        drop(lease0);
        assert!(lease1.path().join("src/lib.rs").is_file());
        let lease_reused = acquire_slot_in(&repo, &pool_root, "gates", &sha2, None).unwrap();
        assert!(lease_reused.path().ends_with("kantei-gates-slot-0"));
        assert_eq!(Some(cache), lease_reused.build_cache());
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

        let lease = acquire_slot_in(&repo, &pool_root, "gates", &sha1, None).unwrap();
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

        let lease = acquire_slot_in(&repo, &pool_root, "gates", &sha1, None).unwrap();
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
