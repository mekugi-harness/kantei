use crate::config::KagamiConfig as KanteiKagamiConfig;
use crate::git::ChangedFile;
use crate::types::StageDiagnostic;
use anyhow::{Context, Result, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use kagami::config::{KagamiConfig, normalize_rel_path, parse_allowlist};
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, DeadSymbol, analyze_dead};
use kagami::graph::scip::{apply_scip_overlay, load_scip_file};
use kagami::graph::{CodeGraph, SourceBuildOptions};
use kagami::ir::similar::{SimilarOptions, find_similar_all_cancellable};
use kagami::lang::CancelledError;
use kagami::model::{Confidence, Language, SymbolKind};
use kagami::walker::detect_language;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_KAGAMI_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PARSE_TIMEOUT_MICROS: u64 = 2_000_000;
const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024;
const SIMILAR_LIMIT: usize = 15;

const META_DIRS: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".bzr",
    ".kagami",
    ".worktrees",
    "node_modules",
    "target",
    ".svelte-kit",
    "dist",
    "build",
    "__pycache__",
];

pub fn is_markdown_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

fn non_markdown_langs() -> HashSet<Language> {
    [
        Language::Go,
        Language::Rust,
        Language::TypeScript,
        Language::JavaScript,
        Language::Svelte,
        Language::Just,
        Language::Bash,
        Language::JsonSchema,
    ]
    .into_iter()
    .collect()
}

fn resolve_git_toplevel(repo: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipSource {
    pub path: PathBuf,
    pub repo_confined: bool,
}

#[derive(Debug, Clone)]
pub struct KagamiAnalysisOptions {
    pub min_confidence: Confidence,
    pub cross_lang_similar: bool,
    pub min_similarity: f64,
    pub scip_files: Vec<ScipSource>,
}

impl Default for KagamiAnalysisOptions {
    fn default() -> Self {
        let cfg = KanteiKagamiConfig::default();
        Self {
            min_confidence: cfg.min_confidence,
            cross_lang_similar: cfg.cross_lang_similar,
            min_similarity: cfg.min_similarity,
            scip_files: Vec::new(),
        }
    }
}

impl KagamiAnalysisOptions {
    pub fn from_config_and_cli(
        repo: &Path,
        cfg: &KanteiKagamiConfig,
        cli_scip_files: &[PathBuf],
    ) -> Self {
        #[derive(Hash, PartialEq, Eq)]
        enum ScipDedupKey {
            Canonical(PathBuf),
            Raw(std::ffi::OsString),
        }

        let repo_root = resolve_git_toplevel(repo).unwrap_or_else(|| repo.to_path_buf());
        let dedup_key = |p: &Path| -> ScipDedupKey {
            match std::fs::canonicalize(p) {
                Ok(c) => ScipDedupKey::Canonical(c),
                Err(_) => ScipDedupKey::Raw(p.as_os_str().to_os_string()),
            }
        };
        let mut scip_files: Vec<ScipSource> = Vec::new();
        let mut seen_idx: HashMap<ScipDedupKey, usize> = HashMap::new();
        for raw in &cfg.scip_files {
            let p = PathBuf::from(raw);
            let resolved = if p.is_absolute() { p } else { repo_root.join(p) };
            let key = dedup_key(&resolved);
            if let std::collections::hash_map::Entry::Vacant(e) = seen_idx.entry(key) {
                e.insert(scip_files.len());
                scip_files.push(ScipSource {
                    path: resolved,
                    repo_confined: true,
                });
            }
        }
        for p in cli_scip_files {
            let key = dedup_key(p);
            if let Some(&idx) = seen_idx.get(&key) {
                // Explicit operator CLI --scip replaces any matching PR config entry.
                scip_files[idx] = ScipSource {
                    path: p.clone(),
                    repo_confined: false,
                };
            } else {
                seen_idx.insert(key, scip_files.len());
                scip_files.push(ScipSource {
                    path: p.clone(),
                    repo_confined: false,
                });
            }
        }
        Self {
            min_confidence: cfg.min_confidence,
            cross_lang_similar: cfg.cross_lang_similar,
            min_similarity: cfg.min_similarity,
            scip_files,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KagamiDiffScope {
    pub code_prod_paths: Vec<String>,
    pub changed_md_paths: Vec<String>,
    pub all_changed_paths: HashSet<String>,
    pub head_to_base: HashMap<String, String>,
}

impl KagamiDiffScope {
    pub fn from_changed_files(files: &[ChangedFile], generated_set: &HashSet<String>) -> Self {
        let mut scope = Self::default();
        for f in files {
            let norm_path = normalize_path(&f.path);
            let norm_old = f
                .old_path
                .as_deref()
                .map(normalize_path)
                .filter(|p| !p.is_empty());
            if !norm_path.is_empty() {
                scope.all_changed_paths.insert(norm_path.clone());
            }
            if let Some(ref old) = norm_old {
                scope.all_changed_paths.insert(old.clone());
            }
            if !norm_path.is_empty() && !f.status.starts_with('A') && !f.status.starts_with('D') {
                let base_path = norm_old.unwrap_or_else(|| norm_path.clone());
                scope.head_to_base.insert(norm_path.clone(), base_path);
            }
            if !norm_path.is_empty()
                && !f.is_test
                && !f.status.starts_with('D')
                && !generated_set.contains(&f.path)
            {
                if is_markdown_path(&norm_path) {
                    scope.changed_md_paths.push(norm_path);
                } else {
                    scope.code_prod_paths.push(norm_path);
                }
            }
        }
        scope
    }

    #[cfg(test)]
    pub fn from_paths(paths: &[String]) -> Self {
        let mut scope = Self::default();
        for raw in paths {
            let norm = normalize_path(raw);
            if norm.is_empty() {
                continue;
            }
            scope.all_changed_paths.insert(norm.clone());
            scope.head_to_base.insert(norm.clone(), norm.clone());
            if is_markdown_path(&norm) {
                scope.changed_md_paths.push(norm);
            } else {
                scope.code_prod_paths.push(norm);
            }
        }
        scope
    }
}

#[derive(Debug, Clone)]
pub struct BlastQuery {
    pub file: String,
    pub symbol: Option<String>,
    pub depth: usize,
    pub direction: Direction,
    pub include_env: bool,
    pub include_tests: bool,
    pub include_docs: bool,
    pub cross_lang: bool,
    pub use_base: bool,
}

#[cfg(test)]
impl BlastQuery {
    pub fn new(file: impl Into<String>, symbol: Option<String>) -> Self {
        Self {
            file: file.into(),
            symbol,
            depth: 2,
            direction: Direction::Both,
            include_env: false,
            include_tests: true,
            include_docs: true,
            cross_lang: true,
            use_base: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct KagamiPreflight {
    pub dead: Option<Value>,
    pub doc_diagnostics: Option<Value>,
    pub similar: Option<Value>,
    pub diagnostic: StageDiagnostic,
}

struct IndexedRef {
    graph: Arc<CodeGraph>,
    allowlist: HashSet<String>,
    files_indexed: usize,
    build_ms: u128,
    scip_edges_applied: usize,
    scip_errors: Vec<String>,
}

struct KagamiIndexInner {
    repo: PathBuf,
    analysis_root: PathBuf,
    head_sha: String,
    base_sha: String,
    timeout: Duration,
    focus_paths: HashSet<String>,
    options: KagamiAnalysisOptions,
    head: Result<Arc<IndexedRef>, String>,
    base: OnceLock<Result<Arc<IndexedRef>, String>>,
}

#[derive(Clone)]
pub struct KagamiIndex {
    inner: Arc<KagamiIndexInner>,
}

impl fmt::Debug for KagamiIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KagamiIndex")
            .field("repo", &self.inner.repo)
            .field("head_sha", &self.inner.head_sha)
            .field("base_sha", &self.inner.base_sha)
            .field("head_ok", &self.inner.head.is_ok())
            .field("base_loaded", &self.inner.base.get().is_some())
            .finish()
    }
}

enum KagamiOpError {
    TimedOut(Duration),
    Failed(String),
}

impl KagamiOpError {
    fn into_message(self, op: &str) -> String {
        match self {
            Self::TimedOut(d) => format!("kagami {op} timed out after {}ms", d.as_millis()),
            Self::Failed(msg) => format!("kagami {op} failed: {msg}"),
        }
    }
}

struct CancelContext {
    flag: Arc<AtomicBool>,
    active_child: Arc<Mutex<Option<Arc<Mutex<Child>>>>>,
}

impl CancelContext {
    fn new(cancelled: bool) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(cancelled)),
            active_child: Arc::new(Mutex::new(None)),
        }
    }

    fn flag(&self) -> &AtomicBool {
        &self.flag
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    fn register_child(&self, child: Arc<Mutex<Child>>) -> Result<ActiveChildGuard<'_>> {
        if let Ok(mut slot) = self.active_child.lock() {
            *slot = Some(Arc::clone(&child));
        }
        let guard = ActiveChildGuard { ctx: self };
        if self.is_cancelled() {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            drop(guard);
            return Err(CancelledError.into());
        }
        Ok(guard)
    }
}

struct ActiveChildGuard<'a> {
    ctx: &'a CancelContext,
}

impl Drop for ActiveChildGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.ctx.active_child.lock() {
            *slot = None;
        }
    }
}

struct CancelGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        if let Ok(mut finished) = lock.lock() {
            *finished = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn trigger_cancel(flag: &AtomicBool, active_child: &Mutex<Option<Arc<Mutex<Child>>>>) {
    flag.store(true, Ordering::Release);
    let child = active_child.lock().ok().and_then(|slot| slot.clone());
    if let Some(child_arc) = child
        && let Ok(mut c) = child_arc.lock()
    {
        let _ = c.kill();
    }
}

fn run_with_cancel_timeout<T, F>(timeout: Duration, work: F) -> Result<T, KagamiOpError>
where
    F: FnOnce(&CancelContext) -> Result<T>,
{
    if timeout.is_zero() {
        let ctx = CancelContext::new(true);
        return match work(&ctx) {
            Ok(v) => Ok(v),
            Err(e) if e.is::<CancelledError>() || ctx.is_cancelled() => {
                Err(KagamiOpError::TimedOut(timeout))
            }
            Err(e) => Err(KagamiOpError::Failed(format!("{e:#}"))),
        };
    }

    let ctx = CancelContext::new(false);
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let flag_thread = Arc::clone(&ctx.flag);
    let child_thread = Arc::clone(&ctx.active_child);
    let done_thread = Arc::clone(&done);
    let deadline = Instant::now() + timeout;

    let handle = std::thread::spawn(move || {
        let (lock, cvar) = &*done_thread;
        let Ok(mut finished) = lock.lock() else {
            return;
        };
        while !*finished {
            let now = Instant::now();
            if now >= deadline {
                trigger_cancel(&flag_thread, &child_thread);
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let Ok((guard, wait_res)) = cvar.wait_timeout(finished, remaining) else {
                break;
            };
            finished = guard;
            if wait_res.timed_out() && !*finished && Instant::now() >= deadline {
                trigger_cancel(&flag_thread, &child_thread);
                break;
            }
        }
    });

    let _guard = CancelGuard {
        done,
        handle: Some(handle),
    };

    match work(&ctx) {
        Ok(v) => Ok(v),
        Err(e) if e.is::<CancelledError>() || ctx.is_cancelled() => {
            Err(KagamiOpError::TimedOut(timeout))
        }
        Err(e) => Err(KagamiOpError::Failed(format!("{e:#}"))),
    }
}

fn normalize_path(raw: &str) -> String {
    let norm = normalize_rel_path(raw);
    norm.trim_start_matches('/').trim_end_matches('/').to_string()
}

fn has_meta_dir_component(rel_path: &str) -> bool {
    let mut parts = rel_path.split('/').peekable();
    while let Some(seg) = parts.next() {
        if parts.peek().is_some() && META_DIRS.contains(&seg) {
            return true;
        }
    }
    false
}

fn is_vendored_path(rel_path: &str) -> bool {
    rel_path.contains("/vendor/")
        || rel_path.starts_with("vendor/")
        || rel_path.starts_with("third_party/")
}

fn is_minified_asset(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".min.js") || lower.ends_with(".min.css")
}

fn is_manifest_file(rel_path: &str) -> bool {
    rel_path == "Cargo.toml"
        || rel_path.ends_with("/Cargo.toml")
        || rel_path == "go.mod"
        || rel_path.ends_with("/go.mod")
}

fn is_dot_ignore_file(rel_path: &str) -> bool {
    rel_path == ".ignore" || rel_path.ends_with("/.ignore")
}

struct PinnedIgnoreRules {
    matchers: Vec<(String, Gitignore)>,
}

impl PinnedIgnoreRules {
    fn from_blobs(entries: &[(&str, &Arc<[u8]>)]) -> Self {
        let mut sorted: Vec<(&str, &Arc<[u8]>)> = entries.to_vec();
        sorted.sort_by_key(|(path, _)| (path.matches('/').count(), *path));

        let mut matchers = Vec::new();
        for (path, bytes) in sorted {
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
            let mut builder = GitignoreBuilder::new(Path::new(dir));
            for line in text.lines() {
                let _ = builder.add_line(None, line);
            }
            if let Ok(gi) = builder.build() {
                matchers.push((dir.to_string(), gi));
            }
        }
        Self { matchers }
    }

    fn is_ignored(&self, rel_path: &str) -> bool {
        if self.matchers.is_empty() {
            return false;
        }
        let path = Path::new(rel_path);
        let mut ignored = false;
        for (dir, gi) in &self.matchers {
            let in_scope = dir.is_empty()
                || rel_path
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'));
            if !in_scope {
                continue;
            }
            match gi.matched_path_or_any_parents(path, false) {
                ignore::Match::Ignore(_) => ignored = true,
                ignore::Match::Whitelist(_) => ignored = false,
                ignore::Match::None => {}
            }
        }
        ignored
    }
}

struct TreeBlob {
    path: String,
    oid: String,
}

fn run_git_output_cancellable(
    repo: &Path,
    args: &[&str],
    cancel: &CancelContext,
) -> Result<Vec<u8>> {
    if cancel.is_cancelled() {
        return Err(CancelledError.into());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git {:?}", args))?;

    let mut stdout = child.stdout.take().context("take git stdout")?;
    let mut stderr = child.stderr.take().context("take git stderr")?;
    let child_arc = Arc::new(Mutex::new(child));
    let active_guard = cancel.register_child(Arc::clone(&child_arc))?;

    let (stdout_buf, stderr_buf) = std::thread::scope(|scope| {
        let stderr_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let mut out_buf = Vec::new();
        let read_res = stdout.read_to_end(&mut out_buf);
        let err_buf = stderr_handle.join().unwrap_or_default();
        (read_res.map(|_| out_buf), err_buf)
    });

    drop(active_guard);
    let status = child_arc
        .lock()
        .map_err(|_| anyhow::anyhow!("git child mutex poisoned"))?
        .wait()
        .with_context(|| format!("wait for git {:?}", args))?;

    if cancel.is_cancelled() {
        return Err(CancelledError.into());
    }
    let stdout_bytes = stdout_buf.with_context(|| format!("read stdout of git {:?}", args))?;
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_buf);
        bail!("git {:?} failed: {}", args, stderr_text.trim());
    }
    Ok(stdout_bytes)
}

fn list_git_tree_at_ref(
    repo: &Path,
    git_ref: &str,
    cancel: &CancelContext,
) -> Result<(HashSet<String>, Vec<TreeBlob>)> {
    let stdout = run_git_output_cancellable(
        repo,
        &["ls-tree", "--full-tree", "-r", "-z", git_ref],
        cancel,
    )?;

    let mut known_paths = HashSet::new();
    let mut blobs = Vec::new();
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(tab_idx) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let header = std::str::from_utf8(&entry[..tab_idx]).unwrap_or("");
        let raw_path = String::from_utf8_lossy(&entry[tab_idx + 1..]);
        let path = normalize_path(&raw_path);
        if path.is_empty() {
            continue;
        }
        known_paths.insert(path.clone());

        let mut parts = header.split_whitespace();
        let Some(mode) = parts.next() else {
            continue;
        };
        let Some(obj_type) = parts.next() else {
            continue;
        };
        let Some(oid) = parts.next() else {
            continue;
        };
        if obj_type == "blob" && mode != "120000" {
            blobs.push(TreeBlob {
                path,
                oid: oid.to_string(),
            });
        }
    }
    Ok((known_paths, blobs))
}

fn read_git_blobs_batch(
    repo: &Path,
    oids: &[String],
    cancel: &CancelContext,
) -> Result<HashMap<String, Arc<[u8]>>> {
    if oids.is_empty() {
        return Ok(HashMap::new());
    }
    if cancel.is_cancelled() {
        return Err(CancelledError.into());
    }

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn git cat-file --batch")?;

    let stdin = child.stdin.take().context("take git cat-file stdin")?;
    let stdout = child.stdout.take().context("take git cat-file stdout")?;
    let mut stderr = child.stderr.take();
    let child_arc = Arc::new(Mutex::new(child));
    let active_guard = cancel.register_child(Arc::clone(&child_arc))?;

    let mut loaded: HashMap<String, Arc<[u8]>> = HashMap::with_capacity(oids.len());
    let read_res: Result<()> = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let mut w = BufWriter::new(stdin);
            for (idx, oid) in oids.iter().enumerate() {
                if idx & 63 == 0 && cancel.is_cancelled() {
                    break;
                }
                if w.write_all(oid.as_bytes()).is_err() || w.write_all(b"\n").is_err() {
                    break;
                }
            }
            let _ = w.flush();
        });

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        let mut loop_res: Result<()> = Ok(());

        for oid in oids {
            if cancel.is_cancelled() {
                loop_res = Err(CancelledError.into());
                break;
            }
            header.clear();
            let n = match reader.read_line(&mut header) {
                Ok(n) => n,
                Err(e) => {
                    loop_res = if cancel.is_cancelled() {
                        Err(CancelledError.into())
                    } else {
                        Err(e).context("read git cat-file --batch header")
                    };
                    break;
                }
            };
            if n == 0 {
                loop_res = if cancel.is_cancelled() {
                    Err(CancelledError.into())
                } else {
                    Err(anyhow::anyhow!(
                        "unexpected EOF from git cat-file --batch while reading {oid}"
                    ))
                };
                break;
            }
            let trimmed = header.trim_end_matches(['\r', '\n']);
            let mut parts = trimmed.split_whitespace();
            let _resp_oid = parts.next();
            let Some(second) = parts.next() else {
                continue;
            };
            if second == "missing" || second == "ambiguous" {
                loop_res = Err(anyhow::anyhow!(
                    "git object {oid} is {second} locally (GIT_NO_LAZY_FETCH=1)"
                ));
                break;
            }
            let Some(size_str) = parts.next() else {
                continue;
            };
            let Ok(size) = size_str.parse::<usize>() else {
                loop_res = Err(anyhow::anyhow!(
                    "invalid size '{size_str}' from git cat-file --batch for {oid}"
                ));
                break;
            };

            if size > MAX_BLOB_BYTES {
                if let Err(e) = io::copy(
                    &mut reader.by_ref().take((size as u64).saturating_add(1)),
                    &mut io::sink(),
                ) {
                    loop_res = if cancel.is_cancelled() {
                        Err(CancelledError.into())
                    } else {
                        Err(e).context("skip oversized git blob")
                    };
                    break;
                }
                continue;
            }

            let mut buf = vec![0u8; size];
            if let Err(e) = reader.read_exact(&mut buf) {
                loop_res = if cancel.is_cancelled() {
                    Err(CancelledError.into())
                } else {
                    Err(e).with_context(|| format!("read git blob {oid}"))
                };
                break;
            }
            let mut nl = [0u8; 1];
            if let Err(e) = reader.read_exact(&mut nl) {
                loop_res = if cancel.is_cancelled() {
                    Err(CancelledError.into())
                } else {
                    Err(e).with_context(|| format!("read trailing newline for {oid}"))
                };
                break;
            }
            loaded.insert(oid.clone(), Arc::from(buf));
        }

        if loop_res.is_err() {
            drop(reader);
            if let Ok(mut c) = child_arc.lock() {
                let _ = c.kill();
            }
        }
        let _ = writer.join();
        loop_res
    });

    drop(active_guard);
    let status = child_arc
        .lock()
        .map_err(|_| anyhow::anyhow!("git cat-file child mutex poisoned"))?
        .wait()
        .context("wait for git cat-file --batch")?;

    read_res?;
    if cancel.is_cancelled() {
        return Err(CancelledError.into());
    }
    if !status.success() {
        let mut err_text = String::new();
        if let Some(ref mut se) = stderr {
            let _ = se.read_to_string(&mut err_text);
        }
        bail!("git cat-file --batch exited {status}: {}", err_text.trim());
    }
    Ok(loaded)
}

fn build_indexed_ref(
    repo: &Path,
    analysis_root: &Path,
    git_ref: &str,
    focus_paths: &HashSet<String>,
    scip_files: &[ScipSource],
    timeout: Duration,
) -> Result<Arc<IndexedRef>, String> {
    let t0 = Instant::now();
    let parse_timeout_micros = if timeout.is_zero() {
        Some(1)
    } else {
        let micros = timeout.as_micros().min(MAX_PARSE_TIMEOUT_MICROS as u128) as u64;
        Some(micros.max(1))
    };

    run_with_cancel_timeout(timeout, |cancel| {
        if cancel.is_cancelled() {
            return Err(CancelledError.into());
        }

        let (known_paths, blobs) = list_git_tree_at_ref(repo, git_ref, cancel)?;
        if cancel.is_cancelled() {
            return Err(CancelledError.into());
        }

        // Load pinned .kagami.toml and committed .ignore files in one batch before filtering sources
        let mut meta_oids: Vec<String> = Vec::new();
        let mut meta_seen: HashSet<&str> = HashSet::new();
        let mut kagami_toml_oid: Option<&str> = None;
        let mut ignore_entries: Vec<(&str, &str)> = Vec::new();
        for blob in &blobs {
            if blob.path == ".kagami.toml" {
                kagami_toml_oid = Some(blob.oid.as_str());
                if meta_seen.insert(blob.oid.as_str()) {
                    meta_oids.push(blob.oid.clone());
                }
            } else if !has_meta_dir_component(&blob.path) && is_dot_ignore_file(&blob.path) {
                ignore_entries.push((blob.path.as_str(), blob.oid.as_str()));
                if meta_seen.insert(blob.oid.as_str()) {
                    meta_oids.push(blob.oid.clone());
                }
            }
        }

        let meta_blobs = read_git_blobs_batch(repo, &meta_oids, cancel)?;
        if cancel.is_cancelled() {
            return Err(CancelledError.into());
        }

        let kagami_cfg = match kagami_toml_oid.and_then(|oid| meta_blobs.get(oid)) {
            Some(raw) => {
                let text = std::str::from_utf8(raw).context("decode .kagami.toml as UTF-8")?;
                KagamiConfig::parse(text).context("parse .kagami.toml")?
            }
            None => KagamiConfig::default(),
        };

        let resolved_ignores: Vec<(&str, &Arc<[u8]>)> = ignore_entries
            .into_iter()
            .filter_map(|(path, oid)| meta_blobs.get(oid).map(|b| (path, b)))
            .collect();
        let dot_ignore = PinnedIgnoreRules::from_blobs(&resolved_ignores);

        let extra_ignores = kagami_cfg
            .build_ignore_globset()
            .context("compile .kagami.toml ignore globs")?;
        let test_paths = kagami_cfg
            .build_test_paths_globset()
            .context("compile .kagami.toml test_paths globs")?;

        let allowlist_rel = kagami_cfg
            .dead
            .allowlist
            .as_deref()
            .map(normalize_path)
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| ".deadcode-allowlist".to_string());

        let mut allowlist_oid: Option<String> = None;
        let mut selected: Vec<(&str, &str)> = Vec::new();
        let mut unique_oids: Vec<String> = Vec::new();
        let mut seen_oids: HashSet<&str> = HashSet::new();

        for blob in &blobs {
            if blob.path == allowlist_rel {
                allowlist_oid = Some(blob.oid.clone());
                if seen_oids.insert(blob.oid.as_str()) {
                    unique_oids.push(blob.oid.clone());
                }
                continue;
            }
            if has_meta_dir_component(&blob.path) {
                continue;
            }
            let manifest = is_manifest_file(&blob.path);
            if !manifest {
                if extra_ignores.is_match(&blob.path)
                    || dot_ignore.is_ignored(&blob.path)
                    || is_minified_asset(&blob.path)
                {
                    continue;
                }
                if is_vendored_path(&blob.path) && !focus_paths.contains(&blob.path) {
                    continue;
                }
                if detect_language(Path::new(&blob.path)).is_none() {
                    continue;
                }
            }
            selected.push((blob.path.as_str(), blob.oid.as_str()));
            if seen_oids.insert(blob.oid.as_str()) {
                unique_oids.push(blob.oid.clone());
            }
        }

        let blob_map = read_git_blobs_batch(repo, &unique_oids, cancel)?;
        if cancel.is_cancelled() {
            return Err(CancelledError.into());
        }

        let allowlist = allowlist_oid
            .as_deref()
            .and_then(|oid| blob_map.get(oid))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(parse_allowlist)
            .unwrap_or_default();

        let mut sources: Vec<(String, Arc<[u8]>)> = Vec::with_capacity(selected.len());
        let mut cargo_manifests: HashMap<String, String> = HashMap::new();
        for (path, oid) in selected {
            let Some(bytes) = blob_map.get(oid) else {
                continue;
            };
            if (path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
                && let Ok(text) = std::str::from_utf8(bytes)
            {
                cargo_manifests.insert(path.to_string(), text.to_string());
                continue;
            }
            sources.push((path.to_string(), Arc::clone(bytes)));
        }

        let build_opts = SourceBuildOptions {
            cargo_manifests,
            markdown: kagami_cfg.markdown,
            known_paths: Some(&known_paths),
            extra_ignores: Some(&extra_ignores),
            test_paths: test_paths.as_ref(),
            cancel: Some(cancel.flag()),
            parse_timeout_micros,
        };
        let mut graph = CodeGraph::build_from_sources(&sources, &build_opts)?;
        let mut scip_edges_applied = 0usize;
        let mut scip_errors = Vec::new();
        for scip_source in scip_files {
            if cancel.is_cancelled() {
                return Err(CancelledError.into());
            }
            match validate_scip_source(scip_source, analysis_root)
                .and_then(|safe_path| load_scip_file(&safe_path))
            {
                Ok(scip_idx) => {
                    scip_edges_applied += apply_scip_overlay(&mut graph, &scip_idx, analysis_root);
                }
                Err(e) => {
                    scip_errors.push(format!(
                        "kagami scip failed for '{}': {e:#}",
                        scip_source.path.display()
                    ));
                }
            }
        }
        let files_indexed = graph.extracts.len();
        Ok(Arc::new(IndexedRef {
            graph: Arc::new(graph),
            allowlist,
            files_indexed,
            build_ms: t0.elapsed().as_millis(),
            scip_edges_applied,
            scip_errors,
        }))
    })
    .map_err(|e| e.into_message("index"))
}

fn validate_scip_source(source: &ScipSource, analysis_root: &Path) -> Result<PathBuf> {
    let target = if source.repo_confined {
        let canon_root = std::fs::canonicalize(analysis_root).with_context(|| {
            format!(
                "canonicalize repository root '{}'",
                analysis_root.display()
            )
        })?;
        let canon_file = std::fs::canonicalize(&source.path).with_context(|| {
            format!("resolve configured scip path '{}'", source.path.display())
        })?;
        if !canon_file.starts_with(&canon_root) {
            bail!(
                "configured scip path '{}' escapes repository root '{}'",
                source.path.display(),
                canon_root.display()
            );
        }
        canon_file
    } else {
        source.path.clone()
    };
    let meta = std::fs::metadata(&target)
        .with_context(|| format!("stat scip path '{}'", target.display()))?;
    if !meta.is_file() {
        bail!("scip path '{}' is not a regular file", target.display());
    }
    Ok(target)
}

fn dead_mod_scope_map(
    graph: &CodeGraph,
) -> HashMap<(String, String, SymbolKind, usize, usize), String> {
    let mut map = HashMap::new();
    for ext in &graph.extracts {
        if ext.symbol_mod_scopes.is_empty() {
            continue;
        }
        for sym in &ext.symbols {
            if let Some(mod_scope) = ext.symbol_mod_scopes.get(&sym.id) {
                map.insert(
                    (
                        sym.file.clone(),
                        sym.qualified_name.clone(),
                        sym.kind,
                        sym.span.start_line,
                        sym.span.end_line,
                    ),
                    mod_scope.clone(),
                );
            }
        }
    }
    map
}

fn dead_symbol_mod_scope(
    scope_map: &HashMap<(String, String, SymbolKind, usize, usize), String>,
    sym: &DeadSymbol,
) -> String {
    scope_map
        .get(&(
            sym.file.clone(),
            sym.symbol.clone(),
            sym.kind,
            sym.span.start_line,
            sym.span.end_line,
        ))
        .cloned()
        .unwrap_or_default()
}

fn resolve_doc_target_path(doc_file: &str, raw_target: &str) -> String {
    let without_frag = raw_target.split('#').next().unwrap_or("");
    let path_part = without_frag.split("::").next().unwrap_or("").trim();
    if path_part.is_empty() {
        return normalize_path(doc_file);
    }
    let cleaned = path_part.replace('\\', "/");
    if let Some(abs_rel) = cleaned.strip_prefix('/') {
        return normalize_path(abs_rel);
    }
    let base_dir = doc_file.rsplit_once('/').map_or("", |(d, _)| d);
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    normalize_path(&parts.join("/"))
}

fn doc_link_target_hits_changed(
    doc_file: &str,
    raw_target: &str,
    changed_paths: &HashSet<String>,
) -> bool {
    let resolved = resolve_doc_target_path(doc_file, raw_target);
    !resolved.is_empty() && changed_paths.contains(&resolved)
}

fn docs_referencing_changed_files(
    graph: &CodeGraph,
    changed_paths: &HashSet<String>,
) -> HashSet<String> {
    let mut docs = HashSet::new();
    if changed_paths.is_empty() {
        return docs;
    }
    for edge in &graph.edges {
        let Some(from_sym) = graph.symbols.get(&edge.from) else {
            continue;
        };
        if from_sym.lang != Language::Markdown {
            continue;
        }
        let Some(to_sym) = graph.symbols.get(&edge.to) else {
            continue;
        };
        if changed_paths.contains(&to_sym.file) {
            docs.insert(from_sym.file.clone());
        }
    }
    for fdr in &graph.file_doc_refs {
        if !changed_paths.contains(&fdr.target_file) {
            continue;
        }
        if let Some(from_sym) = graph.symbols.get(&fdr.from_symbol_id)
            && from_sym.lang == Language::Markdown
        {
            docs.insert(from_sym.file.clone());
        }
    }
    docs
}

fn base_path_for_doc<'a>(
    doc_file: &'a str,
    scope: &'a KagamiDiffScope,
    changed_md_set: &HashSet<&str>,
) -> Option<&'a str> {
    if let Some(base) = scope.head_to_base.get(doc_file) {
        Some(base.as_str())
    } else if changed_md_set.contains(doc_file) {
        None
    } else {
        Some(doc_file)
    }
}

impl KagamiIndex {
    pub fn build(
        repo: PathBuf,
        head_sha: String,
        base_sha: String,
        scope: &KagamiDiffScope,
        options: KagamiAnalysisOptions,
        timeout: Duration,
    ) -> (Self, KagamiPreflight) {
        let t0 = Instant::now();
        let mut focus_set: HashSet<String> = scope.all_changed_paths.clone();
        for p in scope.code_prod_paths.iter().chain(scope.changed_md_paths.iter()) {
            let norm = normalize_path(p);
            if !norm.is_empty() {
                focus_set.insert(norm);
            }
        }
        let analysis_root = resolve_git_toplevel(&repo).unwrap_or_else(|| repo.clone());
        let head = build_indexed_ref(
            &repo,
            &analysis_root,
            &head_sha,
            &focus_set,
            &options.scip_files,
            timeout,
        );
        let index = Self {
            inner: Arc::new(KagamiIndexInner {
                repo,
                analysis_root,
                head_sha,
                base_sha,
                timeout,
                focus_paths: focus_set,
                options,
                head,
                base: OnceLock::new(),
            }),
        };

        let indexed = match &index.inner.head {
            Ok(idx) => idx,
            Err(err) => {
                let diag = StageDiagnostic::new(
                    "kagami",
                    "error",
                    format!("{err} ({}ms)", t0.elapsed().as_millis()),
                );
                return (
                    index,
                    KagamiPreflight {
                        dead: None,
                        doc_diagnostics: None,
                        similar: None,
                        diagnostic: diag,
                    },
                );
            }
        };

        let files_indexed = indexed.files_indexed;
        let symbol_count = indexed.graph.symbols.len();
        let build_ms = indexed.build_ms;
        let scip_suffix = if !index.inner.options.scip_files.is_empty() {
            format!("; scip={} edges", indexed.scip_edges_applied)
        } else {
            String::new()
        };

        let mut errors = indexed.scip_errors.clone();

        if scope.code_prod_paths.is_empty()
            && scope.changed_md_paths.is_empty()
            && scope.all_changed_paths.is_empty()
        {
            let diag = if errors.is_empty() {
                StageDiagnostic::new(
                    "kagami",
                    "ok",
                    format!(
                        "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms{scip_suffix}; dead/docs/similar skipped (no changed files)"
                    ),
                )
            } else {
                StageDiagnostic::new(
                    "kagami",
                    "error",
                    format!(
                        "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms{scip_suffix}; {}",
                        errors.join("; ")
                    ),
                )
            };
            return (
                index,
                KagamiPreflight {
                    dead: None,
                    doc_diagnostics: None,
                    similar: None,
                    diagnostic: diag,
                },
            );
        }

        let t_dead = Instant::now();
        let dead = if scope.code_prod_paths.is_empty() {
            None
        } else {
            match index.dead_for_scope(scope) {
                Ok(val) => val,
                Err(err) => {
                    errors.push(err);
                    None
                }
            }
        };
        let dead_ms = t_dead.elapsed().as_millis();

        let t_docs = Instant::now();
        let doc_diagnostics = match index.doc_diagnostics_for_scope(scope) {
            Ok(val) => val,
            Err(err) => {
                errors.push(err);
                None
            }
        };
        let doc_ms = t_docs.elapsed().as_millis();

        let sim_budget = timeout.saturating_sub(t0.elapsed());
        let t_sim = Instant::now();
        let similar = if scope.code_prod_paths.is_empty() {
            None
        } else {
            match index.similar_for_paths(&scope.code_prod_paths, sim_budget) {
                Ok(val) => val,
                Err(err) => {
                    errors.push(err);
                    None
                }
            }
        };
        let sim_ms = t_sim.elapsed().as_millis();

        let diagnostic = if errors.is_empty() {
            let dead_count = dead
                .as_ref()
                .and_then(|v| v.get("total_dead"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let doc_count = doc_diagnostics
                .as_ref()
                .and_then(|v| v.get("total_dead"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let sim_count = similar
                .as_ref()
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            StageDiagnostic::new(
                "kagami",
                "ok",
                format!(
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms{scip_suffix}; dead={dead_count} ({dead_ms}ms), docs={doc_count} ({doc_ms}ms), similar={sim_count} ({sim_ms}ms)"
                ),
            )
        } else {
            StageDiagnostic::new(
                "kagami",
                "error",
                format!(
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms{scip_suffix}; {}",
                    errors.join("; ")
                ),
            )
        };

        (
            index,
            KagamiPreflight {
                dead,
                doc_diagnostics,
                similar,
                diagnostic,
            },
        )
    }

    fn resolve_ref(&self, use_base: bool) -> Result<&Arc<IndexedRef>, String> {
        if !use_base || self.inner.base_sha == self.inner.head_sha {
            return self.inner.head.as_ref().map_err(Clone::clone);
        }
        self.inner
            .base
            .get_or_init(|| {
                build_indexed_ref(
                    &self.inner.repo,
                    &self.inner.analysis_root,
                    &self.inner.base_sha,
                    &self.inner.focus_paths,
                    &[],
                    self.inner.timeout,
                )
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn blast_radius(&self, query: &BlastQuery) -> Result<Value, String> {
        let indexed = self.resolve_ref(query.use_base)?;
        let norm_file = normalize_path(&query.file);
        let is_md = is_markdown_path(&norm_file);
        let effective_symbol = match query
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => s,
            None if is_md => "<doc>",
            None => {
                return Err(format!(
                    "missing symbol (required for non-Markdown file '{}')",
                    query.file
                ));
            }
        };
        let mut report = analyze_blast_radius(
            &indexed.graph,
            &norm_file,
            effective_symbol,
            &BlastOptions {
                depth: query.depth,
                direction: query.direction,
                cross_lang: query.cross_lang,
                include_env: query.include_env,
                include_tests: query.include_tests,
                include_docs: query.include_docs,
            },
        )
        .map_err(|e| format!("kagami blast-radius failed: {e}"))?;
        if !query.include_tests {
            let before = report.impacts.len();
            report
                .impacts
                .retain(|impact| !impact.is_test && !crate::git::is_test_path(&impact.file));
            if report.impacts.len() != before {
                report.total_impacted = report.impacts.len();
                let mut by_language = std::collections::BTreeMap::new();
                for impact in &report.impacts {
                    *by_language
                        .entry(impact.lang.as_str().to_string())
                        .or_insert(0) += 1;
                }
                report.by_language = by_language;
            }
        }
        serde_json::to_value(&report).map_err(|e| format!("serialize kagami blast-radius: {e}"))
    }

    pub fn dead_for_scope(&self, scope: &KagamiDiffScope) -> Result<Option<Value>, String> {
        let exact_paths: HashSet<String> = scope
            .code_prod_paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if exact_paths.is_empty() {
            return Ok(None);
        }
        let head_idx = self.resolve_ref(false)?;
        let code_langs = non_markdown_langs();
        let mut report = analyze_dead(
            &head_idx.graph,
            &DeadOptions {
                scope: DeadScope::Prod,
                langs: Some(code_langs.clone()),
                allowlist: head_idx.allowlist.clone(),
                include_clusters: true,
                path_filter: None,
                exact_paths: Some(exact_paths),
                min_confidence: self.inner.options.min_confidence,
                kinds: DeadKinds::All,
            },
        );

        if self.inner.base_sha != self.inner.head_sha && !report.symbols.is_empty() {
            let base_exact_paths: HashSet<String> = report
                .symbols
                .iter()
                .filter_map(|s| scope.head_to_base.get(&s.file).cloned())
                .collect();
            if !base_exact_paths.is_empty() {
                let base_idx = self.resolve_ref(true)?;
                let base_report = analyze_dead(
                    &base_idx.graph,
                    &DeadOptions {
                        scope: DeadScope::Prod,
                        langs: Some(code_langs),
                        allowlist: base_idx.allowlist.clone(),
                        include_clusters: true,
                        path_filter: None,
                        exact_paths: Some(base_exact_paths),
                        min_confidence: self.inner.options.min_confidence,
                        kinds: DeadKinds::All,
                    },
                );
                let head_mod_scopes = dead_mod_scope_map(&head_idx.graph);
                let base_mod_scopes = dead_mod_scope_map(&base_idx.graph);
                let mut base_counts: HashMap<(String, String, String, SymbolKind), usize> =
                    HashMap::new();
                for s in base_report.symbols {
                    let mod_scope = dead_symbol_mod_scope(&base_mod_scopes, &s);
                    *base_counts
                        .entry((s.file, mod_scope, s.symbol, s.kind))
                        .or_insert(0) += 1;
                }

                let mut filtered = Vec::with_capacity(report.symbols.len());
                let mut unreferenced = 0usize;
                let mut unreachable_clusters = 0usize;
                for sym in report.symbols {
                    let mod_scope = dead_symbol_mod_scope(&head_mod_scopes, &sym);
                    let is_preexisting =
                        scope.head_to_base.get(&sym.file).is_some_and(|base_file| {
                            let key = (base_file.clone(), mod_scope, sym.symbol.clone(), sym.kind);
                            if let Some(count) = base_counts.get_mut(&key)
                                && *count > 0
                            {
                                *count -= 1;
                                true
                            } else {
                                false
                            }
                        });
                    if is_preexisting {
                        continue;
                    }
                    if sym.reason == "unreachable_cluster" {
                        unreachable_clusters += 1;
                    } else {
                        unreferenced += 1;
                    }
                    filtered.push(sym);
                }
                report.total_dead = filtered.len();
                report.unreferenced = unreferenced;
                report.unreachable_clusters = unreachable_clusters;
                report.symbols = filtered;
            }
        }

        serde_json::to_value(&report)
            .map(Some)
            .map_err(|e| format!("serialize kagami dead: {e}"))
    }

    pub fn doc_diagnostics_for_scope(
        &self,
        scope: &KagamiDiffScope,
    ) -> Result<Option<Value>, String> {
        if scope.changed_md_paths.is_empty() && scope.all_changed_paths.is_empty() {
            return Ok(None);
        }
        let head_idx = self.resolve_ref(false)?;
        if !head_idx
            .graph
            .symbols
            .values()
            .any(|s| s.lang == Language::Markdown)
        {
            return Ok(None);
        }

        let md_langs = HashSet::from([Language::Markdown]);
        let doc_min_confidence = self.inner.options.min_confidence;
        let mut report = analyze_dead(
            &head_idx.graph,
            &DeadOptions {
                scope: DeadScope::Prod,
                langs: Some(md_langs.clone()),
                allowlist: head_idx.allowlist.clone(),
                include_clusters: true,
                path_filter: None,
                exact_paths: None,
                min_confidence: doc_min_confidence,
                kinds: DeadKinds::Docs,
            },
        );
        if report.symbols.is_empty() {
            return Ok(None);
        }

        let changed_md_set: HashSet<&str> =
            scope.changed_md_paths.iter().map(String::as_str).collect();
        let any_md_changed = !changed_md_set.is_empty()
            || scope
                .all_changed_paths
                .iter()
                .any(|p| is_markdown_path(p));
        let referencing_docs =
            docs_referencing_changed_files(&head_idx.graph, &scope.all_changed_paths);

        let is_diff = self.inner.base_sha != self.inner.head_sha;
        let relevant: Vec<DeadSymbol> = report
            .symbols
            .into_iter()
            .filter(|d| {
                changed_md_set.contains(d.file.as_str())
                    || referencing_docs.contains(&d.file)
                    || ((d.reason == "broken_link" || d.reason == "broken_anchor")
                        && doc_link_target_hits_changed(
                            &d.file,
                            &d.symbol,
                            &scope.all_changed_paths,
                        ))
                    || (is_diff && d.reason == "stale_ref")
                    || (any_md_changed
                        && (d.reason == "unreferenced" || d.reason == "unreachable_cluster"))
            })
            .collect();
        if relevant.is_empty() {
            return Ok(None);
        }

        let final_symbols = if is_diff {
            let base_doc_paths: HashSet<String> = relevant
                .iter()
                .filter_map(|d| base_path_for_doc(&d.file, scope, &changed_md_set))
                .map(str::to_string)
                .collect();
            if base_doc_paths.is_empty() {
                relevant
            } else {
                let base_idx = self.resolve_ref(true)?;
                let base_report = analyze_dead(
                    &base_idx.graph,
                    &DeadOptions {
                        scope: DeadScope::Prod,
                        langs: Some(md_langs),
                        allowlist: base_idx.allowlist.clone(),
                        include_clusters: true,
                        path_filter: None,
                        exact_paths: Some(base_doc_paths),
                        min_confidence: doc_min_confidence,
                        kinds: DeadKinds::Docs,
                    },
                );
                let mut base_counts: HashMap<(String, String, String), usize> = HashMap::new();
                for s in base_report.symbols {
                    *base_counts
                        .entry((s.file, s.symbol, s.reason))
                        .or_insert(0) += 1;
                }
                relevant
                    .into_iter()
                    .filter(|d| {
                        let Some(base_file) = base_path_for_doc(&d.file, scope, &changed_md_set)
                        else {
                            return true;
                        };
                        let expected_base_sym = if d.symbol == d.file {
                            base_file.to_string()
                        } else {
                            d.symbol.clone()
                        };
                        let key = (
                            base_file.to_string(),
                            expected_base_sym,
                            d.reason.clone(),
                        );
                        if let Some(count) = base_counts.get_mut(&key)
                            && *count > 0
                        {
                            *count -= 1;
                            false
                        } else {
                            true
                        }
                    })
                    .collect()
            }
        } else {
            relevant
        };

        if final_symbols.is_empty() {
            return Ok(None);
        }

        let mut unreferenced = 0usize;
        let mut unreachable_clusters = 0usize;
        for sym in &final_symbols {
            if sym.reason == "unreferenced" {
                unreferenced += 1;
            } else if sym.reason == "unreachable_cluster" {
                unreachable_clusters += 1;
            }
        }
        report.total_dead = final_symbols.len();
        report.unreferenced = unreferenced;
        report.unreachable_clusters = unreachable_clusters;
        report.symbols = final_symbols;

        serde_json::to_value(&report)
            .map(Some)
            .map_err(|e| format!("serialize kagami doc diagnostics: {e}"))
    }

    pub fn similar_for_paths(
        &self,
        paths: &[String],
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let focus_paths: HashSet<String> = paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if focus_paths.is_empty() {
            return Ok(None);
        }
        let indexed = self.resolve_ref(false)?;
        let all_funcs: Vec<_> = indexed
            .graph
            .extracts
            .iter()
            .flat_map(|e| e.ir_funcs.iter().cloned())
            .collect();
        let opts = SimilarOptions {
            min_similarity: self.inner.options.min_similarity,
            cross_lang: self.inner.options.cross_lang_similar,
            include_docs: false,
            limit: SIMILAR_LIMIT,
            focus_paths: Some(focus_paths),
            ..SimilarOptions::default()
        };
        let pairs = run_with_cancel_timeout(timeout, |cancel| {
            find_similar_all_cancellable(&all_funcs, &[], &opts, Some(cancel.flag()))
        })
        .map_err(|e| e.into_message("similar"))?;
        serde_json::to_value(&pairs)
            .map(Some)
            .map_err(|e| format!("serialize kagami similar: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static TEST_REPO_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempGitRepo {
        dir: PathBuf,
    }

    impl TempGitRepo {
        fn new(label: &str) -> Self {
            let seq = TEST_REPO_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "kantei-kagami-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp repo dir");
            let repo = Self { dir };
            repo.git(&["init", "-q"]);
            repo.git(&["config", "user.name", "Kantei Test"]);
            repo.git(&["config", "user.email", "test@kantei.local"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            repo
        }

        fn path(&self) -> &Path {
            &self.dir
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn write(&self, rel: &str, content: &str) {
            let full = self.dir.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(&full, content).expect("write fixture file");
        }

        fn commit_all(&self, msg: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", msg]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    impl Drop for TempGitRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn test_pinned_non_checked_out_head_and_dirty_worktree_zero_disk_writes() {
        let repo = TempGitRepo::new("pinned-ref");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod lib;\nfn main() {\n    lib::shared_live();\n    lib::base_only_fn();\n}\n",
        );
        repo.write(
            "src/lib.rs",
            "pub fn shared_live() -> i32 { 1 }\npub fn base_only_fn() -> i32 { 2 }\n",
        );
        let base_sha = repo.commit_all("base");

        repo.write(
            "src/main.rs",
            "mod lib;\nfn main() {\n    lib::shared_live();\n}\n",
        );
        repo.write(
            "src/lib.rs",
            "pub fn shared_live() -> i32 { 1 }\nfn head_only_dead() -> i32 { 42 }\n",
        );
        let head_sha = repo.commit_all("head");

        // Detach checkout back to base_sha AND dirty the working tree so neither matches head_sha
        repo.git(&["checkout", "-q", &base_sha]);
        repo.write(
            "src/lib.rs",
            "pub fn shared_live() -> i32 { 1 }\nfn dirty_worktree_only() -> i32 { 99 }\n",
        );
        repo.write("src/untracked.rs", "fn untracked_fn() -> i32 { 7 }\n");

        let focus = vec!["src/lib.rs".to_string()];
        let (index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            base_sha.clone(),
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        assert_eq!(preflight.diagnostic.stage, "kagami");
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);
        assert!(
            !repo.path().join(".kagami").exists(),
            "in-memory indexing must not create .kagami/ inside repo"
        );

        let dead = preflight.dead.expect("expected dead report");
        let dead_names: Vec<&str> = dead["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(dead_names.contains(&"head_only_dead"), "dead={dead_names:?}");
        assert!(!dead_names.contains(&"dirty_worktree_only"), "dead={dead_names:?}");
        assert!(!dead_names.contains(&"base_only_fn"), "dead={dead_names:?}");

        // head_sha blast-radius sees head_only_dead, not base_only_fn or dirty_worktree_only
        let head_br = index.blast_radius(&BlastQuery::new("src/lib.rs", Some("head_only_dead".to_string())));
        assert!(head_br.is_ok(), "head blast-radius failed: {head_br:?}");
        assert!(index.blast_radius(&BlastQuery::new("src/lib.rs", Some("base_only_fn".to_string()))).is_err());
        assert!(index.blast_radius(&BlastQuery::new("src/lib.rs", Some("dirty_worktree_only".to_string()))).is_err());

        // Lazy base_sha blast-radius sees base_only_fn and its caller main()
        let mut base_query = BlastQuery::new("src/lib.rs", Some("base_only_fn".to_string()));
        base_query.use_base = true;
        let base_br = index
            .blast_radius(&base_query)
            .expect("lazy base blast-radius should succeed");
        assert_eq!(base_br["target"]["name"], "base_only_fn");
        assert!(
            !repo.path().join(".kagami").exists(),
            "lazy base indexing must not create .kagami/ inside repo"
        );
    }

    #[test]
    fn test_indexing_from_repository_subdirectory_preserves_full_tree_paths() {
        let repo = TempGitRepo::new("subdir");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"subdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() { let _ = helper::used_from_main(); }\n",
        );
        repo.write(
            "src/helper.rs",
            "pub fn used_from_main() -> i32 { 1 }\nfn dead_in_helper() -> i32 { 2 }\n",
        );
        repo.write(
            "other/pkg.ts",
            "export function otherSiblingDead(): number { return 3; }\n",
        );
        let head_sha = repo.commit_all("init");

        // Invoke from a subdirectory (src/) while passing repo-root-relative focus paths
        let subdir = repo.path().join("src");
        let focus = vec!["src/helper.rs".to_string(), "other/pkg.ts".to_string()];
        let (index, preflight) = KagamiIndex::build(
            subdir,
            head_sha.clone(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);

        let dead = preflight.dead.expect("expected dead report");
        let dead_names: Vec<&str> = dead["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(dead_names.contains(&"dead_in_helper"), "dead={dead_names:?}");
        assert!(dead_names.contains(&"otherSiblingDead"), "dead={dead_names:?}");
        assert!(!dead_names.contains(&"used_from_main"), "dead={dead_names:?}");

        let br = index
            .blast_radius(&BlastQuery::new("src/helper.rs", Some("used_from_main".to_string())))
            .expect("blast-radius from subdir should resolve root-relative path");
        assert_eq!(br["target"]["file"], "src/helper.rs");
        assert!(br["total_impacted"].as_u64().unwrap_or(0) >= 1);
    }

    #[test]
    fn test_similar_detects_copy_of_unchanged_helper_in_single_file_pr() {
        let repo = TempGitRepo::new("similar-unchanged");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"simdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/existing.rs",
            r#"pub fn compute_weighted_score(items: &[i32], factor: i32) -> i32 {
    let mut total = 0;
    let mut bonus = 0;
    for &item in items {
        if item > 10 {
            total += item * factor;
            bonus += 2;
        } else if item > 0 {
            total += item + factor;
            bonus += 1;
        } else {
            total -= item;
        }
    }
    if bonus > 5 {
        total + bonus * 3
    } else {
        total + bonus
    }
}
"#,
        );
        repo.write(
            "src/main.rs",
            "mod existing;\nfn main() {\n    let _ = existing::compute_weighted_score(&[1, 20], 3);\n}\n",
        );
        let base_sha = repo.commit_all("base");

        // 1-file PR adding a near-duplicate copy of existing::compute_weighted_score
        repo.write(
            "src/changed.rs",
            r#"pub fn calc_scaled_value(values: &[i32], mult: i32) -> i32 {
    let mut acc = 0;
    let mut extra = 0;
    for &val in values {
        if val > 10 {
            acc += val * mult;
            extra += 2;
        } else if val > 0 {
            acc += val + mult;
            extra += 1;
        } else {
            acc -= val;
        }
    }
    if extra > 5 {
        acc + extra * 3
    } else {
        acc + extra
    }
}
"#,
        );
        let head_sha = repo.commit_all("add duplicate in single changed file");

        let focus = vec!["src/changed.rs".to_string()];
        let (_index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);

        let pairs = preflight
            .similar
            .expect("expected similar output")
            .as_array()
            .cloned()
            .expect("similar pairs array");
        assert!(
            pairs.iter().any(|p| {
                let fa = p["file_a"].as_str().unwrap_or("");
                let fb = p["file_b"].as_str().unwrap_or("");
                (fa == "src/changed.rs" && fb == "src/existing.rs")
                    || (fa == "src/existing.rs" && fb == "src/changed.rs")
            }),
            "expected similar pair between src/changed.rs and unchanged src/existing.rs, got: {pairs:?}"
        );
    }

    #[test]
    fn test_over_20_files_and_glob_metachar_bracket_paths() {
        let repo = TempGitRepo::new("many-and-brackets");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"many\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        let mut main_src = String::new();
        let mut focus = Vec::new();
        for i in 1..=24 {
            let rel = format!("src/mod_{i:02}.rs");
            main_src.push_str(&format!("mod mod_{i:02};\n"));
            repo.write(
                &rel,
                &format!("fn dead_fn_{i:02}() -> usize {{ {i} }}\n"),
            );
            focus.push(rel);
        }
        main_src.push_str("fn main() {}\n");
        repo.write("src/main.rs", &main_src);

        let bracket_path = "src/routes/users/[id]/handler.ts";
        repo.write(
            bracket_path,
            "function unusedBracketRouteHelper(x: number): number { return x + 1; }\n",
        );
        focus.push(bracket_path.to_string());

        let head_sha = repo.commit_all("25 files with brackets");

        let (_index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);

        let dead = preflight.dead.expect("expected dead report");
        let syms = dead["symbols"].as_array().expect("dead symbols array");
        let files: HashSet<&str> = syms
            .iter()
            .filter_map(|s| s.get("file").and_then(Value::as_str))
            .collect();
        assert!(
            files.contains("src/mod_24.rs"),
            "file #24 must not be dropped by a 20-file cap; got files={files:?}"
        );
        assert!(
            files.contains(bracket_path),
            "literal [id] route path must match without globset failure; got files={files:?}"
        );
    }

    #[test]
    fn test_allowlist_and_kagami_toml_read_from_pinned_ref() {
        let repo = TempGitRepo::new("pinned-allowlist");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"allow\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            ".kagami.toml",
            "ignore = [\"src/ignored_by_toml.rs\"]\n\n[dead]\nallowlist = \"custom-allowlist.txt\"\n",
        );
        repo.write("custom-allowlist.txt", "allowlisted_dead_fn\n");
        repo.write(
            "src/ignored_by_toml.rs",
            "fn ignored_toml_dead_fn() -> i32 { 3 }\n",
        );
        repo.write(
            "src/main.rs",
            "fn main() {}\nfn allowlisted_dead_fn() -> i32 { 1 }\nfn real_dead_fn() -> i32 { 2 }\n",
        );
        let head_sha = repo.commit_all("with .kagami.toml and custom allowlist");

        // Corrupt working-tree .kagami.toml and remove custom-allowlist.txt to prove pinned ref is used
        repo.write(".kagami.toml", "not valid toml = [[[\n");
        std::fs::remove_file(repo.path().join("custom-allowlist.txt"))
            .expect("remove working tree custom allowlist");

        let focus = vec![
            "src/main.rs".to_string(),
            "src/ignored_by_toml.rs".to_string(),
        ];
        let (_index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);
        let dead = preflight.dead.expect("expected dead report");
        let names: Vec<&str> = dead["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"real_dead_fn"), "names={names:?}");
        assert!(!names.contains(&"allowlisted_dead_fn"), "names={names:?}");
        assert!(!names.contains(&"ignored_toml_dead_fn"), "names={names:?}");
    }

    #[test]
    fn test_dot_ignore_read_from_pinned_ref_with_negation_and_subdir_scope() {
        let repo = TempGitRepo::new("pinned-dot-ignore");
        repo.write(".ignore", "\u{feff}fixtures/*.ts\n!fixtures/kept.ts\n");
        repo.write("sub/.ignore", "skip_local.ts\n");
        repo.write(
            "fixtures/ignored.ts",
            "function ignoredFixtureDead(): number { return 1; }\n",
        );
        repo.write(
            "fixtures/kept.ts",
            "function keptFixtureDead(): number { return 2; }\n",
        );
        repo.write(
            "sub/skip_local.ts",
            "function subdirIgnoredDead(): number { return 3; }\n",
        );
        repo.write(
            "sub/live_local.ts",
            "function subdirKeptDead(): number { return 4; }\n",
        );
        let head_sha = repo.commit_all("with committed .ignore files");

        // Replace working-tree .ignore with opposite rules to prove pinned ref is used
        repo.write(".ignore", "sub/live_local.ts\n");
        std::fs::remove_file(repo.path().join("sub/.ignore")).expect("remove working tree sub/.ignore");

        let focus = vec![
            "fixtures/ignored.ts".to_string(),
            "fixtures/kept.ts".to_string(),
            "sub/skip_local.ts".to_string(),
            "sub/live_local.ts".to_string(),
        ];
        let (_index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);
        let dead = preflight.dead.expect("expected dead report");
        let names: Vec<&str> = dead["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(!names.contains(&"ignoredFixtureDead"), "names={names:?}");
        assert!(names.contains(&"keptFixtureDead"), "names={names:?}");
        assert!(!names.contains(&"subdirIgnoredDead"), "names={names:?}");
        assert!(names.contains(&"subdirKeptDead"), "names={names:?}");
    }

    #[test]
    fn test_timeout_and_error_surface_in_stage_diagnostics() {
        let repo = TempGitRepo::new("diag-errors");
        repo.write("src/main.rs", "fn main() {}\n");
        let head_sha = repo.commit_all("init");
        let focus = vec!["src/main.rs".to_string()];

        // Immediate cooperative timeout (Duration::ZERO)
        let (timed_out_index, timed_out_pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            Duration::ZERO,
        );
        assert_eq!(timed_out_pf.diagnostic.stage, "kagami");
        assert_eq!(timed_out_pf.diagnostic.status, "error");
        assert!(
            timed_out_pf.diagnostic.message.contains("timed out"),
            "msg={}",
            timed_out_pf.diagnostic.message
        );
        assert!(timed_out_pf.dead.is_none());
        assert!(timed_out_pf.similar.is_none());
        let br_err = timed_out_index
            .blast_radius(&BlastQuery::new("src/main.rs", Some("main".to_string())))
            .unwrap_err();
        assert!(br_err.contains("timed out"), "br_err={br_err}");

        // Invalid git ref surfaces error diagnostic instead of silent None
        let (_bad_index, bad_pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            "nonexistent-ref-0000000".to_string(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(bad_pf.diagnostic.stage, "kagami");
        assert_eq!(bad_pf.diagnostic.status, "error");
        assert!(bad_pf.dead.is_none());
        assert!(bad_pf.similar.is_none());
    }

    #[test]
    fn test_positive_timeout_kills_stalled_child_and_unblocks_read() {
        let repo = TempGitRepo::new("stalled-child-timeout");
        repo.write("src/main.rs", "fn main() {}\n");
        let _head_sha = repo.commit_all("init");

        let t0 = Instant::now();
        let res: Result<(), KagamiOpError> =
            run_with_cancel_timeout(Duration::from_millis(60), |cancel| {
                let mut child = Command::new("git")
                    .arg("-C")
                    .arg(repo.path())
                    .env("GIT_NO_LAZY_FETCH", "1")
                    .args(["cat-file", "--batch"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("spawn stalled git cat-file --batch")?;
                let _held_stdin = child.stdin.take();
                let mut stdout = child.stdout.take().context("take stdout")?;
                let child_arc = Arc::new(Mutex::new(child));
                let active_guard = cancel.register_child(Arc::clone(&child_arc))?;

                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);

                drop(active_guard);
                let _ = child_arc
                    .lock()
                    .map_err(|_| anyhow::anyhow!("child mutex poisoned"))?
                    .wait();

                if cancel.is_cancelled() {
                    return Err(CancelledError.into());
                }
                Ok(())
            });

        assert!(
            matches!(res, Err(KagamiOpError::TimedOut(_))),
            "expected positive-deadline timeout to kill stalled git child"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "watchdog kill should unblock read promptly, took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn test_concurrent_blast_radius_head_and_lazy_base() {
        let repo = TempGitRepo::new("concurrent-br");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"conc\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() { helper::old_api(); }\n",
        );
        repo.write("src/helper.rs", "pub fn old_api() -> i32 { 1 }\n");
        let base_sha = repo.commit_all("base");

        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() { helper::new_api(); }\n",
        );
        repo.write("src/helper.rs", "pub fn new_api() -> i32 { 2 }\n");
        let head_sha = repo.commit_all("head");

        let focus = vec!["src/helper.rs".to_string()];
        let (index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok");

        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for i in 0..8 {
                let idx = index.clone();
                handles.push(s.spawn(move || {
                    if i % 2 == 0 {
                        let res = idx
                            .blast_radius(&BlastQuery::new("src/helper.rs", Some("new_api".to_string())))
                            .unwrap();
                        assert_eq!(res["target"]["name"], "new_api");
                    } else {
                        let mut q = BlastQuery::new("src/helper.rs", Some("old_api".to_string()));
                        q.use_base = true;
                        let res = idx.blast_radius(&q).unwrap();
                        assert_eq!(res["target"]["name"], "old_api");
                    }
                }));
            }
            for h in handles {
                h.join().expect("worker thread panicked");
            }
        });
    }

    #[test]
    fn test_differential_dead_subtracts_preexisting_includes_types_and_filters_confidence() {
        let repo = TempGitRepo::new("diff-dead-types-conf");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"diffdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod lib;\nfn main() {\n    let _ = lib::was_called_fn();\n    let _ = lib::still_live();\n}\n",
        );
        repo.write(
            "src/lib.rs",
            r#"pub fn still_live() -> i32 { 1 }
pub fn was_called_fn() -> i32 { 2 }
fn preexisting_dead_fn() -> i32 { 3 }
struct PreexistingDeadType {
    value: i32,
}
"#,
        );
        let base_sha = repo.commit_all("base");

        repo.write(
            "src/main.rs",
            "mod lib;\nfn main() {\n    let _ = lib::still_live();\n}\n",
        );
        // Shift preexisting dead symbols down by adding header lines, plus add new dead fn, struct, and Heuristic serde struct
        repo.write(
            "src/lib.rs",
            r#"// header line 1
// header line 2
// header line 3
pub fn still_live() -> i32 { 1 }
pub fn was_called_fn() -> i32 { 2 }
fn newly_dead_fn() -> i32 { 10 }
struct NewlyDeadStruct {
    count: usize,
}
#[derive(Serialize)]
struct HeuristicSerdeStruct {
    field: String,
}
fn preexisting_dead_fn() -> i32 { 3 }
struct PreexistingDeadType {
    value: i32,
}
"#,
        );
        let head_sha = repo.commit_all("head");

        let scope = KagamiDiffScope::from_paths(&["src/lib.rs".to_string()]);
        let (_idx, pf_resolved) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            base_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_resolved.diagnostic.status, "ok", "{}", pf_resolved.diagnostic.message);
        let dead = pf_resolved.dead.expect("expected dead report");
        let names: HashSet<&str> = dead["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(names.contains("newly_dead_fn"), "names={names:?}");
        assert!(names.contains("was_called_fn"), "names={names:?}");
        assert!(names.contains("NewlyDeadStruct"), "names={names:?}");
        assert!(
            !names.contains("preexisting_dead_fn"),
            "preexisting dead fn must be subtracted even after line shift; names={names:?}"
        );
        assert!(
            !names.contains("PreexistingDeadType"),
            "preexisting dead struct must be subtracted; names={names:?}"
        );
        assert!(
            !names.contains("HeuristicSerdeStruct"),
            "heuristic dynamic candidate must be filtered at default Resolved confidence; names={names:?}"
        );

        let heuristic_opts = KagamiAnalysisOptions {
            min_confidence: Confidence::Heuristic,
            ..KagamiAnalysisOptions::default()
        };
        let (_idx_h, pf_heur) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            heuristic_opts,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let dead_h = pf_heur.dead.expect("expected dead report");
        let names_h: HashSet<&str> = dead_h["symbols"]
            .as_array()
            .expect("dead symbols array")
            .iter()
            .filter_map(|s| s.get("symbol").and_then(Value::as_str))
            .collect();
        assert!(
            names_h.contains("HeuristicSerdeStruct"),
            "heuristic candidate should appear when min_confidence=heuristic; names={names_h:?}"
        );
        assert!(!names_h.contains("preexisting_dead_fn"));
    }

    #[test]
    fn test_doc_diagnostics_detects_broken_links_anchors_stale_refs_and_orphans_differentially() {
        let repo = TempGitRepo::new("doc-health-diff");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"docdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() { let _ = helper::documented_api(); }\n",
        );
        repo.write("src/helper.rs", "pub fn documented_api() -> i32 { 1 }\n");
        repo.write(
            "docs/guide.md",
            "# Guide\n\n## Usage\n\nSee `src/helper.rs`.\n",
        );
        repo.write(
            "README.md",
            "# Demo\n\nSee [Guide](docs/guide.md#usage) and `documented_api` in `src/helper.rs`.\n\nOld broken [link](docs/preexisting_missing.md).\n",
        );
        let base_sha = repo.commit_all("base");

        // Head: stop calling documented_api (stale_ref in unmodified README.md), rename heading in docs/guide.md
        // (broken_anchor in unmodified README.md), and add unlinked docs/orphan.md with a broken link.
        repo.write("src/main.rs", "mod helper;\nfn main() {}\n");
        repo.write(
            "docs/guide.md",
            "# Guide\n\n## Running\n\nSee `src/helper.rs`.\n",
        );
        repo.write(
            "docs/orphan.md",
            "# Orphan\n\nBroken [target](docs/newly_missing.md).\n",
        );
        let head_sha = repo.commit_all("head");

        let changed = crate::git::changed_files(repo.path(), &base_sha, &head_sha).unwrap();
        let scope = KagamiDiffScope::from_changed_files(&changed, &HashSet::new());
        let (_idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok", "{}", preflight.diagnostic.message);
        let doc_diags = preflight
            .doc_diagnostics
            .expect("expected deterministic doc diagnostics");
        let items = doc_diags["symbols"].as_array().expect("doc symbols array");

        let has_diag = |file: &str, reason: &str, substr: &str| {
            items.iter().any(|item| {
                item["file"].as_str() == Some(file)
                    && item["reason"].as_str() == Some(reason)
                    && item["symbol"].as_str().is_some_and(|s| s.contains(substr))
            })
        };
        assert!(
            has_diag("docs/orphan.md", "broken_link", "newly_missing.md"),
            "expected broken_link in docs/orphan.md; items={items:?}"
        );
        assert!(
            has_diag("docs/orphan.md", "unreferenced", "docs/orphan.md"),
            "expected orphaned doc diagnostic for docs/orphan.md; items={items:?}"
        );
        assert!(
            has_diag("README.md", "broken_anchor", "guide.md#usage"),
            "expected broken_anchor in unmodified README.md; items={items:?}"
        );
        assert!(
            has_diag("README.md", "stale_ref", "documented_api"),
            "expected stale_ref in unmodified README.md; items={items:?}"
        );
        assert!(
            !has_diag("README.md", "broken_link", "preexisting_missing.md"),
            "pre-existing broken link in README.md must be subtracted; items={items:?}"
        );
    }

    #[test]
    fn test_similar_excludes_docs_and_honors_cross_lang_and_min_similarity() {
        let repo = TempGitRepo::new("similar-no-docs");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"simopts\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        let prose = "# Architecture\n\n## Overview\n\nThe review harness isolates diff inspection from the author conversation and enforces proof-backed blocking findings across every repository boundary.\n\nEach stage runs in a fresh read-only context and reports deterministic metrics and structured JSON verdicts for downstream consumers.\n";
        repo.write("docs/a.md", prose);
        repo.write("docs/b.md", prose);
        repo.write(
            "src/calc.ts",
            r#"export function scoreTs(items: number[], factor: number): number {
    let total = 0;
    let bonus = 0;
    let penalty = 0;
    for (const item of items) {
        if (item > 10) {
            total += item * factor;
            bonus += 2;
        } else if (item > 0) {
            total += item + factor;
            bonus += 1;
        } else {
            penalty += item;
        }
    }
    if (bonus > 5) {
        return total + bonus * 3 - penalty;
    }
    return total + bonus - penalty;
}
"#,
        );
        repo.write(
            "src/calc.js",
            r#"export function scoreJs(items, factor) {
    let total = 0;
    let bonus = 0;
    let penalty = 0;
    for (const item of items) {
        if (item > 10) {
            total += item * factor;
            bonus += 2;
        } else if (item > 0) {
            total += item + factor;
            bonus += 1;
        } else {
            penalty += item;
        }
    }
    if (bonus > 5) {
        return total + bonus * 3 - penalty;
    }
    return total + bonus - penalty;
}
"#,
        );
        let head_sha = repo.commit_all("init");

        let scope = KagamiDiffScope::from_paths(&["src/calc.ts".to_string(), "docs/a.md".to_string()]);
        let (_idx_default, pf_default) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_default.diagnostic.status, "ok");
        let default_pairs = pf_default
            .similar
            .expect("expected similar output")
            .as_array()
            .cloned()
            .expect("similar array");
        assert!(
            default_pairs.iter().all(|p| {
                !is_markdown_path(p["file_a"].as_str().unwrap_or(""))
                    && !is_markdown_path(p["file_b"].as_str().unwrap_or(""))
            }),
            "code similar must exclude Markdown docs; got {default_pairs:?}"
        );
        assert!(
            default_pairs.is_empty(),
            "cross_lang_similar=false must not pair TS with JS; got {default_pairs:?}"
        );

        let cross_opts = KagamiAnalysisOptions {
            cross_lang_similar: true,
            min_similarity: 0.85,
            ..KagamiAnalysisOptions::default()
        };
        let (_idx_cross, pf_cross) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &scope,
            cross_opts,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let cross_pairs = pf_cross
            .similar
            .expect("expected cross-lang similar output")
            .as_array()
            .cloned()
            .expect("similar array");
        assert!(
            cross_pairs.iter().any(|p| {
                let fa = p["file_a"].as_str().unwrap_or("");
                let fb = p["file_b"].as_str().unwrap_or("");
                (fa == "src/calc.ts" && fb == "src/calc.js")
                    || (fa == "src/calc.js" && fb == "src/calc.ts")
            }),
            "cross_lang_similar=true should match src/calc.ts and src/calc.js; got {cross_pairs:?}"
        );
    }

    #[test]
    fn test_scip_overlay_adds_exact_edges_and_surfaces_load_errors() {
        let repo = TempGitRepo::new("scip-overlay");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"scipdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod plugin;\nfn main() {\n    // dynamic dispatch resolved only by SCIP\n}\n",
        );
        repo.write(
            "src/plugin.rs",
            "pub fn dynamic_entry() -> i32 {\n    7\n}\n",
        );
        let head_sha = repo.commit_all("init");

        let scope = KagamiDiffScope::from_paths(&["src/plugin.rs".to_string()]);
        let (idx_plain, pf_plain) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_plain.diagnostic.status, "ok");
        let plain_dead = pf_plain.dead.expect("expected plain dead report");
        assert!(
            plain_dead["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["symbol"].as_str() == Some("dynamic_entry")),
            "without SCIP, dynamic_entry should appear dead"
        );
        let plain_br = idx_plain
            .blast_radius(&BlastQuery::new("src/plugin.rs", Some("dynamic_entry".to_string())))
            .unwrap();
        assert_eq!(plain_br["total_impacted"], 0);

        let scip_path = repo.path().join("index.scip.json");
        let scip_json = serde_json::json!({
            "metadata": { "project_root": format!("file://{}", repo.path().display()) },
            "documents": [
                {
                    "relative_path": "src/plugin.rs",
                    "occurrences": [
                        { "range": [0, 7, 20], "symbol": "rust-analyzer cargo scipdemo 0.1.0 plugin/dynamic_entry().", "symbol_roles": 1 }
                    ]
                },
                {
                    "relative_path": "src/main.rs",
                    "occurrences": [
                        { "range": [1, 3, 7], "symbol": "rust-analyzer cargo scipdemo 0.1.0 main().", "symbol_roles": 1 },
                        { "range": [2, 4, 17], "symbol": "rust-analyzer cargo scipdemo 0.1.0 plugin/dynamic_entry().", "symbol_roles": 0 }
                    ]
                }
            ]
        });
        std::fs::write(&scip_path, serde_json::to_string_pretty(&scip_json).unwrap()).unwrap();

        let scip_opts = KagamiAnalysisOptions {
            scip_files: vec![ScipSource {
                path: scip_path,
                repo_confined: true,
            }],
            ..KagamiAnalysisOptions::default()
        };
        let (idx_scip, pf_scip) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &scope,
            scip_opts,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_scip.diagnostic.status, "ok", "{}", pf_scip.diagnostic.message);
        assert!(
            pf_scip.diagnostic.message.contains("scip=1 edges"),
            "msg={}",
            pf_scip.diagnostic.message
        );
        let scip_dead = pf_scip.dead.expect("expected scip dead report");
        assert_eq!(
            scip_dead["total_dead"], 0,
            "SCIP caller edge must keep dynamic_entry alive; dead={scip_dead:?}"
        );
        let scip_br = idx_scip
            .blast_radius(&BlastQuery::new("src/plugin.rs", Some("dynamic_entry".to_string())))
            .unwrap();
        let impacts = scip_br["impacts"].as_array().unwrap();
        assert!(
            impacts.iter().any(|i| {
                i["symbol"].as_str() == Some("main")
                    && i["confidence"].as_str() == Some("exact")
                    && i["via_bridge"].as_str() == Some("SCIP")
            }),
            "expected SCIP exact edge from main; impacts={impacts:?}"
        );

        // Missing SCIP file reports error diagnostic while keeping graph usable
        let bad_scip_opts = KagamiAnalysisOptions {
            scip_files: vec![ScipSource {
                path: repo.path().join("missing.scip"),
                repo_confined: false,
            }],
            ..KagamiAnalysisOptions::default()
        };
        let (idx_bad, pf_bad) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha.clone(),
            &scope,
            bad_scip_opts,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_bad.diagnostic.status, "error");
        assert!(
            pf_bad.diagnostic.message.contains("kagami scip failed"),
            "msg={}",
            pf_bad.diagnostic.message
        );
        assert!(
            idx_bad
                .blast_radius(&BlastQuery::new("src/plugin.rs", Some("dynamic_entry".to_string())))
                .is_ok()
        );

        // Symlink escape from repo-confined config SCIP path is rejected
        let outside_repo = TempGitRepo::new("scip-outside");
        outside_repo.write("outside.scip.json", "{}");
        let outside_file = outside_repo.path().join("outside.scip.json");
        let link_path = repo.path().join("escape.scip.json");
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(&outside_file, &link_path);
            let escape_opts = KagamiAnalysisOptions {
                scip_files: vec![ScipSource {
                    path: link_path,
                    repo_confined: true,
                }],
                ..KagamiAnalysisOptions::default()
            };
            let (_idx_esc, pf_esc) = KagamiIndex::build(
                repo.path().to_path_buf(),
                head_sha.clone(),
                head_sha,
                &scope,
                escape_opts,
                DEFAULT_KAGAMI_TIMEOUT,
            );
            assert_eq!(pf_esc.diagnostic.status, "error");
            assert!(
                pf_esc.diagnostic.message.contains("escapes repository root"),
                "msg={}",
                pf_esc.diagnostic.message
            );
        }
    }

    #[test]
    fn test_analysis_options_merges_config_and_cli_scip_paths() {
        let repo = TempGitRepo::new("opts-merge");
        repo.write("src/main.rs", "fn main() {}\n");
        repo.write("target/a.scip", "{}");
        let _ = repo.commit_all("init");
        let subdir = repo.path().join("src");
        let cfg = KanteiKagamiConfig {
            scip_files: vec![
                "target/a.scip".to_string(),
                "target/a.scip/".to_string(),
            ],
            min_confidence: Confidence::Exact,
            cross_lang_similar: true,
            min_similarity: 0.92,
        };
        let toplevel = resolve_git_toplevel(&subdir).unwrap();
        let cli_a_alias = toplevel.join("target").join(".").join("a.scip");
        let cli_b = PathBuf::from("/tmp/b.scip.json");
        let opts = KagamiAnalysisOptions::from_config_and_cli(
            &subdir,
            &cfg,
            &[cli_a_alias.clone(), cli_b.clone()],
        );
        assert_eq!(opts.min_confidence, Confidence::Exact);
        assert!(opts.cross_lang_similar);
        assert_eq!(opts.min_similarity, 0.92);
        // Existing target/a.scip deduplicates with its CLI alias (retaining the CLI path & policy),
        // while the malformed trailing-slash config entry remains separate and does not swallow CLI a.scip.
        assert_eq!(
            opts.scip_files,
            vec![
                ScipSource {
                    path: cli_a_alias,
                    repo_confined: false,
                },
                ScipSource {
                    path: toplevel.join("target/a.scip/"),
                    repo_confined: true,
                },
                ScipSource {
                    path: cli_b,
                    repo_confined: false,
                },
            ]
        );
    }

    #[test]
    fn test_review_edge_cases_inline_mod_namesakes_deleted_md_root_directives_and_dup_links() {
        // 1. Two inline Rust modules defining the same function name + line shift
        let repo = TempGitRepo::new("inline-mod-namesakes");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"moddemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write("src/main.rs", "mod parser;\nfn main() {}\n");
        repo.write("src/parser.rs", "mod old {\n    fn parse() -> i32 { 1 }\n}\n");
        let base_sha = repo.commit_all("base");
        repo.write(
            "src/parser.rs",
            "// shift line 1\n// shift line 2\nmod old {\n    fn parse() -> i32 { 1 }\n}\nmod new {\n    fn parse() -> i32 { 2 }\n}\n",
        );
        let head_sha = repo.commit_all("head");
        let scope = KagamiDiffScope::from_paths(&["src/parser.rs".to_string()]);
        let (_idx, pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let dead = pf.dead.expect("expected dead report");
        let syms = dead["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 1, "expected only new::parse; syms={syms:?}");
        assert_eq!(syms[0]["symbol"].as_str(), Some("parse"));
        assert_eq!(syms[0]["span"]["start_line"].as_u64(), Some(7));

        // 2. Deleting only README.md newly orphans docs/guide.md
        let del_repo = TempGitRepo::new("delete-md-root");
        del_repo.write("README.md", "# Root\n\nSee [Guide](docs/guide.md).\n");
        del_repo.write("docs/guide.md", "# Guide\n\nContent.\n");
        let del_base = del_repo.commit_all("base");
        std::fs::remove_file(del_repo.path().join("README.md")).unwrap();
        let del_head = del_repo.commit_all("delete readme");
        let del_changed = crate::git::changed_files(del_repo.path(), &del_base, &del_head).unwrap();
        let del_scope = KagamiDiffScope::from_changed_files(&del_changed, &HashSet::new());
        let (_idx2, pf2) = KagamiIndex::build(
            del_repo.path().to_path_buf(),
            del_head,
            del_base,
            &del_scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let del_docs = pf2.doc_diagnostics.expect("expected orphaned guide diagnostic");
        assert!(
            del_docs["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["file"] == "docs/guide.md" && s["reason"] == "unreferenced"),
            "docs={del_docs:?}"
        );

        // 3. Unchanged kagami:ref directive breaks when target symbol is removed (README.md untouched)
        let dir_repo = TempGitRepo::new("unchanged-directive");
        dir_repo.write(
            "Cargo.toml",
            "[package]\nname = \"dirdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        dir_repo.write("src/main.rs", "mod api;\nfn main() { api::run(); }\n");
        dir_repo.write("src/api.rs", "pub fn run() {}\n");
        dir_repo.write(
            "README.md",
            "# Demo\n\n<!-- kagami:ref ./src/api.rs::run -->\n",
        );
        let dir_base = dir_repo.commit_all("base");
        dir_repo.write("src/main.rs", "mod api;\nfn main() {}\n");
        dir_repo.write("src/api.rs", "pub fn other() {}\n");
        let dir_head = dir_repo.commit_all("head");
        let dir_changed = crate::git::changed_files(dir_repo.path(), &dir_base, &dir_head).unwrap();
        let dir_scope = KagamiDiffScope::from_changed_files(&dir_changed, &HashSet::new());
        assert!(dir_scope.changed_md_paths.is_empty());
        let (_idx3, pf3) = KagamiIndex::build(
            dir_repo.path().to_path_buf(),
            dir_head,
            dir_base,
            &dir_scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let dir_docs = pf3.doc_diagnostics.expect("expected doc diagnostics");
        let dir_items = dir_docs["symbols"].as_array().unwrap();
        assert!(
            dir_items.iter().any(|s| {
                s["file"] == "README.md"
                    && s["reason"] == "broken_anchor"
                    && s["symbol"].as_str().is_some_and(|t| t.contains("api.rs::run"))
            }),
            "expected broken_anchor for unchanged kagami:ref directive; items={dir_items:?}"
        );

        // 4. Adding a duplicate broken link to an already-broken destination is reported 1-to-1
        let dup_repo = TempGitRepo::new("dup-broken-links");
        dup_repo.write("README.md", "# Demo\n\nOld [broken](docs/missing.md).\n");
        let dup_base = dup_repo.commit_all("base");
        dup_repo.write(
            "README.md",
            "# Demo\n\nOld [broken](docs/missing.md).\n\nNew [broken2](docs/missing.md).\n",
        );
        let dup_head = dup_repo.commit_all("head");
        let dup_changed = crate::git::changed_files(dup_repo.path(), &dup_base, &dup_head).unwrap();
        let dup_scope = KagamiDiffScope::from_changed_files(&dup_changed, &HashSet::new());
        let (_idx4, pf4) = KagamiIndex::build(
            dup_repo.path().to_path_buf(),
            dup_head,
            dup_base,
            &dup_scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let dup_docs = pf4.doc_diagnostics.expect("expected duplicate broken link diagnostic");
        let dup_items = dup_docs["symbols"].as_array().unwrap();
        let dup_broken_count = dup_items
            .iter()
            .filter(|s| {
                s["file"] == "README.md"
                    && s["reason"] == "broken_link"
                    && s["symbol"] == "docs/missing.md"
            })
            .count();
        assert_eq!(
            dup_broken_count, 1,
            "expected 1 newly added duplicate broken link (2 head - 1 base); items={dup_items:?}"
        );
    }
}
