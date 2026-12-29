use crate::approach_gate::{FileGateSummary, GateEvaluation};
use crate::auth::{ResolvedAuth, ServiceTier};
use crate::config::{
    BudgetsConfig, DEFAULT_APPROACH_STAGE_A_STEPS, DEFAULT_APPROACH_STAGE_B_STEPS,
    DEFAULT_APPROACH_STAGE_TIMEOUT_SECS, DEFAULT_APPROACH_TOTAL_TIMEOUT_SECS,
};
use crate::git;
use crate::kagami::ChangedBoundarySummary;
use crate::pipeline::extract_json_object;
use crate::runner::{self, RepoReadContext, StageConfig, ToolProfile};
use crate::types::{
    ApproachCurrentCost, ApproachEstimatedReduction, ApproachFinding, ApproachMeta,
    ApproachProposedAlternative, ApproachSteelmanDefense, DecisionEntry,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const MAX_CONTEXT_PACKET_BYTES: usize = 18 * 1024;
const MAX_PR_CONTEXT_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApproachBudget {
    pub stage_a_max_steps: usize,
    pub stage_b_max_steps: usize,
    pub stage_timeout_secs: u64,
    pub total_cap_secs: u64,
}

pub fn resolve_approach_budget(
    cfg: &BudgetsConfig,
    effective_critic_steps: usize,
    effective_falsifier_steps: usize,
    effective_timeout_secs: u64,
) -> ApproachBudget {
    let stage_a_max_steps = cfg
        .approach_stage_a_steps
        .unwrap_or_else(|| {
            DEFAULT_APPROACH_STAGE_A_STEPS
                .max(effective_critic_steps / 2)
                .min(24)
        })
        .max(1);
    let stage_b_max_steps = cfg
        .approach_stage_b_steps
        .unwrap_or_else(|| {
            DEFAULT_APPROACH_STAGE_B_STEPS
                .max(effective_falsifier_steps)
                .min(28)
        })
        .max(1);
    let total_cap_secs = cfg
        .approach_total_timeout_secs
        .unwrap_or_else(|| {
            DEFAULT_APPROACH_TOTAL_TIMEOUT_SECS.max((effective_timeout_secs * 2) / 3)
        })
        .min(effective_timeout_secs.max(30))
        .max(15);
    let stage_timeout_secs = cfg
        .approach_stage_timeout_secs
        .unwrap_or_else(|| DEFAULT_APPROACH_STAGE_TIMEOUT_SECS.max(effective_timeout_secs / 3))
        .min(total_cap_secs)
        .max(15);
    ApproachBudget {
        stage_a_max_steps,
        stage_b_max_steps,
        stage_timeout_secs,
        total_cap_secs,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ApproachPrIntent {
    pub pr_context: String,
    pub commit_subjects: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NewSurfaceInventory {
    pub public_types: Vec<String>,
    pub unsafe_and_syscalls: Vec<String>,
    pub routes: Vec<String>,
    pub manifest_deltas: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoPrimitives {
    pub manifests: Vec<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeadScaffoldingItem {
    pub file: String,
    pub symbol: String,
    pub kind: String,
    pub reason: String,
    pub lines: [usize; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeadScaffoldingSummary {
    pub total_dead: usize,
    pub unreferenced: usize,
    pub unreachable_clusters: usize,
    pub items: Vec<DeadScaffoldingItem>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl DeadScaffoldingSummary {
    pub fn from_kagami_value(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let raw_syms = obj.get("symbols").and_then(Value::as_array);
        let mut items = Vec::new();
        if let Some(arr) = raw_syms {
            for entry in arr {
                let Some(e) = entry.as_object() else {
                    continue;
                };
                let file = e
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let symbol = e
                    .get("symbol")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if file.is_empty() && symbol.is_empty() {
                    continue;
                }
                let kind = e
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let reason = e
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unreferenced")
                    .to_string();
                let start = e
                    .get("span")
                    .and_then(|sp| sp.get("start_line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let end = e
                    .get("span")
                    .and_then(|sp| sp.get("end_line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(start as u64) as usize;
                let confidence = e
                    .get("confidence")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                items.push(DeadScaffoldingItem {
                    file,
                    symbol,
                    kind,
                    reason,
                    lines: [start, end],
                    confidence,
                });
            }
        }
        let total_dead = obj
            .get("total_dead")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(items.len());
        let unreferenced = obj
            .get("unreferenced")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        let unreachable_clusters = obj
            .get("unreachable_clusters")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        if total_dead == 0 && items.is_empty() {
            return None;
        }
        let truncated = items.len() > 15;
        items.truncate(15);
        Some(Self {
            total_dead,
            unreferenced,
            unreachable_clusters,
            items,
            truncated,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SimilarImplementationItem {
    pub file_a: String,
    pub symbol_a: String,
    pub lines_a: [usize; 2],
    pub file_b: String,
    pub symbol_b: String,
    pub lines_b: [usize; 2],
    pub score: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SimilarImplementationsSummary {
    pub total_pairs: usize,
    pub items: Vec<SimilarImplementationItem>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl SimilarImplementationsSummary {
    pub fn from_kagami_value(val: &Value) -> Option<Self> {
        let arr = val.as_array()?;
        if arr.is_empty() {
            return None;
        }
        let mut items = Vec::new();
        for entry in arr {
            let Some(e) = entry.as_object() else {
                continue;
            };
            let file_a = e
                .get("file_a")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let symbol_a = e
                .get("symbol_a")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let file_b = e
                .get("file_b")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let symbol_b = e
                .get("symbol_b")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if file_a.is_empty() && file_b.is_empty() {
                continue;
            }
            let a_start = e
                .get("span_a")
                .and_then(|sp| sp.get("start_line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let a_end = e
                .get("span_a")
                .and_then(|sp| sp.get("end_line"))
                .and_then(Value::as_u64)
                .unwrap_or(a_start as u64) as usize;
            let b_start = e
                .get("span_b")
                .and_then(|sp| sp.get("start_line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let b_end = e
                .get("span_b")
                .and_then(|sp| sp.get("end_line"))
                .and_then(Value::as_u64)
                .unwrap_or(b_start as u64) as usize;
            let score = e.get("score").and_then(Value::as_f64).unwrap_or(0.0);
            items.push(SimilarImplementationItem {
                file_a,
                symbol_a,
                lines_a: [a_start, a_end],
                file_b,
                symbol_b,
                lines_b: [b_start, b_end],
                score: (score * 1000.0).round() / 1000.0,
            });
        }
        let total_pairs = items.len();
        if total_pairs == 0 {
            return None;
        }
        let truncated = items.len() > 10;
        items.truncate(10);
        Some(Self {
            total_pairs,
            items,
            truncated,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct KagamiBoundaryMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_symbol_boundaries: Option<ChangedBoundarySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dead_scaffolding: Option<DeadScaffoldingSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similar_implementations: Option<SimilarImplementationsSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApproachContextPacket {
    pub pr_intent: ApproachPrIntent,
    pub file_concentration: Vec<FileGateSummary>,
    pub kagami_boundary_map: KagamiBoundaryMap,
    pub new_surface_inventory: NewSurfaceInventory,
    pub repo_primitives: RepoPrimitives,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ApproachCandidate {
    pub problem_statement: String,
    pub current_approach_cost: ApproachCurrentCost,
    pub failure_class_risk: String,
    pub proposed_alternative: ApproachProposedAlternative,
    pub tradeoffs: Vec<String>,
    pub estimated_reduction: ApproachEstimatedReduction,
}

#[derive(Debug, Deserialize)]
struct StageAResponse {
    candidates: Vec<ApproachCandidate>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum StageBDecision {
    #[serde(rename = "UPHOLD")]
    Uphold,
    #[serde(rename = "DROP")]
    Drop,
}

#[derive(Debug, Deserialize)]
struct StageBResponse {
    decision: StageBDecision,
    #[serde(default)]
    drop_reason: String,
    steelman_defense_considered: ApproachSteelmanDefense,
    #[serde(default)]
    refined_reduction: Option<ApproachEstimatedReduction>,
}

pub struct ApproachOutcome {
    pub findings: Vec<ApproachFinding>,
    pub meta: ApproachMeta,
    pub dropped_log_entries: Vec<DecisionEntry>,
    pub had_error: bool,
}

/// Rust-core invariant from SPEC-0002 Section 5:
/// Drop any promoted finding where loc_reduction_pct < 50 && state_reduction_pct < 50 && !eliminates_failure_class.
pub fn satisfies_reduction_invariant(est: &ApproachEstimatedReduction) -> bool {
    est.loc_reduction_pct >= 50 || est.state_reduction_pct >= 50 || est.eliminates_failure_class
}

fn promote_stage_b_candidate(
    id: String,
    cand: ApproachCandidate,
    stage_b: StageBResponse,
) -> Result<ApproachFinding, String> {
    if stage_b.decision != StageBDecision::Uphold {
        let reason = if stage_b.drop_reason.trim().is_empty() {
            "stage B decision=DROP".to_string()
        } else {
            stage_b.drop_reason
        };
        return Err(reason);
    }
    let est = stage_b
        .refined_reduction
        .unwrap_or(cand.estimated_reduction);
    if !satisfies_reduction_invariant(&est) {
        return Err(format!(
            "failed reduction invariant (loc={}%, state={}%, eliminates_failure_class={})",
            est.loc_reduction_pct, est.state_reduction_pct, est.eliminates_failure_class
        ));
    }
    if stage_b
        .steelman_defense_considered
        .strongest_defense
        .trim()
        .is_empty()
        || stage_b
            .steelman_defense_considered
            .why_alternative_still_wins
            .trim()
            .is_empty()
    {
        return Err("missing steelman_defense_considered".to_string());
    }
    if cand.proposed_alternative.grounded_primitives.is_empty() {
        return Err("missing grounded_primitives in proposed_alternative".to_string());
    }
    Ok(ApproachFinding {
        id,
        blocking: false,
        problem_statement: cand.problem_statement,
        current_approach_cost: cand.current_approach_cost,
        failure_class_risk: cand.failure_class_risk,
        proposed_alternative: cand.proposed_alternative,
        tradeoffs: cand.tradeoffs,
        estimated_reduction: est,
        steelman_defense_considered: stage_b.steelman_defense_considered,
    })
}

pub(crate) fn bounded_pr_context(text: &str) -> String {
    truncate_utf8(text.trim(), MAX_PR_CONTEXT_BYTES)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...[truncated]", &s[..cut])
}

fn build_new_surface_inventory<'a>(
    paths: impl Iterator<Item = &'a str>,
    diffs: &git::PinnedDiff,
) -> NewSurfaceInventory {
    let mut public_types = Vec::new();
    let mut unsafe_and_syscalls = Vec::new();
    let mut routes = Vec::new();
    let mut manifest_deltas = Vec::new();

    let mut files: Vec<_> = paths.collect();
    files.sort();

    for path in files {
        let is_manifest = path.ends_with("Cargo.toml")
            || path.ends_with("package.json")
            || path.ends_with("go.mod");
        for raw in diffs.added_lines(path) {
            let t = raw.trim();
            if t.is_empty() || t.starts_with("//") || (t.starts_with('#') && !t.starts_with("#[")) {
                continue;
            }
            if is_manifest {
                if manifest_deltas.len() < 30 {
                    manifest_deltas.push(format!("{path}: {}", truncate_utf8(t, 120)));
                }
                continue;
            }
            if public_types.len() < 40
                && (t.starts_with("pub struct ")
                    || t.starts_with("pub enum ")
                    || t.starts_with("pub trait ")
                    || t.starts_with("pub(crate) struct ")
                    || t.starts_with("pub(crate) enum ")
                    || t.starts_with("export interface ")
                    || t.starts_with("export class "))
            {
                public_types.push(format!("{path}: {}", truncate_utf8(t, 120)));
            }
            if unsafe_and_syscalls.len() < 30
                && (t.contains("unsafe ")
                    || t.contains("unsafe{")
                    || t.contains("libc::")
                    || t.contains("openat")
                    || t.contains("O_PATH")
                    || t.contains("O_SEARCH")
                    || t.contains("O_NOFOLLOW")
                    || t.contains("seccomp")
                    || t.contains("ioctl"))
            {
                unsafe_and_syscalls.push(format!("{path}: {}", truncate_utf8(t, 120)));
            }
            if routes.len() < 25
                && (t.contains(".route(")
                    || t.contains("#[get(")
                    || t.contains("#[post(")
                    || t.contains("#[put(")
                    || t.contains("#[delete(")
                    || t.contains("/api/")
                    || t.contains("Router::new"))
            {
                routes.push(format!("{path}: {}", truncate_utf8(t, 120)));
            }
        }
    }

    NewSurfaceInventory {
        public_types,
        unsafe_and_syscalls,
        routes,
        manifest_deltas,
    }
}

fn collect_repo_primitives(repo: &Path, head_sha: &str) -> RepoPrimitives {
    let candidates = [
        "Cargo.toml",
        "codex-rs/Cargo.toml",
        "package.json",
        "go.mod",
    ];
    let mut manifests = Vec::new();
    for path in candidates {
        if let Ok(content) =
            git::git_stdout(repo, &["cat-file", "blob", &format!("{head_sha}:{path}")])
        {
            let compact = truncate_utf8(&git::numbered_lines(&content, 1, 140), 1600);
            manifests.push(format!("=== {path} ===\n{compact}"));
        }
    }
    RepoPrimitives { manifests }
}

#[allow(clippy::too_many_arguments)]
fn build_context_packet(
    ctx: &RepoReadContext,
    pr_context_text: &str,
    gate_eval: &GateEvaluation,
    kagami_boundaries: Option<&ChangedBoundarySummary>,
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
) -> ApproachContextPacket {
    let pr_intent = ApproachPrIntent {
        pr_context: bounded_pr_context(pr_context_text),
        commit_subjects: git::commit_subjects(&ctx.repo, &ctx.base_sha, &ctx.head_sha, 30),
    };
    let file_concentration = gate_eval.file_summaries.iter().take(25).cloned().collect();
    let changed_symbol_boundaries = kagami_boundaries.cloned().map(|mut b| {
        if b.symbols.len() > 20 {
            b.symbols.truncate(20);
            b.truncated = true;
        }
        b
    });
    let kagami_boundary_map = KagamiBoundaryMap {
        changed_symbol_boundaries,
        dead_scaffolding: kagami_dead.and_then(DeadScaffoldingSummary::from_kagami_value),
        similar_implementations: kagami_similar
            .and_then(SimilarImplementationsSummary::from_kagami_value),
    };
    // Only a triggered stage needs this inventory. Reuse the eligible paths
    // from the gate rather than carrying a second copy of every addition.
    let new_surface_inventory = build_new_surface_inventory(
        gate_eval
            .file_summaries
            .iter()
            .map(|file| file.path.as_str()),
        &ctx.diffs,
    );
    let repo_primitives = collect_repo_primitives(&ctx.repo, &ctx.head_sha);

    ApproachContextPacket {
        pr_intent,
        file_concentration,
        kagami_boundary_map,
        new_surface_inventory,
        repo_primitives,
    }
}

fn trim_kagami_boundary_map(
    map: &mut KagamiBoundaryMap,
    max_boundary_syms: usize,
    max_ext_files: usize,
    max_bridges: usize,
    max_dead_items: usize,
    max_similar_items: usize,
) {
    if let Some(ref mut b) = map.changed_symbol_boundaries {
        if b.symbols.len() > max_boundary_syms {
            b.symbols.truncate(max_boundary_syms);
            b.truncated = true;
        }
        for sym in &mut b.symbols {
            if sym.external_caller_files.len() > max_ext_files {
                sym.external_caller_files.truncate(max_ext_files);
                b.truncated = true;
            }
            if sym.external_callee_files.len() > max_ext_files {
                sym.external_callee_files.truncate(max_ext_files);
                b.truncated = true;
            }
            if sym.bridges.len() > max_bridges {
                sym.bridges.truncate(max_bridges);
                b.truncated = true;
            }
        }
    }
    if let Some(ref mut d) = map.dead_scaffolding
        && d.items.len() > max_dead_items
    {
        d.items.truncate(max_dead_items);
        d.truncated = true;
    }
    if let Some(ref mut s) = map.similar_implementations
        && s.items.len() > max_similar_items
    {
        s.items.truncate(max_similar_items);
        s.truncated = true;
    }
}

/// Serializes ApproachContextPacket strictly within max_bytes (18 KB) without raw diffs,
/// trimming sections proportionally so high-signal Kagami summaries survive tight budgets.
pub fn serialize_bounded_packet(
    packet: &mut ApproachContextPacket,
    max_bytes: usize,
) -> Result<String> {
    let mut encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }

    // Pass 1: Gentle proportional trim across bulky non-Kagami and Kagami sections
    for m in &mut packet.repo_primitives.manifests {
        *m = truncate_utf8(m, 800);
    }
    packet.pr_intent.pr_context = truncate_utf8(&packet.pr_intent.pr_context, 2500);
    packet.new_surface_inventory.public_types.truncate(25);
    packet
        .new_surface_inventory
        .unsafe_and_syscalls
        .truncate(20);
    packet.new_surface_inventory.routes.truncate(15);
    packet.new_surface_inventory.manifest_deltas.truncate(15);
    trim_kagami_boundary_map(&mut packet.kagami_boundary_map, 12, 5, 5, 10, 6);
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }

    // Pass 2: Medium proportional trim preserving top entries in every Kagami section
    for m in &mut packet.repo_primitives.manifests {
        *m = truncate_utf8(m, 400);
    }
    packet.repo_primitives.manifests.truncate(2);
    packet.pr_intent.pr_context = truncate_utf8(&packet.pr_intent.pr_context, 1500);
    packet.pr_intent.commit_subjects.truncate(15);
    packet.file_concentration.truncate(15);
    packet.new_surface_inventory.public_types.truncate(12);
    packet
        .new_surface_inventory
        .unsafe_and_syscalls
        .truncate(12);
    packet.new_surface_inventory.routes.truncate(8);
    packet.new_surface_inventory.manifest_deltas.truncate(8);
    trim_kagami_boundary_map(&mut packet.kagami_boundary_map, 6, 3, 3, 5, 3);
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }

    // Pass 3: Tight proportional trim still keeping top Kagami items + total counts
    for m in &mut packet.repo_primitives.manifests {
        *m = truncate_utf8(m, 200);
    }
    packet.repo_primitives.manifests.truncate(1);
    packet.pr_intent.pr_context = truncate_utf8(&packet.pr_intent.pr_context, 800);
    packet.pr_intent.commit_subjects.truncate(8);
    packet.file_concentration.truncate(10);
    packet.new_surface_inventory.public_types.truncate(6);
    packet.new_surface_inventory.unsafe_and_syscalls.truncate(6);
    packet.new_surface_inventory.routes.truncate(4);
    packet.new_surface_inventory.manifest_deltas.truncate(4);
    trim_kagami_boundary_map(&mut packet.kagami_boundary_map, 3, 2, 2, 3, 2);
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }

    // Pass 4: Deterministic round-robin pruning to guarantee <= max_bytes without prematurely
    // nulling entire Kagami sections.
    while encoded.len() > max_bytes {
        let mut shrunk = false;
        if !packet.repo_primitives.manifests.is_empty() {
            packet.repo_primitives.manifests.pop();
            shrunk = true;
        }
        if !packet.pr_intent.commit_subjects.is_empty() {
            packet.pr_intent.commit_subjects.pop();
            shrunk = true;
        }
        if !packet.new_surface_inventory.manifest_deltas.is_empty() {
            packet.new_surface_inventory.manifest_deltas.pop();
            shrunk = true;
        }
        if !packet.new_surface_inventory.routes.is_empty() {
            packet.new_surface_inventory.routes.pop();
            shrunk = true;
        }
        if !packet.new_surface_inventory.unsafe_and_syscalls.is_empty() {
            packet.new_surface_inventory.unsafe_and_syscalls.pop();
            shrunk = true;
        }
        if !packet.new_surface_inventory.public_types.is_empty() {
            packet.new_surface_inventory.public_types.pop();
            shrunk = true;
        }
        if packet.file_concentration.len() > 1 {
            packet.file_concentration.pop();
            shrunk = true;
        }
        if let Some(ref mut s) = packet.kagami_boundary_map.similar_implementations
            && s.items.len() > 1
        {
            s.items.pop();
            s.truncated = true;
            shrunk = true;
        }
        if let Some(ref mut d) = packet.kagami_boundary_map.dead_scaffolding
            && d.items.len() > 1
        {
            d.items.pop();
            d.truncated = true;
            shrunk = true;
        }
        if let Some(ref mut b) = packet.kagami_boundary_map.changed_symbol_boundaries
            && b.symbols.len() > 1
        {
            b.symbols.pop();
            b.truncated = true;
            shrunk = true;
        }

        if !shrunk {
            if !packet.pr_intent.pr_context.is_empty() {
                packet.pr_intent.pr_context.clear();
            } else if let Some(ref mut s) = packet.kagami_boundary_map.similar_implementations
                && !s.items.is_empty()
            {
                s.items.clear();
                s.truncated = true;
            } else if let Some(ref mut d) = packet.kagami_boundary_map.dead_scaffolding
                && !d.items.is_empty()
            {
                d.items.clear();
                d.truncated = true;
            } else if let Some(ref mut b) = packet.kagami_boundary_map.changed_symbol_boundaries
                && !b.symbols.is_empty()
            {
                b.symbols.clear();
                b.truncated = true;
            } else if !packet.file_concentration.is_empty() {
                packet.file_concentration.clear();
            } else if packet.kagami_boundary_map.similar_implementations.is_some() {
                packet.kagami_boundary_map.similar_implementations = None;
            } else if packet.kagami_boundary_map.dead_scaffolding.is_some() {
                packet.kagami_boundary_map.dead_scaffolding = None;
            } else if packet
                .kagami_boundary_map
                .changed_symbol_boundaries
                .is_some()
            {
                packet.kagami_boundary_map.changed_symbol_boundaries = None;
            } else {
                bail!(
                    "ApproachContextPacket still exceeds {} bytes ({} bytes) after pruning",
                    max_bytes,
                    encoded.len()
                );
            }
        }
        encoded = serde_json::to_string(packet)?;
    }
    Ok(encoded)
}

const STAGE_A_SYSTEM_INSTRUCTIONS: &str = r#"You are Stage A (Approach Challenger) of kantei.
Your role is a principal architect zooming out to evaluate problem/solution proportionality and abstraction boundaries.

Code Mode (`exec` or `mcp__kantei__exec`) runs raw JavaScript in a fresh QuickJS async sandbox (no Node, filesystem, network, imports, subprocesses, or `console`; unawaited promises are discarded).
Available API: `tools.read_file({ path, start_line?, end_line?, ref? })` (default 120-line window), `tools.rg({ pattern, path_glob?, ref?, max_matches? })`, `tools.list_files({ prefix?, limit? })`, `tools.kagami_blast_radius({ file, symbol?, depth?, direction?, include_env?, no_tests?, no_docs?, no_cross_lang?, ref? })` (`symbol` optional for `.md`/`.markdown`, defaults to `<doc>`), and `text(value)`.
`tools.git_diff` is intentionally withheld in Stage A so you evaluate the architectural boundary rather than line-level hunks.

Code Mode discipline: locate symbols before reading bodies, read only needed line ranges, batch independent calls with `await Promise.all(...)` or `await Promise.allSettled(...)`, and filter/slice/select fields in JS before calling `text(...)` to stay within the 20 KiB per-turn output budget.

A separate downstream Stage B Steelman / Falsifier will rigorously defend the PR author's design and drop any naive or overreaching alternative. Do NOT stay timidly silent when a genuine architectural disproportion exists—use Code Mode on turn 1 to inspect the top triggered files and callers, then challenge the design if it fits an architectural anti-pattern below.

HIGH-SIGNAL ARCHITECTURAL ANTI-PATTERNS TO CHALLENGE:
- Disproportionate hand-rolled parsers/lexers/scanners (e.g., custom multi-language streaming lexers built for best-effort/provisional previews, or bespoke Bash/heredoc parsers where an existing parser crate like tree-sitter or a simpler structured/post-completion boundary suffices).
- Wrong abstraction boundary (e.g., fragile text/AST heuristics where an OS/kernel observer or structured tool boundary already exists in the repo; or hand-rolled low-level openat/O_PATH/symlink traversal syscalls instead of capability/root-confined primitives).
- Heavy bespoke engine behind a narrow or best-effort surface (thousands of lines of complex state machinery whose benefit is marginal relative to its maintenance and edge-case spiral risk).

HARD RULES:
1. Propose at most 2 candidates. Return an empty candidates list ([]) when the PR's scale is genuinely justified at the right abstraction boundary (e.g., an OS/kernel write-observer backend, a full UI/transport migration, or multi-crate isolation plumbing).
2. NEVER emit vague refactoring advice ("split this file", "this PR is large", "use a cleaner abstraction").
3. NEVER report line-level bugs, edge cases, lints, or local helper extractions.
4. Every candidate MUST name a concrete, grounded alternative (existing repo primitive/crate, OS boundary, or simpler architectural boundary) that reduces production LoC or state by >= 50% OR eliminates an entire structural failure class.

Emit ONLY a raw JSON object matching the requested schema."#;

const STAGE_B_SYSTEM_INSTRUCTIONS: &str = r#"You are Stage B (Approach Steelman / Falsifier) of kantei.
Your role is an adversarial defender of the PR author's design.

Code Mode (`exec` or `mcp__kantei__exec`) runs raw JavaScript in a fresh QuickJS async sandbox (no Node, filesystem, network, imports, subprocesses, or `console`; unawaited promises are discarded).
Available API: `tools.read_file({ path, start_line?, end_line?, ref? })` (default 120-line window), `tools.rg({ pattern, path_glob?, ref?, max_matches? })`, `tools.list_files({ prefix?, limit? })`, `tools.kagami_blast_radius({ file, symbol?, depth?, direction?, include_env?, no_tests?, no_docs?, no_cross_lang?, ref? })` (`symbol` optional for `.md`/`.markdown`, defaults to `<doc>`), `tools.git_diff({ path?, offset_bytes? })`, and `text(value)`.
Code Mode discipline: locate symbols before reading bodies, read only needed line ranges, batch independent calls with `await Promise.all(...)` or `await Promise.allSettled(...)`, and filter/slice/select fields in JS before calling `text(...)` to stay within the 20 KiB per-turn output budget.

Actively hunt for hidden constraints, tests, platform gates, or caller requirements that make the Stage A Challenger's alternative naive, broken, or merely complexity-displacing.

MANDATORY DROP CONDITIONS (return decision = "DROP" if ANY hold):
1. The alternative breaks a hard system, correctness, security, or external caller contract evidenced in tests or callers (do NOT drop merely because the alternative replaces the PR author's chosen mechanism or trades away a best-effort/optional UX nice-to-have when that trade-off is honestly stated and the current mechanism is disproportionate).
2. The alternative yields < 50% LoC and < 50% state reduction without eliminating a structural failure class.
3. The alternative merely moves equivalent complexity to another layer.
4. The candidate attacks justified scale at the right abstraction boundary (e.g. kernel/OS observers, full UI cutover, multi-crate isolation).
5. The candidate leaks into line-level bug, edge-case, or lint feedback.

Return decision = "UPHOLD" ONLY if the architectural critique survives your strongest steelman defense of the PR author's design, and populate steelman_defense_considered honestly.

Emit ONLY a raw JSON object matching the requested schema."#;

fn stage_a_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["candidates"],
        "properties": {
            "candidates": {
                "type": "array",
                "maxItems": 2,
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["problem_statement", "current_approach_cost", "failure_class_risk", "proposed_alternative", "tradeoffs", "estimated_reduction"],
                    "properties": {
                        "problem_statement": { "type": "string" },
                        "current_approach_cost": {
                            "type": "object", "additionalProperties": false,
                            "required": ["prod_loc", "files", "complexity_summary"],
                            "properties": {
                                "prod_loc": { "type": "integer" },
                                "files": { "type": "array", "items": { "type": "string" } },
                                "complexity_summary": { "type": "string" }
                            }
                        },
                        "failure_class_risk": { "type": "string" },
                        "proposed_alternative": {
                            "type": "object", "additionalProperties": false,
                            "required": ["summary", "abstraction_boundary", "grounded_primitives", "implementation_sketch"],
                            "properties": {
                                "summary": { "type": "string" },
                                "abstraction_boundary": { "type": "string" },
                                "grounded_primitives": { "type": "array", "items": { "type": "string" } },
                                "implementation_sketch": { "type": "string" }
                            }
                        },
                        "tradeoffs": { "type": "array", "items": { "type": "string" } },
                        "estimated_reduction": {
                            "type": "object", "additionalProperties": false,
                            "required": ["loc_reduction_pct", "state_reduction_pct", "eliminates_failure_class", "rationale"],
                            "properties": {
                                "loc_reduction_pct": { "type": "integer" },
                                "state_reduction_pct": { "type": "integer" },
                                "eliminates_failure_class": { "type": "boolean" },
                                "rationale": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

fn stage_b_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["decision", "drop_reason", "steelman_defense_considered", "refined_reduction"],
        "properties": {
            "decision": { "type": "string", "enum": ["UPHOLD", "DROP"] },
            "drop_reason": { "type": "string" },
            "steelman_defense_considered": {
                "type": "object", "additionalProperties": false,
                "required": ["strongest_defense", "why_alternative_still_wins"],
                "properties": {
                    "strongest_defense": { "type": "string" },
                    "why_alternative_still_wins": { "type": "string" }
                }
            },
            "refined_reduction": {
                "type": "object", "additionalProperties": false,
                "required": ["loc_reduction_pct", "state_reduction_pct", "eliminates_failure_class", "rationale"],
                "properties": {
                    "loc_reduction_pct": { "type": "integer" },
                    "state_reduction_pct": { "type": "integer" },
                    "eliminates_failure_class": { "type": "boolean" },
                    "rationale": { "type": "string" }
                }
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_approach_pipeline(
    auth: &ResolvedAuth,
    model: &str,
    service_tier: ServiceTier,
    thinking_effort: &str,
    read_ctx: Arc<RepoReadContext>,
    pr_context_text: &str,
    gate_eval: &GateEvaluation,
    kagami_boundaries: Option<&ChangedBoundarySummary>,
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
    round_number: usize,
    prod_lines_added: usize,
    overall_deadline: Instant,
    budget: ApproachBudget,
    llm_sem: Arc<tokio::sync::Semaphore>,
) -> ApproachOutcome {
    let approach_deadline =
        overall_deadline.min(Instant::now() + Duration::from_secs(budget.total_cap_secs));

    let run_res = run_approach_inner(
        auth,
        model,
        service_tier,
        thinking_effort,
        read_ctx,
        pr_context_text,
        gate_eval,
        kagami_boundaries,
        kagami_dead,
        kagami_similar,
        round_number,
        prod_lines_added,
        approach_deadline,
        budget,
        llm_sem,
    )
    .await;

    match run_res {
        Ok((findings, candidates_proposed, candidates_dropped, dropped_log_entries, errors)) => {
            let candidates_upheld = findings.len();
            let had_err = !errors.is_empty();
            ApproachOutcome {
                findings,
                meta: ApproachMeta {
                    status: if had_err {
                        "skipped_error".to_string()
                    } else {
                        "ran".to_string()
                    },
                    gate: gate_eval.decision.clone(),
                    candidates_proposed,
                    candidates_upheld,
                    candidates_dropped,
                    error: if had_err {
                        Some(errors.join("; "))
                    } else {
                        None
                    },
                },
                dropped_log_entries,
                had_error: had_err,
            }
        }
        Err(err) => ApproachOutcome {
            findings: Vec::new(),
            meta: ApproachMeta {
                status: "skipped_error".to_string(),
                gate: gate_eval.decision.clone(),
                candidates_proposed: 0,
                candidates_upheld: 0,
                candidates_dropped: 0,
                error: Some(format!("{err:#}")),
            },
            dropped_log_entries: Vec::new(),
            had_error: true,
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_approach_inner(
    auth: &ResolvedAuth,
    model: &str,
    service_tier: ServiceTier,
    thinking_effort: &str,
    read_ctx: Arc<RepoReadContext>,
    pr_context_text: &str,
    gate_eval: &GateEvaluation,
    kagami_boundaries: Option<&ChangedBoundarySummary>,
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
    round_number: usize,
    prod_lines_added: usize,
    approach_deadline: Instant,
    budget: ApproachBudget,
    llm_sem: Arc<tokio::sync::Semaphore>,
) -> Result<(
    Vec<ApproachFinding>,
    usize,
    usize,
    Vec<DecisionEntry>,
    Vec<String>,
)> {
    let mut packet = build_context_packet(
        &read_ctx,
        pr_context_text,
        gate_eval,
        kagami_boundaries,
        kagami_dead,
        kagami_similar,
    );
    let packet_json = serialize_bounded_packet(&mut packet, MAX_CONTEXT_PACKET_BYTES)?;
    let stage_timeout_ms = budget.stage_timeout_secs.saturating_mul(1_000);
    let minimum = Duration::from_secs(5);
    let schema_a_str = serde_json::to_string(&stage_a_schema())?;
    let focus = gate_eval.growth_focus.as_deref().unwrap_or_default();
    let stage_a_input = format!(
        "Gate Reasons: {:?}{focus}\n\nZoom-Out Context Packet (JSON, raw unified diffs intentionally omitted):\n{packet_json}\n\nReturn ONLY a raw JSON object matching this schema:\n{schema_a_str}",
        gate_eval.decision.reasons
    );
    let stage_a_out = {
        let (_permit, remaining) = runner::acquire_stage_slot(&llm_sem, approach_deadline, minimum)
            .await?
            .context("Approach Stage A skipped: insufficient time remaining")?;
        let stage_a_cfg = StageConfig {
            stage: "approach".into(),
            auth: auth.clone(),
            model: model.to_string(),
            service_tier,
            thinking_effort: thinking_effort.to_string(),
            max_steps: budget.stage_a_max_steps,
            timeout_ms: remaining.min(stage_timeout_ms),
            prefix_ready: None,
            initial_turn_state: None,
        };
        runner::run_stage(
            &stage_a_cfg,
            Arc::clone(&read_ctx),
            STAGE_A_SYSTEM_INSTRUCTIONS.to_string(),
            stage_a_input,
            true,
            ToolProfile::ApproachStageA,
            format!("kantei-approach-a-{}", read_ctx.head_sha),
        )
        .await
        .context("Approach Challenger Stage A failed")?
    };
    let mut errors: Vec<String> = Vec::new();
    if stage_a_out.budget_exhausted {
        errors.push(format!(
            "Stage A exhausted step budget ({} steps)",
            budget.stage_a_max_steps
        ));
    }

    let mut stage_a_parsed: StageAResponse =
        serde_json::from_str(extract_json_object(&stage_a_out.text))
            .with_context(|| format!("parse Approach Stage A JSON: {}", stage_a_out.text))?;
    stage_a_parsed.candidates.truncate(2);
    let candidates_proposed = stage_a_parsed.candidates.len();
    if candidates_proposed == 0 {
        return Ok((Vec::new(), 0, 0, Vec::new(), errors));
    }

    // Stage B: Parallel per-candidate Steelman / Falsifier with FULL read-only Code Mode (including git_diff)
    let schema_b_str = serde_json::to_string(&stage_b_schema())?;
    let mut handles = tokio::task::JoinSet::new();
    for (idx, cand) in stage_a_parsed.candidates.into_iter().enumerate() {
        let Some((permit, remaining)) =
            runner::acquire_stage_slot(&llm_sem, approach_deadline, minimum).await?
        else {
            errors.push(format!(
                "Stage B candidate #{idx} skipped: insufficient time remaining"
            ));
            break;
        };
        let cfg_b = StageConfig {
            stage: "approach".into(),
            auth: auth.clone(),
            model: model.to_string(),
            service_tier,
            thinking_effort: thinking_effort.to_string(),
            max_steps: budget.stage_b_max_steps,
            timeout_ms: remaining.min(stage_timeout_ms),
            prefix_ready: None,
            initial_turn_state: None,
        };
        let rctx = Arc::clone(&read_ctx);
        let pjson = packet_json.clone();
        let sb_schema = schema_b_str.clone();
        let cand_json = serde_json::to_string_pretty(&cand)?;
        let head_sha = read_ctx.head_sha.clone();
        handles.spawn(async move {
            let _permit = permit;
            let input_b = format!(
                "Zoom-Out Context Packet:\n{pjson}\n\nStage A Candidate #{idx} to Steelman / Falsify:\n{cand_json}\n\nInspect the actual diff (tools.git_diff), callers, and tests to defend the PR author's design. Return ONLY a raw JSON object matching this schema:\n{sb_schema}"
            );
            let out = runner::run_stage(
                &cfg_b,
                rctx,
                STAGE_B_SYSTEM_INSTRUCTIONS.to_string(),
                input_b,
                true,
                ToolProfile::FullReadOnly,
                format!("kantei-approach-b-{head_sha}-{idx}"),
            )
            .await;
            (idx, cand, out)
        });
    }

    let mut findings = Vec::new();
    let mut dropped_log_entries = Vec::new();
    let mut candidates_dropped = 0;
    let now_rfc3339 = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();

    // Dropping the group on deadline also cancels its outstanding sidecars.
    let mut results = Vec::new();
    while let Some(result) = handles.join_next().await {
        match result {
            Ok(triple) => results.push(triple),
            Err(e) => {
                errors.push(format!("Stage B task panicked/cancelled: {e}"));
                candidates_dropped += 1;
            }
        }
    }
    results.sort_by_key(|(idx, _, _)| *idx);
    for (idx, cand, res) in results {
        let out = match res {
            Ok(o) => o,
            Err(e) => {
                errors.push(format!("Stage B candidate #{idx} failed: {e:#}"));
                candidates_dropped += 1;
                continue;
            }
        };
        if out.budget_exhausted {
            errors.push(format!(
                "Stage B candidate #{idx} exhausted step budget ({} steps)",
                budget.stage_b_max_steps
            ));
        }
        let parsed: StageBResponse = match serde_json::from_str(extract_json_object(&out.text)) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("Stage B candidate #{idx} JSON parse error: {e}"));
                candidates_dropped += 1;
                continue;
            }
        };
        let first_file = cand
            .current_approach_cost
            .files
            .first()
            .cloned()
            .unwrap_or_else(|| "<architecture>".to_string());
        let summary_for_log = cand.problem_statement.clone();
        let finding_id = format!("A-{:03}", findings.len() + 1);
        match promote_stage_b_candidate(finding_id, cand, parsed) {
            Ok(f) => findings.push(f),
            Err(drop_reason) => {
                candidates_dropped += 1;
                dropped_log_entries.push(DecisionEntry {
                    round: round_number,
                    finding_id: None,
                    external_repro: None,
                    file: first_file,
                    summary: format!(
                        "Approach candidate dropped: {summary_for_log} ({drop_reason})"
                    ),
                    outcome: "approach_dropped".to_string(),
                    had_repro: false,
                    prod_loc_added: prod_lines_added,
                    recorded_at: now_rfc3339.clone(),
                });
            }
        }
    }

    Ok((
        findings,
        candidates_proposed,
        candidates_dropped,
        dropped_log_entries,
        errors,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_candidate(loc: u32, state: u32, eliminates: bool) -> ApproachCandidate {
        ApproachCandidate {
            problem_statement: "Provisional live diff preview for shell commands".to_string(),
            current_approach_cost: ApproachCurrentCost {
                prod_loc: 2830,
                files: vec!["src/shell_edit_stream.rs".to_string()],
                complexity_summary: "Hand-rolled 3-language incremental lexer".to_string(),
            },
            failure_class_risk: "Unbounded lexical edge-case spiral across JS/Shell/Python"
                .to_string(),
            proposed_alternative: ApproachProposedAlternative {
                summary: "Use post-completion OS diff capture or structured patch tool".to_string(),
                abstraction_boundary: "OS write observer / structured tool boundary".to_string(),
                grounded_primitives: vec!["codex-exec-track".to_string()],
                implementation_sketch: "Emit preview from apply_patch or settle on turn/completed"
                    .to_string(),
            },
            tradeoffs: vec![
                "No token-by-token provisional preview for raw bash redirections".to_string(),
            ],
            estimated_reduction: ApproachEstimatedReduction {
                loc_reduction_pct: loc,
                state_reduction_pct: state,
                eliminates_failure_class: eliminates,
                rationale: "Removes 3-language streaming lexer".to_string(),
            },
        }
    }

    #[test]
    fn test_reduction_invariant_enforced() {
        let fail = ApproachEstimatedReduction {
            loc_reduction_pct: 49,
            state_reduction_pct: 49,
            eliminates_failure_class: false,
            rationale: "modest cleanup".to_string(),
        };
        assert!(!satisfies_reduction_invariant(&fail));

        let pass_loc = ApproachEstimatedReduction {
            loc_reduction_pct: 50,
            state_reduction_pct: 0,
            eliminates_failure_class: false,
            rationale: "cuts half LoC".to_string(),
        };
        assert!(satisfies_reduction_invariant(&pass_loc));

        let pass_state = ApproachEstimatedReduction {
            loc_reduction_pct: 10,
            state_reduction_pct: 50,
            eliminates_failure_class: false,
            rationale: "cuts half state".to_string(),
        };
        assert!(satisfies_reduction_invariant(&pass_state));

        let pass_class = ApproachEstimatedReduction {
            loc_reduction_pct: 20,
            state_reduction_pct: 10,
            eliminates_failure_class: true,
            rationale: "eliminates TOCTOU symlink traversal class".to_string(),
        };
        assert!(satisfies_reduction_invariant(&pass_class));
    }

    #[test]
    fn test_promote_stage_b_enforces_invariant_and_steelman() {
        let weak_cand = sample_candidate(30, 20, false);
        let uphold = StageBResponse {
            decision: StageBDecision::Uphold,
            drop_reason: String::new(),
            steelman_defense_considered: ApproachSteelmanDefense {
                strongest_defense: "Users like live previews".to_string(),
                why_alternative_still_wins: "2.8k LOC lexer is disproportionate".to_string(),
            },
            refined_reduction: None,
        };
        assert!(promote_stage_b_candidate("A-001".to_string(), weak_cand, uphold).is_err());

        let strong_cand = sample_candidate(80, 90, true);
        let uphold2 = StageBResponse {
            decision: StageBDecision::Uphold,
            drop_reason: String::new(),
            steelman_defense_considered: ApproachSteelmanDefense {
                strongest_defense: "Users like live previews".to_string(),
                why_alternative_still_wins: "2.8k LOC lexer is disproportionate".to_string(),
            },
            refined_reduction: None,
        };
        let promoted =
            promote_stage_b_candidate("A-001".to_string(), strong_cand, uphold2).unwrap();
        assert!(!promoted.blocking);
        assert_eq!(promoted.id, "A-001");

        // Unknown decision strings must fail deserialization (fail-closed under --approach)
        let bad_json = r#"{"decision":"uphold","drop_reason":"","steelman_defense_considered":{"strongest_defense":"a","why_alternative_still_wins":"b"},"refined_reduction":null}"#;
        assert!(serde_json::from_str::<StageBResponse>(bad_json).is_err());
    }

    #[test]
    fn test_packet_respects_18kb_cap() {
        use crate::kagami::{ChangedSymbolBoundary, CrossBoundaryEdge};

        let boundary_syms: Vec<ChangedSymbolBoundary> = (0..25)
            .map(|i| ChangedSymbolBoundary {
                file: format!("src/module_{i}/handler.rs"),
                symbol: format!("Handler::handle_{i}"),
                kind: "method".to_string(),
                lang: "rust".to_string(),
                lines: [10 + i, 40 + i],
                direct_callers: 5 + i,
                direct_callees: 3,
                caller_examples: Vec::new(),
                external_caller_files: (0..6).map(|j| format!("src/caller_{i}_{j}.rs")).collect(),
                external_callee_files: vec![format!("src/db_{i}.rs")],
                bridges: vec![CrossBoundaryEdge {
                    direction: "caller".to_string(),
                    symbol: format!("fetchEndpoint{i}"),
                    file: format!("web/src/client_{i}.ts"),
                    lang: "ts".to_string(),
                    edge_kind: "wire_rpc".to_string(),
                    via_bridge: Some(format!("WireContract:/api/v1/item/{i}")),
                    cross_lang: true,
                }],
            })
            .collect();
        let dead_items: Vec<DeadScaffoldingItem> = (0..20)
            .map(|i| DeadScaffoldingItem {
                file: format!("src/dead_{i}.rs"),
                symbol: format!("unused_helper_{i}"),
                kind: "function".to_string(),
                reason: "unreferenced".to_string(),
                lines: [1 + i, 12 + i],
                confidence: Some("resolved".to_string()),
            })
            .collect();
        let similar_items: Vec<SimilarImplementationItem> = (0..15)
            .map(|i| SimilarImplementationItem {
                file_a: format!("src/dup_a_{i}.rs"),
                symbol_a: format!("compute_a_{i}"),
                lines_a: [10, 40],
                file_b: format!("src/dup_b_{i}.rs"),
                symbol_b: format!("compute_b_{i}"),
                lines_b: [20, 50],
                score: 0.94,
            })
            .collect();

        let mut packet = ApproachContextPacket {
            pr_intent: ApproachPrIntent {
                pr_context: "x".repeat(4000),
                commit_subjects: vec!["feat: big change".to_string(); 30],
            },
            file_concentration: Vec::new(),
            kagami_boundary_map: KagamiBoundaryMap {
                changed_symbol_boundaries: Some(ChangedBoundarySummary {
                    total_changed_symbols: 25,
                    symbols_with_external_callers: 25,
                    symbols_with_bridges: 25,
                    symbols: boundary_syms,
                    truncated: false,
                }),
                dead_scaffolding: Some(DeadScaffoldingSummary {
                    total_dead: 20,
                    unreferenced: 20,
                    unreachable_clusters: 0,
                    items: dead_items,
                    truncated: false,
                }),
                similar_implementations: Some(SimilarImplementationsSummary {
                    total_pairs: 15,
                    items: similar_items,
                    truncated: false,
                }),
            },
            new_surface_inventory: NewSurfaceInventory {
                public_types: vec![
                    "a/very/long/path/to/some/module/file.rs: pub struct Foo"
                        .repeat(3);
                    40
                ],
                unsafe_and_syscalls: vec![
                        "b/very/long/path/to/some/module/file.rs: unsafe { libc::openat() }"
                            .repeat(3);
                        30
                    ],
                routes: Vec::new(),
                manifest_deltas: Vec::new(),
            },
            repo_primitives: RepoPrimitives {
                manifests: vec!["m".repeat(5000); 3],
            },
        };
        let serialized = serialize_bounded_packet(&mut packet, MAX_CONTEXT_PACKET_BYTES).unwrap();
        assert!(serialized.len() <= MAX_CONTEXT_PACKET_BYTES);

        // Proportional trimming must preserve all three Kagami sections (not null them out prematurely)
        let b = packet
            .kagami_boundary_map
            .changed_symbol_boundaries
            .as_ref()
            .expect("changed_symbol_boundaries must survive proportional trimming");
        assert!(!b.symbols.is_empty());
        assert_eq!(b.total_changed_symbols, 25);
        assert!(b.truncated);

        let d = packet
            .kagami_boundary_map
            .dead_scaffolding
            .as_ref()
            .expect("dead_scaffolding must survive proportional trimming");
        assert!(!d.items.is_empty());
        assert_eq!(d.total_dead, 20);
        assert!(d.truncated);

        let s = packet
            .kagami_boundary_map
            .similar_implementations
            .as_ref()
            .expect("similar_implementations must survive proportional trimming");
        assert!(!s.items.is_empty());
        assert_eq!(s.total_pairs, 15);
        assert!(s.truncated);
    }

    #[test]
    fn test_surface_inventory_captures_attribute_routes() {
        let diffs = git::PinnedDiff::parse(
            concat!(
                "diff --git a/src/http.rs b/src/http.rs\n",
                "@@ -0,0 +1,2 @@\n",
                "+#[get(\"/api/items\")]\n",
                "+pub struct ItemResponse { id: u64 }\n",
            )
            .into(),
        );
        let inv = build_new_surface_inventory(["src/http.rs"].into_iter(), &diffs);
        assert_eq!(inv.routes.len(), 1);
        assert!(inv.routes[0].contains("#[get("));
        assert_eq!(inv.public_types.len(), 1);
    }

    #[test]
    fn test_kagami_boundary_map_typed_parsing_from_raw_kagami_json() {
        let dead_val = json!({
            "total_dead": 2,
            "unreferenced": 2,
            "unreachable_clusters": 0,
            "symbols": [
                {
                    "symbol": "stale_helper",
                    "kind": "function",
                    "lang": "rust",
                    "file": "src/util.rs",
                    "span": { "start_line": 12, "end_line": 20 },
                    "reason": "unreferenced",
                    "confidence": "resolved"
                }
            ]
        });
        let sim_val = json!([
            {
                "score": 0.91234,
                "match_kind": "near",
                "symbol_a": "parse_a",
                "file_a": "src/a.rs",
                "lang_a": "rust",
                "span_a": { "start_line": 5, "end_line": 25 },
                "symbol_b": "parse_b",
                "file_b": "src/b.rs",
                "lang_b": "rust",
                "span_b": { "start_line": 10, "end_line": 30 },
                "ir_nodes_a": 24,
                "ir_nodes_b": 24,
                "reason": "similar"
            }
        ]);
        let dead = DeadScaffoldingSummary::from_kagami_value(&dead_val).expect("dead summary");
        assert_eq!(dead.total_dead, 2);
        assert_eq!(dead.items.len(), 1);
        assert_eq!(dead.items[0].symbol, "stale_helper");
        assert_eq!(dead.items[0].lines, [12, 20]);

        let sim = SimilarImplementationsSummary::from_kagami_value(&sim_val).expect("sim summary");
        assert_eq!(sim.total_pairs, 1);
        assert_eq!(sim.items[0].symbol_a, "parse_a");
        assert_eq!(sim.items[0].score, 0.912);
    }

    #[test]
    fn test_resolve_approach_budget_scales_with_cli_and_honors_config_overrides() {
        let default_b = resolve_approach_budget(&BudgetsConfig::default(), 24, 14, 420);
        assert_eq!(default_b.stage_a_max_steps, 12);
        assert_eq!(default_b.stage_b_max_steps, 14);
        assert_eq!(default_b.stage_timeout_secs, 140);
        assert_eq!(default_b.total_cap_secs, 280);

        // Large CLI budgets scale up approach caps instead of staying stuck at 6/8 steps and 60/120s
        let scaled = resolve_approach_budget(&BudgetsConfig::default(), 64, 24, 1500);
        assert_eq!(scaled.stage_a_max_steps, 24);
        assert_eq!(scaled.stage_b_max_steps, 24);
        assert_eq!(scaled.stage_timeout_secs, 500);
        assert_eq!(scaled.total_cap_secs, 1000);

        // Explicit config overrides take precedence
        let cfg = BudgetsConfig {
            approach_stage_a_steps: Some(9),
            approach_stage_b_steps: Some(11),
            approach_stage_timeout_secs: Some(95),
            approach_total_timeout_secs: Some(190),
            ..Default::default()
        };
        let overridden = resolve_approach_budget(&cfg, 64, 24, 1500);
        assert_eq!(overridden.stage_a_max_steps, 9);
        assert_eq!(overridden.stage_b_max_steps, 11);
        assert_eq!(overridden.stage_timeout_secs, 95);
        assert_eq!(overridden.total_cap_secs, 190);
    }
}
