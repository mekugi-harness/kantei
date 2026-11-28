use crate::approach;
use crate::approach_gate::{self, ApproachMode};
use crate::auth::{self, ResolvedAuth, ServiceTier};
use crate::decision_log;
use crate::git;
use crate::kagami::KagamiClient;
use crate::prompts;
use crate::repro::{self, ReproProposal, SandboxMode};
use crate::runner::{self, RepoReadContext, StageConfig};
use crate::ui::{self, UiRequirement};
use crate::types::{
    ApproachGateDecision, ApproachMeta, BloatCandidate, BlockingFinding, DecisionEntry,
    DocWordingFinding, FindingProof, PerfFinding, RejectedFinding, ReviewReport, RoutingInfo,
    StaticGateReport, TargetInfo, TestQualityFinding, UiMeta, UsageSummary, Verdict,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Debug)]
pub struct PreflightError(pub String);

impl fmt::Display for PreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PreflightError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyReproMode { Auto, Always, Never }

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub repo: PathBuf,
    pub base_ref: Option<String>,
    pub head_ref: String,
    pub pr_context_path: Option<PathBuf>,
    pub decision_log_path: Option<PathBuf>,
    pub kagami_bin: Option<String>,
    pub verify_repro: VerifyReproMode,
    pub sandbox: SandboxMode,
    pub sandbox_image: String,
    pub no_static_gates: bool,
    pub skip_browser: bool,
    pub approach_mode: ApproachMode,
    pub model: String,
    pub falsifier_model: Option<String>,
    pub auditor_model: Option<String>,
    pub service_tier: ServiceTier,
    pub thinking_effort: Option<String>,
    pub max_critic_steps: usize,
    pub max_falsifier_steps: usize,
    pub timeout_secs: u64,
    pub auth: ResolvedAuth,
}

#[derive(Debug, Deserialize)]
struct CriticCandidate {
    channel: String, category: String, severity: String, file: String,
    lines: [usize; 2], summary: String, initial_evidence: String,
}
#[derive(Debug, Deserialize)]
struct CriticDocNote { file: String, lines: [usize; 2], summary: String }
#[derive(Debug, Deserialize)]
struct CriticPerfNote {
    file: String,
    lines: [usize; 2],
    kind: String,
    hot_path: String,
    summary: String,
    suggested_fix: String,
}
#[derive(Debug, Deserialize)]
struct CriticTestQualityNote {
    file: String,
    lines: [usize; 2],
    kind: String,
    test_name: String,
    summary: String,
    suggested_fix: String,
}
#[derive(Debug, Deserialize)]
struct CriticResponse {
    candidates: Vec<CriticCandidate>,
    doc_and_wording_findings: Vec<CriticDocNote>,
    #[serde(default)]
    perf_findings: serde_json::Value,
    #[serde(default)]
    test_quality_findings: serde_json::Value,
}
#[derive(Debug, Deserialize)]
struct FalsifierResponse {
    decision: String, rejection_reason: String, notes: String,
    proof_type: String, evidence: String, test_patch: String,
}
#[derive(Debug, Deserialize)]
struct AuditorCandidate {
    source: String, file: String, lines: [usize; 2], kind: String,
    rationale: String, estimated_loc_saved: usize,
}
#[derive(Debug, Deserialize)]
struct AuditorResponse { bloat_candidates: Vec<AuditorCandidate> }

/// Enforces ADR-0002 proof policy for reachability_trace vs repro_test.
pub fn is_reachability_trace_allowed(channel: &str, mode: VerifyReproMode) -> bool {
    match mode {
        VerifyReproMode::Always => false,
        VerifyReproMode::Auto => channel != "local_control_flow",
        VerifyReproMode::Never => true,
    }
}

const VALID_PERF_KINDS: &[&str] = &[
    "redundant_allocation",
    "full_pass_rescan",
    "repeated_work_in_loop",
    "unnecessary_clone",
    "blocking_on_hot_path",
];

const VALID_TEST_QUALITY_KINDS: &[&str] = &[
    "tautological_test",
    "change_detector_test",
    "redundant_test_case",
    "slow_or_sleep_test",
];

fn filter_perf_findings<F>(raw: serde_json::Value, mut file_exists: F) -> Vec<PerfFinding>
where
    F: FnMut(&str) -> bool,
{
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| serde_json::from_value::<CriticPerfNote>(v.clone()).ok())
        .filter(|p| {
            let file = p.file.trim();
            let kind = p.kind.trim();
            !file.is_empty()
                && !p.hot_path.trim().is_empty()
                && VALID_PERF_KINDS.contains(&kind)
                && file_exists(file)
        })
        .enumerate()
        .map(|(i, p)| PerfFinding {
            id: format!("P-{:03}", i + 1),
            file: p.file.trim().to_string(),
            lines: p.lines,
            kind: p.kind.trim().to_string(),
            hot_path: p.hot_path.trim().to_string(),
            summary: p.summary,
            suggested_fix: p.suggested_fix,
        })
        .collect()
}

fn filter_test_quality_findings<F>(raw: serde_json::Value, mut file_exists: F) -> Vec<TestQualityFinding>
where
    F: FnMut(&str) -> bool,
{
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| serde_json::from_value::<CriticTestQualityNote>(v.clone()).ok())
        .filter(|t| {
            let file = t.file.trim();
            let kind = t.kind.trim();
            !file.is_empty()
                && !t.test_name.trim().is_empty()
                && !t.summary.trim().is_empty()
                && VALID_TEST_QUALITY_KINDS.contains(&kind)
                && file_exists(file)
        })
        .enumerate()
        .map(|(i, t)| TestQualityFinding {
            id: format!("T-{:03}", i + 1),
            file: t.file.trim().to_string(),
            lines: t.lines,
            kind: t.kind.trim().to_string(),
            test_name: t.test_name.trim().to_string(),
            summary: t.summary.trim().to_string(),
            suggested_fix: t.suggested_fix.trim().to_string(),
        })
        .collect()
}

fn build_prioritized_diff_preview(repo: &std::path::Path, base_sha: &str, head_sha: &str, files: &[git::ChangedFile], budget: usize) -> Result<(String, Vec<String>, Vec<String>)> {
    let mut out = String::new();
    let mut truncated_prod = Vec::new();
    let mut truncated_tests = Vec::new();
    // Production files first (skip lockfiles/generated), then tests
    let mut ordered: Vec<&git::ChangedFile> = files.iter().collect();
    ordered.sort_by_key(|f| (f.is_test, is_generated_or_lock(&f.path)));
    for f in ordered {
        if is_generated_or_lock(&f.path) {
            continue;
        }
        let remaining = budget.saturating_sub(out.len());
        if remaining < 512 {
            if f.is_test {
                truncated_tests.push(f.path.clone());
            } else {
                truncated_prod.push(f.path.clone());
            }
            continue;
        }
        let piece = git::diff_text(repo, base_sha, head_sha, Some(&f.path), remaining)?;
        if piece.contains("[diff truncated;") {
            if f.is_test {
                truncated_tests.push(f.path.clone());
            } else {
                truncated_prod.push(f.path.clone());
            }
        }
        out.push_str(&piece);
        out.push('\n');
    }
    Ok((out, truncated_prod, truncated_tests))
}

fn is_generated_or_lock(path: &str) -> bool {
    path.ends_with(".lock")
        || path.ends_with("package-lock.json")
        || path.ends_with(".min.js")
        || path.ends_with("dist/runtime.mjs")
        || path.ends_with("dist/ui_probe.mjs")
}

fn extract_json_object(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("```json")
        && let Some(end) = rest.rfind("```")
    {
        return rest[..end].trim();
    } else if let Some(rest) = s.strip_prefix("```")
        && let Some(end) = rest.rfind("```")
    {
        return rest[..end].trim();
    }
    if let (Some(start), Some(end)) = (s.find('{'), s.rfind('}')) && end > start {
        return &s[start..=end];
    }
    s
}

pub fn build_routing_info(
    critic_model: &str,
    falsifier_model: &str,
    auditor_model: &str,
    explicit_effort: Option<&str>,
    service_tier: ServiceTier,
) -> RoutingInfo {
    let critic_effort = explicit_effort
        .map(str::to_string)
        .unwrap_or_else(|| auth::default_effort_for_model(critic_model).to_string());
    let falsifier_effort = explicit_effort
        .map(str::to_string)
        .unwrap_or_else(|| auth::default_effort_for_model(falsifier_model).to_string());
    RoutingInfo {
        critic_model: critic_model.to_string(),
        critic_effort,
        falsifier_model: falsifier_model.to_string(),
        falsifier_effort,
        auditor_model: auditor_model.to_string(),
        auditor_effort: "low".to_string(),
        service_tier: service_tier.as_cli_str().to_string(),
    }
}

pub async fn run_review(opts: RunOptions) -> Result<ReviewReport> {
    let falsifier_model = opts.falsifier_model.clone().unwrap_or_else(|| opts.model.clone());
    let auditor_model = opts.auditor_model.clone().unwrap_or_else(|| opts.model.clone());
    let routing = build_routing_info(
        &opts.model,
        &falsifier_model,
        &auditor_model,
        opts.thinking_effort.as_deref(),
        opts.service_tier,
    );
    let run_deadline = std::time::Instant::now() + Duration::from_secs(opts.timeout_secs.max(30));
    let base_ref = opts.base_ref.clone().unwrap_or_else(|| git::default_base_ref(&opts.repo));
    let base_sha = git::rev_parse(&opts.repo, &base_ref).with_context(|| format!("resolve base ref {base_ref}"))?;
    let head_sha = git::rev_parse(&opts.repo, &opts.head_ref).with_context(|| format!("resolve head ref {}", opts.head_ref))?;
    let files = git::changed_files(&opts.repo, &base_sha, &head_sha)?;
    let mut metrics = git::compute_metrics(&opts.repo, &base_sha, &head_sha, &files)?;
    let mut dlog = match &opts.decision_log_path { Some(p) => decision_log::load(p)?, None => Default::default() };
    let cb_files = decision_log::check_circuit_breaker(&dlog, &metrics);
    if !cb_files.is_empty() {
        metrics.circuit_breaker_triggered = true;
        metrics.circuit_breaker_files = cb_files;
    }
    let static_gates = StaticGateReport { status: if opts.no_static_gates { "skipped".to_string() } else { "not_configured".to_string() }, checks: Vec::new() };
    let default_approach_meta = ApproachMeta {
        status: if opts.approach_mode == ApproachMode::ForceOff {
            "disabled".to_string()
        } else {
            "gated_out".to_string()
        },
        gate: ApproachGateDecision {
            override_mode: opts.approach_mode.as_str().to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    if metrics.circuit_breaker_triggered {
        return Ok(ReviewReport {
            schema_version: "0.6".to_string(),
            target: TargetInfo { repo: runner::repo_display(&opts.repo), base_ref, head_ref: opts.head_ref, base_sha, head_sha },
            routing,
            verdict: Verdict::CircuitBreaker, static_gates, diff_metrics: metrics,
            blocking_findings: Vec::new(), doc_and_wording_findings: Vec::new(),
            perf_findings: Vec::new(), test_quality_findings: Vec::new(), bloat_candidates: Vec::new(), rejected_findings: Vec::new(),
            approach_findings: Vec::new(), approach_meta: default_approach_meta,
            ui_findings: Vec::new(), ui_meta: UiMeta::default(),
            usage: UsageSummary::default(),
        });
    }
    if files.is_empty() {
        return Ok(ReviewReport {
            schema_version: "0.6".to_string(),
            target: TargetInfo { repo: runner::repo_display(&opts.repo), base_ref, head_ref: opts.head_ref, base_sha, head_sha },
            routing,
            verdict: Verdict::Clean, static_gates, diff_metrics: metrics,
            blocking_findings: Vec::new(), doc_and_wording_findings: Vec::new(),
            perf_findings: Vec::new(), test_quality_findings: Vec::new(), bloat_candidates: Vec::new(), rejected_findings: Vec::new(),
            approach_findings: Vec::new(), approach_meta: default_approach_meta,
            ui_findings: Vec::new(), ui_meta: UiMeta::default(),
            usage: UsageSummary::default(),
        });
    }

    // Stage 0: Fail-fast browser preflight & deterministic UI/UX audit BEFORE spending any LLM tokens
    // Decide no-UI-changes and explicit --skip-browser BEFORE loading/validating .kantei.toml
    let (ui_findings, ui_meta) = if !ui::has_prod_ui_changes(&files) {
        (Vec::new(), UiRequirement::SkippedNoUiChanges.skipped_meta())
    } else if opts.skip_browser {
        (Vec::new(), UiRequirement::SkippedByFlag.skipped_meta())
    } else {
        let ui_cfg = ui::load_ui_config(&opts.repo, &head_sha)?;
        match ui::evaluate_ui_requirement(&files, ui_cfg, opts.skip_browser) {
            UiRequirement::Required(cfg) => {
                let repo_c = opts.repo.clone();
                let preflight = tokio::task::spawn_blocking(move || ui::preflight_browser(&repo_c)).await?;
                if !preflight.all_ok() {
                    return Err(PreflightError(preflight.format_stage0_error()).into());
                }
                let pw_path = preflight
                    .playwright_path
                    .clone()
                    .ok_or_else(|| PreflightError(preflight.format_stage0_error()))?;
                let chromium_path = preflight.chromium_path.clone();
                let repo_c2 = opts.repo.clone();
                let hsha = head_sha.clone();
                let ui_budget = run_deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_secs(90));
                tokio::task::spawn_blocking(move || {
                    ui::run_ui_audit(&repo_c2, &hsha, &cfg, &pw_path, chromium_path.as_deref(), ui_budget)
                })
                .await??
            }
            other => (Vec::new(), other.skipped_meta()),
        }
    };

    let kagami = KagamiClient::discover(opts.kagami_bin.as_deref());
    let prod_paths: Vec<String> = files.iter().filter(|f| !f.is_test).map(|f| f.path.clone()).collect();
    let kagami_dead = kagami.dead_for_paths(&opts.repo, &prod_paths);
    let kagami_similar = kagami.similar_for_paths(&opts.repo, &prod_paths);
    let gate_eval = approach_gate::evaluate_gate_for_repo(&opts.repo, &base_sha, &head_sha, opts.approach_mode, &files)?;
    let (diff_preview, truncated_prod, truncated_tests) = build_prioritized_diff_preview(&opts.repo, &base_sha, &head_sha, &files, 96 * 1024)?;
    let pr_context_text = match &opts.pr_context_path {
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("read pr_context {}", p.display()))?,
        None => String::new(),
    };
    let read_ctx = Arc::new(RepoReadContext { repo: opts.repo.clone(), base_sha: base_sha.clone(), head_sha: head_sha.clone(), kagami: kagami.clone() });
    let mut total_usage = UsageSummary::default();

    // Shared cacheable prefix across ALL stages: identical instructions + tools + cache_key + diff prefix
    let shared_cache_key = format!("kantei-{head_sha}");
    let file_list = files.iter().map(|f| format!("- {} ({}, +{} -{}{})", f.path, f.status, f.added, f.deleted, if f.is_test { ", test" } else { "" })).collect::<Vec<_>>().join("\n");
    let mut trunc_note = String::new();
    if !truncated_prod.is_empty() {
        trunc_note.push_str(&format!(
            "\n\nTRUNCATED PRODUCTION FILES (fetch these via Promise.all(paths.map(p => tools.git_diff({{ path: p }}))) on turn 1):\n{}",
            truncated_prod.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
        ));
    }
    if !truncated_tests.is_empty() {
        trunc_note.push_str(&format!(
            "\n\nTRUNCATED TEST FILES (fetch via tools.git_diff({{ path }}) if needed for test_quality_findings):\n{}",
            truncated_tests.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n")
        ));
    }
    let shared_diff_prefix = format!("Target diff: {base_sha}..{head_sha}\n\nChanged files:\n{file_list}{trunc_note}\n\nUnified diff:\n{diff_preview}");

    // Stage 1: Scoped Critic (blind to pr_context and decision_log)
    let critic_schema_str = serde_json::to_string(&prompts::critic_schema())?;
    let critic_input = format!("{shared_diff_prefix}\n\n=== STAGE ROLE ===\n{}\n\nReturn ONLY a raw JSON object matching this schema:\n{critic_schema_str}", prompts::CRITIC_INSTRUCTIONS);
    let remaining_ms = run_deadline.saturating_duration_since(std::time::Instant::now()).as_millis().max(15_000) as u64;
    let critic_cfg = StageConfig { auth: opts.auth.clone(), model: opts.model.clone(), service_tier: opts.service_tier, thinking_effort: routing.critic_effort.clone(), max_steps: opts.max_critic_steps, timeout_ms: remaining_ms };
    let critic_out = runner::run_stage(&critic_cfg, Arc::clone(&read_ctx), prompts::SHARED_SYSTEM_INSTRUCTIONS.to_string(), critic_input, true, None, None, shared_cache_key.clone()).await.context("critic stage failed")?;
    add_usage(&mut total_usage, &critic_out.usage);
    let mut had_stage_error = critic_out.budget_exhausted;
    let critic_parsed: CriticResponse = serde_json::from_str(extract_json_object(&critic_out.text)).with_context(|| format!("parse critic JSON: {}", critic_out.text))?;
    let doc_findings: Vec<DocWordingFinding> = critic_parsed.doc_and_wording_findings.into_iter().enumerate().map(|(i, d)| DocWordingFinding { id: format!("D-{:03}", i + 1), file: d.file, lines: d.lines, summary: d.summary }).collect();
    let perf_findings = filter_perf_findings(critic_parsed.perf_findings, |file| {
        git::file_exists_at_ref(&opts.repo, &head_sha, file)
            || git::file_exists_at_ref(&opts.repo, &base_sha, file)
    });
    let test_quality_findings = filter_test_quality_findings(critic_parsed.test_quality_findings, |file| {
        git::file_exists_at_ref(&opts.repo, &head_sha, file)
            || git::file_exists_at_ref(&opts.repo, &base_sha, file)
    });

    let mut lcf_per_file: HashMap<String, usize> = HashMap::new();
    let mut capped_candidates = Vec::new();
    let mut rejected_findings = Vec::new();
    for cand in critic_parsed.candidates {
        if cand.channel == "local_control_flow" {
            let count = lcf_per_file.entry(cand.file.clone()).or_insert(0);
            if *count >= 3 {
                rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: "complexity_not_justified".to_string(), notes: "Dropped by local_control_flow per-file cap (3)".to_string() });
                continue;
            }
            *count += 1;
        }
        capped_candidates.push(cand);
    }

    // Stage 2: Parallel Per-Finding Skeptical Falsifier
    let falsifier_schema_str = serde_json::to_string(&prompts::falsifier_schema())?;
    // Exclude approach_dropped entries so architectural drops do not pollute correctness falsification
    let mut correctness_dlog = dlog.clone();
    correctness_dlog.entries.retain(|e| e.outcome != "approach_dropped");
    let decision_log_json = serde_json::to_string_pretty(&correctness_dlog)?;
    let mut handles = Vec::new();
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    for (idx, cand) in capped_candidates.into_iter().enumerate() {
        let permit = sem.clone().acquire_owned().await?;
        let rem_ms = run_deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
        if rem_ms < 5_000 {
            had_stage_error = true;
            break;
        }
        let fcfg = StageConfig { auth: opts.auth.clone(), model: falsifier_model.clone(), service_tier: opts.service_tier, thinking_effort: routing.falsifier_effort.clone(), max_steps: opts.max_falsifier_steps, timeout_ms: rem_ms };
        let rctx = Arc::clone(&read_ctx);
        let pr_ctx = pr_context_text.clone();
        let dlog_str = decision_log_json.clone();
        let diff_prefix = shared_diff_prefix.clone();
        let ckey = shared_cache_key.clone();
        let fschema = falsifier_schema_str.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let f_input = format!("{diff_prefix}\n\n=== STAGE ROLE ===\n{}\n\nCandidate #{idx}:\n- channel: {}\n- category: {}\n- severity: {}\n- file: {}:{}-{}\n- summary: {}\n- critic_evidence: {}\n\nPR Context (intent, non-goals, stacked-PR boundaries):\n{}\n\nDecision Log (prior rounds):\n{dlog_str}\n\nReturn ONLY a raw JSON object matching this schema:\n{fschema}", prompts::FALSIFIER_INSTRUCTIONS, cand.channel, cand.category, cand.severity, cand.file, cand.lines[0], cand.lines[1], cand.summary, cand.initial_evidence, if pr_ctx.is_empty() { "(none provided)" } else { pr_ctx.as_str() });
            let out = runner::run_stage(&fcfg, rctx, prompts::SHARED_SYSTEM_INSTRUCTIONS.to_string(), f_input, true, None, None, ckey).await;
            (cand, out)
        }));
    }

    let mut blocking_findings = Vec::new();
    let mut new_log_entries = Vec::new();
    for handle in handles {
        let (cand, res) = match handle.await {
            Ok(pair) => pair,
            Err(_) => { had_stage_error = true; continue; }
        };
        let out = match res {
            Ok(o) => o,
            Err(e) => {
                // Fail closed per ADR-0001 (F-004): stage failure must yield Verdict::Incomplete
                had_stage_error = true;
                rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: "unverified_repro".to_string(), notes: format!("Falsifier stage error: {e}") });
                continue;
            }
        };
        add_usage(&mut total_usage, &out.usage);
        if out.budget_exhausted { had_stage_error = true; }
        let parsed: FalsifierResponse = match serde_json::from_str(extract_json_object(&out.text)) {
            Ok(p) => p,
            Err(e) => {
                had_stage_error = true;
                rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: "unverified_repro".to_string(), notes: format!("Invalid falsifier JSON: {e}") });
                continue;
            }
        };
        match parsed.decision.as_str() {
            "survived" => {}
            "rejected" => {
                let reason = if parsed.rejection_reason.is_empty() { "unreachable".to_string() } else { parsed.rejection_reason };
                rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: reason, notes: parsed.notes });
                continue;
            }
            other => {
                had_stage_error = true;
                rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: "unverified_repro".to_string(), notes: format!("Invalid falsifier decision: {other}") });
                continue;
            }
        }
        let finding_id = format!("F-{:03}", blocking_findings.len() + 1);
        let (proof_type, verified, evidence, demote_reason) = if parsed.proof_type == "repro_test" {
            match opts.verify_repro {
                VerifyReproMode::Never => {
                    if parsed.evidence.trim().is_empty() && parsed.test_patch.trim().is_empty() {
                        ("repro_test".to_string(), false, String::new(), Some("empty repro_test evidence and test_patch".to_string()))
                    } else {
                        ("repro_test".to_string(), false, parsed.evidence, None)
                    }
                }
                VerifyReproMode::Auto | VerifyReproMode::Always => {
                    let proposal = ReproProposal { finding_id: finding_id.clone(), target_file: cand.file.clone(), test_patch: parsed.test_patch.clone() };
                    let repo_c = opts.repo.clone(); let bsha = base_sha.clone(); let hsha = head_sha.clone(); let sb = opts.sandbox;
                    let sb_img = opts.sandbox_image.clone();
                    let repro_budget = run_deadline.saturating_duration_since(std::time::Instant::now()).min(Duration::from_secs(90));
                    let outcome = tokio::task::spawn_blocking(move || repro::verify_repro(&repo_c, &bsha, &hsha, &proposal, sb, &sb_img, repro_budget)).await?;
                    if outcome.verified {
                        ("repro_test".to_string(), true, outcome.evidence, None)
                    } else {
                        if outcome.infra_error { had_stage_error = true; }
                        // F-002: Do not silently promote a failed repro into a verified trace
                        ("repro_test".to_string(), false, outcome.evidence, Some(outcome.failure_reason.unwrap_or_else(|| "repro failed".to_string())))
                    }
                }
            }
        } else if parsed.proof_type == "reachability_trace" && !parsed.evidence.trim().is_empty() {
            if !is_reachability_trace_allowed(&cand.channel, opts.verify_repro) {
                ("reachability_trace".to_string(), false, parsed.evidence, Some(format!("channel {} requires an executable repro_test under current --verify-repro mode", cand.channel)))
            } else if !git::file_exists_at_ref(&opts.repo, &head_sha, &cand.file) && !git::file_exists_at_ref(&opts.repo, &base_sha, &cand.file) {
                ("reachability_trace".to_string(), false, parsed.evidence, Some(format!("cited file {} does not exist at base or head", cand.file)))
            } else {
                // Reachability traces are statically traced (only executable repro_test sets verified=true)
                ("reachability_trace".to_string(), false, parsed.evidence, None)
            }
        } else {
            ("reachability_trace".to_string(), false, String::new(), Some("missing concrete proof".to_string()))
        };
        if let Some(reason_note) = demote_reason {
            rejected_findings.push(RejectedFinding { id: format!("R-{:03}", rejected_findings.len() + 1), file: cand.file, summary: cand.summary, rejection_reason: "unverified_repro".to_string(), notes: reason_note });
            continue;
        }
        let now_rfc3339 = OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default();
        new_log_entries.push(DecisionEntry { round: dlog.rounds + 1, file: cand.file.clone(), summary: cand.summary.clone(), outcome: "reported".to_string(), had_repro: proof_type == "repro_test" && verified, prod_loc_added: metrics.prod_lines_added, recorded_at: now_rfc3339 });
        blocking_findings.push(BlockingFinding { id: finding_id, channel: cand.channel, category: cand.category, severity: cand.severity, file: cand.file, lines: cand.lines, summary: cand.summary, proof: FindingProof { proof_type, verified, evidence }, falsifier_notes: parsed.notes });
    }

    // Stage 4: Subtractive Auditor (single-shot over diff + kagami dead/similar)
    let auditor_schema_str = serde_json::to_string(&prompts::auditor_schema())?;
    let aud_rem_ms = run_deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u64;
    let auditor_input = format!("{shared_diff_prefix}\n\n=== STAGE ROLE ===\n{}\n\nkagami dead (scoped to changed prod files):\n{}\n\nkagami similar (scoped to changed prod files):\n{}\n\nReturn ONLY a raw JSON object matching this schema:\n{auditor_schema_str}", prompts::AUDITOR_INSTRUCTIONS, kagami_dead.as_ref().map(|v| serde_json::to_string_pretty(v).unwrap_or_default()).unwrap_or_else(|| "null".to_string()), kagami_similar.as_ref().map(|v| serde_json::to_string_pretty(v).unwrap_or_default()).unwrap_or_else(|| "null".to_string()));
    let mut bloat_candidates = Vec::new();
    if aud_rem_ms >= 5_000 {
        let auditor_cfg = StageConfig { auth: opts.auth.clone(), model: auditor_model, service_tier: opts.service_tier, thinking_effort: routing.auditor_effort.clone(), max_steps: 2, timeout_ms: aud_rem_ms };
        if let Ok(aud_out) = runner::run_stage(&auditor_cfg, Arc::clone(&read_ctx), prompts::SHARED_SYSTEM_INSTRUCTIONS.to_string(), auditor_input, false, None, None, shared_cache_key).await {
        add_usage(&mut total_usage, &aud_out.usage);
        if let Ok(parsed) = serde_json::from_str::<AuditorResponse>(extract_json_object(&aud_out.text)) {
            bloat_candidates = parsed.bloat_candidates.into_iter().enumerate().map(|(i, b)| BloatCandidate { id: format!("B-{:03}", i + 1), source: b.source, file: b.file, lines: b.lines, kind: b.kind, rationale: b.rationale, estimated_loc_saved: b.estimated_loc_saved }).collect();
        }
        }
    }

    // Stage 5: Approach Challenger (SPEC-0002 — strictly advisory, non-blocking)
    let (approach_findings, approach_meta) = if gate_eval.decision.triggered {
        let outcome = approach::run_approach_pipeline(
            &opts.auth,
            &opts.model,
            opts.service_tier,
            &routing.critic_effort,
            Arc::clone(&read_ctx),
            &pr_context_text,
            &gate_eval,
            kagami_dead.as_ref(),
            kagami_similar.as_ref(),
            dlog.rounds + 1,
            metrics.prod_lines_added,
            run_deadline,
        )
        .await;
        add_usage(&mut total_usage, &outcome.usage);
        new_log_entries.extend(outcome.dropped_log_entries);
        if outcome.had_error && opts.approach_mode == ApproachMode::ForceOn {
            had_stage_error = true;
        }
        (outcome.findings, outcome.meta)
    } else {
        (
            Vec::new(),
            ApproachMeta {
                status: if opts.approach_mode == ApproachMode::ForceOff {
                    "disabled".to_string()
                } else {
                    "gated_out".to_string()
                },
                gate: gate_eval.decision,
                ..Default::default()
            },
        )
    };

    if let Some(p) = &opts.decision_log_path {
        decision_log::append_round_entries(&mut dlog, metrics.prod_lines_added, new_log_entries);
        decision_log::save(p, &dlog)?;
    }
    let verdict = if had_stage_error {
        Verdict::Incomplete
    } else if !blocking_findings.is_empty() {
        Verdict::Blocking
    } else {
        Verdict::Clean
    };
    Ok(ReviewReport {
        schema_version: "0.6".to_string(),
        target: TargetInfo { repo: runner::repo_display(&opts.repo), base_ref, head_ref: opts.head_ref, base_sha, head_sha },
        routing,
        verdict, static_gates, diff_metrics: metrics, blocking_findings, doc_and_wording_findings: doc_findings,
        perf_findings, test_quality_findings, bloat_candidates, rejected_findings, approach_findings, approach_meta, ui_findings, ui_meta, usage: total_usage,
    })
}

fn add_usage(total: &mut UsageSummary, delta: &UsageSummary) {
    total.input_tokens += delta.input_tokens; total.cached_input_tokens += delta.cached_input_tokens;
    total.output_tokens += delta.output_tokens; total.total_tokens += delta.total_tokens;
    total.stage_calls += delta.stage_calls; total.code_mode_calls += delta.code_mode_calls;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_filter_perf_findings() {
        let raw = r#"{
            "candidates": [],
            "doc_and_wording_findings": [],
            "perf_findings": [
                {
                    "file": "src/stream.rs",
                    "lines": [42, 55],
                    "kind": "redundant_allocation",
                    "hot_path": "per-delta SSE stream callback",
                    "summary": "Allocates a fresh Vec on every token delta",
                    "suggested_fix": "Reuse the caller buffer or push directly into the accumulator"
                },
                {
                    "file": "src/ghost.rs",
                    "lines": [10, 12],
                    "kind": "unnecessary_clone",
                    "hot_path": "inner loop",
                    "summary": "Clones string in nonexistent file",
                    "suggested_fix": "Borrow &str"
                },
                {
                    "file": "src/stream.rs",
                    "lines": [70, 74],
                    "kind": "full_pass_rescan",
                    "hot_path": "   ",
                    "summary": "Missing hot_path rationale",
                    "suggested_fix": "Track offset"
                },
                {
                    "file": "src/render.ts",
                    "lines": [18, 29],
                    "kind": "full_pass_rescan",
                    "hot_path": "per-render reactive effect",
                    "summary": "Rescans entire message list on every delta",
                    "suggested_fix": "Update only the active tail item"
                },
                {
                    "file": "src/stream.rs",
                    "lines": [90, 95],
                    "kind": "unknown_kind",
                    "hot_path": "inner loop",
                    "summary": "Unrecognized kind must be dropped",
                    "suggested_fix": "Drop it"
                }
            ]
        }"#;

        let parsed: CriticResponse = serde_json::from_str(extract_json_object(raw)).unwrap();
        let filtered = filter_perf_findings(parsed.perf_findings, |f| {
            f == "src/stream.rs" || f == "src/render.ts"
        });
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].id, "P-001");
        assert_eq!(filtered[0].file, "src/stream.rs");
        assert_eq!(filtered[0].lines, [42, 55]);
        assert_eq!(filtered[0].kind, "redundant_allocation");
        assert_eq!(filtered[0].hot_path, "per-delta SSE stream callback");
        assert_eq!(filtered[1].id, "P-002");
        assert_eq!(filtered[1].file, "src/render.ts");
        assert_eq!(filtered[1].kind, "full_pass_rescan");
    }

    #[test]
    fn test_critic_response_defaults_perf_findings_when_omitted() {
        let raw = r#"{"candidates": [], "doc_and_wording_findings": []}"#;
        let parsed: CriticResponse = serde_json::from_str(raw).unwrap();
        assert!(filter_perf_findings(parsed.perf_findings, |_| true).is_empty());
    }

    #[test]
    fn test_malformed_perf_finding_does_not_abort_critic_parse() {
        let raw = r#"{
            "candidates": [{
                "channel": "cross_file_contract",
                "category": "correctness",
                "severity": "P1",
                "file": "src/stream.rs",
                "lines": [10, 12],
                "summary": "Valid blocking candidate",
                "initial_evidence": "concrete trace"
            }],
            "doc_and_wording_findings": [],
            "perf_findings": [
                {
                    "file": "src/stream.rs",
                    "lines": [-1, 42],
                    "kind": "redundant_allocation",
                    "hot_path": "per-delta",
                    "summary": "Bad negative line number",
                    "suggested_fix": "Reuse buffer"
                },
                {
                    "file": "src/stream.rs",
                    "lines": [20, 30],
                    "kind": "unnecessary_clone",
                    "hot_path": "per-delta stream callback",
                    "summary": "Valid advisory note",
                    "suggested_fix": "Borrow slice"
                }
            ]
        }"#;
        let parsed: CriticResponse = serde_json::from_str(extract_json_object(raw)).unwrap();
        assert_eq!(parsed.candidates.len(), 1);
        let filtered = filter_perf_findings(parsed.perf_findings, |f| f == "src/stream.rs");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "P-001");
        assert_eq!(filtered[0].summary, "Valid advisory note");
    }

    #[test]
    fn test_parse_and_filter_test_quality_findings() {
        let raw = r#"{
            "candidates": [],
            "doc_and_wording_findings": [],
            "perf_findings": [],
            "test_quality_findings": [
                {
                    "file": "src/auth_test.rs",
                    "lines": [12, 28],
                    "kind": "tautological_test",
                    "test_name": "test_mock_returns_token",
                    "summary": "Asserts stubbed mock returns the exact token configured on line 14 without invoking auth logic",
                    "suggested_fix": "Delete this test or exercise the real token validation path"
                },
                {
                    "file": "src/ghost_test.rs",
                    "lines": [1, 10],
                    "kind": "tautological_test",
                    "test_name": "test_ghost",
                    "summary": "Nonexistent file must be dropped",
                    "suggested_fix": "Delete"
                },
                {
                    "file": "src/auth_test.rs",
                    "lines": [30, 40],
                    "kind": "change_detector_test",
                    "test_name": "   ",
                    "summary": "Empty test_name must be dropped",
                    "suggested_fix": "Delete"
                },
                {
                    "file": "src/auth_test.rs",
                    "lines": [42, 50],
                    "kind": "unknown_kind",
                    "test_name": "test_bad_kind",
                    "summary": "Unknown kind must be dropped",
                    "suggested_fix": "Delete"
                },
                {
                    "file": "src/router.rs",
                    "lines": [210, 235],
                    "kind": "change_detector_test",
                    "test_name": "test_internal_call_order",
                    "summary": "Asserts exact mock call sequence on private helper rather than observable HTTP response",
                    "suggested_fix": "Assert on the returned status and body instead of internal helper calls"
                }
            ]
        }"#;

        let parsed: CriticResponse = serde_json::from_str(extract_json_object(raw)).unwrap();
        let filtered = filter_test_quality_findings(parsed.test_quality_findings, |f| {
            f == "src/auth_test.rs" || f == "src/router.rs"
        });
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].id, "T-001");
        assert_eq!(filtered[0].kind, "tautological_test");
        assert_eq!(filtered[0].test_name, "test_mock_returns_token");
        assert_eq!(filtered[1].id, "T-002");
        assert_eq!(filtered[1].kind, "change_detector_test");
        assert_eq!(filtered[1].file, "src/router.rs");
    }

    #[test]
    fn test_malformed_test_quality_finding_does_not_abort_critic_parse() {
        let raw = r#"{
            "candidates": [],
            "doc_and_wording_findings": [],
            "perf_findings": [],
            "test_quality_findings": [
                {
                    "file": "src/router.rs",
                    "lines": [-5, 10],
                    "kind": "slow_or_sleep_test",
                    "test_name": "test_bad_lines",
                    "summary": "Negative line number",
                    "suggested_fix": "Remove sleep"
                },
                {
                    "file": "src/router.rs",
                    "lines": [80, 95],
                    "kind": "slow_or_sleep_test",
                    "test_name": "test_retry_backoff",
                    "summary": "Sleeps 5 real seconds to test pure backoff calculation",
                    "suggested_fix": "Test the backoff duration function directly without sleeping"
                }
            ]
        }"#;
        let parsed: CriticResponse = serde_json::from_str(extract_json_object(raw)).unwrap();
        let filtered = filter_test_quality_findings(parsed.test_quality_findings, |f| f == "src/router.rs");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "T-001");
        assert_eq!(filtered[0].test_name, "test_retry_backoff");
    }
}
