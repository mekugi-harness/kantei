use crate::approach_gate::{FileGateSummary, GateEvaluation};
use crate::auth::{ResolvedAuth, ServiceTier};
use crate::git;
use crate::runner::{self, RepoReadContext, StageConfig, ToolProfile};
use crate::types::{
    ApproachCurrentCost, ApproachEstimatedReduction, ApproachFinding, ApproachMeta,
    ApproachProposedAlternative, ApproachSteelmanDefense, DecisionEntry, UsageSummary,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const MAX_CONTEXT_PACKET_BYTES: usize = 18 * 1024;
const MAX_PR_CONTEXT_BYTES: usize = 4 * 1024;
const STAGE_A_MAX_STEPS: usize = 6;
const STAGE_B_MAX_STEPS: usize = 8;
const STAGE_TIMEOUT_MS: u64 = 60_000;
const TOTAL_APPROACH_CAP_SECS: u64 = 120;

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

#[derive(Debug, Clone, Serialize)]
pub struct KagamiBoundaryMap {
    pub dead_scaffolding: Value,
    pub similar_implementations: Value,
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
    pub usage: UsageSummary,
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
    let est = stage_b.refined_reduction.unwrap_or(cand.estimated_reduction);
    if !satisfies_reduction_invariant(&est) {
        return Err(format!(
            "failed reduction invariant (loc={}%, state={}%, eliminates_failure_class={})",
            est.loc_reduction_pct, est.state_reduction_pct, est.eliminates_failure_class
        ));
    }
    if stage_b.steelman_defense_considered.strongest_defense.trim().is_empty()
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

pub fn build_new_surface_inventory(
    added_lines_by_file: &HashMap<String, Vec<String>>,
) -> NewSurfaceInventory {
    let mut public_types = Vec::new();
    let mut unsafe_and_syscalls = Vec::new();
    let mut routes = Vec::new();
    let mut manifest_deltas = Vec::new();

    let mut files: Vec<&String> = added_lines_by_file.keys().collect();
    files.sort();

    for path in files {
        let lines = &added_lines_by_file[path];
        let is_manifest = path.ends_with("Cargo.toml")
            || path.ends_with("package.json")
            || path.ends_with("go.mod");
        for raw in lines {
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
        if !git::file_exists_at_ref(repo, head_sha, path) {
            continue;
        }
        if let Ok(content) = git::read_file_at_ref(repo, head_sha, path, 1, 140) {
            let compact = truncate_utf8(&content, 1600);
            manifests.push(format!("=== {path} ===\n{compact}"));
        }
    }
    RepoPrimitives { manifests }
}

pub fn build_context_packet(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
    pr_context_text: &str,
    gate_eval: &GateEvaluation,
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
) -> ApproachContextPacket {
    let pr_intent = ApproachPrIntent {
        pr_context: truncate_utf8(pr_context_text.trim(), MAX_PR_CONTEXT_BYTES),
        commit_subjects: git::commit_subjects(repo, base_sha, head_sha, 30),
    };
    let file_concentration = gate_eval.file_summaries.iter().take(25).cloned().collect();
    let kagami_boundary_map = KagamiBoundaryMap {
        dead_scaffolding: kagami_dead.cloned().unwrap_or(Value::Null),
        similar_implementations: kagami_similar.cloned().unwrap_or(Value::Null),
    };
    let new_surface_inventory = build_new_surface_inventory(&gate_eval.added_lines_by_file);
    let repo_primitives = collect_repo_primitives(repo, head_sha);

    ApproachContextPacket {
        pr_intent,
        file_concentration,
        kagami_boundary_map,
        new_surface_inventory,
        repo_primitives,
    }
}

/// Serializes ApproachContextPacket strictly within max_bytes (18 KB) without raw diffs.
pub fn serialize_bounded_packet(
    packet: &mut ApproachContextPacket,
    max_bytes: usize,
) -> Result<String> {
    let mut encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }
    packet.kagami_boundary_map.similar_implementations = Value::Null;
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }
    packet.kagami_boundary_map.dead_scaffolding = Value::Null;
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }
    for m in &mut packet.repo_primitives.manifests {
        *m = truncate_utf8(m, 600);
    }
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }
    packet.new_surface_inventory.public_types.truncate(15);
    packet.new_surface_inventory.unsafe_and_syscalls.truncate(15);
    packet.new_surface_inventory.routes.truncate(10);
    packet.new_surface_inventory.manifest_deltas.truncate(10);
    packet.repo_primitives.manifests.truncate(2);
    encoded = serde_json::to_string(packet)?;
    if encoded.len() <= max_bytes {
        return Ok(encoded);
    }
    packet.pr_intent.pr_context = truncate_utf8(&packet.pr_intent.pr_context, 1500);
    packet.file_concentration.truncate(15);
    encoded = serde_json::to_string(packet)?;
    if encoded.len() > max_bytes {
        packet.repo_primitives.manifests.clear();
        packet.pr_intent.commit_subjects.truncate(10);
        encoded = serde_json::to_string(packet)?;
    }
    // Final deterministic pruning loop to guarantee <= max_bytes even on huge surface inventories
    while encoded.len() > max_bytes {
        if !packet.pr_intent.commit_subjects.is_empty() {
            packet.pr_intent.commit_subjects.pop();
        } else if !packet.new_surface_inventory.manifest_deltas.is_empty() {
            packet.new_surface_inventory.manifest_deltas.pop();
        } else if !packet.new_surface_inventory.routes.is_empty() {
            packet.new_surface_inventory.routes.pop();
        } else if !packet.new_surface_inventory.unsafe_and_syscalls.is_empty() {
            packet.new_surface_inventory.unsafe_and_syscalls.pop();
        } else if !packet.new_surface_inventory.public_types.is_empty() {
            packet.new_surface_inventory.public_types.pop();
        } else if packet.file_concentration.len() > 1 {
            packet.file_concentration.pop();
        } else if !packet.pr_intent.pr_context.is_empty() {
            packet.pr_intent.pr_context.clear();
        } else if !packet.file_concentration.is_empty() {
            packet.file_concentration.clear();
        } else {
            bail!(
                "ApproachContextPacket still exceeds {} bytes ({} bytes) after pruning",
                max_bytes,
                encoded.len()
            );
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
Available API: `tools.read_file({ path, start_line?, end_line?, ref? })` (default 120-line window), `tools.rg({ pattern, path_glob?, ref?, max_matches? })`, `tools.list_files({ prefix?, limit? })`, `tools.kagami_blast_radius({ file, symbol?, depth?, direction?, include_env?, no_tests?, no_docs?, no_cross_lang?, ref? })` (`symbol` optional for `.md`/`.markdown`, defaults to `<doc>`), `tools.git_diff({ path? })`, and `text(value)`.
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

fn extract_json_object(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("\x60\x60\x60json")
        && let Some(end) = rest.rfind("\x60\x60\x60")
    {
        return rest[..end].trim();
    } else if let Some(rest) = s.strip_prefix("\x60\x60\x60")
        && let Some(end) = rest.rfind("\x60\x60\x60")
    {
        return rest[..end].trim();
    }
    if let (Some(start), Some(end)) = (s.find('{'), s.rfind('}'))
        && end > start
    {
        return &s[start..=end];
    }
    s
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
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
    round_number: usize,
    prod_lines_added: usize,
    overall_deadline: Instant,
    llm_sem: Arc<tokio::sync::Semaphore>,
) -> ApproachOutcome {
    let mut total_usage = UsageSummary::default();
    let approach_deadline =
        overall_deadline.min(Instant::now() + Duration::from_secs(TOTAL_APPROACH_CAP_SECS));

    let run_res = run_approach_inner(
        auth,
        model,
        service_tier,
        thinking_effort,
        read_ctx,
        pr_context_text,
        gate_eval,
        kagami_dead,
        kagami_similar,
        round_number,
        prod_lines_added,
        approach_deadline,
        llm_sem,
        &mut total_usage,
    )
    .await;

    match run_res {
        Ok((findings, candidates_proposed, candidates_dropped, dropped_log_entries, had_err)) => {
            let candidates_upheld = findings.len();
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
                        Some("partial stage error or budget exhaustion in Approach Challenger".to_string())
                    } else {
                        None
                    },
                },
                dropped_log_entries,
                usage: total_usage,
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
            usage: total_usage,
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
    kagami_dead: Option<&Value>,
    kagami_similar: Option<&Value>,
    round_number: usize,
    prod_lines_added: usize,
    approach_deadline: Instant,
    llm_sem: Arc<tokio::sync::Semaphore>,
    total_usage: &mut UsageSummary,
) -> Result<(Vec<ApproachFinding>, usize, usize, Vec<DecisionEntry>, bool)> {
    let mut packet = build_context_packet(
        &read_ctx.repo,
        &read_ctx.base_sha,
        &read_ctx.head_sha,
        pr_context_text,
        gate_eval,
        kagami_dead,
        kagami_similar,
    );
    let packet_json = serialize_bounded_packet(&mut packet, MAX_CONTEXT_PACKET_BYTES)?;
    let stage_a_rem = approach_deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    if stage_a_rem < 5_000 {
        bail!("insufficient time budget remaining for Approach Challenger Stage A");
    }
    let stage_a_cfg = StageConfig {
        auth: auth.clone(),
        model: model.to_string(),
        service_tier,
        thinking_effort: thinking_effort.to_string(),
        max_steps: STAGE_A_MAX_STEPS,
        timeout_ms: stage_a_rem.min(STAGE_TIMEOUT_MS),
        initial_turn_state: None,
    };
    let schema_a_str = serde_json::to_string(&stage_a_schema())?;
    let stage_a_input = format!(
        "Gate Reasons: {:?}\n\nZoom-Out Context Packet (JSON, raw unified diffs intentionally omitted):\n{packet_json}\n\nReturn ONLY a raw JSON object matching this schema:\n{schema_a_str}",
        gate_eval.decision.reasons
    );
    let stage_a_out = {
        let _permit = llm_sem.clone().acquire_owned().await?;
        runner::run_stage_with_profile(
            &stage_a_cfg,
            Arc::clone(&read_ctx),
            STAGE_A_SYSTEM_INSTRUCTIONS.to_string(),
            stage_a_input,
            true,
            ToolProfile::ApproachStageA,
            None,
            None,
            format!("kantei-approach-a-{}", read_ctx.head_sha),
        )
        .await
        .context("Approach Challenger Stage A failed")?
    };
    add_usage(total_usage, &stage_a_out.usage);
    let mut had_err = stage_a_out.budget_exhausted;

    let mut stage_a_parsed: StageAResponse =
        serde_json::from_str(extract_json_object(&stage_a_out.text))
            .with_context(|| format!("parse Approach Stage A JSON: {}", stage_a_out.text))?;
    stage_a_parsed.candidates.truncate(2);
    let candidates_proposed = stage_a_parsed.candidates.len();
    if candidates_proposed == 0 {
        return Ok((Vec::new(), 0, 0, Vec::new(), had_err));
    }

    // Stage B: Parallel per-candidate Steelman / Falsifier with FULL read-only Code Mode (including git_diff)
    let schema_b_str = serde_json::to_string(&stage_b_schema())?;
    let mut handles = Vec::new();
    for (idx, cand) in stage_a_parsed.candidates.into_iter().enumerate() {
        let rem_ms = approach_deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if rem_ms < 5_000 {
            had_err = true;
            break;
        }
        let cfg_b = StageConfig {
            auth: auth.clone(),
            model: model.to_string(),
            service_tier,
            thinking_effort: thinking_effort.to_string(),
            max_steps: STAGE_B_MAX_STEPS,
            timeout_ms: rem_ms.min(STAGE_TIMEOUT_MS),
            initial_turn_state: None,
        };
        let rctx = Arc::clone(&read_ctx);
        let pjson = packet_json.clone();
        let sb_schema = schema_b_str.clone();
        let cand_json = serde_json::to_string_pretty(&cand)?;
        let head_sha = read_ctx.head_sha.clone();
        let sem_b = Arc::clone(&llm_sem);
        handles.push(tokio::spawn(async move {
            let _permit = match sem_b.acquire_owned().await {
                Ok(p) => p,
                Err(e) => return (cand, Err(anyhow::anyhow!("llm semaphore closed: {e}"))),
            };
            let input_b = format!(
                "Zoom-Out Context Packet:\n{pjson}\n\nStage A Candidate #{idx} to Steelman / Falsify:\n{cand_json}\n\nInspect the actual diff (tools.git_diff), callers, and tests to defend the PR author's design. Return ONLY a raw JSON object matching this schema:\n{sb_schema}"
            );
            let out = runner::run_stage_with_profile(
                &cfg_b,
                rctx,
                STAGE_B_SYSTEM_INSTRUCTIONS.to_string(),
                input_b,
                true,
                ToolProfile::FullReadOnly,
                None,
                None,
                format!("kantei-approach-b-{head_sha}-{idx}"),
            )
            .await;
            (cand, out)
        }));
    }

    let mut findings = Vec::new();
    let mut dropped_log_entries = Vec::new();
    let mut candidates_dropped = 0;
    let now_rfc3339 = OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default();

    for handle in handles {
        let (cand, res) = match handle.await {
            Ok(pair) => pair,
            Err(_) => {
                had_err = true;
                candidates_dropped += 1;
                continue;
            }
        };
        let out = match res {
            Ok(o) => o,
            Err(_) => {
                had_err = true;
                candidates_dropped += 1;
                continue;
            }
        };
        add_usage(total_usage, &out.usage);
        if out.budget_exhausted {
            had_err = true;
        }
        let parsed: StageBResponse = match serde_json::from_str(extract_json_object(&out.text)) {
            Ok(p) => p,
            Err(_) => {
                had_err = true;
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
                    file: first_file,
                    summary: format!("Approach candidate dropped: {summary_for_log} ({drop_reason})"),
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
        had_err,
    ))
}

fn add_usage(total: &mut UsageSummary, delta: &UsageSummary) {
    total.input_tokens += delta.input_tokens;
    total.cached_input_tokens += delta.cached_input_tokens;
    total.output_tokens += delta.output_tokens;
    total.total_tokens += delta.total_tokens;
    total.stage_calls += delta.stage_calls;
    total.code_mode_calls += delta.code_mode_calls;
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
            failure_class_risk: "Unbounded lexical edge-case spiral across JS/Shell/Python".to_string(),
            proposed_alternative: ApproachProposedAlternative {
                summary: "Use post-completion OS diff capture or structured patch tool".to_string(),
                abstraction_boundary: "OS write observer / structured tool boundary".to_string(),
                grounded_primitives: vec!["codex-exec-track".to_string()],
                implementation_sketch: "Emit preview from apply_patch or settle on turn/completed".to_string(),
            },
            tradeoffs: vec!["No token-by-token provisional preview for raw bash redirections".to_string()],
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
        let promoted = promote_stage_b_candidate("A-001".to_string(), strong_cand, uphold2).unwrap();
        assert!(!promoted.blocking);
        assert_eq!(promoted.id, "A-001");

        // Unknown decision strings must fail deserialization (fail-closed under --approach)
        let bad_json = r#"{"decision":"uphold","drop_reason":"","steelman_defense_considered":{"strongest_defense":"a","why_alternative_still_wins":"b"},"refined_reduction":null}"#;
        assert!(serde_json::from_str::<StageBResponse>(bad_json).is_err());
    }

    #[test]
    fn test_packet_respects_18kb_cap() {
        let mut packet = ApproachContextPacket {
            pr_intent: ApproachPrIntent {
                pr_context: "x".repeat(4000),
                commit_subjects: vec!["feat: big change".to_string(); 30],
            },
            file_concentration: Vec::new(),
            kagami_boundary_map: KagamiBoundaryMap {
                dead_scaffolding: json!({ "blob": "d".repeat(12000) }),
                similar_implementations: json!({ "blob": "s".repeat(12000) }),
            },
            new_surface_inventory: NewSurfaceInventory {
                public_types: vec!["a/very/long/path/to/some/module/file.rs: pub struct Foo".repeat(3); 40],
                unsafe_and_syscalls: vec!["b/very/long/path/to/some/module/file.rs: unsafe { libc::openat() }".repeat(3); 30],
                routes: Vec::new(),
                manifest_deltas: Vec::new(),
            },
            repo_primitives: RepoPrimitives {
                manifests: vec!["m".repeat(5000); 3],
            },
        };
        let serialized = serialize_bounded_packet(&mut packet, MAX_CONTEXT_PACKET_BYTES).unwrap();
        assert!(serialized.len() <= MAX_CONTEXT_PACKET_BYTES);
    }

    #[test]
    fn test_surface_inventory_captures_attribute_routes() {
        let mut map = HashMap::new();
        map.insert(
            "src/http.rs".to_string(),
            vec![
                "#[get(\"/api/items\")]".to_string(),
                "pub struct ItemResponse { id: u64 }".to_string(),
            ],
        );
        let inv = build_new_surface_inventory(&map);
        assert_eq!(inv.routes.len(), 1);
        assert!(inv.routes[0].contains("#[get("));
        assert_eq!(inv.public_types.len(), 1);
    }
}
