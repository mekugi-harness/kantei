use crate::types::StageDiagnostic;
use anyhow::{Context, Result, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use kagami::config::{KagamiConfig, normalize_rel_path, parse_allowlist};
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::graph::{CodeGraph, SourceBuildOptions};
use kagami::ir::similar::{SimilarOptions, find_similar_all_cancellable};
use kagami::lang::CancelledError;
use kagami::model::Confidence;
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

#[derive(Debug, Clone)]
pub struct KagamiPreflight {
    pub dead: Option<Value>,
    pub similar: Option<Value>,
    pub diagnostic: StageDiagnostic,
}

struct IndexedRef {
    graph: Arc<CodeGraph>,
    allowlist: HashSet<String>,
    files_indexed: usize,
    build_ms: u128,
}

struct KagamiIndexInner {
    repo: PathBuf,
    head_sha: String,
    base_sha: String,
    timeout: Duration,
    focus_paths: HashSet<String>,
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
    git_ref: &str,
    focus_paths: &HashSet<String>,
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
        let graph = CodeGraph::build_from_sources(&sources, &build_opts)?;
        let files_indexed = graph.extracts.len();
        Ok(Arc::new(IndexedRef {
            graph: Arc::new(graph),
            allowlist,
            files_indexed,
            build_ms: t0.elapsed().as_millis(),
        }))
    })
    .map_err(|e| e.into_message("index"))
}

impl KagamiIndex {
    pub fn build(
        repo: PathBuf,
        head_sha: String,
        base_sha: String,
        focus_paths: &[String],
        timeout: Duration,
    ) -> (Self, KagamiPreflight) {
        let t0 = Instant::now();
        let focus_set: HashSet<String> = focus_paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();

        let head = build_indexed_ref(&repo, &head_sha, &focus_set, timeout);
        let index = Self {
            inner: Arc::new(KagamiIndexInner {
                repo,
                head_sha,
                base_sha,
                timeout,
                focus_paths: focus_set,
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
                        similar: None,
                        diagnostic: diag,
                    },
                );
            }
        };

        let files_indexed = indexed.files_indexed;
        let symbol_count = indexed.graph.symbols.len();
        let build_ms = indexed.build_ms;

        if index.inner.focus_paths.is_empty() {
            let diag = StageDiagnostic::new(
                "kagami",
                "ok",
                format!(
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms; dead/similar skipped (no changed prod files)"
                ),
            );
            return (
                index,
                KagamiPreflight {
                    dead: None,
                    similar: None,
                    diagnostic: diag,
                },
            );
        }

        let mut errors = Vec::new();

        let t_dead = Instant::now();
        let dead = match index.dead_for_paths(focus_paths) {
            Ok(val) => val,
            Err(err) => {
                errors.push(err);
                None
            }
        };
        let dead_ms = t_dead.elapsed().as_millis();

        let sim_budget = timeout.saturating_sub(t0.elapsed());
        let t_sim = Instant::now();
        let similar = match index.similar_for_paths(focus_paths, sim_budget) {
            Ok(val) => val,
            Err(err) => {
                errors.push(err);
                None
            }
        };
        let sim_ms = t_sim.elapsed().as_millis();

        let diagnostic = if errors.is_empty() {
            let dead_count = dead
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
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms; dead={dead_count} ({dead_ms}ms), similar={sim_count} ({sim_ms}ms)"
                ),
            )
        } else {
            StageDiagnostic::new(
                "kagami",
                "error",
                format!(
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms; {}",
                    errors.join("; ")
                ),
            )
        };

        (
            index,
            KagamiPreflight {
                dead,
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
                    &self.inner.base_sha,
                    &self.inner.focus_paths,
                    self.inner.timeout,
                )
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn blast_radius(
        &self,
        file: &str,
        symbol: &str,
        depth: usize,
        use_base: bool,
    ) -> Result<Value, String> {
        let indexed = self.resolve_ref(use_base)?;
        let norm_file = normalize_path(file);
        let report = analyze_blast_radius(
            &indexed.graph,
            &norm_file,
            symbol,
            &BlastOptions {
                depth,
                direction: Direction::Both,
                cross_lang: true,
                include_env: false,
                include_tests: true,
                include_docs: true,
            },
        )
        .map_err(|e| format!("kagami blast-radius failed: {e}"))?;
        serde_json::to_value(&report).map_err(|e| format!("serialize kagami blast-radius: {e}"))
    }

    pub fn dead_for_paths(&self, paths: &[String]) -> Result<Option<Value>, String> {
        let exact_paths: HashSet<String> = paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if exact_paths.is_empty() {
            return Ok(None);
        }
        let indexed = self.resolve_ref(false)?;
        let report = analyze_dead(
            &indexed.graph,
            &DeadOptions {
                scope: DeadScope::Prod,
                langs: None,
                allowlist: indexed.allowlist.clone(),
                include_clusters: true,
                path_filter: None,
                exact_paths: Some(exact_paths),
                min_confidence: Confidence::Heuristic,
                kinds: DeadKinds::Callables,
            },
        );
        serde_json::to_value(&report)
            .map(Some)
            .map_err(|e| format!("serialize kagami dead: {e}"))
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
        let all_doc_units: Vec<_> = indexed
            .graph
            .extracts
            .iter()
            .flat_map(|e| e.doc_units.iter().cloned())
            .collect();
        let opts = SimilarOptions {
            limit: SIMILAR_LIMIT,
            focus_paths: Some(focus_paths),
            ..SimilarOptions::default()
        };
        let pairs = run_with_cancel_timeout(timeout, |cancel| {
            find_similar_all_cancellable(&all_funcs, &all_doc_units, &opts, Some(cancel.flag()))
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
            &focus,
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
        let head_br = index.blast_radius("src/lib.rs", "head_only_dead", 2, false);
        assert!(head_br.is_ok(), "head blast-radius failed: {head_br:?}");
        assert!(index.blast_radius("src/lib.rs", "base_only_fn", 2, false).is_err());
        assert!(index.blast_radius("src/lib.rs", "dirty_worktree_only", 2, false).is_err());

        // Lazy base_sha blast-radius sees base_only_fn and its caller main()
        let base_br = index
            .blast_radius("src/lib.rs", "base_only_fn", 2, true)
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
            &focus,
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
            .blast_radius("src/helper.rs", "used_from_main", 2, false)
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
            &focus,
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
            &focus,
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
            &focus,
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
            &focus,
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
            &focus,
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
            .blast_radius("src/main.rs", "main", 2, false)
            .unwrap_err();
        assert!(br_err.contains("timed out"), "br_err={br_err}");

        // Invalid git ref surfaces error diagnostic instead of silent None
        let (_bad_index, bad_pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            "nonexistent-ref-0000000".to_string(),
            head_sha,
            &focus,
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
            &focus,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(preflight.diagnostic.status, "ok");

        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for i in 0..8 {
                let idx = index.clone();
                handles.push(s.spawn(move || {
                    if i % 2 == 0 {
                        let res = idx.blast_radius("src/helper.rs", "new_api", 2, false).unwrap();
                        assert_eq!(res["target"]["name"], "new_api");
                    } else {
                        let res = idx.blast_radius("src/helper.rs", "old_api", 2, true).unwrap();
                        assert_eq!(res["target"]["name"], "old_api");
                    }
                }));
            }
            for h in handles {
                h.join().expect("worker thread panicked");
            }
        });
    }
}
