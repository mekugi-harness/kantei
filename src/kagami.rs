use crate::config::KagamiConfig as KanteiKagamiConfig;
use crate::git::{self, ChangedFile};
use crate::types::StageDiagnostic;
use anyhow::{Context, Result, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use kagami::cache::GraphSnapshot;
use kagami::config::{KagamiConfig, normalize_rel_path, parse_allowlist};
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_snapshot};
use kagami::graph::dead::{
    DeadKinds, DeadOptions, DeadReport, DeadScope, DeadSymbol, analyze_dead, analyze_dead_snapshot,
};
use kagami::graph::scip::{apply_scip_overlay, load_scip_file};
use kagami::graph::{CodeGraph, SourceBuildOptions};
use kagami::ir::IrFunc;
use kagami::ir::similar::{SimilarOptions, SimilarPair, find_similar_all_cancellable};
use kagami::lang::CancelledError;
use kagami::model::{Confidence, Edge, EdgeKind, Language, RustUseItem, Symbol, SymbolKind};
use kagami::walker::detect_language;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_KAGAMI_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_KAGAMI_PASS_MIN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PARSE_TIMEOUT_MICROS: u64 = 2_000_000;

fn post_index_pass_budget(total_timeout: Duration, elapsed: Duration) -> Duration {
    let remaining = total_timeout.saturating_sub(elapsed);
    let floor = total_timeout.min(DEFAULT_KAGAMI_PASS_MIN_TIMEOUT);
    remaining.max(floor)
}
const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024;
const SIMILAR_LIMIT: usize = 15;
const DEAD_ROW_LIMIT: usize = 25;
const DOC_DIAGNOSTICS_ROW_LIMIT: usize = 25;
const UNCHANGED_DEAD_LIMIT: usize = 10;
const UNCHANGED_DEAD_CIRCUIT_BREAKER: usize = 25;
const UNCHANGED_DEAD_BFS_MAX_DEPTH: usize = 6;
const UNCHANGED_DEAD_MAX_CALLERS: usize = 5;
const MAX_BLAST_ANALYSIS_SYMBOLS: usize = 200;
const MAX_BOUNDARY_SUMMARY_SYMBOLS: usize = 30;
const MAX_BOUNDARY_EXTERNAL_FILES: usize = 8;
const MAX_BOUNDARY_BRIDGES_PER_SYMBOL: usize = 8;
const MAX_TRACE_BFS_DEPTH: usize = 3;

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
        Language::Php,
        Language::Swift,
    ]
    .into_iter()
    .collect()
}

fn resolve_git_toplevel(repo: &Path) -> Option<PathBuf> {
    let out = git::local_command(repo)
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
    pub exclude_globs: Vec<String>,
}

impl Default for KagamiAnalysisOptions {
    fn default() -> Self {
        let cfg = KanteiKagamiConfig::default();
        Self {
            min_confidence: cfg.min_confidence,
            cross_lang_similar: cfg.cross_lang_similar,
            min_similarity: cfg.min_similarity,
            scip_files: Vec::new(),
            exclude_globs: Vec::new(),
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
            let resolved = if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            };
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
            exclude_globs: cfg.exclude_globs.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedFileLines {
    pub added_lines: Vec<usize>,
    pub deletion_anchors: Vec<usize>,
}

impl ChangedFileLines {
    pub fn is_empty(&self) -> bool {
        self.added_lines.is_empty() && self.deletion_anchors.is_empty()
    }

    pub fn overlaps_span(&self, start_line: usize, end_line: usize) -> bool {
        self.added_lines
            .iter()
            .any(|&ln| ln >= start_line && ln <= end_line)
            || self
                .deletion_anchors
                .iter()
                .any(|&ln| ln > start_line && ln <= end_line)
    }
}

pub fn parse_changed_file_lines(unified_diff: &str) -> ChangedFileLines {
    let mut out = ChangedFileLines::default();
    let mut cur_new_line: Option<usize> = None;

    for line in unified_diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ ") {
            cur_new_line = parse_hunk_new_start(rest);
            continue;
        }
        let Some(ln) = cur_new_line else {
            continue;
        };
        if line.starts_with("diff --git ") {
            cur_new_line = None;
            continue;
        }
        if line.starts_with('+') {
            if ln > 0 {
                out.added_lines.push(ln);
                cur_new_line = Some(ln + 1);
            }
        } else if line.starts_with('-') {
            if ln > 0 {
                out.deletion_anchors.push(ln);
            }
        } else if line.starts_with(' ') {
            cur_new_line = Some(ln + 1);
        } else if line.starts_with('\\') {
            // "\ No newline at end of file" does not advance line numbers
        } else {
            cur_new_line = None;
        }
    }
    out
}

fn parse_hunk_new_start(after_at: &str) -> Option<usize> {
    let header = after_at.split(" @@").next()?;
    for tok in header.split_whitespace() {
        if let Some(plus) = tok.strip_prefix('+') {
            let start_str = plus.split(',').next()?;
            return start_str.parse::<usize>().ok();
        }
    }
    None
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrossBoundaryEdge {
    pub direction: String,
    pub symbol: String,
    pub file: String,
    pub lang: String,
    pub edge_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_bridge: Option<String>,
    pub cross_lang: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangedSymbolBoundary {
    pub file: String,
    pub symbol: String,
    pub kind: String,
    pub lang: String,
    pub lines: [usize; 2],
    pub direct_callers: usize,
    pub direct_callees: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_caller_files: Vec<String>,
    // Only the review prompts see source lines, not offline evidence or
    // the diff-blind Approach packet.
    #[serde(skip)]
    pub(crate) caller_examples: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_callee_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bridges: Vec<CrossBoundaryEdge>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangedBoundarySummary {
    pub total_changed_symbols: usize,
    pub symbols_with_external_callers: usize,
    pub symbols_with_bridges: usize,
    pub symbols: Vec<ChangedSymbolBoundary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl ChangedBoundarySummary {
    pub fn format_boundary_summary(
        &self,
        max_bytes: usize,
        shard: Option<&[String]>,
    ) -> Option<String> {
        let interesting: Vec<&ChangedSymbolBoundary> = self
            .symbols
            .iter()
            .filter(|s| {
                shard.is_none_or(|files| files.contains(&s.file))
                    && (!s.bridges.is_empty()
                        || !s.external_caller_files.is_empty()
                        || !s.caller_examples.is_empty()
                        || (shard.is_none() && !s.external_callee_files.is_empty()))
            })
            .collect();
        if interesting.is_empty() {
            return None;
        }
        let trunc_tag = if self.truncated { ", truncated" } else { "" };
        let mut out = format!(
            "Precomputed Cross-Boundary Symbol Map (diff: {} changed symbols{trunc_tag}; {} with external callers; {} with cross-language/bridge edges):\n",
            self.total_changed_symbols,
            self.symbols_with_external_callers,
            self.symbols_with_bridges
        );
        let mut omitted = 0;
        for sym in interesting {
            let mut line = format!(
                "- {}:{}-{} `{}` ({}, callers={}, callees={})",
                sym.file,
                sym.lines[0],
                sym.lines[1],
                sym.symbol,
                sym.lang,
                sym.direct_callers,
                sym.direct_callees
            );
            // A single contract can have many generated mirrors. Prefer
            // editable sources and leave room for the actual call sites.
            for (label, files) in [
                ("ext_callers", &sym.external_caller_files),
                ("ext_callees", &sym.external_callee_files),
            ] {
                if files.is_empty() {
                    continue;
                }
                let mut preview: Vec<_> = files.iter().map(String::as_str).collect();
                preview.sort_by_cached_key(|file| git::is_generated_or_artifact(file, &[]));
                preview.truncate(if sym.caller_examples.is_empty() { 5 } else { 2 });
                line.push_str(&format!(" | {label}: {}", preview.join(", ")));
                if files.len() > preview.len() {
                    line.push_str(&format!(" (+{})", files.len() - preview.len()));
                }
            }
            if !sym.bridges.is_empty() {
                let mut bridges: Vec<_> = sym.bridges.iter().collect();
                bridges.sort_by_cached_key(|edge| git::is_generated_or_artifact(&edge.file, &[]));
                let b_parts: Vec<String> = bridges
                    .into_iter()
                    .take(4)
                    .map(|b| match &b.via_bridge {
                        Some(via) => format!(
                            "{} {}({}) -> {}::{} ({})",
                            b.direction, b.edge_kind, via, b.file, b.symbol, b.lang
                        ),
                        None => format!(
                            "{} {} -> {}::{} ({})",
                            b.direction, b.edge_kind, b.file, b.symbol, b.lang
                        ),
                    })
                    .collect();
                line.push_str(" | bridges: ");
                line.push_str(&b_parts.join("; "));
                if sym.bridges.len() > b_parts.len() {
                    line.push_str(&format!(" (+{})", sym.bridges.len() - b_parts.len()));
                }
            }
            line.push('\n');
            if out.len() + line.len() > max_bytes.saturating_sub(96) {
                omitted += 1;
                continue;
            }
            out.push_str(&line);
            for example in &sym.caller_examples {
                if out.len() + example.len() <= max_bytes.saturating_sub(96) {
                    out.push_str(example);
                }
            }
        }
        if omitted > 0 {
            out.push_str(&format!(
                "... ({omitted} cross-boundary symbols omitted; use tools.kagami_blast_radius)\n"
            ));
        } else if self.truncated {
            let note = "... (preflight boundary map was capped; use tools.kagami_blast_radius for additional changed symbols)\n";
            if out.len() + note.len() <= max_bytes {
                out.push_str(note);
            }
        }
        Some(out.trim_end().to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSymbolNewness {
    NewInHead { symbols: Vec<String> },
    ExistedOnBase { symbols: Vec<String> },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceHopCitation {
    pub raw: String,
    pub file: String,
    pub line: Option<usize>,
    pub end_line: Option<usize>,
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachabilityCorroboration {
    pub valid: bool,
    pub hops_checked: usize,
    pub symbols_corroborated: usize,
    pub graph_links_confirmed: usize,
    pub rejection_reason: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Default)]
pub struct KagamiDiffScope {
    pub code_prod_paths: Vec<String>,
    pub changed_md_paths: Vec<String>,
    pub all_changed_paths: HashSet<String>,
    pub head_to_base: HashMap<String, String>,
    pub changed_lines_by_file: HashMap<String, ChangedFileLines>,
    // Only 'run' needs caller excerpts. Respect the diff exclusions even
    // for unchanged callers that can still provide graph connectivity.
    pub(crate) review_excludes: Option<Vec<String>>,
    // Former callers are identified in the base graph, even across moves.
    pub prod_deletion_paths: HashSet<String>,
    pub has_code_deletions: bool,
    pub has_any_deletions: bool,
    pub has_md_renames: bool,
}

impl KagamiDiffScope {
    pub fn from_changed_files(
        files: &[ChangedFile],
        generated_set: &HashSet<String>,
        diffs: &git::PinnedDiff,
    ) -> Self {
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
            let base_path = norm_old.as_ref().unwrap_or(&norm_path);
            if !norm_path.is_empty() && !f.status.starts_with('A') && !f.status.starts_with('D') {
                scope
                    .head_to_base
                    .insert(norm_path.clone(), base_path.clone());
            }
            if (f.status.starts_with('R') || f.old_path.is_some())
                && (is_markdown_path(&norm_path)
                    || f.old_path.as_deref().is_some_and(is_markdown_path))
            {
                scope.has_md_renames = true;
            }
            let file_has_deletions = f.deleted > 0 || f.status.starts_with('D');
            if file_has_deletions {
                scope.has_any_deletions = true;
                if !norm_path.is_empty()
                    && !is_markdown_path(&norm_path)
                    && !generated_set.contains(&f.path)
                {
                    scope.has_code_deletions = true;
                    if !f.is_test {
                        scope.prod_deletion_paths.insert(base_path.clone());
                    }
                }
            }
            if !norm_path.is_empty()
                && !f.is_test
                && !f.status.starts_with('D')
                && !generated_set.contains(&f.path)
            {
                if is_markdown_path(&norm_path) {
                    scope.changed_md_paths.push(norm_path);
                } else {
                    if let Some(diff) = diffs.get(&f.path) {
                        let lines = parse_changed_file_lines(diff);
                        if !lines.is_empty() {
                            scope.changed_lines_by_file.insert(norm_path.clone(), lines);
                        }
                    }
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
            .prod_deletion_paths
            .extend(scope.code_prod_paths.iter().cloned());
        scope.has_code_deletions = !scope.code_prod_paths.is_empty();
        scope.has_any_deletions = !scope.all_changed_paths.is_empty();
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

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FormerCallerInDiff {
    pub file: String,
    pub symbol: String,
    pub base_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnchangedDeadSymbol {
    #[serde(flatten)]
    pub dead: DeadSymbol,
    pub former_callers_in_diff: Vec<FormerCallerInDiff>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnchangedDeadReport {
    pub total_unchanged_dead: usize,
    pub unreferenced: usize,
    pub unreachable_clusters: usize,
    pub symbols: Vec<UnchangedDeadSymbol>,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeadFindings {
    #[serde(flatten)]
    pub report: DeadReport,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl DeadFindings {
    fn limited(mut report: DeadReport, limit: usize) -> Self {
        let truncated = report.symbols.len() > limit;
        report.symbols.truncate(limit);
        Self { report, truncated }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UnchangedDeadOutcome {
    Skipped {
        reason: &'static str,
    },
    Suppressed {
        raw_count: usize,
    },
    Empty,
    Error,
    #[serde(rename = "ok")]
    Report(UnchangedDeadReport),
}

impl UnchangedDeadOutcome {
    pub fn into_report(self) -> Option<UnchangedDeadReport> {
        match self {
            Self::Report(report) => Some(report),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SimilarFindings {
    pub total_pairs: usize,
    pub pairs: Vec<SimilarPair>,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct KagamiPreflight {
    pub diagnostic: StageDiagnostic,
    pub dead: Option<DeadFindings>,
    pub unchanged_dead: UnchangedDeadOutcome,
    pub similar: Option<SimilarFindings>,
    pub doc_diagnostics: Option<DeadFindings>,
    pub boundaries: Option<ChangedBoundarySummary>,
}

impl KagamiPreflight {
    pub fn empty(diagnostic: StageDiagnostic, reason: &'static str) -> Self {
        Self {
            diagnostic,
            dead: None,
            unchanged_dead: UnchangedDeadOutcome::Skipped { reason },
            similar: None,
            doc_diagnostics: None,
            boundaries: None,
        }
    }
}

type DeadKey = (String, String, String, SymbolKind);

type DeadModScopes = HashMap<(String, String, SymbolKind, usize, usize), String>;

#[derive(Default)]
struct HeadPasses {
    boundaries: Option<ChangedBoundarySummary>,
    bound_ms: u128,
    similar: Option<SimilarFindings>,
    sim_ms: u128,
    errors: Vec<String>,
}

struct TraceFile {
    total_lines: usize,
    rust_uses: Vec<RustUseItem>,
}

struct IndexedRef {
    graph: GraphSnapshot,
    trace_outgoing: OnceLock<Vec<Vec<u32>>>,
    trace_files: HashMap<String, TraceFile>,
    mod_scopes: HashMap<String, String>,
    dead_mod_scopes: DeadModScopes,
    known_paths: HashSet<String>,
    allowlist: HashSet<String>,
    allowlist_path: String,
    pre_scip_dead_counts: Option<HashMap<DeadKey, usize>>,
    build_ms: u128,
    scip_edges_applied: usize,
}

impl IndexedRef {
    fn mod_scope(&self, sym: &Symbol) -> &str {
        self.mod_scopes.get(&sym.id).map_or("", String::as_str)
    }

    fn dead_key(&self, sym: &Symbol, file: &str) -> DeadKey {
        (
            file.to_owned(),
            self.mod_scope(sym).to_owned(),
            sym.qualified_name.clone(),
            sym.kind,
        )
    }
}

struct KagamiIndexInner {
    repo: PathBuf,
    analysis_root: PathBuf,
    head_sha: String,
    base_sha: String,
    timeout: Duration,
    focus_paths: HashSet<String>,
    options: KagamiAnalysisOptions,
    head: Result<IndexedRef, String>,
    base: OnceLock<Result<IndexedRef, String>>,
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
    let start = Instant::now();

    let handle = std::thread::spawn(move || {
        let (lock, cvar) = &*done_thread;
        let Ok(mut finished) = lock.lock() else {
            return;
        };
        while !*finished {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                trigger_cancel(&flag_thread, &child_thread);
                break;
            }
            let Ok((guard, _)) = cvar.wait_timeout(finished, remaining) else {
                break;
            };
            finished = guard;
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
    norm.trim_start_matches('/')
        .trim_end_matches('/')
        .to_string()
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
    let mut child = git::local_command(repo)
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

    let mut child = git::local_command(repo)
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
    options: &KagamiAnalysisOptions,
    timeout: Duration,
    mut head: Option<(&KagamiDiffScope, &mut HeadPasses)>,
) -> Result<IndexedRef, String> {
    let t0 = Instant::now();
    let scip_files = if head.is_some() {
        options.scip_files.as_slice()
    } else {
        &[]
    };
    let parse_timeout_micros = if timeout.is_zero() {
        Some(1)
    } else {
        let micros = timeout.as_micros().min(MAX_PARSE_TIMEOUT_MICROS as u128) as u64;
        Some(micros.max(1))
    };

    let result = run_with_cancel_timeout(timeout, |cancel| {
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
        let kantei_excludes = if options.exclude_globs.is_empty() {
            None
        } else {
            let mut builder = GitignoreBuilder::new("");
            for glob in &options.exclude_globs {
                let _ = builder.add_line(None, glob);
            }
            builder.build().ok()
        };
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
                    || kantei_excludes.as_ref().is_some_and(|ex| {
                        ex.matched_path_or_any_parents(&blob.path, false)
                            .is_ignore()
                    })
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
        drop(blob_map);
        let mut graph = CodeGraph::build_from_sources(&sources, &build_opts)?;
        if head
            .as_ref()
            .is_none_or(|(scope, _)| scope.review_excludes.is_none())
        {
            sources.clear();
        }
        let dead_mod_scopes = dead_mod_scope_map(&graph);
        let pre_scip_counts_candidate = if !scip_files.is_empty() {
            let pre_report = analyze_dead(
                &graph,
                &DeadOptions {
                    scope: DeadScope::Prod,
                    langs: Some(non_markdown_langs()),
                    allowlist: allowlist.clone(),
                    include_clusters: true,
                    path_filter: None,
                    exact_paths: None,
                    min_confidence: options.min_confidence,
                    kinds: DeadKinds::All,
                },
            );
            Some(dead_key_counts(&dead_mod_scopes, &pre_report.symbols))
        } else {
            None
        };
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
        let pre_scip_dead_counts = if scip_edges_applied > 0 {
            pre_scip_counts_candidate
        } else {
            None
        };
        let mut bound_time = Duration::ZERO;
        if let Some((scope, passes)) = &mut head {
            passes.errors = scip_errors;
            let budget = post_index_pass_budget(timeout, t0.elapsed());
            let start = Instant::now();
            passes.boundaries =
                KagamiIndex::changed_symbol_boundaries(&graph, scope, &sources, budget);
            bound_time = start.elapsed();
            passes.bound_ms = bound_time.as_millis();
        }

        drop(sources);

        // Keep only the compact graph for queries. Move head IR into the
        // one similarity pass; discard both refs' raw parser data.
        let mut funcs = Vec::new();
        let mut trace_files = HashMap::new();
        let mut mod_scopes = HashMap::new();
        for ext in graph.extracts {
            mod_scopes.extend(ext.symbol_mod_scopes);
            if let Some((scope, _)) = &head {
                if !scope.changed_lines_by_file.is_empty() {
                    funcs.extend(ext.ir_funcs.into_iter().filter(|f| !f.is_test));
                }
                trace_files.insert(
                    ext.file,
                    TraceFile {
                        total_lines: ext.total_lines,
                        rust_uses: ext.rust_uses,
                    },
                );
            }
        }
        let snapshot = GraphSnapshot::from_graph_parts(
            [0; 32],
            &graph.symbols,
            &graph.edges,
            &graph.interface_impls,
            &graph.unresolved_doc_links,
            &graph.file_doc_refs,
            &graph.go_build_tagged_files,
        )
        .context("unindexed graph endpoint")?;
        let index = IndexedRef {
            graph: snapshot,
            trace_outgoing: OnceLock::new(),
            trace_files,
            mod_scopes,
            dead_mod_scopes,
            known_paths,
            allowlist,
            allowlist_path: allowlist_rel,
            pre_scip_dead_counts,
            build_ms: (t0.elapsed() - bound_time).as_millis(),
            scip_edges_applied,
        };
        Ok((index, funcs))
    })
    .map(|(index, funcs)| {
        if let Some((scope, passes)) = head
            && !scope.code_prod_paths.is_empty()
        {
            let budget = post_index_pass_budget(timeout, t0.elapsed());
            let start = Instant::now();
            match KagamiIndex::similar_for_scope(options, scope, funcs, budget) {
                Ok(mut pairs) => {
                    let total_pairs = pairs.len();
                    pairs.truncate(SIMILAR_LIMIT);
                    passes.similar = Some(SimilarFindings {
                        total_pairs,
                        pairs,
                        truncated: total_pairs > SIMILAR_LIMIT,
                    });
                }
                Err(err) => passes.errors.push(err),
            }
            passes.sim_ms = start.elapsed().as_millis();
        }
        index
    });
    // Inference can take minutes. Return the parser and graph builder's
    // freed pages to the OS instead of holding them throughout the review.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: glibc's malloc_trim is thread-safe, takes only a padding
    // size, and never touches live allocations.
    unsafe {
        libc::malloc_trim(0);
    }
    result.map_err(|e| e.into_message("index"))
}

fn validate_scip_source(source: &ScipSource, analysis_root: &Path) -> Result<PathBuf> {
    let target = if source.repo_confined {
        let canon_root = std::fs::canonicalize(analysis_root).with_context(|| {
            format!("canonicalize repository root '{}'", analysis_root.display())
        })?;
        let canon_file = std::fs::canonicalize(&source.path)
            .with_context(|| format!("resolve configured scip path '{}'", source.path.display()))?;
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

fn dead_mod_scope_map(graph: &CodeGraph) -> DeadModScopes {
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

fn dead_symbol_mod_scope(scope_map: &DeadModScopes, sym: &DeadSymbol) -> String {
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

fn dead_key_counts(mod_scopes: &DeadModScopes, symbols: &[DeadSymbol]) -> HashMap<DeadKey, usize> {
    let mut counts: HashMap<DeadKey, usize> = HashMap::new();
    for s in symbols {
        let mod_scope = dead_symbol_mod_scope(mod_scopes, s);
        *counts
            .entry((s.file.clone(), mod_scope, s.symbol.clone(), s.kind))
            .or_insert(0) += 1;
    }
    counts
}

fn filter_newly_dead<F>(
    post_symbols: Vec<DeadSymbol>,
    head_mod_scopes: &DeadModScopes,
    base_counts: &mut HashMap<DeadKey, usize>,
    pre_scip_counts: Option<&HashMap<DeadKey, usize>>,
    map_head_file_to_base: F,
) -> Vec<DeadSymbol>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(pre_map) = pre_scip_counts {
        let mut newly_dead_pre: HashMap<DeadKey, usize> = HashMap::new();
        for (head_key, &pre_count) in pre_map {
            let net = match map_head_file_to_base(&head_key.0) {
                Some(base_file) => {
                    let base_key = (
                        base_file,
                        head_key.1.clone(),
                        head_key.2.clone(),
                        head_key.3,
                    );
                    let base_c = base_counts.get(&base_key).copied().unwrap_or(0);
                    pre_count.saturating_sub(base_c)
                }
                None => pre_count,
            };
            if net > 0 {
                newly_dead_pre.insert(head_key.clone(), net);
            }
        }
        post_symbols
            .into_iter()
            .filter(|sym| {
                let mod_scope = dead_symbol_mod_scope(head_mod_scopes, sym);
                let key = (sym.file.clone(), mod_scope, sym.symbol.clone(), sym.kind);
                if let Some(count) = newly_dead_pre.get_mut(&key)
                    && *count > 0
                {
                    *count -= 1;
                    true
                } else {
                    false
                }
            })
            .collect()
    } else {
        post_symbols
            .into_iter()
            .filter(|sym| {
                let mod_scope = dead_symbol_mod_scope(head_mod_scopes, sym);
                let is_preexisting = map_head_file_to_base(&sym.file).is_some_and(|base_file| {
                    let key = (base_file, mod_scope, sym.symbol.clone(), sym.kind);
                    if let Some(count) = base_counts.get_mut(&key)
                        && *count > 0
                    {
                        *count -= 1;
                        true
                    } else {
                        false
                    }
                });
                !is_preexisting
            })
            .collect()
    }
}

fn dead_reason_rank(reason: &str) -> u8 {
    if reason == "unreachable_cluster" {
        1
    } else {
        0
    }
}

fn has_config_or_ignore_drift(changed: &HashSet<String>, allowlist_path: &str) -> bool {
    changed.contains(".kagami.toml")
        || changed.contains(allowlist_path)
        || changed.iter().any(|p| is_dot_ignore_file(p))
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
    graph: &GraphSnapshot,
    changed_paths: &HashSet<String>,
) -> HashSet<String> {
    let mut docs = HashSet::new();
    if changed_paths.is_empty() {
        return docs;
    }
    for edge in &graph.edges {
        let from_sym = &graph.symbols[edge.from as usize];
        if from_sym.lang == Language::Markdown
            && changed_paths.contains(&graph.symbols[edge.to as usize].file)
        {
            docs.insert(from_sym.file.clone());
        }
    }
    for fdr in &graph.file_doc_refs {
        let from_sym = &graph.symbols[fdr.from as usize];
        if from_sym.lang == Language::Markdown
            && changed_paths.contains(&graph.files[fdr.target_file_idx as usize])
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
        for p in scope
            .code_prod_paths
            .iter()
            .chain(scope.changed_md_paths.iter())
        {
            let norm = normalize_path(p);
            if !norm.is_empty() {
                focus_set.insert(norm);
            }
        }
        let analysis_root = resolve_git_toplevel(&repo).unwrap_or_else(|| repo.clone());
        let mut passes = HeadPasses::default();
        let head = build_indexed_ref(
            &repo,
            &analysis_root,
            &head_sha,
            &focus_set,
            &options,
            timeout,
            Some((scope, &mut passes)),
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
                    KagamiPreflight::empty(diag, "head index unavailable"),
                );
            }
        };

        let files_indexed = indexed.trace_files.len();
        let symbol_count = indexed.graph.symbols.len();
        let build_ms = indexed.build_ms;
        let scip_suffix = if !index.inner.options.scip_files.is_empty() {
            format!("; scip={} edges", indexed.scip_edges_applied)
        } else {
            String::new()
        };

        let HeadPasses {
            boundaries,
            bound_ms,
            similar,
            sim_ms,
            mut errors,
        } = passes;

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
            return (index, KagamiPreflight::empty(diag, "no changed files"));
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

        let t_unchanged = Instant::now();
        let unchanged_budget = post_index_pass_budget(timeout, t0.elapsed());
        let unchanged_dead = match index.unchanged_dead_for_scope(scope, unchanged_budget) {
            Ok(outcome) => outcome,
            Err(err) => {
                errors.push(err);
                UnchangedDeadOutcome::Error
            }
        };
        let unchanged_ms = t_unchanged.elapsed().as_millis();

        let t_docs = Instant::now();
        let doc_diagnostics = match index.doc_diagnostics_for_scope(scope) {
            Ok(val) => val,
            Err(err) => {
                errors.push(err);
                None
            }
        };
        let doc_ms = t_docs.elapsed().as_millis();

        let diagnostic = if errors.is_empty() {
            let dead_count = dead.as_ref().map_or(0, |d| d.report.total_dead);
            let doc_count = doc_diagnostics.as_ref().map_or(0, |d| d.report.total_dead);
            let sim_count = similar.as_ref().map_or(0, |s| s.pairs.len());
            let bound_suffix = match &boundaries {
                Some(b) => format!(
                    ", boundaries={} ({} bridges, {bound_ms}ms)",
                    b.symbols.len(),
                    b.symbols_with_bridges
                ),
                None => String::new(),
            };
            let unchanged_suffix = match &unchanged_dead {
                UnchangedDeadOutcome::Suppressed { raw_count } => format!(
                    ", unchanged_dead=suppressed({raw_count}>{UNCHANGED_DEAD_CIRCUIT_BREAKER}, {unchanged_ms}ms)"
                ),
                UnchangedDeadOutcome::Report(report) => format!(
                    ", unchanged_dead={} ({unchanged_ms}ms)",
                    report.total_unchanged_dead
                ),
                _ => String::new(),
            };
            StageDiagnostic::new(
                "kagami",
                "ok",
                format!(
                    "indexed {files_indexed} files ({symbol_count} symbols) in {build_ms}ms{scip_suffix}; dead={dead_count} ({dead_ms}ms){unchanged_suffix}, docs={doc_count} ({doc_ms}ms), similar={sim_count} ({sim_ms}ms){bound_suffix}"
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
                unchanged_dead,
                doc_diagnostics,
                similar,
                boundaries,
                diagnostic,
            },
        )
    }

    fn resolve_ref(&self, use_base: bool) -> Result<&IndexedRef, String> {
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
                    &self.inner.options,
                    self.inner.timeout,
                    None,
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
        let mut report = analyze_blast_snapshot(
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

    fn dead_for_scope(&self, scope: &KagamiDiffScope) -> Result<Option<DeadFindings>, String> {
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
        let mut report = analyze_dead_snapshot(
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
            if !base_exact_paths.is_empty() || head_idx.pre_scip_dead_counts.is_some() {
                let mut base_counts = if base_exact_paths.is_empty() {
                    HashMap::new()
                } else {
                    let base_idx = self.resolve_ref(true)?;
                    let base_report = analyze_dead_snapshot(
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
                    dead_key_counts(&base_idx.dead_mod_scopes, &base_report.symbols)
                };
                let filtered = filter_newly_dead(
                    report.symbols,
                    &head_idx.dead_mod_scopes,
                    &mut base_counts,
                    head_idx.pre_scip_dead_counts.as_ref(),
                    |f| scope.head_to_base.get(f).cloned(),
                );
                let mut unreferenced = 0usize;
                let mut unreachable_clusters = 0usize;
                for sym in &filtered {
                    if sym.reason == "unreachable_cluster" {
                        unreachable_clusters += 1;
                    } else {
                        unreferenced += 1;
                    }
                }
                report.total_dead = filtered.len();
                report.unreferenced = unreferenced;
                report.unreachable_clusters = unreachable_clusters;
                report.symbols = filtered;
            }
        }

        report.symbols.sort_by(|a, b| {
            dead_reason_rank(&a.reason)
                .cmp(&dead_reason_rank(&b.reason))
                .then_with(|| b.confidence.cmp(&a.confidence))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.span.start_line.cmp(&b.span.start_line))
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
        Ok(Some(DeadFindings::limited(report, DEAD_ROW_LIMIT)))
    }

    fn unchanged_dead_for_scope(
        &self,
        scope: &KagamiDiffScope,
        remaining: Duration,
    ) -> Result<UnchangedDeadOutcome, String> {
        if self.inner.base_sha == self.inner.head_sha || scope.prod_deletion_paths.is_empty() {
            return Ok(UnchangedDeadOutcome::Skipped {
                reason: "no production code deletions",
            });
        }
        let head_idx = self.resolve_ref(false)?;
        if has_config_or_ignore_drift(&scope.all_changed_paths, &head_idx.allowlist_path) {
            return Ok(UnchangedDeadOutcome::Skipped {
                reason: "Kagami config, allowlist or ignore rules changed",
            });
        }
        // Skip optional unchanged-file orphan scan if preflight budget is exhausted,
        // and check remaining budget BEFORE calling resolve_ref(true) so a tight preflight
        // never poisons the shared base OnceLock for later Code Mode base queries.
        if remaining.is_zero()
            || (self.inner.base.get().is_none() && remaining.as_millis() <= head_idx.build_ms)
        {
            return Ok(UnchangedDeadOutcome::Skipped {
                reason: "insufficient analysis time",
            });
        }

        let base_idx = self.resolve_ref(true)?;
        if has_config_or_ignore_drift(&scope.all_changed_paths, &base_idx.allowlist_path) {
            return Ok(UnchangedDeadOutcome::Skipped {
                reason: "Kagami config, allowlist or ignore rules changed",
            });
        }

        let code_langs = non_markdown_langs();
        let head_report = analyze_dead_snapshot(
            &head_idx.graph,
            &DeadOptions {
                scope: DeadScope::Prod,
                langs: Some(code_langs.clone()),
                allowlist: head_idx.allowlist.clone(),
                include_clusters: true,
                path_filter: None,
                exact_paths: None,
                min_confidence: self.inner.options.min_confidence,
                kinds: DeadKinds::All,
            },
        );
        if head_report.symbols.is_empty() {
            return Ok(UnchangedDeadOutcome::Empty);
        }

        let mut head_dead_keys: HashSet<DeadKey> =
            HashSet::with_capacity(head_report.symbols.len());
        let mut unchanged_post: Vec<DeadSymbol> = Vec::new();
        for sym in head_report.symbols {
            let mod_scope = dead_symbol_mod_scope(&head_idx.dead_mod_scopes, &sym);
            head_dead_keys.insert((sym.file.clone(), mod_scope, sym.symbol.clone(), sym.kind));
            if !scope.all_changed_paths.contains(&sym.file)
                && sym.confidence >= Confidence::Resolved
            {
                unchanged_post.push(sym);
            }
        }
        if unchanged_post.is_empty() {
            return Ok(UnchangedDeadOutcome::Empty);
        }

        let base_report = analyze_dead_snapshot(
            &base_idx.graph,
            &DeadOptions {
                scope: DeadScope::Prod,
                langs: Some(code_langs),
                allowlist: base_idx.allowlist.clone(),
                include_clusters: true,
                path_filter: None,
                exact_paths: None,
                min_confidence: self.inner.options.min_confidence,
                kinds: DeadKinds::All,
            },
        );
        let mut base_counts = dead_key_counts(&base_idx.dead_mod_scopes, &base_report.symbols);
        let newly_dead = filter_newly_dead(
            unchanged_post,
            &head_idx.dead_mod_scopes,
            &mut base_counts,
            head_idx.pre_scip_dead_counts.as_ref(),
            |f| Some(f.to_string()),
        );
        if newly_dead.is_empty() {
            return Ok(UnchangedDeadOutcome::Empty);
        }

        // Map every prod symbol in base by its DeadKey so we verify existence in base and
        // seed the reverse BFS directly from base_idx.graph without extra git I/O.
        let base_to_head: HashMap<&str, &str> = scope
            .head_to_base
            .iter()
            .map(|(h, b)| (b.as_str(), h.as_str()))
            .collect();
        // Track (caller_key, callee_key) edges that still exist in head so if a modified wrapper
        // still calls an orphaned helper (and became dead itself), BFS traverses through the
        // wrapper to cite the actual deleted call site rather than stopping at the wrapper.
        // InterfaceCall is a possible blast caller, not unconditional liveness.
        // Conditional dispatch is attributed through interface_impls below.
        let skip_edge = |kind| {
            matches!(
                kind,
                EdgeKind::EnvRef | EdgeKind::DocRef | EdgeKind::InterfaceCall
            )
        };
        let mut head_live_edges: HashSet<(DeadKey, DeadKey)> = HashSet::new();
        for edge in &head_idx.graph.edges {
            if skip_edge(edge.kind) {
                continue;
            }
            let src = &head_idx.graph.symbols[edge.from as usize];
            let dst = &head_idx.graph.symbols[edge.to as usize];
            if !src.is_test && scope.all_changed_paths.contains(&src.file) {
                head_live_edges.insert((
                    head_idx.dead_key(src, &src.file),
                    head_idx.dead_key(dst, &dst.file),
                ));
            }
        }
        let mut base_syms_by_key = HashMap::new();
        let base = &base_idx.graph;
        for (i, sym) in base.symbols.iter().enumerate() {
            if sym.is_test || sym.lang == Language::Markdown {
                continue;
            }
            let key = (
                sym.file.as_str(),
                base_idx.mod_scope(sym),
                sym.qualified_name.as_str(),
                sym.kind,
            );
            base_syms_by_key
                .entry(key)
                .or_insert_with(Vec::new)
                .push(i as u32);
        }

        // Reverse prod-liveness edges, including interface implementation hops.
        let mut rev_adj = vec![Vec::new(); base.symbols.len()];
        for edge in &base.edges {
            let src = &base.symbols[edge.from as usize];
            if skip_edge(edge.kind)
                || src.is_test
                || (src.lang == Language::Markdown
                    && matches!(edge.kind, EdgeKind::WireRpc | EdgeKind::CliExec))
            {
                continue;
            }
            rev_adj[edge.to as usize].push((edge.from, None));
        }
        for imp in &base.interface_impls {
            for &mid in &imp.method_indices {
                for pred in [imp.receiver_type_idx, imp.interface_idx] {
                    if !base.symbols[pred as usize].is_test {
                        rev_adj[mid as usize].push((pred, Some("interface_impl")));
                    }
                }
            }
        }

        let as_head_key = |sym: &Symbol| {
            let path = base_to_head
                .get(sym.file.as_str())
                .copied()
                .unwrap_or(&sym.file);
            base_idx.dead_key(sym, path)
        };
        let mut attributed: Vec<UnchangedDeadSymbol> = Vec::new();
        for cand in newly_dead {
            let mod_scope = dead_symbol_mod_scope(&head_idx.dead_mod_scopes, &cand);
            let key = (
                cand.file.as_str(),
                mod_scope.as_str(),
                cand.symbol.as_str(),
                cand.kind,
            );
            let Some(start_ids) = base_syms_by_key.get(&key) else {
                // Must exist in base_idx.graph.symbols (eliminates newly unignored files or base parse timeouts).
                continue;
            };

            let mut visited = HashSet::new();
            let mut queue: VecDeque<(u32, usize, Option<String>)> = VecDeque::new();
            for &sid in start_ids {
                if visited.insert(sid) {
                    queue.push_back((sid, 0, None));
                }
            }

            let mut callers: Vec<FormerCallerInDiff> = Vec::new();
            while let Some((curr_id, depth, via_chain)) = queue.pop_front() {
                if depth >= UNCHANGED_DEAD_BFS_MAX_DEPTH {
                    continue;
                }
                let curr = &base.symbols[curr_id as usize];
                for &(pred_id, hop_label) in &rev_adj[curr_id as usize] {
                    let pred = &base.symbols[pred_id as usize];
                    let next_via = match (&via_chain, hop_label) {
                        (Some(prev), Some(lbl)) => Some(format!("{prev} <- {lbl}")),
                        (Some(prev), None) => Some(prev.clone()),
                        (None, Some(lbl)) => Some(lbl.to_string()),
                        (None, None) => None,
                    };
                    let pred_head_key = as_head_key(pred);
                    let changed = scope.all_changed_paths.contains(&pred.file);
                    let retained_in_dead_caller = changed
                        && !pred.is_entrypoint
                        && head_dead_keys.contains(&pred_head_key)
                        && head_live_edges.contains(&(pred_head_key.clone(), as_head_key(curr)));
                    if changed && !retained_in_dead_caller {
                        // A removed edge ends this path. Only an eligible deletion
                        // can supply a caller or contribute to the suppression limit.
                        if scope.prod_deletion_paths.contains(&pred.file) {
                            callers.push(FormerCallerInDiff {
                                file: pred.file.clone(),
                                symbol: pred.qualified_name.clone(),
                                base_line: pred.span.start_line,
                                via: next_via,
                            });
                        }
                        continue;
                    }
                    if !visited.contains(&pred_id) {
                        // Expand intermediate nodes ONLY if they are also dead in head.
                        if head_dead_keys.contains(&pred_head_key) {
                            visited.insert(pred_id);
                            let inter_via = match next_via {
                                Some(prev) => Some(format!("{prev} <- {}", pred.qualified_name)),
                                None => Some(pred.qualified_name.clone()),
                            };
                            queue.push_back((pred_id, depth + 1, inter_via));
                        }
                    }
                }
            }

            if callers.is_empty() {
                continue;
            }
            callers.sort_by(|a, b| {
                a.file
                    .cmp(&b.file)
                    .then_with(|| a.base_line.cmp(&b.base_line))
                    .then_with(|| a.symbol.cmp(&b.symbol))
                    .then_with(|| a.via.cmp(&b.via))
            });
            callers.dedup_by(|a, b| {
                a.file == b.file && a.base_line == b.base_line && a.symbol == b.symbol
            });
            callers.truncate(UNCHANGED_DEAD_MAX_CALLERS);
            attributed.push(UnchangedDeadSymbol {
                dead: cand,
                former_callers_in_diff: callers,
            });
        }

        if attributed.is_empty() {
            return Ok(UnchangedDeadOutcome::Empty);
        }
        if attributed.len() > UNCHANGED_DEAD_CIRCUIT_BREAKER {
            return Ok(UnchangedDeadOutcome::Suppressed {
                raw_count: attributed.len(),
            });
        }

        attributed.sort_by(|a, b| {
            dead_reason_rank(&a.dead.reason)
                .cmp(&dead_reason_rank(&b.dead.reason))
                .then_with(|| b.dead.confidence.cmp(&a.dead.confidence))
                .then_with(|| a.dead.file.cmp(&b.dead.file))
                .then_with(|| a.dead.span.start_line.cmp(&b.dead.span.start_line))
                .then_with(|| a.dead.symbol.cmp(&b.dead.symbol))
        });
        let total_unchanged_dead = attributed.len();
        let mut unreferenced = 0usize;
        let mut unreachable_clusters = 0usize;
        for sym in &attributed {
            if sym.dead.reason == "unreachable_cluster" {
                unreachable_clusters += 1;
            } else {
                unreferenced += 1;
            }
        }
        let truncated = total_unchanged_dead > UNCHANGED_DEAD_LIMIT;
        if truncated {
            attributed.truncate(UNCHANGED_DEAD_LIMIT);
        }
        let report = UnchangedDeadReport {
            total_unchanged_dead,
            unreferenced,
            unreachable_clusters,
            symbols: attributed,
            truncated,
        };
        Ok(UnchangedDeadOutcome::Report(report))
    }

    fn doc_diagnostics_for_scope(
        &self,
        scope: &KagamiDiffScope,
    ) -> Result<Option<DeadFindings>, String> {
        if scope.changed_md_paths.is_empty() && scope.all_changed_paths.is_empty() {
            return Ok(None);
        }
        let head_idx = self.resolve_ref(false)?;
        if !head_idx
            .graph
            .symbols
            .iter()
            .any(|s| s.lang == Language::Markdown)
        {
            return Ok(None);
        }

        let md_langs = HashSet::from([Language::Markdown]);
        let doc_min_confidence = self.inner.options.min_confidence;
        let mut report = analyze_dead_snapshot(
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
            || scope.all_changed_paths.iter().any(|p| is_markdown_path(p));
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
                    || (is_diff && scope.has_code_deletions && d.reason == "stale_ref")
                    || (any_md_changed
                        && (scope.has_any_deletions || scope.has_md_renames)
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
                let base_report = analyze_dead_snapshot(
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
                    *base_counts.entry((s.file, s.symbol, s.reason)).or_insert(0) += 1;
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
                        let key = (base_file.to_string(), expected_base_sym, d.reason.clone());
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

        let mut final_symbols = final_symbols;
        final_symbols.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.span.start_line.cmp(&b.span.start_line))
                .then_with(|| a.reason.cmp(&b.reason))
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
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
        Ok(Some(DeadFindings::limited(
            report,
            DOC_DIAGNOSTICS_ROW_LIMIT,
        )))
    }

    fn similar_for_scope(
        options: &KagamiAnalysisOptions,
        scope: &KagamiDiffScope,
        mut all_funcs: Vec<IrFunc>,
        timeout: Duration,
    ) -> Result<Vec<SimilarPair>, String> {
        let focus_paths: HashSet<_> = scope.changed_lines_by_file.keys().cloned().collect();
        if focus_paths.is_empty() {
            return Ok(Vec::new());
        }
        // Partition hunk-touched functions ahead of untouched functions so Kagami's large-bucket
        // sampler (>64 identical functions, first 32 focused) always prioritizes changed hunks.
        all_funcs.sort_by_key(|func| {
            let touched = scope
                .changed_lines_by_file
                .get(&func.file)
                .is_some_and(|lines| lines.overlaps_span(func.span.start_line, func.span.end_line));
            !touched
        });
        let opts = SimilarOptions {
            min_similarity: options.min_similarity,
            cross_lang: options.cross_lang_similar,
            include_docs: false,
            include_tests: false,
            limit: 0,
            focus_paths: Some(focus_paths),
            ..SimilarOptions::default()
        };
        let mut pairs = run_with_cancel_timeout(timeout, |cancel| {
            find_similar_all_cancellable(&all_funcs, &[], &opts, Some(cancel.flag()))
        })
        .map_err(|e| e.into_message("similar"))?;
        pairs.retain(|pair| {
            let a_hit = scope
                .changed_lines_by_file
                .get(&pair.file_a)
                .is_some_and(|lines| {
                    lines.overlaps_span(pair.span_a.start_line, pair.span_a.end_line)
                });
            let b_hit = scope
                .changed_lines_by_file
                .get(&pair.file_b)
                .is_some_and(|lines| {
                    lines.overlaps_span(pair.span_b.start_line, pair.span_b.end_line)
                });
            a_hit || b_hit
        });
        Ok(pairs)
    }

    fn changed_symbol_boundaries(
        graph: &CodeGraph,
        scope: &KagamiDiffScope,
        sources: &[(String, Arc<[u8]>)],
        timeout: Duration,
    ) -> Option<ChangedBoundarySummary> {
        if timeout.is_zero()
            || scope.code_prod_paths.is_empty()
            || scope.changed_lines_by_file.is_empty()
        {
            return None;
        }
        let t0 = Instant::now();
        let prod_paths: HashSet<String> = scope
            .code_prod_paths
            .iter()
            .map(|p| normalize_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        let mut candidates: Vec<&Symbol> = graph
            .symbols
            .values()
            .filter(|sym| {
                prod_paths.contains(&sym.file)
                    && !sym.is_test
                    && !crate::git::is_test_path(&sym.file)
                    && sym.lang != Language::Markdown
                    && !is_non_code_boundary_kind(sym.kind)
                    && scope
                        .changed_lines_by_file
                        .get(&sym.file)
                        .is_some_and(|cl| cl.overlaps_span(sym.span.start_line, sym.span.end_line))
            })
            .collect();
        candidates.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.span.start_line.cmp(&b.span.start_line))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut seen_keys: HashSet<(&str, &str)> = HashSet::new();
        candidates.retain(|sym| seen_keys.insert((sym.file.as_str(), sym.qualified_name.as_str())));
        let total_changed_symbols = candidates.len();
        if total_changed_symbols == 0 {
            return None;
        }

        // Kagami keeps whole-file links (e.g. Rust include_str!) outside
        // symbol adjacency. Index the two directions once, not per hunk.
        let mut included_by = HashMap::<_, Vec<_>>::new();
        let mut includes = HashMap::<_, HashMap<_, _>>::new();
        for link in &graph.file_doc_refs {
            let Some(owner) = graph.symbols.get(&link.from_symbol_id) else {
                continue;
            };
            if owner.lang == Language::Markdown || owner.is_test || git::is_test_path(&owner.file) {
                continue;
            }
            if prod_paths.contains(&link.target_file) {
                included_by
                    .entry(&link.target_file)
                    .or_default()
                    .push(owner);
            }
            if prod_paths.contains(&owner.file)
                && !link.target_is_test
                && !git::is_test_path(&link.target_file)
            {
                includes
                    .entry(&owner.id)
                    .or_default()
                    .insert(&link.target_file, link.target_lang);
            }
        }

        // Give each changed file a turn before a large table or generated
        // block uses up the analysis limit. Connected symbols come first.
        if candidates.len() > MAX_BLAST_ANALYSIS_SYMBOLS {
            let mut ranks = HashMap::new();
            let mut ranked: Vec<_> = candidates
                .into_iter()
                .map(|sym| {
                    let isolated = !graph.incoming.contains_key(&sym.id)
                        && !graph.outgoing.contains_key(&sym.id)
                        && !includes.contains_key(&sym.id)
                        && !included_by.contains_key(&sym.file);
                    let rank = ranks.entry((isolated, &sym.file)).or_insert(0usize);
                    *rank += 1;
                    ((isolated, *rank), sym)
                })
                .collect();
            ranked.sort_by_key(|(key, _)| *key);
            candidates = ranked.into_iter().map(|(_, sym)| sym).collect();
        }
        let sources: HashMap<_, _> = sources
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_ref()))
            .collect();
        let mut eligible_files = HashMap::new();
        let mut sampled_lines = HashMap::new();
        let mut boundaries = Vec::with_capacity(candidates.len().min(MAX_BLAST_ANALYSIS_SYMBOLS));
        let mut analyzed_truncated = candidates.len() > MAX_BLAST_ANALYSIS_SYMBOLS;
        for sym in candidates.into_iter().take(MAX_BLAST_ANALYSIS_SYMBOLS) {
            if t0.elapsed() >= timeout {
                analyzed_truncated = true;
                break;
            }
            let mut direct_callers = 0;
            let mut direct_callees = 0;
            let mut ext_caller_files = BTreeSet::new();
            let mut ext_callee_files = BTreeSet::new();
            let mut bridge_seen = HashSet::new();
            let mut bridges = Vec::new();
            let mut samples = Vec::new();

            // The hunk already identified the exact symbol. A name-based
            // blast would scan the whole graph again and can pick the wrong
            // overload. For one hop, count each neighbor once per direction.
            for (direction, indices) in [
                ("caller", graph.incoming.get(&sym.id)),
                ("callee", graph.outgoing.get(&sym.id)),
            ] {
                let mut seen = HashSet::new();
                for &idx in indices.into_iter().flatten() {
                    let edge = &graph.edges[idx];
                    let id = if direction == "caller" {
                        &edge.from
                    } else {
                        &edge.to
                    };
                    if id == &sym.id || edge.kind == EdgeKind::AssertionLink {
                        continue;
                    }
                    let Some(other) = graph.symbols.get(id) else {
                        continue;
                    };
                    if other.lang == Language::Markdown
                        || other.is_test
                        || git::is_test_path(&other.file)
                    {
                        continue;
                    }
                    if direction == "caller"
                        && edge.kind == EdgeKind::Calls
                        && edge.confidence >= Confidence::Resolved
                        && edge.file == other.file
                        && let Some(globs) = &scope.review_excludes
                        && !other.is_generated
                        && (other.file != sym.file
                            || !scope.changed_lines_by_file[&sym.file]
                                .overlaps_span(edge.line.saturating_sub(3), edge.line + 3))
                        && *eligible_files
                            .entry(other.file.as_str())
                            .or_insert_with(|| !git::is_generated_or_artifact(&other.file, globs))
                    {
                        samples.push((other, edge));
                    }
                    if !seen.insert(id) {
                        continue;
                    }
                    if direction == "caller" {
                        direct_callers += 1;
                        if other.file != sym.file {
                            ext_caller_files.insert(&other.file);
                        }
                    } else {
                        direct_callees += 1;
                        if other.file != sym.file {
                            ext_callee_files.insert(&other.file);
                        }
                    }
                    let cross_lang = edge.cross_lang || other.lang != sym.lang;
                    if (edge.via_bridge.is_some()
                        || cross_lang
                        || matches!(
                            edge.kind,
                            EdgeKind::WireRpc | EdgeKind::CliExec | EdgeKind::EnvRef
                        ))
                        && bridge_seen.insert((
                            direction,
                            &other.file,
                            &other.qualified_name,
                            edge.kind,
                            &edge.via_bridge,
                        ))
                    {
                        bridges.push(CrossBoundaryEdge {
                            direction: direction.to_string(),
                            symbol: other.qualified_name.clone(),
                            file: other.file.clone(),
                            lang: other.lang.as_str().to_string(),
                            edge_kind: edge_kind_str(edge.kind).to_string(),
                            via_bridge: edge.via_bridge.clone(),
                            cross_lang,
                        });
                    }
                }
                // As in blast-radius, prefer a direct symbol edge over a
                // second link from the same owner to the whole file.
                if direction == "caller"
                    && let Some(owners) = included_by.get(&sym.file)
                {
                    for &owner in owners {
                        if owner.id == sym.id || !seen.insert(&owner.id) {
                            continue;
                        }
                        direct_callers += 1;
                        if owner.file != sym.file {
                            ext_caller_files.insert(&owner.file);
                        }
                        bridges.push(CrossBoundaryEdge {
                            direction: direction.into(),
                            symbol: owner.qualified_name.clone(),
                            file: owner.file.clone(),
                            lang: owner.lang.as_str().into(),
                            edge_kind: edge_kind_str(EdgeKind::Imports).into(),
                            via_bridge: Some(format!("FileRef:{}", sym.file)),
                            cross_lang: owner.lang != sym.lang,
                        });
                    }
                }
            }
            if let Some(targets) = includes.get(&sym.id) {
                for (&file, &lang) in targets {
                    direct_callees += 1;
                    if file != &sym.file {
                        ext_callee_files.insert(file);
                    }
                    bridges.push(CrossBoundaryEdge {
                        direction: "callee".into(),
                        symbol: file.clone(),
                        file: file.clone(),
                        lang: lang.as_str().into(),
                        edge_kind: edge_kind_str(EdgeKind::Imports).into(),
                        via_bridge: Some(format!("FileRef:{file}")),
                        cross_lang: sym.lang != lang,
                    });
                }
            }
            samples.sort_by_key(|(caller, edge)| {
                (
                    scope.all_changed_paths.contains(&caller.file),
                    std::cmp::Reverse(edge.confidence),
                    !caller.is_entrypoint,
                    &caller.file,
                    edge.line,
                    &caller.id,
                )
            });
            let mut sampled = HashSet::new();
            let caller_examples = samples
                .into_iter()
                .filter(|(caller, _)| sampled.insert(&caller.file))
                .take(2)
                .filter_map(|(caller, edge)| {
                    // Repeated examples often come from the same caller file.
                    // Index only the prefix needed so far, borrowing its bytes.
                    let path = caller.file.as_str();
                    let bytes = sources.get(path)?;
                    let (lines, rest) = sampled_lines
                        .entry(path)
                        .or_insert_with(|| (Vec::new(), bytes.split(|&b| b == b'\n')));
                    let extra = edge.line.saturating_add(1).saturating_sub(lines.len());
                    lines.extend(rest.by_ref().take(extra));
                    caller_example(lines, caller, edge)
                })
                .collect();

            bridges.sort_by(|a, b| {
                a.via_bridge
                    .is_none()
                    .cmp(&b.via_bridge.is_none())
                    .then_with(|| a.direction.cmp(&b.direction))
                    .then_with(|| a.file.cmp(&b.file))
                    .then_with(|| a.symbol.cmp(&b.symbol))
            });
            bridges.truncate(MAX_BOUNDARY_BRIDGES_PER_SYMBOL);

            boundaries.push(ChangedSymbolBoundary {
                file: sym.file.clone(),
                symbol: sym.qualified_name.clone(),
                kind: symbol_kind_str(sym.kind).to_string(),
                lang: sym.lang.as_str().to_string(),
                lines: [sym.span.start_line, sym.span.end_line],
                direct_callers,
                direct_callees,
                caller_examples,
                external_caller_files: ext_caller_files
                    .into_iter()
                    .take(MAX_BOUNDARY_EXTERNAL_FILES)
                    .cloned()
                    .collect(),
                external_callee_files: ext_callee_files
                    .into_iter()
                    .take(MAX_BOUNDARY_EXTERNAL_FILES)
                    .cloned()
                    .collect(),
                bridges,
            });
        }

        if boundaries.is_empty() {
            return None;
        }

        let symbols_with_external_callers = boundaries
            .iter()
            .filter(|b| !b.external_caller_files.is_empty())
            .count();
        let symbols_with_bridges = boundaries.iter().filter(|b| !b.bridges.is_empty()).count();

        boundaries.sort_by(|a, b| {
            a.bridges
                .is_empty()
                .cmp(&b.bridges.is_empty())
                .then_with(|| b.bridges.len().cmp(&a.bridges.len()))
                .then_with(|| {
                    b.external_caller_files
                        .len()
                        .cmp(&a.external_caller_files.len())
                })
                .then_with(|| b.direct_callers.cmp(&a.direct_callers))
                .then_with(|| {
                    b.external_callee_files
                        .len()
                        .cmp(&a.external_callee_files.len())
                })
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.lines[0].cmp(&b.lines[0]))
                .then_with(|| a.symbol.cmp(&b.symbol))
        });

        let truncated = analyzed_truncated || boundaries.len() > MAX_BOUNDARY_SUMMARY_SYMBOLS;
        boundaries.truncate(MAX_BOUNDARY_SUMMARY_SYMBOLS);

        Some(ChangedBoundarySummary {
            total_changed_symbols,
            symbols_with_external_callers,
            symbols_with_bridges,
            symbols: boundaries,
            truncated,
        })
    }

    pub fn classify_target_symbol_newness(
        &self,
        target_file: &str,
        target_lines: [usize; 2],
        base_target_file: Option<&str>,
    ) -> TargetSymbolNewness {
        if self.inner.base_sha == self.inner.head_sha {
            return TargetSymbolNewness::Unknown;
        }
        let norm_head = normalize_path(target_file);
        if norm_head.is_empty() || (target_lines[0] == 0 && target_lines[1] == 0) {
            return TargetSymbolNewness::Unknown;
        }
        let Ok(head_idx) = self.resolve_ref(false) else {
            return TargetSymbolNewness::Unknown;
        };
        let lo = if target_lines[0] == 0 {
            target_lines[1]
        } else if target_lines[1] == 0 {
            target_lines[0]
        } else {
            target_lines[0].min(target_lines[1])
        }
        .max(1);
        let hi = target_lines[0].max(target_lines[1]).max(lo);

        let overlapping: Vec<&kagami::model::Symbol> = head_idx
            .graph
            .symbols
            .iter()
            .filter(|s| {
                s.file == norm_head
                    && !s.is_test
                    && !is_non_code_boundary_kind(s.kind)
                    && s.span.start_line <= hi
                    && s.span.end_line >= lo
            })
            .collect();
        if overlapping.is_empty() {
            return TargetSymbolNewness::Unknown;
        }

        let enclosing: Vec<&kagami::model::Symbol> = overlapping
            .iter()
            .copied()
            .filter(|s| s.span.start_line <= lo && s.span.end_line >= hi)
            .collect();
        let selected: Vec<&kagami::model::Symbol> = if !enclosing.is_empty() {
            let min_width = enclosing
                .iter()
                .map(|s| s.span.end_line.saturating_sub(s.span.start_line))
                .min()
                .unwrap_or(usize::MAX);
            enclosing
                .into_iter()
                .filter(|s| s.span.end_line.saturating_sub(s.span.start_line) == min_width)
                .collect()
        } else {
            overlapping
        };

        let Ok(base_idx) = self.resolve_ref(true) else {
            return TargetSymbolNewness::Unknown;
        };
        let norm_base = base_target_file
            .map(normalize_path)
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| norm_head.clone());

        let base_keys: HashSet<(&str, SymbolKind, &str)> = base_idx
            .graph
            .symbols
            .iter()
            .filter(|s| s.file == norm_base && !s.is_test && !is_non_code_boundary_kind(s.kind))
            .map(|s| {
                let scope = base_idx.mod_scope(s);
                (s.qualified_name.as_str(), s.kind, scope)
            })
            .collect();

        let mut existed = Vec::new();
        let mut new_only = Vec::new();
        let mut head_file_sym_keys: Option<HashSet<(&str, &str, SymbolKind)>> = None;
        let mut moved_candidate = false;
        for sym in selected {
            let scope = head_idx.mod_scope(sym);
            if base_keys.contains(&(sym.qualified_name.as_str(), sym.kind, scope)) {
                existed.push(sym.qualified_name.clone());
            } else {
                // Guard against cross-file symbol moves: only treat a vanished same-name symbol
                // from another base file as a move when its source tokens corroborate a move
                // (so an unrelated deletion of `xml::parse` does not block `json::parse`).
                let head_keys = head_file_sym_keys.get_or_insert_with(|| {
                    head_idx
                        .graph
                        .symbols
                        .iter()
                        .filter(|s| !s.is_test && !is_non_code_boundary_kind(s.kind))
                        .map(|s| (s.file.as_str(), s.name.as_str(), s.kind))
                        .collect()
                });
                let head_tokens = git_span_tokens(
                    &self.inner.repo,
                    &self.inner.head_sha,
                    &sym.file,
                    sym.span.start_line,
                    sym.span.end_line,
                );
                let vanished_from_other_base_file = base_idx.graph.symbols.iter().any(|bs| {
                    bs.file != norm_base
                        && !bs.is_test
                        && bs.kind == sym.kind
                        && (bs.qualified_name == sym.qualified_name || bs.name == sym.name)
                        && !head_keys.contains(&(bs.file.as_str(), bs.name.as_str(), bs.kind))
                        && match (
                            &head_tokens,
                            git_span_tokens(
                                &self.inner.repo,
                                &self.inner.base_sha,
                                &bs.file,
                                bs.span.start_line,
                                bs.span.end_line,
                            ),
                        ) {
                            (Some(ht), Some(bt)) => token_jaccard(ht, &bt) >= 0.45,
                            // Fail closed if we could not read source text for comparison
                            _ => true,
                        }
                });
                if vanished_from_other_base_file {
                    moved_candidate = true;
                } else {
                    new_only.push(sym.qualified_name.clone());
                }
            }
        }
        existed.sort();
        existed.dedup();
        new_only.sort();
        new_only.dedup();

        if !existed.is_empty() {
            TargetSymbolNewness::ExistedOnBase { symbols: existed }
        } else if moved_candidate {
            TargetSymbolNewness::Unknown
        } else if !new_only.is_empty() {
            TargetSymbolNewness::NewInHead { symbols: new_only }
        } else {
            TargetSymbolNewness::Unknown
        }
    }

    pub fn head_error(&self) -> Option<&str> {
        self.inner.head.as_ref().err().map(String::as_str)
    }

    pub fn corroborate_reachability_trace(
        &self,
        evidence: &str,
        primary_file: &str,
    ) -> ReachabilityCorroboration {
        let Ok(head_idx) = self.resolve_ref(false) else {
            return ReachabilityCorroboration {
                valid: true,
                hops_checked: 0,
                symbols_corroborated: 0,
                graph_links_confirmed: 0,
                rejection_reason: None,
                summary: "kagami head graph unavailable; skipped symbol corroboration".to_string(),
            };
        };

        let hops = extract_trace_hops(evidence, &head_idx.known_paths);
        if hops.is_empty() {
            let norm_primary = normalize_path(primary_file);
            if !norm_primary.is_empty()
                && !head_idx.known_paths.contains(&norm_primary)
                && !head_idx.trace_files.contains_key(&norm_primary)
            {
                return ReachabilityCorroboration {
                    valid: false,
                    hops_checked: 0,
                    symbols_corroborated: 0,
                    graph_links_confirmed: 0,
                    rejection_reason: Some(format!(
                        "cited primary file '{}' does not exist at head",
                        primary_file
                    )),
                    summary: String::new(),
                };
            }
            return ReachabilityCorroboration {
                valid: true,
                hops_checked: 0,
                symbols_corroborated: 0,
                graph_links_confirmed: 0,
                rejection_reason: None,
                summary: String::new(),
            };
        }

        let graph = &head_idx.graph;
        let mut syms_by_file: HashMap<&str, Vec<u32>> = HashMap::new();
        for (idx, sym) in graph.symbols.iter().enumerate() {
            syms_by_file.entry(&sym.file).or_default().push(idx as u32);
        }
        let mut edges_by_file: HashMap<&str, Vec<usize>> = HashMap::new();
        for (idx, edge) in graph.edges.iter().enumerate() {
            let file = &graph.files[edge.file_idx as usize];
            let from = &graph.symbols[edge.from as usize];
            edges_by_file.entry(file).or_default().push(idx);
            if &from.file != file {
                edges_by_file.entry(&from.file).or_default().push(idx);
            }
        }

        let mut symbols_corroborated = 0usize;
        let mut resolved_hop_ids: Vec<Vec<u32>> = Vec::with_capacity(hops.len());

        for hop in &hops {
            let resolved_file_owned = resolve_hop_file_path(
                &hop.file,
                &self.inner.focus_paths,
                &head_idx.known_paths,
                &head_idx.trace_files,
                &syms_by_file,
            );
            let Some(resolved_file) = resolved_file_owned.as_deref() else {
                return ReachabilityCorroboration {
                    valid: false,
                    hops_checked: resolved_hop_ids.len(),
                    symbols_corroborated,
                    graph_links_confirmed: 0,
                    rejection_reason: Some(format!(
                        "reachability_trace cites nonexistent file '{}' at head (hop: {})",
                        hop.file, hop.raw
                    )),
                    summary: String::new(),
                };
            };

            let file_ext = head_idx.trace_files.get(resolved_file);
            if let Some(ln) = hop.line {
                if ln == 0 {
                    return ReachabilityCorroboration {
                        valid: false,
                        hops_checked: resolved_hop_ids.len(),
                        symbols_corroborated,
                        graph_links_confirmed: 0,
                        rejection_reason: Some(format!(
                            "reachability_trace cites invalid line 0 in '{}' (hop: {})",
                            resolved_file, hop.raw
                        )),
                        summary: String::new(),
                    };
                }
                if let Some(end_ln) = hop.end_line
                    && end_ln < ln
                {
                    return ReachabilityCorroboration {
                        valid: false,
                        hops_checked: resolved_hop_ids.len(),
                        symbols_corroborated,
                        graph_links_confirmed: 0,
                        rejection_reason: Some(format!(
                            "reachability_trace cites inverted line range {}:{}-{} (hop: {})",
                            resolved_file, ln, end_ln, hop.raw
                        )),
                        summary: String::new(),
                    };
                }
                let total_lines = file_ext
                    .map(|ext| ext.total_lines)
                    .filter(|&n| n > 0)
                    .or_else(|| {
                        git_blob_line_count(&self.inner.repo, &self.inner.head_sha, resolved_file)
                    });
                if let Some(total) = total_lines {
                    let check_ln = hop.end_line.unwrap_or(ln).max(ln);
                    if check_ln > total {
                        return ReachabilityCorroboration {
                            valid: false,
                            hops_checked: resolved_hop_ids.len(),
                            symbols_corroborated,
                            graph_links_confirmed: 0,
                            rejection_reason: Some(format!(
                                "reachability_trace cites out-of-range line {}:{} (file has {} lines; hop: {})",
                                resolved_file, check_ln, total, hop.raw
                            )),
                            summary: String::new(),
                        };
                    }
                }
            }

            let file_syms = syms_by_file
                .get(resolved_file)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut hop_ids = Vec::new();
            if let Some(ref sym_query) = hop.symbol {
                if file_ext.is_some() && !is_markdown_path(resolved_file) {
                    let cited_range = hop.line.map(|ln| {
                        let hi = hop.end_line.unwrap_or(ln).max(ln);
                        (ln, hi)
                    });
                    for &id in file_syms {
                        let s = &graph.symbols[id as usize];
                        if !symbol_matches_query(s, sym_query) {
                            continue;
                        }
                        if let Some((lo, hi)) = cited_range {
                            let span_lo = s.span.start_line.saturating_sub(2);
                            let span_hi = s.span.end_line.saturating_add(2);
                            if lo <= span_hi && hi >= span_lo {
                                hop_ids.push(id);
                            }
                        } else {
                            hop_ids.push(id);
                        }
                    }
                    let mut matched = !hop_ids.is_empty();
                    let mut query_candidates: Vec<&str> = vec![sym_query.as_str()];
                    if let Some(ext) = file_ext {
                        for u in &ext.rust_uses {
                            if u.local_name == *sym_query {
                                query_candidates.push(u.target_path.as_str());
                                if let Some(tail) = u.target_path.rsplit("::").next()
                                    && !tail.is_empty()
                                {
                                    query_candidates.push(tail);
                                }
                            }
                        }
                    }
                    if !matched && let Some(edge_indices) = edges_by_file.get(resolved_file) {
                        for &eidx in edge_indices {
                            let edge = &graph.edges[eidx];
                            let to_sym = &graph.symbols[edge.to as usize];
                            if !query_candidates
                                .iter()
                                .any(|q| symbol_matches_query(to_sym, q))
                            {
                                continue;
                            }
                            let line_matches = match cited_range {
                                None => true,
                                Some((lo, hi)) => {
                                    let line = edge.line as usize;
                                    if line > 0 {
                                        line >= lo.saturating_sub(2) && line <= hi.saturating_add(2)
                                    } else {
                                        let from = &graph.symbols[edge.from as usize];
                                        from.file == resolved_file
                                            && from.span.start_line <= hi
                                            && from.span.end_line >= lo
                                    }
                                }
                            };
                            if line_matches {
                                hop_ids.push(edge.to);
                                matched = true;
                            }
                        }
                    }
                    if !matched
                        && let Some(ext) = file_ext
                        && ext.rust_uses.iter().any(|u| {
                            u.local_name == *sym_query || u.target_path.ends_with(sym_query)
                        })
                    {
                        let enclosed_by_unrelated = cited_range.is_some_and(|(lo, hi)| {
                            file_syms.iter().any(|&id| {
                                let s = &graph.symbols[id as usize];
                                !is_non_code_boundary_kind(s.kind)
                                    && s.span.start_line <= lo
                                    && s.span.end_line >= hi
                            })
                        });
                        if !enclosed_by_unrelated {
                            matched = true;
                        }
                    }
                    if !matched {
                        let reason = match cited_range {
                            Some((lo, _)) => format!(
                                "reachability_trace cites symbol '{}' at {}:{} which does not match any definition or reference at that line (hop: {})",
                                sym_query, resolved_file, lo, hop.raw
                            ),
                            None => format!(
                                "reachability_trace cites symbol '{}' not found in '{}' at head (hop: {})",
                                sym_query, resolved_file, hop.raw
                            ),
                        };
                        return ReachabilityCorroboration {
                            valid: false,
                            hops_checked: resolved_hop_ids.len(),
                            symbols_corroborated,
                            graph_links_confirmed: 0,
                            rejection_reason: Some(reason),
                            summary: String::new(),
                        };
                    }
                    symbols_corroborated += 1;
                }
            } else if let Some(ln) = hop.line {
                for &id in file_syms {
                    let s = &graph.symbols[id as usize];
                    if !is_non_code_boundary_kind(s.kind)
                        && s.span.start_line <= ln
                        && s.span.end_line >= ln
                    {
                        hop_ids.push(id);
                    }
                }
                if !hop_ids.is_empty() {
                    symbols_corroborated += 1;
                }
            }

            hop_ids.sort();
            hop_ids.dedup();
            resolved_hop_ids.push(hop_ids);
        }

        let mut graph_links_confirmed = 0usize;
        for pair in resolved_hop_ids.windows(2) {
            if !pair[0].is_empty()
                && !pair[1].is_empty()
                && has_graph_path_within_depth(
                    head_idx.trace_outgoing.get_or_init(|| {
                        let mut outgoing = vec![Vec::new(); graph.symbols.len()];
                        for edge in &graph.edges {
                            outgoing[edge.from as usize].push(edge.to);
                        }
                        outgoing
                    }),
                    &pair[0],
                    &pair[1],
                    MAX_TRACE_BFS_DEPTH,
                )
            {
                graph_links_confirmed += 1;
            }
        }

        let hops_checked = hops.len();
        let summary = format!(
            "[kagami corroboration: checked {hops_checked} hop(s), {symbols_corroborated} symbol(s) verified on head, {graph_links_confirmed} graph link(s) confirmed]"
        );
        ReachabilityCorroboration {
            valid: true,
            hops_checked,
            symbols_corroborated,
            graph_links_confirmed,
            rejection_reason: None,
            summary,
        }
    }
}

// Include the actual arguments, plus the adjacent guard or consumption
// when present. Never cross the caller's span or read the working tree.
fn caller_example(lines: &[&[u8]], caller: &Symbol, edge: &Edge) -> Option<String> {
    let line = edge.line;
    if line == 0 || !(caller.span.start_line..=caller.span.end_line).contains(&line) {
        return None;
    }
    let start = (line - 1).max(caller.span.start_line).max(1);
    let end = (line + 1).min(caller.span.end_line);
    let mut out = format!(
        "  head {}:{line} in {} ({:?} call):\n",
        caller.file, caller.qualified_name, edge.confidence,
    );
    for (i, raw) in lines.iter().enumerate().take(end).skip(start - 1) {
        let text = std::str::from_utf8(raw).ok()?.trim();
        let cut = text.floor_char_boundary(160);
        let more = if cut < text.len() { "..." } else { "" };
        out.push_str(&format!("    {}: {}{more}\n", i + 1, &text[..cut]));
    }
    Some(out)
}

fn is_non_code_boundary_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::WireContract
            | SymbolKind::ExecTarget
            | SymbolKind::EnvKey
            | SymbolKind::Document
            | SymbolKind::Section
    )
}

fn symbol_kind_str(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Type => "type",
        SymbolKind::Interface => "interface",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Const => "const",
        SymbolKind::Var => "var",
        SymbolKind::Recipe => "recipe",
        SymbolKind::Component => "component",
        SymbolKind::Script => "script",
        SymbolKind::WireContract => "wire_contract",
        SymbolKind::ExecTarget => "exec_target",
        SymbolKind::EnvKey => "env_key",
        SymbolKind::Document => "document",
        SymbolKind::Section => "section",
        SymbolKind::Field => "field",
        SymbolKind::Variant => "variant",
    }
}

fn edge_kind_str(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Calls => "calls",
        EdgeKind::InterfaceCall => "interface_call",
        EdgeKind::Imports => "imports",
        EdgeKind::TypeRef => "type_ref",
        EdgeKind::FieldRead => "field_read",
        EdgeKind::VariantConstruct => "variant_construct",
        EdgeKind::Implements => "implements",
        EdgeKind::TemplateRef => "template_ref",
        EdgeKind::WireRpc => "wire_rpc",
        EdgeKind::CliExec => "cli_exec",
        EdgeKind::EnvRef => "env_ref",
        EdgeKind::RecipeDep => "recipe_dep",
        EdgeKind::DocLink => "doc_link",
        EdgeKind::DocRef => "doc_ref",
        EdgeKind::AssertionLink => "assertion_link",
    }
}

fn symbol_matches_query(sym: &kagami::model::Symbol, raw_query: &str) -> bool {
    let q = raw_query
        .trim()
        .trim_end_matches("()")
        .trim_start_matches("crate::")
        .trim_start_matches("self::")
        .trim_start_matches("super::");
    if q.is_empty() {
        return false;
    }
    if sym.name == q || sym.qualified_name == q {
        return true;
    }
    let norm_q = q.replace('.', "::");
    let norm_qual = sym.qualified_name.replace('.', "::");
    if norm_qual == norm_q {
        return true;
    }
    let suffix = format!("::{norm_q}");
    if norm_qual.ends_with(&suffix) {
        return true;
    }
    // Allow module/package-qualified citations like `auth::verify_token` for `src/auth.rs`
    let qual_suffix = format!("::{norm_qual}");
    if let Some(prefix) = norm_q.strip_suffix(&qual_suffix) {
        let last_prefix_seg = prefix.rsplit("::").next().unwrap_or(prefix);
        let file_stem = Path::new(&sym.file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let pkg_tail = sym
            .package_or_module
            .rsplit(['/', ':', '.'])
            .next()
            .unwrap_or("");
        if (!file_stem.is_empty() && last_prefix_seg == file_stem)
            || (!pkg_tail.is_empty() && last_prefix_seg == pkg_tail)
        {
            return true;
        }
    }
    false
}

fn has_graph_path_within_depth(
    outgoing: &[Vec<u32>],
    from_ids: &[u32],
    to_ids: &[u32],
    max_depth: usize,
) -> bool {
    // Starting at either end checks both directions without storing a reverse graph.
    for (start, end) in [(from_ids, to_ids), (to_ids, from_ids)] {
        let mut visited: HashSet<_> = start.iter().copied().collect();
        let mut queue: VecDeque<_> = visited.iter().map(|&id| (id, 0)).collect();
        while let Some((curr, dist)) = queue.pop_front() {
            if end.contains(&curr) {
                return true;
            }
            if dist < max_depth {
                for &next in &outgoing[curr as usize] {
                    if visited.insert(next) {
                        queue.push_back((next, dist + 1));
                    }
                }
            }
        }
    }
    false
}

fn is_plausible_repo_path(raw: &str, require_known_ext: bool) -> bool {
    let s = raw.trim();
    if s.is_empty()
        || s.contains("://")
        || s.starts_with("http:")
        || s.starts_with("https:")
        || s.starts_with("ws:")
        || s.starts_with("wss:")
        || s.contains("..")
    {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let known_bare = matches!(base, "dockerfile" | "makefile" | "justfile");
    const KNOWN_EXTS: &[&str] = &[
        ".rs",
        ".go",
        ".ts",
        ".tsx",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        ".svelte",
        ".py",
        ".sh",
        ".bash",
        ".md",
        ".markdown",
        ".json",
        ".toml",
        ".yml",
        ".yaml",
        ".sql",
        ".proto",
        ".c",
        ".h",
        ".cc",
        ".cpp",
        ".hpp",
        ".java",
        ".kt",
        ".rb",
        ".php",
        ".css",
        ".scss",
        ".html",
    ];
    let has_known_ext = KNOWN_EXTS.iter().any(|ext| lower.ends_with(ext));
    if require_known_ext {
        return has_known_ext || known_bare;
    }
    if known_bare || has_known_ext {
        return true;
    }
    s.contains('/') && base.contains('.')
}

fn is_valid_symbol_token(raw: &str) -> bool {
    let s = raw.trim().trim_end_matches("()");
    if s.is_empty() || s.len() > 160 {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    const STOPWORDS: &[&str] = &[
        "at",
        "in",
        "on",
        "to",
        "by",
        "of",
        "or",
        "and",
        "the",
        "from",
        "via",
        "into",
        "with",
        "when",
        "where",
        "then",
        "see",
        "line",
        "lines",
        "file",
        "call",
        "calls",
        "caller",
        "callee",
        "hop",
        "step",
        "entry",
        "entry_point",
        "call_path",
        "failing_state",
        "state",
        "path",
        "head",
        "base",
        "error",
        "panic",
        "race",
        "bug",
    ];
    if STOPWORDS.contains(&lower.as_str()) {
        return false;
    }
    let mut chars = s.chars().peekable();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    while let Some(c) = chars.next() {
        if c.is_ascii_alphanumeric() || c == '_' {
            continue;
        }
        if c == ':' && chars.peek() == Some(&':') {
            chars.next();
            if chars
                .peek()
                .is_none_or(|nc| !(nc.is_ascii_alphabetic() || *nc == '_'))
            {
                return false;
            }
            continue;
        }
        if c == '.' {
            if chars
                .peek()
                .is_none_or(|nc| !(nc.is_ascii_alphabetic() || *nc == '_'))
            {
                return false;
            }
            continue;
        }
        return false;
    }
    true
}

fn git_blob_line_count(repo: &Path, git_ref: &str, rel_path: &str) -> Option<usize> {
    let out = git::local_command(repo)
        .args(["cat-file", "-p", &format!("{git_ref}:{rel_path}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let count = text.lines().count();
    if count > 0 { Some(count) } else { None }
}

fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'[' | b']' | b'@')
}

fn strip_unmatched_leading_brackets(mut start: usize, end: usize, evidence: &str) -> (usize, &str) {
    let bytes = evidence.as_bytes();
    while start < end && bytes[start] == b'[' {
        let rest = &evidence[start..end];
        let opens = rest.bytes().filter(|&b| b == b'[').count();
        let closes = rest.bytes().filter(|&b| b == b']').count();
        if opens > closes {
            start += 1;
        } else {
            break;
        }
    }
    (start, &evidence[start..end])
}

fn git_span_tokens(
    repo: &Path,
    git_ref: &str,
    rel_path: &str,
    start_line: usize,
    end_line: usize,
) -> Option<HashSet<String>> {
    let out = git::local_command(repo)
        .args(["cat-file", "-p", &format!("{git_ref}:{rel_path}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lo = start_line.saturating_sub(1);
    let hi = end_line.max(start_line);
    let mut tokens = HashSet::new();
    for line in text.lines().skip(lo).take(hi.saturating_sub(lo)) {
        for tok in line
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            tokens.insert(tok.to_string());
        }
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

fn token_jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

fn is_single_quoted_path_candidate(candidate: &str) -> bool {
    !candidate.contains('\n')
        && !candidate.contains(':')
        && !candidate.contains("->")
        && !candidate.contains("=>")
        && !candidate.contains('→')
        && is_plausible_repo_path(candidate, false)
}

fn scan_path_before_colon(evidence: &str, colon_idx: usize) -> (usize, &str) {
    let bytes = evidence.as_bytes();
    // Case A: `path with spaces`:line or "path with spaces":line
    if colon_idx > 0 && matches!(bytes[colon_idx - 1], b'`' | b'"' | b'\'') {
        let delim = bytes[colon_idx - 1];
        if let Some(open_idx) = evidence[..colon_idx - 1].rfind(delim as char) {
            let candidate = &evidence[open_idx + 1..colon_idx - 1];
            if is_single_quoted_path_candidate(candidate) {
                return (open_idx + 1, candidate);
            }
        }
    }

    // Case B: `path with spaces:line` (colon inside backticks or quotes)
    if let Some((open_idx, delim)) = find_enclosing_quote_start(evidence, colon_idx)
        && evidence[colon_idx + 1..]
            .find(delim as char)
            .is_some_and(|rel| {
                let after_colon = &evidence[colon_idx + 1..colon_idx + 1 + rel];
                after_colon
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'L' | b'-'))
            })
    {
        let candidate = &evidence[open_idx + 1..colon_idx];
        if is_single_quoted_path_candidate(candidate) {
            return (open_idx + 1, candidate);
        }
    }

    // Case C: unquoted path token
    let mut path_end = colon_idx;
    if path_end > 0 && matches!(bytes[path_end - 1], b'`' | b'"' | b'\'') {
        path_end -= 1;
    }
    let mut path_start = path_end;
    while path_start > 0 && is_path_byte(bytes[path_start - 1]) {
        path_start -= 1;
    }
    strip_unmatched_leading_brackets(path_start, path_end, evidence)
}

fn find_enclosing_quote_start(evidence: &str, pos: usize) -> Option<(usize, u8)> {
    let prefix = &evidence[..pos];
    for delim in *b"`\"" {
        let mut count = 0usize;
        let mut last = None;
        for (idx, b) in prefix.bytes().enumerate() {
            if b == delim {
                count += 1;
                last = Some(idx);
            }
        }
        if count % 2 == 1
            && let Some(idx) = last
            && !prefix[idx..].contains('\n')
        {
            return Some((idx, delim));
        }
    }
    None
}

fn extract_trace_hops(evidence: &str, known_paths: &HashSet<String>) -> Vec<TraceHopCitation> {
    let bytes = evidence.as_bytes();
    let mut hops: Vec<TraceHopCitation> = Vec::new();
    let mut seen: HashSet<(String, Option<usize>, Option<String>)> = HashSet::new();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b':' {
            // Case 1: file::Symbol (double colon without line number)
            if i + 1 < bytes.len() && bytes[i + 1] == b':' {
                let mut start = i;
                while start > 0 && is_path_byte(bytes[start - 1]) {
                    start -= 1;
                }
                let (start, raw_path) = strip_unmatched_leading_brackets(start, i, evidence);
                if is_plausible_repo_path(raw_path, true) {
                    let sym_start = i + 2;
                    let mut sym_end = sym_start;
                    while sym_end < bytes.len()
                        && (bytes[sym_end].is_ascii_alphanumeric()
                            || matches!(bytes[sym_end], b'_' | b':' | b'.'))
                    {
                        sym_end += 1;
                    }
                    let mut end = sym_end;
                    if evidence[end..].starts_with("()") {
                        end += 2;
                    }
                    let sym_raw = evidence[sym_start..sym_end].trim_end_matches([':', '.']);
                    if is_valid_symbol_token(sym_raw) {
                        let norm = normalize_path(raw_path);
                        let sym = Some(sym_raw.to_string());
                        if !norm.is_empty() && seen.insert((norm.clone(), None, sym.clone())) {
                            hops.push(TraceHopCitation {
                                raw: evidence[start..end].to_string(),
                                file: norm,
                                line: None,
                                end_line: None,
                                symbol: sym,
                            });
                        }
                        i = end;
                        continue;
                    }
                }
                i += 2;
                continue;
            }

            // Case 2: file:line (or `file`:line or `file with spaces:line`)
            let (path_start, raw_path) = scan_path_before_colon(evidence, i);

            let mut num_start = i + 1;
            if num_start < bytes.len() && bytes[num_start] == b'L' {
                num_start += 1;
            }
            let mut num_end = num_start;
            while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
                num_end += 1;
            }
            if num_end > num_start
                && (is_plausible_repo_path(raw_path, false) || known_paths.contains(raw_path))
                && let Ok(line_num) = evidence[num_start..num_end].parse::<usize>()
            {
                // Parse optional -end_line range (e.g. file.rs:10-24)
                let mut after = num_end;
                let mut end_line: Option<usize> = None;
                if after < bytes.len() && bytes[after] == b'-' {
                    let mut range_end = after + 1;
                    if range_end < bytes.len() && bytes[range_end] == b'L' {
                        range_end += 1;
                    }
                    let d_start = range_end;
                    while range_end < bytes.len() && bytes[range_end].is_ascii_digit() {
                        range_end += 1;
                    }
                    if range_end > d_start {
                        end_line = evidence[d_start..range_end].parse::<usize>().ok();
                        after = range_end;
                    }
                }
                let mut raw_end = after;
                if raw_end < bytes.len() && matches!(bytes[raw_end], b'`' | b'"' | b'\'') {
                    raw_end += 1;
                }

                // Look for an explicit symbol citation right after or right before file:line
                let (symbol, final_end) = extract_adjacent_symbol(evidence, path_start, raw_end);
                let norm = normalize_path(raw_path);
                if !norm.is_empty() && seen.insert((norm.clone(), Some(line_num), symbol.clone())) {
                    hops.push(TraceHopCitation {
                        raw: evidence[path_start..final_end].trim().to_string(),
                        file: norm,
                        line: Some(line_num),
                        end_line,
                        symbol,
                    });
                }
                i = final_end.max(after);
                continue;
            }
        }
        i += 1;
    }
    hops
}

fn extract_adjacent_symbol(
    evidence: &str,
    path_start: usize,
    after_citation: usize,
) -> (Option<String>, usize) {
    let tail = &evidence[after_citation..];

    // Form A: file:line::Symbol
    if let Some(rest) = tail.strip_prefix("::") {
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.'))
            .count();
        let sym = rest[..len].trim_end_matches([':', '.']);
        if is_valid_symbol_token(sym) {
            let mut end = after_citation + 2 + len;
            if evidence[end..].starts_with("()") {
                end += 2;
            }
            return (Some(sym.to_string()), end);
        }
    }

    let ws_len = tail
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    let trimmed_tail = &tail[ws_len..];

    // Form B: file:line (Symbol) or file:line (`Symbol`)
    if let Some(after_open) = trimmed_tail.strip_prefix('(')
        && let Some(close_idx) = after_open.find(')')
    {
        let inner = after_open[..close_idx].trim().trim_matches('`').trim();
        let cleaned = inner.trim_end_matches("()");
        if is_valid_symbol_token(cleaned) {
            return (
                Some(cleaned.to_string()),
                after_citation + ws_len + 1 + close_idx + 1,
            );
        }
    }

    // Form C: file:line `Symbol`
    if let Some(after_tick) = trimmed_tail.strip_prefix('`')
        && let Some(close_idx) = after_tick.find('`')
    {
        let inner = after_tick[..close_idx].trim();
        let cleaned = inner.trim_end_matches("()");
        if is_valid_symbol_token(cleaned) {
            return (
                Some(cleaned.to_string()),
                after_citation + ws_len + 1 + close_idx + 1,
            );
        }
    }

    // Form D: file:line Symbol() (explicit parens after token)
    let tok_len = trimmed_tail
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.'))
        .count();
    if tok_len > 0 && trimmed_tail[tok_len..].starts_with("()") {
        let sym = trimmed_tail[..tok_len].trim_end_matches([':', '.']);
        if is_valid_symbol_token(sym) {
            return (Some(sym.to_string()), after_citation + ws_len + tok_len + 2);
        }
    }

    // Form E: Symbol (file:line) or `Symbol` (`file:line`) or Symbol [file:line]
    let prefix = evidence[..path_start].trim_end_matches(['`', '"', '\'']);
    let prefix_trimmed = prefix.trim_end();
    if let Some(before_delim) = prefix_trimmed
        .strip_suffix('(')
        .or_else(|| prefix_trimmed.strip_suffix('['))
    {
        let before_trim = before_delim.trim_end();
        let was_backticked = before_trim.ends_with('`');
        let before = before_trim.trim_end_matches('`');
        let tok_start = before
            .bytes()
            .rposition(|b| {
                !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'(' | b')'))
            })
            .map_or(0, |p| p + 1);
        let raw_tok = &before[tok_start..];
        if is_unambiguous_form_e_symbol(raw_tok, was_backticked) {
            let cand = raw_tok.trim_end_matches("()");
            return (Some(cand.to_string()), after_citation);
        }
    }

    (None, after_citation)
}

fn is_unambiguous_form_e_symbol(raw_tok: &str, was_backticked: bool) -> bool {
    let has_parens = raw_tok.ends_with("()");
    let cand = raw_tok.trim_end_matches("()");
    if !is_valid_symbol_token(cand) {
        return false;
    }
    if was_backticked || has_parens {
        return true;
    }
    cand.contains("::")
        || cand.contains('.')
        || cand.contains('_')
        || cand.bytes().skip(1).any(|b| b.is_ascii_uppercase())
}

fn resolve_hop_file_path(
    hop_file: &str,
    focus_paths: &HashSet<String>,
    known_paths: &HashSet<String>,
    extracts_by_file: &HashMap<String, TraceFile>,
    syms_by_file: &HashMap<&str, Vec<u32>>,
) -> Option<String> {
    if known_paths.contains(hop_file)
        || extracts_by_file.contains_key(hop_file)
        || syms_by_file.contains_key(hop_file)
    {
        return Some(hop_file.to_string());
    }
    if hop_file.contains('/') {
        return None;
    }
    let suffix = format!("/{hop_file}");
    // Prefer unambiguous match among changed (focus) files first, then fall back to all known paths
    let mut focus_matches = focus_paths
        .iter()
        .filter(|p| (*p == hop_file || p.ends_with(&suffix)) && known_paths.contains(*p));
    if let Some(first) = focus_matches.next()
        && focus_matches.next().is_none()
    {
        return Some(first.clone());
    }
    let mut known_matches = known_paths
        .iter()
        .filter(|p| *p == hop_file || p.ends_with(&suffix));
    if let Some(first) = known_matches.next()
        && known_matches.next().is_none()
    {
        return Some(first.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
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

        fn diff_scope(&self, base: &str, head: &str) -> KagamiDiffScope {
            let files = git::changed_files(self.path(), base, head).unwrap();
            let diffs = git::diff_by_file(self.path(), base, head).unwrap();
            KagamiDiffScope::from_changed_files(&files, &HashSet::new(), &diffs)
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
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );
        assert!(
            !repo.path().join(".kagami").exists(),
            "in-memory indexing must not create .kagami/ inside repo"
        );

        let dead = preflight.dead.expect("expected dead report");
        let dead_names: Vec<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
            .collect();
        assert!(
            dead_names.contains(&"head_only_dead"),
            "dead={dead_names:?}"
        );
        assert!(
            !dead_names.contains(&"dirty_worktree_only"),
            "dead={dead_names:?}"
        );
        assert!(!dead_names.contains(&"base_only_fn"), "dead={dead_names:?}");

        // head_sha blast-radius sees head_only_dead, not base_only_fn or dirty_worktree_only
        let head_br = index.blast_radius(&BlastQuery::new(
            "src/lib.rs",
            Some("head_only_dead".to_string()),
        ));
        assert!(head_br.is_ok(), "head blast-radius failed: {head_br:?}");
        assert!(
            index
                .blast_radius(&BlastQuery::new(
                    "src/lib.rs",
                    Some("base_only_fn".to_string())
                ))
                .is_err()
        );
        assert!(
            index
                .blast_radius(&BlastQuery::new(
                    "src/lib.rs",
                    Some("dirty_worktree_only".to_string())
                ))
                .is_err()
        );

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
        repo.write("other/lib.php", "<?php\nfunction unusedPhp() {}\n");
        repo.write("other/lib.swift", "func unusedSwift() {}\n");
        let head_sha = repo.commit_all("init");

        // Invoke from a subdirectory (src/) while passing repo-root-relative focus paths
        let subdir = repo.path().join("src");
        let focus = [
            "src/helper.rs",
            "other/pkg.ts",
            "other/lib.php",
            "other/lib.swift",
        ]
        .map(String::from);
        let (index, preflight) = KagamiIndex::build(
            subdir,
            head_sha.clone(),
            head_sha,
            &KagamiDiffScope::from_paths(&focus),
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );

        let dead = preflight.dead.expect("expected dead report");
        let dead_names: Vec<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
            .collect();
        assert!(
            dead_names.contains(&"dead_in_helper"),
            "dead={dead_names:?}"
        );
        for name in ["otherSiblingDead", "unusedPhp", "unusedSwift"] {
            assert!(dead_names.contains(&name), "dead={dead_names:?}");
        }
        assert!(
            !dead_names.contains(&"used_from_main"),
            "dead={dead_names:?}"
        );

        let br = index
            .blast_radius(&BlastQuery::new(
                "src/helper.rs",
                Some("used_from_main".to_string()),
            ))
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

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (_index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );

        let pairs = preflight.similar.expect("expected similar output").pairs;
        assert!(
            pairs.iter().any(|p| {
                let fa = &p.file_a;
                let fb = &p.file_b;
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
            repo.write(&rel, &format!("fn dead_fn_{i:02}() -> usize {{ {i} }}\n"));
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
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );

        let dead = preflight.dead.expect("expected dead report");
        let files: HashSet<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.file.as_str())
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
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );
        let dead = preflight.dead.expect("expected dead report");
        let names: Vec<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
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
        std::fs::remove_file(repo.path().join("sub/.ignore"))
            .expect("remove working tree sub/.ignore");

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
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );
        let dead = preflight.dead.expect("expected dead report");
        let names: Vec<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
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
        assert!(timed_out_index.head_error().unwrap().contains("timed out"));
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
                            .blast_radius(&BlastQuery::new(
                                "src/helper.rs",
                                Some("new_api".to_string()),
                            ))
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
    fn differential_dead_keeps_the_baseline_for_an_edited_move() {
        let repo = TempGitRepo::new("diff-dead-move");
        repo.git(&["config", "diff.renames", "false"]);
        let old = "fn already_unused() -> usize { 100 }\nfn also_unused() -> usize { 200 }\n";
        repo.write("before.rs", old);
        let base = repo.commit_all("base");
        repo.git(&["rm", "before.rs"]);
        repo.write("after.rs", &format!("{old}fn newly_unused() {{}}\n"));
        let head = repo.commit_all("move and edit");

        let scope = repo.diff_scope(&base, &head);
        let (_, result) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head,
            base,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(
            result.diagnostic.status, "ok",
            "{}",
            result.diagnostic.message
        );
        let dead = result.dead.expect("new dead symbol");
        let symbols = dead.report.symbols;
        assert_eq!(symbols.len(), 1, "{symbols:?}");
        assert_eq!(symbols[0].symbol, "newly_unused");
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
        assert_eq!(
            pf_resolved.diagnostic.status, "ok",
            "{}",
            pf_resolved.diagnostic.message
        );
        let dead = pf_resolved.dead.expect("expected dead report");
        let names: HashSet<&str> = dead
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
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
        let names_h: HashSet<&str> = dead_h
            .report
            .symbols
            .iter()
            .map(|s| s.symbol.as_str())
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

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (_idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(
            preflight.diagnostic.status, "ok",
            "{}",
            preflight.diagnostic.message
        );
        let doc_diags = preflight
            .doc_diagnostics
            .expect("expected deterministic doc diagnostics");
        let items = doc_diags.report.symbols;

        let has_diag = |file: &str, reason: &str, substr: &str| {
            items.iter().any(|item| {
                item.file == file && item.reason == reason && item.symbol.contains(substr)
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
        let base_sha = repo.commit_all("base");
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

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (_idx_default, pf_default) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            base_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf_default.diagnostic.status, "ok");
        let default_pairs = pf_default.similar.expect("expected similar output").pairs;
        assert!(
            default_pairs
                .iter()
                .all(|p| { !is_markdown_path(&p.file_a) && !is_markdown_path(&p.file_b) }),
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
            base_sha.clone(),
            &scope,
            cross_opts,
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let cross_pairs = pf_cross
            .similar
            .expect("expected cross-lang similar output")
            .pairs;
        assert!(
            cross_pairs.iter().any(|p| {
                let fa = &p.file_a;
                let fb = &p.file_b;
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
            plain_dead
                .report
                .symbols
                .iter()
                .any(|s| s.symbol == "dynamic_entry"),
            "without SCIP, dynamic_entry should appear dead"
        );
        let plain_br = idx_plain
            .blast_radius(&BlastQuery::new(
                "src/plugin.rs",
                Some("dynamic_entry".to_string()),
            ))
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
        std::fs::write(
            &scip_path,
            serde_json::to_string_pretty(&scip_json).unwrap(),
        )
        .unwrap();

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
        assert_eq!(
            pf_scip.diagnostic.status, "ok",
            "{}",
            pf_scip.diagnostic.message
        );
        assert!(
            pf_scip.diagnostic.message.contains("scip=1 edges"),
            "msg={}",
            pf_scip.diagnostic.message
        );
        let scip_dead = pf_scip.dead.expect("expected scip dead report");
        assert_eq!(
            scip_dead.report.total_dead, 0,
            "SCIP caller edge must keep dynamic_entry alive; dead={scip_dead:?}"
        );
        let scip_br = idx_scip
            .blast_radius(&BlastQuery::new(
                "src/plugin.rs",
                Some("dynamic_entry".to_string()),
            ))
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
                .blast_radius(&BlastQuery::new(
                    "src/plugin.rs",
                    Some("dynamic_entry".to_string())
                ))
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
                pf_esc
                    .diagnostic
                    .message
                    .contains("escapes repository root"),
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
            scip_files: vec!["target/a.scip".to_string(), "target/a.scip/".to_string()],
            min_confidence: Confidence::Exact,
            cross_lang_similar: true,
            min_similarity: 0.92,
            ..Default::default()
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
        repo.write(
            "src/parser.rs",
            "mod old {\n    fn parse() -> i32 { 1 }\n}\n",
        );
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
        let syms = dead.report.symbols;
        assert_eq!(syms.len(), 1, "expected only new::parse; syms={syms:?}");
        assert_eq!(syms[0].symbol, "parse");
        assert_eq!(syms[0].span.start_line, 7);

        // 2. Deleting only README.md newly orphans docs/guide.md
        let del_repo = TempGitRepo::new("delete-md-root");
        del_repo.write("README.md", "# Root\n\nSee [Guide](docs/guide.md).\n");
        del_repo.write("docs/guide.md", "# Guide\n\nContent.\n");
        let del_base = del_repo.commit_all("base");
        std::fs::remove_file(del_repo.path().join("README.md")).unwrap();
        let del_head = del_repo.commit_all("delete readme");
        let del_scope = del_repo.diff_scope(&del_base, &del_head);
        let (_idx2, pf2) = KagamiIndex::build(
            del_repo.path().to_path_buf(),
            del_head,
            del_base,
            &del_scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let del_docs = pf2
            .doc_diagnostics
            .expect("expected orphaned guide diagnostic");
        assert!(
            del_docs
                .report
                .symbols
                .iter()
                .any(|s| s.file == "docs/guide.md" && s.reason == "unreferenced"),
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
        let dir_scope = dir_repo.diff_scope(&dir_base, &dir_head);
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
        let dir_items = dir_docs.report.symbols;
        assert!(
            dir_items.iter().any(|s| {
                s.file == "README.md"
                    && s.reason == "broken_anchor"
                    && s.symbol.contains("api.rs::run")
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
        let dup_scope = dup_repo.diff_scope(&dup_base, &dup_head);
        let (_idx4, pf4) = KagamiIndex::build(
            dup_repo.path().to_path_buf(),
            dup_head,
            dup_base,
            &dup_scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let dup_docs = pf4
            .doc_diagnostics
            .expect("expected duplicate broken link diagnostic");
        let dup_items = dup_docs.report.symbols;
        let dup_broken_count = dup_items
            .iter()
            .filter(|s| {
                s.file == "README.md" && s.reason == "broken_link" && s.symbol == "docs/missing.md"
            })
            .count();
        assert_eq!(
            dup_broken_count, 1,
            "expected 1 newly added duplicate broken link (2 head - 1 base); items={dup_items:?}"
        );
    }

    #[test]
    fn test_changed_symbol_boundaries_maps_hunks_callers_and_cross_lang_env_bridges() {
        let repo = TempGitRepo::new("changed-boundaries");
        for path in [
            "src/client.generated.rs",
            "src/legacy.rs",
            "tests/caller.rs",
        ] {
            repo.write(
                path,
                "mod api;\nfn call() { let decoy = api::modified_handler(); }\n",
            );
        }
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"bounddemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod api;\nfn main() {\n    let _ = api::modified_handler();\n}\n",
        );
        repo.write(
            "scripts/deploy.sh",
            "#!/usr/bin/env bash\nexport KANTEI_BRIDGE_URL=http://127.0.0.1:8080\n",
        );
        repo.write(
            "src/api.rs",
            concat!(
                "pub fn modified_handler() -> String {\n",
                "    let url = std::env::var(\"KANTEI_BRIDGE_URL\").unwrap_or_default();\n",
                "    format!(\"{url}/v1\")\n",
                "}\n\n",
                "// separator 1\n// separator 2\n// separator 3\n// separator 4\n\n",
                "pub fn untouched_helper() -> usize {\n",
                "    modified_handler().len()\n",
                "}\n",
            ),
        );
        let base_sha = repo.commit_all("base");

        // Modify ONLY modified_handler in src/api.rs; leave untouched_helper completely unchanged.
        repo.write(
            "src/api.rs",
            concat!(
                "pub fn modified_handler() -> String {\n",
                "    let url = std::env::var(\"KANTEI_BRIDGE_URL\").unwrap_or_default();\n",
                "    format!(\"{url}/v2\")\n",
                "}\n\n",
                "// separator 1\n// separator 2\n// separator 3\n// separator 4\n\n",
                "pub fn untouched_helper() -> usize {\n",
                "    modified_handler().len()\n",
                "}\n",
            ),
        );
        let head_sha = repo.commit_all("head");

        let mut scope = repo.diff_scope(&base_sha, &head_sha);
        scope.review_excludes = Some(vec!["src/legacy.rs".into()]);
        let (_idx, pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        assert_eq!(pf.diagnostic.status, "ok", "diag={:?}", pf.diagnostic);
        let summary = pf
            .boundaries
            .expect("expected precomputed changed_symbol_boundaries");
        assert_eq!(summary.total_changed_symbols, 1);
        assert_eq!(summary.symbols.len(), 1);
        let entry = &summary.symbols[0];
        assert_eq!(entry.file, "src/api.rs");
        assert_eq!(entry.symbol, "modified_handler");
        let api = std::fs::read(repo.path().join("src/api.rs")).unwrap();
        let graph =
            CodeGraph::build_from_sources(&[("src/api.rs", api)], &Default::default()).unwrap();
        assert!(
            KagamiIndex::changed_symbol_boundaries(&graph, &scope, &[], Duration::ZERO).is_none()
        );
        assert!(entry.direct_callers >= 1, "entry={entry:?}");
        assert!(
            entry
                .external_caller_files
                .iter()
                .any(|f| f == "src/main.rs"),
            "expected src/main.rs in external_caller_files; entry={entry:?}"
        );
        assert!(
            entry.bridges.iter().any(|b| {
                b.file == "scripts/deploy.sh"
                    && b.via_bridge
                        .as_deref()
                        .is_some_and(|v| v.contains("KANTEI_BRIDGE_URL"))
            }),
            "expected EnvKey cross-language bridge to scripts/deploy.sh; entry={entry:?}"
        );
        assert_eq!(summary.symbols_with_bridges, 1);
        assert!(
            !summary
                .symbols
                .iter()
                .any(|s| s.symbol == "untouched_helper"),
            "untouched_helper must not appear in changed boundaries"
        );

        let xbound_text = summary
            .format_boundary_summary(4096, None)
            .expect("expected compact xbound summary");
        assert!(xbound_text.contains("modified_handler"));
        assert!(xbound_text.contains("src/main.rs:3"));
        assert!(xbound_text.contains("modified_handler().len()"));
        assert!(!xbound_text.contains("decoy"));
        let packet = serde_json::to_string(&summary).unwrap();
        assert!(!packet.contains("modified_handler()"));
        assert!(xbound_text.contains("KANTEI_BRIDGE_URL"));
    }

    #[test]
    fn changed_boundaries_keep_both_sides_of_file_includes() {
        let repo = TempGitRepo::new("include-boundaries");
        repo.write(
            "src/embed.rs",
            "pub fn script() -> String { String::new() }\n",
        );
        repo.write(
            "src/helper.js",
            "export function label() { return 'old'; }\n",
        );
        repo.write(
            "tests/caller.rs",
            "fn sample() { let _ = include_str!(\"../src/helper.js\"); }\n",
        );
        let base = repo.commit_all("base");
        repo.write(
            "src/embed.rs",
            concat!(
                "pub fn script() -> String {\n",
                "    let js = include_str!(\"helper.js\");\n",
                "    format!(\"{js}{}\", include_str!(\"helper.js\"))\n",
                "}\n",
            ),
        );
        repo.write(
            "src/helper.js",
            "export function label() { return 'new'; }\n",
        );
        let head = repo.commit_all("head");
        let scope = repo.diff_scope(&base, &head);
        let (_, result) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head,
            base,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let map = result.boundaries.unwrap();
        let owner = map.symbols.iter().find(|s| s.symbol == "script").unwrap();
        let helper = map.symbols.iter().find(|s| s.symbol == "label").unwrap();
        assert_eq!(helper.external_caller_files, ["src/embed.rs"]);
        assert_eq!(owner.external_callee_files, ["src/helper.js"]);
        for (entry, direction) in [(owner, "callee"), (helper, "caller")] {
            let bridges: Vec<_> = entry
                .bridges
                .iter()
                .filter(|b| b.via_bridge.as_deref() == Some("FileRef:src/helper.js"))
                .collect();
            assert_eq!(bridges.len(), 1);
            assert_eq!(bridges[0].direction, direction);
            assert!(bridges[0].cross_lang);
        }
    }

    #[test]
    fn test_classify_target_symbol_newness_distinguishes_new_and_existing_symbols_in_same_file() {
        let repo = TempGitRepo::new("target-newness");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"newdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/lib.rs",
            "pub fn existing_fn(x: i32) -> i32 {\n    x + 1\n}\n",
        );
        let base_sha = repo.commit_all("base");

        repo.write(
            "src/lib.rs",
            concat!(
                "pub fn existing_fn(x: i32) -> i32 {\n",
                "    x + 2\n",
                "}\n\n",
                "pub fn brand_new_endpoint(x: i32) -> i32 {\n",
                "    x * 3\n",
                "}\n",
            ),
        );
        let head_sha = repo.commit_all("head");

        let scope = KagamiDiffScope::from_paths(&["src/lib.rs".to_string()]);
        let (idx, _pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        assert_eq!(
            idx.classify_target_symbol_newness("src/lib.rs", [5, 7], None),
            TargetSymbolNewness::NewInHead {
                symbols: vec!["brand_new_endpoint".to_string()],
            }
        );
        assert_eq!(
            idx.classify_target_symbol_newness("src/lib.rs", [1, 3], None),
            TargetSymbolNewness::ExistedOnBase {
                symbols: vec!["existing_fn".to_string()],
            }
        );
    }

    #[test]
    fn test_corroborate_reachability_trace_accepts_real_hops_and_rejects_hallucinated_hops() {
        let repo = TempGitRepo::new("trace-corroboration");
        repo.write("go.mod", "module demo\n\ngo 1.22\ngo 1.23\n");
        repo.write("Jenkinsfile", "pipeline {}\n");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"tracedemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/main.rs",
            "mod auth;\nmod db;\nfn main() {\n    let _ = auth::verify_token();\n}\n",
        );
        repo.write(
            "src/auth.rs",
            "pub fn verify_token() -> bool {\n    crate::db::check_session()\n}\n",
        );
        repo.write(
            "src/db.rs",
            "pub fn check_session() -> bool {\n    true\n}\n",
        );
        repo.write(".github/workflows/ci.yml", "name: CI\non: [push]\n");
        let head_sha = repo.commit_all("head");

        let scope = KagamiDiffScope::from_paths(&["src/auth.rs".to_string()]);
        let (idx, _pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha.clone(),
            head_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        let config =
            idx.corroborate_reachability_trace("go.mod:3 conflicts with go.mod:4", "go.mod");
        assert!(config.valid && config.hops_checked == 2, "{config:?}");
        assert!(
            !idx.corroborate_reachability_trace("go.mod:42", "go.mod")
                .valid
        );
        let ci = idx.corroborate_reachability_trace("Jenkinsfile:1", "Jenkinsfile");
        assert!(ci.valid && ci.hops_checked == 1, "{ci:?}");

        // 1. Valid multi-hop trace with real files, module-qualified symbol, and real symbols
        let ok = idx.corroborate_reachability_trace(
            "src/main.rs:3 (main) -> src/auth.rs:1-3 (crate::auth::verify_token) -> src/db.rs:1 (check_session) -> failing_state: session accepted",
            "src/auth.rs",
        );
        assert!(ok.valid, "expected valid trace; got {ok:?}");
        assert_eq!(ok.hops_checked, 3);
        assert_eq!(ok.symbols_corroborated, 3);
        assert!(
            ok.graph_links_confirmed >= 1,
            "expected confirmed graph links; got {ok:?}"
        );

        // 2. Hallucinated symbol inside an existing file must be rejected
        let bad_sym = idx.corroborate_reachability_trace(
            "src/main.rs:3 (main) -> src/auth.rs:1 (ghost_validator)",
            "src/auth.rs",
        );
        assert!(!bad_sym.valid, "hallucinated symbol must fail");
        assert!(
            bad_sym
                .rejection_reason
                .as_deref()
                .is_some_and(|r| r.contains("ghost_validator") && r.contains("src/auth.rs")),
            "got {bad_sym:?}"
        );

        // 3. Hallucinated file must be rejected
        let bad_file = idx.corroborate_reachability_trace(
            "src/main.rs:3 (main) -> src/nonexistent.rs:10 (verify_token)",
            "src/auth.rs",
        );
        assert!(!bad_file.valid, "hallucinated file must fail");
        assert!(
            bad_file
                .rejection_reason
                .as_deref()
                .is_some_and(|r| r.contains("src/nonexistent.rs")),
            "got {bad_file:?}"
        );

        // 4. Out-of-range line number must be rejected
        let bad_line =
            idx.corroborate_reachability_trace("src/auth.rs:999 (verify_token)", "src/auth.rs");
        assert!(!bad_line.valid, "out-of-range line must fail");
        assert!(
            bad_line
                .rejection_reason
                .as_deref()
                .is_some_and(|r| r.contains("out-of-range line")),
            "got {bad_line:?}"
        );

        // 5. Non-kagami CI workflow file + parenthesized English prose must NOT false-reject
        let ci_ok = idx.corroborate_reachability_trace(
            ".github/workflows/ci.yml:1 (missing permissions block) -> workflow runs with write-all",
            ".github/workflows/ci.yml",
        );
        assert!(
            ci_ok.valid,
            "valid non-kagami CI hop must not false-reject; got {ci_ok:?}"
        );

        // 6. Multi-byte UTF-8 punctuation/arrows immediately after symbol citations must never panic
        let unicode_ok = idx.corroborate_reachability_trace(
            "src/main.rs::main→src/auth.rs::verify_token—src/db.rs:1 (check_session)",
            "src/auth.rs",
        );
        assert!(
            unicode_ok.valid,
            "unicode arrow after symbol must succeed; got {unicode_ok:?}"
        );
        assert_eq!(unicode_ok.hops_checked, 3);
        assert_eq!(unicode_ok.symbols_corroborated, 3);

        // 7. Out-of-range line in unindexed workflow file must be rejected
        let ci_bad_line = idx.corroborate_reachability_trace(
            ".github/workflows/ci.yml:99 (missing permissions)",
            ".github/workflows/ci.yml",
        );
        assert!(!ci_bad_line.valid, "out-of-range workflow line must fail");
    }

    #[test]
    fn test_review_hardening_moved_symbols_sql_comments_line_binding_and_path_delimiters() {
        // 1. Deleted SQL comment (`-- note` => `--- note` in diff) must not cut off hunk parsing
        let sql_diff = concat!(
            "diff --git a/src/query.rs b/src/query.rs\n",
            "--- a/src/query.rs\n",
            "+++ b/src/query.rs\n",
            "@@ -1,5 +1,5 @@\n",
            " const Q: &str = \"\n",
            "--- old sql comment\n",
            " SELECT 1\n",
            "-FROM old_tbl\n",
            "+FROM new_tbl\n",
            " \";\n",
        );
        let parsed = parse_changed_file_lines(sql_diff);
        assert!(
            parsed.added_lines.contains(&3),
            "hunk lines after deleted `-- ` comment must still be parsed; got {parsed:?}"
        );

        // 2. Truncated boundary summary emits an explicit truncation notice in xbound summary
        let trunc_summary = ChangedBoundarySummary {
            total_changed_symbols: 50,
            symbols_with_external_callers: 1,
            symbols_with_bridges: 0,
            symbols: vec![ChangedSymbolBoundary {
                file: "src/a.rs".to_string(),
                symbol: "foo".to_string(),
                kind: "function".to_string(),
                lang: "rust".to_string(),
                lines: [1, 5],
                direct_callers: 1,
                direct_callees: 0,
                external_caller_files: vec!["src/b.rs".to_string()],
                caller_examples: Vec::new(),
                external_callee_files: Vec::new(),
                bridges: Vec::new(),
            }],
            truncated: true,
        };
        let xbound_trunc = trunc_summary.format_boundary_summary(4096, None).unwrap();
        assert!(xbound_trunc.contains("truncated"), "xbound={xbound_trunc}");
        assert!(
            xbound_trunc.contains("preflight boundary map was capped"),
            "xbound={xbound_trunc}"
        );

        // 3. Moved symbol between existing files must return Unknown (not NewInHead)
        let repo = TempGitRepo::new("moved-and-trace-hardening");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"movedemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/legacy.rs",
            concat!(
                "pub fn parse_count(s: &str) -> usize {\n",
                "    let trimmed = s.trim();\n",
                "    trimmed.len()\n",
                "}\n\n",
                "pub fn parse(xml_doc: &str) -> bool {\n",
                "    xml_doc.starts_with(\"<xml\") && xml_doc.ends_with(\"</xml>\")\n",
                "}\n",
            ),
        );
        repo.write(
            "src/wire.rs",
            "pub fn dispatch_wire(x: usize) -> usize {\n    x + 1\n}\n",
        );
        repo.write(
            "src/parser.rs",
            concat!(
                "use crate::wire::dispatch_wire as send_request;\n\n",
                "pub fn dispatch() -> usize {\n",
                "    let a = 1;\n",
                "    let b = a + 1;\n",
                "    let c = b + 1;\n",
                "    let d = c + 1;\n",
                "    send_request(d)\n",
                "}\n\n",
                "// gap 1\n// gap 2\n// gap 3\n\n",
                "pub fn finish() -> usize {\n",
                "    2\n",
                "}\n",
            ),
        );
        repo.write(
            "src/main.rs",
            "mod legacy;\nmod parser;\nmod wire;\nfn main() { let _ = parser::dispatch(); }\n",
        );
        repo.write(
            "src/ui views/view.ts",
            "export function render() {\n  return 1;\n}\n",
        );
        let base_sha = repo.commit_all("base");

        // Move parse_count from src/legacy.rs into existing src/parser.rs;
        // remove unrelated xml `parse` from src/legacy.rs and add unrelated json `parse` to src/parser.rs.
        repo.write(
            "src/legacy.rs",
            "pub fn remaining_legacy() -> usize { 0 }\n",
        );
        repo.write(
            "src/parser.rs",
            concat!(
                "use crate::wire::dispatch_wire as send_request;\n\n",
                "pub fn dispatch() -> usize {\n",
                "    let a = 1;\n",
                "    let b = a + 1;\n",
                "    let c = b + 1;\n",
                "    let d = c + 1;\n",
                "    send_request(d)\n",
                "}\n\n",
                "// gap 1\n// gap 2\n// gap 3\n\n",
                "pub fn finish() -> usize {\n",
                "    2\n",
                "}\n\n",
                "pub fn parse_count(s: &str) -> usize {\n",
                "    let trimmed = s.trim();\n",
                "    trimmed.len()\n",
                "}\n\n",
                "pub fn parse(json_bytes: &[u8]) -> Option<u64> {\n",
                "    json_bytes.first().map(|byte| (*byte as u64) * 10)\n",
                "}\n",
            ),
        );
        let head_sha = repo.commit_all("head");

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (idx, _pf) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        // Genuine cross-file moved function parse_count must NOT be treated as NewInHead
        assert_eq!(
            idx.classify_target_symbol_newness("src/parser.rs", [19, 22], None),
            TargetSymbolNewness::Unknown
        );

        // Unrelated deletion (`legacy::parse`) + independent addition (`parser::parse`) MUST stay NewInHead
        assert_eq!(
            idx.classify_target_symbol_newness("src/parser.rs", [24, 26], None),
            TargetSymbolNewness::NewInHead {
                symbols: vec!["parse".to_string()],
            }
        );

        // Symbol cited at an unrelated line in the same file must be rejected
        let mismatched_line =
            idx.corroborate_reachability_trace("src/parser.rs:4 (finish)", "src/parser.rs");
        assert!(
            !mismatched_line.valid,
            "symbol at unrelated line must be rejected; got {mismatched_line:?}"
        );

        // Rust import alias call (`use crate::wire::dispatch_wire as send_request`) at call site MUST pass
        let alias_ok = idx.corroborate_reachability_trace(
            "src/parser.rs:8 (send_request) -> src/wire.rs:1 (dispatch_wire)",
            "src/parser.rs",
        );
        assert!(
            alias_ok.valid,
            "aliased call at call-site line must corroborate; got {alias_ok:?}"
        );

        // Same alias cited far from its actual call site inside the same caller MUST be rejected
        let alias_wrong_line =
            idx.corroborate_reachability_trace("src/parser.rs:3 (send_request)", "src/parser.rs");
        assert!(
            !alias_wrong_line.valid,
            "alias cited at wrong line in caller must be rejected; got {alias_wrong_line:?}"
        );

        // Bracketed `[file:line]`, backticked path with spaces, and quoted multi-hop call chain must all pass
        let delimited_ok = idx.corroborate_reachability_trace(
            "dispatch [src/parser.rs:3] -> `src/ui views/view.ts:1` (render)",
            "src/parser.rs",
        );
        assert!(
            delimited_ok.valid,
            "bracketed and quoted space paths must corroborate; got {delimited_ok:?}"
        );
        assert_eq!(delimited_ok.hops_checked, 2);
        assert_eq!(delimited_ok.symbols_corroborated, 2);

        let quoted_chain_ok = idx
            .corroborate_reachability_trace("`src/parser.rs:3 -> src/wire.rs:1`", "src/parser.rs");
        assert!(
            quoted_chain_ok.valid,
            "backticked multi-hop chain must tokenize each hop; got {quoted_chain_ok:?}"
        );
        assert_eq!(quoted_chain_ok.hops_checked, 2);
    }

    #[test]
    fn inline_go_dispatch_is_a_blast_caller_but_not_a_direct_liveness_edge() {
        let repo = TempGitRepo::new("inline-dispatch");
        repo.write("go.mod", "module example.org/app\n\ngo 1.22\n");
        // A private method meets the resolved-only threshold for unchanged files.
        repo.write(
            "worker.go",
            "package main\ntype Worker struct{}\nfunc (Worker) run() {}\n",
        );
        repo.write(
            "main.go",
            "package main\nfunc main() {\n    var x any = Worker{}\n    if w, ok := x.(interface{ run() }); ok { w.run() }\n}\n",
        );
        let base = repo.commit_all("dispatch");
        repo.write("main.go", "package main\nfunc main() { _ = Worker{} }\n");
        let head = repo.commit_all("remove dispatch");
        let scope = repo.diff_scope(&base, &head);
        let (index, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head,
            base,
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );

        let mut query = BlastQuery::new("worker.go", Some("Worker.run".into()));
        query.use_base = true;
        let blast = index.blast_radius(&query).unwrap();
        assert!(
            blast["impacts"].as_array().unwrap().iter().any(|impact| {
                impact["symbol"] == "main" && impact["edge_kind"] == "interface_call"
            }),
            "{blast}"
        );

        let report = preflight
            .unchanged_dead
            .into_report()
            .expect("orphaned method");
        let method = report
            .symbols
            .iter()
            .find(|s| s.dead.symbol == "Worker.run")
            .unwrap();
        assert!(
            method.former_callers_in_diff.iter().any(|caller| {
                caller.symbol == "main" && caller.via.as_deref() == Some("interface_impl")
            }),
            "{method:?}"
        );
    }

    #[test]
    fn test_unchanged_file_orphan_detection_with_causal_callers_and_deleted_file() {
        let repo = TempGitRepo::new("unchanged-orphan");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "src/helper.rs",
            "pub fn still_used() -> i32 { 1 }\n\
             pub fn used_by_mod() -> i32 { 2 }\n\
             pub fn used_by_deleted() -> i32 { 3 }\n\
             pub fn chain_mid() -> i32 { chain_leaf() }\n\
             fn chain_leaf() -> i32 { 4 }\n\
             fn preexisting_dead() -> i32 { 5 }\n",
        );
        repo.write(
            "src/doomed.rs",
            "use crate::helper;\npub fn run_doomed() -> i32 { helper::used_by_deleted() }\n",
        );
        repo.write(
            "src/main.rs",
            "mod helper;\nmod doomed;\nfn main() {\n    let _ = helper::still_used();\n    let _ = helper::used_by_mod();\n    let _ = helper::chain_mid();\n    let _ = doomed::run_doomed();\n}\n",
        );
        let base_sha = repo.commit_all("base");

        // Remove calls in main.rs and delete src/doomed.rs while leaving src/helper.rs untouched
        std::fs::remove_file(repo.path().join("src/doomed.rs")).expect("remove doomed.rs");
        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() {\n    let _ = helper::still_used();\n}\n",
        );
        let head_sha = repo.commit_all("remove callers and delete doomed.rs");

        let scope = repo.diff_scope(&base_sha, &head_sha);
        assert!(!scope.prod_deletion_paths.is_empty());

        let (_idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );

        // Changed-files dead must stay isolated to changed files only
        if let Some(dead) = preflight.dead.as_ref() {
            let dead_files: Vec<&str> = dead
                .report
                .symbols
                .iter()
                .map(|s| s.file.as_str())
                .collect();
            assert!(
                !dead_files.contains(&"src/helper.rs"),
                "changed-file dead must not include unchanged files: {dead_files:?}"
            );
        }

        let unchanged = preflight
            .unchanged_dead
            .into_report()
            .expect("unchanged_dead must surface newly orphaned helpers");
        let syms = unchanged.symbols;
        let by_name: HashMap<&str, &UnchangedDeadSymbol> =
            syms.iter().map(|s| (s.dead.symbol.as_str(), s)).collect();

        assert!(
            by_name.contains_key("used_by_mod"),
            "missing used_by_mod: {syms:?}"
        );
        assert!(
            by_name.contains_key("used_by_deleted"),
            "missing used_by_deleted: {syms:?}"
        );
        assert!(
            by_name.contains_key("chain_mid"),
            "missing chain_mid: {syms:?}"
        );
        assert!(
            by_name.contains_key("chain_leaf"),
            "missing chain_leaf: {syms:?}"
        );
        assert!(
            !by_name.contains_key("preexisting_dead"),
            "preexisting dead must be excluded"
        );
        assert!(
            !by_name.contains_key("still_used"),
            "live helper must be excluded"
        );

        let mod_callers = &by_name["used_by_mod"].former_callers_in_diff;
        assert!(
            mod_callers
                .iter()
                .any(|c| c.file == "src/main.rs" && c.symbol == "main"),
            "expected src/main.rs::main caller for used_by_mod, got {mod_callers:?}"
        );
        let del_callers = &by_name["used_by_deleted"].former_callers_in_diff;
        assert!(
            del_callers
                .iter()
                .any(|c| c.file == "src/doomed.rs" && c.symbol == "run_doomed"),
            "expected src/doomed.rs::run_doomed caller for used_by_deleted, got {del_callers:?}"
        );
        let leaf_callers = &by_name["chain_leaf"].former_callers_in_diff;
        assert!(
            leaf_callers.iter().any(|c| c.file == "src/main.rs"
                && c.via.as_deref().is_some_and(|v| v.contains("chain_mid"))),
            "expected chain_leaf to attribute src/main.rs via chain_mid, got {leaf_callers:?}"
        );
    }

    #[test]
    fn test_unchanged_file_orphan_guardrails_additive_config_drift_and_tight_budget() {
        let repo = TempGitRepo::new("unchanged-guardrails");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write("src/helper.rs", "pub fn h() -> i32 { 1 }\n");
        repo.write(
            "src/main.rs",
            "mod helper;\nfn main() { let _ = helper::h(); }\n",
        );
        let base_sha = repo.commit_all("base");

        // 1. Purely additive PR: no deletions -> unchanged_dead skipped and base OnceLock untouched
        repo.write("src/extra.rs", "pub fn added() -> i32 { 2 }\n");
        let add_sha = repo.commit_all("additive");
        let add_scope = repo.diff_scope(&base_sha, &add_sha);
        assert!(add_scope.prod_deletion_paths.is_empty());
        let (add_idx, add_preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            add_sha,
            base_sha.clone(),
            &add_scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        assert!(add_preflight.unchanged_dead.into_report().is_none());
        assert!(
            add_idx.inner.base.get().is_none(),
            "additive PR must not eagerly build base graph"
        );

        // 2. Config drift (.kagami.toml changed) + deletion -> unchanged_dead skipped
        repo.write(
            ".kagami.toml",
            "[dead]\nallowlist = \".deadcode-allowlist\"\n",
        );
        repo.write("src/main.rs", "mod helper;\nfn main() {}\n");
        let cfg_sha = repo.commit_all("config drift and delete call");
        let cfg_scope = repo.diff_scope(&base_sha, &cfg_sha);
        assert!(!cfg_scope.prod_deletion_paths.is_empty());
        let (_cfg_idx, cfg_preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            cfg_sha.clone(),
            base_sha.clone(),
            &cfg_scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        assert!(
            cfg_preflight.unchanged_dead.into_report().is_none(),
            "config drift (.kagami.toml) must suppress unchanged_dead pass"
        );

        // 3. Tight remaining preflight budget skips unchanged_dead WITHOUT poisoning base OnceLock
        let mut no_cfg_scope = cfg_scope.clone();
        no_cfg_scope.all_changed_paths.remove(".kagami.toml");
        let (tight_idx, _tight_preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            cfg_sha,
            base_sha,
            &KagamiDiffScope::default(),
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        assert!(tight_idx.inner.base.get().is_none());
        let out = tight_idx
            .unchanged_dead_for_scope(&no_cfg_scope, Duration::ZERO)
            .unwrap();
        assert!(matches!(out, UnchangedDeadOutcome::Skipped { .. }));
        assert!(
            tight_idx.inner.base.get().is_none(),
            "tight budget skip must not poison base OnceLock"
        );
        // Subsequent Code Mode base blast_radius still works cleanly
        let base_blast = tight_idx.blast_radius(&BlastQuery {
            use_base: true,
            ..BlastQuery::new("src/helper.rs", Some("h".to_string()))
        });
        assert!(
            base_blast.is_ok(),
            "base blast_radius must still succeed: {base_blast:?}"
        );
    }

    #[test]
    fn test_scip_pre_post_intersection_prevents_false_positive_differential_dead() {
        let mk_sym = |file: &str, name: &str| DeadSymbol {
            symbol: name.to_string(),
            kind: SymbolKind::Function,
            lang: Language::Rust,
            file: file.to_string(),
            span: kagami::model::Span {
                start_line: 1,
                end_line: 3,
            },
            reason: "unreferenced".to_string(),
            confidence: Confidence::Resolved,
        };
        let head_mod_scopes = HashMap::new();
        let mut base_counts: HashMap<DeadKey, usize> = HashMap::from([(
            (
                "src/a.rs".to_string(),
                String::new(),
                "preexisting_dead".to_string(),
                SymbolKind::Function,
            ),
            1,
        )]);
        // Pre-SCIP head: preexisting_dead, genuine_newly_dead, scip_proved_live
        let pre_scip: HashMap<DeadKey, usize> = HashMap::from([
            (
                (
                    "src/a.rs".to_string(),
                    String::new(),
                    "preexisting_dead".to_string(),
                    SymbolKind::Function,
                ),
                1,
            ),
            (
                (
                    "src/a.rs".to_string(),
                    String::new(),
                    "genuine_newly_dead".to_string(),
                    SymbolKind::Function,
                ),
                1,
            ),
            (
                (
                    "src/a.rs".to_string(),
                    String::new(),
                    "scip_proved_live".to_string(),
                    SymbolKind::Function,
                ),
                1,
            ),
        ]);
        // Post-SCIP head: preexisting_dead, genuine_newly_dead, and scip_pruned_false_positive
        // (the latter was live pre-SCIP via a guessed edge that SCIP pruned, while base had no SCIP).
        let post_syms = vec![
            mk_sym("src/a.rs", "preexisting_dead"),
            mk_sym("src/a.rs", "genuine_newly_dead"),
            mk_sym("src/a.rs", "scip_pruned_false_positive"),
        ];
        let filtered = filter_newly_dead(
            post_syms,
            &head_mod_scopes,
            &mut base_counts,
            Some(&pre_scip),
            |f| Some(f.to_string()),
        );
        let names: Vec<&str> = filtered.iter().map(|s| s.symbol.as_str()).collect();
        assert_eq!(names, vec!["genuine_newly_dead"]);
    }

    #[test]
    fn test_similar_hunk_filtering_excludes_untouched_duplicates_and_prevents_eviction() {
        let repo = TempGitRepo::new("similar-hunk");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        // Build 18 pre-existing identical helper functions (enough to generate >15 pairs and evict
        // any newly added duplicate if file-level top-15 were applied before hunk filtering).
        let mut base_big = String::new();
        for i in 0..18 {
            base_big.push_str(&format!(
                "pub fn old_dup_{i}(x: i32, y: i32) -> i32 {{\n    let mut acc = x;\n    for k in 0..y {{\n        if k % 2 == 0 {{\n            acc += k * 3;\n        }} else {{\n            acc -= k;\n        }}\n    }}\n    acc + 1\n}}\n\n"
            ));
        }
        base_big.push_str("pub fn anchor_fn(v: i32) -> i32 { v + 1 }\n");
        repo.write("src/big.rs", &base_big);
        repo.write(
            "src/other.rs",
            "pub fn target_pattern(a: i32, b: i32) -> i32 {\n    let mut sum = a * 2;\n    for idx in 0..b {\n        if idx % 3 == 0 {\n            sum += idx + 7;\n        } else {\n            sum -= idx * 2;\n        }\n    }\n    sum * 5\n}\n",
        );
        repo.write("src/main.rs", "mod big;\nmod other;\nfn main() { let _ = big::anchor_fn(1); let _ = other::target_pattern(1, 2); }\n");
        let base_sha = repo.commit_all("base");

        // Add a new duplicate of other::target_pattern at the bottom of src/big.rs
        let mut head_big = base_big.clone();
        head_big.push_str(
            "\npub fn new_copy_pattern(a: i32, b: i32) -> i32 {\n    let mut sum = a * 2;\n    for idx in 0..b {\n        if idx % 3 == 0 {\n            sum += idx + 7;\n        } else {\n            sum -= idx * 2;\n        }\n    }\n    sum * 5\n}\n",
        );
        repo.write("src/big.rs", &head_big);
        let head_sha = repo.commit_all("add new duplicate");

        let scope = repo.diff_scope(&base_sha, &head_sha);

        let (_idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let pairs = preflight.similar.expect("similar report present").pairs;
        assert!(
            !pairs.is_empty(),
            "newly added duplicate must not be evicted by pre-existing untouched duplicates"
        );
        for p in pairs {
            let a = p.symbol_a;
            let b = p.symbol_b;
            assert!(
                a == "new_copy_pattern" || b == "new_copy_pattern",
                "untouched pre-existing duplicate leaked past hunk filter: {a} <-> {b}"
            );
        }
    }

    #[test]
    fn test_dead_row_cap_and_additive_doc_diagnostics_skip_base_build() {
        let repo = TempGitRepo::new("caps-and-additive-docs");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write(
            "README.md",
            "# Demo\nSee `src/main.rs` and `missing_symbol_xyz`.\n",
        );
        repo.write("docs/orphan.md", "# Orphan\nUnlinked doc.\n");
        repo.write("src/main.rs", "fn main() {}\n");
        let base_sha = repo.commit_all("base");

        // Purely additive PR: add 30 dead helpers in a new file
        let mut many_dead = String::new();
        for i in 0..30 {
            many_dead.push_str(&format!("fn dead_helper_{i}() -> i32 {{ {i} }}\n"));
        }
        repo.write("src/many.rs", &many_dead);
        let head_sha = repo.commit_all("add 30 dead helpers");

        let scope = repo.diff_scope(&base_sha, &head_sha);
        assert!(scope.prod_deletion_paths.is_empty());
        assert!(!scope.has_any_deletions);

        let (idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let dead = preflight.dead.expect("dead report present");
        assert_eq!(dead.report.total_dead, 30);
        assert_eq!(dead.report.symbols.len(), DEAD_ROW_LIMIT);
        assert!(dead.truncated);
        // Purely additive PR with a brand-new file should never have needed to build base
        assert!(
            idx.inner.base.get().is_none(),
            "additive PR with brand-new file and pre-existing stale_ref/orphan docs must not eagerly build base"
        );
    }

    #[test]
    fn test_review_fixes_edited_wrapper_chain_large_bucket_and_doc_edge_cases() {
        // 1. Edited wrapper still calling unchanged leaf traverses through wrapper to cite main
        let repo = TempGitRepo::new("edited-wrapper");
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        repo.write("src/leaf.rs", "pub fn leaf() -> i32 { 42 }\n");
        repo.write(
            "src/wrap.rs",
            "use crate::leaf;\npub fn wrap() -> i32 { leaf::leaf() }\n",
        );
        repo.write(
            "src/main.rs",
            "mod leaf;\nmod wrap;\nfn main() { let _ = wrap::wrap(); }\n",
        );
        let base_sha = repo.commit_all("base");

        // main stops calling wrap; wrap is also edited (comment) but still calls leaf
        repo.write(
            "src/wrap.rs",
            "use crate::leaf;\n// tweaked comment\npub fn wrap() -> i32 { leaf::leaf() }\n",
        );
        repo.write("src/main.rs", "mod leaf;\nmod wrap;\nfn main() {}\n");
        let head_sha = repo.commit_all("remove main->wrap and edit wrap");

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (_idx, preflight) = KagamiIndex::build(
            repo.path().to_path_buf(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let unchanged = preflight
            .unchanged_dead
            .into_report()
            .expect("leaf must be surfaced");
        let leaf_sym = unchanged
            .symbols
            .iter()
            .find(|s| s.dead.symbol == "leaf")
            .expect("leaf present");
        let callers = &leaf_sym.former_callers_in_diff;
        assert!(
            callers
                .iter()
                .any(|c| c.file == "src/main.rs" && c.symbol == "main"),
            "must traverse through edited dead wrapper to cite src/main.rs::main; got {callers:?}"
        );

        // 2. Large-bucket (>64 identical helpers) still surfaces 66th appended copy
        let bucket_repo = TempGitRepo::new("large-bucket-similar");
        bucket_repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        let mut many = String::new();
        for i in 0..65 {
            many.push_str(&format!(
                "pub fn dup_{i}(x: i32, y: i32) -> i32 {{\n    let mut acc = x;\n    for k in 0..y {{\n        if k % 2 == 0 {{\n            acc += k * 3;\n        }} else {{\n            acc -= k;\n        }}\n    }}\n    acc + 1\n}}\n\n"
            ));
        }
        bucket_repo.write("src/big.rs", &many);
        bucket_repo.write(
            "src/main.rs",
            "mod big;\nfn main() { let _ = big::dup_0(1, 2); }\n",
        );
        let b_base = bucket_repo.commit_all("base 65 copies");

        many.push_str(
            "pub fn dup_65_new(x: i32, y: i32) -> i32 {\n    let mut acc = x;\n    for k in 0..y {\n        if k % 2 == 0 {\n            acc += k * 3;\n        } else {\n            acc -= k;\n        }\n    }\n    acc + 1\n}\n",
        );
        bucket_repo.write("src/big.rs", &many);
        let b_head = bucket_repo.commit_all("append 66th copy");
        let b_scope = bucket_repo.diff_scope(&b_base, &b_head);
        let (_b_idx, b_preflight) = KagamiIndex::build(
            bucket_repo.path().to_path_buf(),
            b_head,
            b_base,
            &b_scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let b_pairs = b_preflight.similar.expect("similar present").pairs;
        assert!(
            b_pairs
                .iter()
                .any(|p| p.symbol_a == "dup_65_new" || p.symbol_b == "dup_65_new"),
            "66th appended copy must not be dropped by >64 bucket sampling; got {b_pairs:?}"
        );

        // 3. Pure Markdown index rename (R100, 0 deleted lines) still detects orphaned linked page
        let md_repo = TempGitRepo::new("md-index-rename");
        md_repo.write("docs/index.md", "# Index\nSee [Setup](setup.md).\n");
        md_repo.write("docs/setup.md", "# Setup\nInstall instructions.\n");
        let m_base = md_repo.commit_all("base docs");
        md_repo.git(&["mv", "docs/index.md", "docs/overview.md"]);
        let m_head = md_repo.commit_all("rename index.md to overview.md");
        let m_scope = md_repo.diff_scope(&m_base, &m_head);
        assert!(m_scope.has_md_renames);
        let (_m_idx, m_preflight) = KagamiIndex::build(
            md_repo.path().to_path_buf(),
            m_head,
            m_base,
            &m_scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let doc_diag = m_preflight
            .doc_diagnostics
            .expect("renamed index must trigger orphan doc diagnostics");
        let doc_files: Vec<&str> = doc_diag
            .report
            .symbols
            .iter()
            .map(|s| s.file.as_str())
            .collect();
        assert!(
            doc_files.contains(&"docs/setup.md"),
            "docs/setup.md must be flagged as orphaned after docs/index.md rename; got {doc_files:?}"
        );

        // 4. Removing an entrypoint attribute (no_mangle) cites the demoted entrypoint rather than dropping the orphan
        let ep_repo = TempGitRepo::new("removed-entrypoint");
        ep_repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        ep_repo.write("src/leaf.rs", "pub fn leaf_ep() -> i32 { 7 }\n");
        ep_repo.write(
            "src/lib.rs",
            "mod leaf;\n#[unsafe(no_mangle)]\npub extern \"C\" fn exported_entry() -> i32 { leaf::leaf_ep() }\n",
        );
        let ep_base = ep_repo.commit_all("base export");
        ep_repo.write(
            "src/lib.rs",
            "mod leaf;\npub fn exported_entry() -> i32 { leaf::leaf_ep() }\n",
        );
        let ep_head = ep_repo.commit_all("remove no_mangle export");
        let ep_scope = ep_repo.diff_scope(&ep_base, &ep_head);
        let (_ep_idx, ep_preflight) = KagamiIndex::build(
            ep_repo.path().to_path_buf(),
            ep_head,
            ep_base,
            &ep_scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let ep_unchanged = ep_preflight
            .unchanged_dead
            .into_report()
            .expect("demoted entrypoint must surface orphaned leaf_ep");
        let ep_leaf = ep_unchanged
            .symbols
            .iter()
            .find(|s| s.dead.symbol == "leaf_ep")
            .expect("leaf_ep present");
        let ep_callers = &ep_leaf.former_callers_in_diff;
        assert!(
            ep_callers
                .iter()
                .any(|c| c.file == "src/lib.rs" && c.symbol == "exported_entry"),
            "must cite demoted entrypoint src/lib.rs::exported_entry; got {ep_callers:?}"
        );
    }

    #[test]
    fn test_post_index_pass_budget_prevents_starvation_and_respects_tiny_timeouts() {
        // Even when indexing consumes nearly the entire 45s budget, post-index passes keep 15s floor
        assert_eq!(
            post_index_pass_budget(Duration::from_secs(45), Duration::from_secs(44)),
            Duration::from_secs(15)
        );
        // When plenty of budget remains, pass receives the full remaining duration
        assert_eq!(
            post_index_pass_budget(Duration::from_secs(45), Duration::from_secs(10)),
            Duration::from_secs(35)
        );
        // Zero/tiny test timeouts stay capped by total_timeout
        assert_eq!(
            post_index_pass_budget(Duration::ZERO, Duration::ZERO),
            Duration::ZERO
        );
        assert_eq!(
            post_index_pass_budget(Duration::from_millis(50), Duration::from_millis(40)),
            Duration::from_millis(50)
        );
    }

    #[test]
    fn test_kagami_exclude_globs_skips_matching_files() {
        let repo = TempGitRepo::new("exclude-globs");
        repo.write("src/main.rs", "pub fn main() { let _ = 1; }\n");
        repo.write("generated/huge.rs", "pub fn generated_fn() -> i32 { 42 }\n");
        let head_sha = repo.commit_all("init");

        let scope = KagamiDiffScope::default();
        let opts = KagamiAnalysisOptions {
            exclude_globs: vec!["generated/**".to_string()],
            ..Default::default()
        };
        let (idx, preflight) = KagamiIndex::build(
            repo.dir.clone(),
            head_sha.clone(),
            head_sha,
            &scope,
            opts,
            Duration::from_secs(15),
        );
        assert_eq!(preflight.diagnostic.status, "ok");
        let head_idx = idx.inner.head.as_ref().expect("head indexed");
        assert!(
            head_idx.trace_files.contains_key("src/main.rs"),
            "src/main.rs should be indexed"
        );
        assert!(
            !head_idx.trace_files.contains_key("generated/huge.rs"),
            "generated/huge.rs should be excluded by exclude_globs"
        );
    }

    #[test]
    fn test_form_e_ignores_prose_words_and_resolves_unambiguous_basenames() {
        let repo = TempGitRepo::new("form-e-and-basename");
        repo.write(
            "pkg/net/server_control.go",
            "package net\n\nfunc handleConnection() {}\n",
        );
        repo.write("pkg/a/app.rs", "pub fn run_a() {}\n");
        repo.write("pkg/b/app.rs", "pub fn run_b() {}\n");
        let head_sha = repo.commit_all("init");

        let mut scope = KagamiDiffScope::default();
        scope
            .all_changed_paths
            .insert("pkg/net/server_control.go".to_string());
        let (idx, _) = KagamiIndex::build(
            repo.dir.clone(),
            head_sha.clone(),
            head_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );

        // Prose words before (file:line) must NOT be extracted as symbol citations
        let prose_trace = "drops active connection (pkg/net/server_control.go:3) during background (pkg/net/server_control.go:3) replacement (pkg/net/server_control.go:3)";
        let parsed_hops = extract_trace_hops(prose_trace, &HashSet::new());
        assert!(
            parsed_hops.iter().all(|h| h.symbol.is_none()),
            "prose words must not be parsed as symbols: {parsed_hops:?}"
        );
        let corr = idx.corroborate_reachability_trace(prose_trace, "pkg/net/server_control.go");
        assert!(
            corr.valid,
            "prose words must not fail symbol corroboration: {:?}",
            corr.rejection_reason
        );

        // Unambiguous basename resolves to pkg/net/server_control.go and corroborates real camelCase symbol
        let basename_trace = "handleConnection (server_control.go:3) leaks socket";
        let corr_base =
            idx.corroborate_reachability_trace(basename_trace, "pkg/net/server_control.go");
        assert!(
            corr_base.valid,
            "unambiguous basename should resolve: {:?}",
            corr_base.rejection_reason
        );
        assert_eq!(corr_base.symbols_corroborated, 1);

        // Ambiguous basename (pkg/a/app.rs and pkg/b/app.rs) must still be rejected
        let ambig_trace = "run_a (app.rs:1) fails";
        let corr_ambig = idx.corroborate_reachability_trace(ambig_trace, "pkg/a/app.rs");
        assert!(
            !corr_ambig.valid,
            "ambiguous basename must not silently resolve"
        );
    }

    #[test]
    fn test_similar_for_scope_excludes_test_functions() {
        let repo = TempGitRepo::new("similar-excludes-tests");
        repo.write("src/lib.rs", "");
        let base_sha = repo.commit_all("base");
        let body = r#"
    let mut acc = 0;
    for i in 0..input.len() {
        if input[i] > 10 {
            acc += input[i] * 2;
        } else {
            acc += input[i] + 1;
        }
    }
    acc
"#;
        repo.write(
            "src/lib.rs",
            &format!(
                "pub fn prod_calc(input: &[i32]) -> i32 {{{body}}}\n\n#[cfg(test)]\nmod tests {{\n    fn test_helper_calc(input: &[i32]) -> i32 {{{body}}}\n}}\n"
            ),
        );
        let head_sha = repo.commit_all("init");

        let scope = repo.diff_scope(&base_sha, &head_sha);
        let (_, preflight) = KagamiIndex::build(
            repo.dir.clone(),
            head_sha,
            base_sha,
            &scope,
            KagamiAnalysisOptions::default(),
            Duration::from_secs(15),
        );
        let sim = preflight.similar.expect("expected similar output");
        let count = sim.total_pairs;
        assert_eq!(
            count, 0,
            "#[cfg(test)] helper must be excluded from prod similarity pairs: {sim:?}"
        );
    }
}
