use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Clean,
    Blocking,
    CircuitBreaker,
    RedesignRequired,
    Incomplete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetInfo {
    pub repo: String,
    pub base_ref: String,
    pub head_ref: String,
    pub base_sha: String,
    pub head_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticCheckResult {
    pub name: String,
    pub command: String,
    pub passed: bool,
    pub exit_code: i32,
    pub output_excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticGateReport {
    pub status: String, // "passed" | "failed" | "skipped"
    pub checks: Vec<StaticCheckResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiffMetrics {
    pub files_changed: usize,
    pub prod_lines_added: usize,
    pub prod_lines_deleted: usize,
    pub prod_net_loc_delta: isize,
    pub test_lines_added: usize,
    pub test_lines_deleted: usize,
    pub branch_delta: isize,
    pub circuit_breaker_triggered: bool,
    pub circuit_breaker_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_finding_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_change: Option<RoundChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundChange {
    pub prior_prod_lines_added: usize,
    pub prod_net_loc_delta: Option<isize>,
    pub replacement_lines: Option<usize>,
    pub rewritten_files: Vec<String>,
    pub repeated_rewrites: Vec<String>,
    pub unverified_blockers: usize,
    pub redesign_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingProof {
    #[serde(rename = "type")]
    pub proof_type: String, // "repro_test" | "reachability_trace"
    pub verified: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockingFinding {
    pub id: String,
    pub channel: String,
    pub category: String,
    pub severity: String,
    pub file: String,
    pub lines: [usize; 2],
    pub summary: String,
    pub proof: FindingProof,
    pub falsifier_notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocWordingFinding {
    pub id: String,
    pub file: String,
    pub lines: [usize; 2],
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfFinding {
    pub id: String,
    pub file: String,
    pub lines: [usize; 2],
    pub kind: String, // "redundant_allocation" | "full_pass_rescan" | "repeated_work_in_loop" | "unnecessary_clone" | "blocking_on_hot_path"
    pub hot_path: String,
    pub summary: String,
    pub suggested_fix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestQualityFinding {
    pub id: String,
    pub file: String,
    pub lines: [usize; 2],
    pub kind: String, // "tautological_test" | "change_detector_test" | "redundant_test_case" | "slow_or_sleep_test"
    pub test_name: String,
    pub summary: String,
    pub suggested_fix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BloatCandidate {
    pub id: String,
    pub source: String, // "kagami_dead" | "kagami_similar" | "subtractive_auditor"
    pub file: String,
    pub lines: [usize; 2],
    pub kind: String,
    pub rationale: String,
    pub estimated_loc_saved: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectedFinding {
    pub id: String,
    pub file: String,
    pub summary: String,
    pub rejection_reason: String,
    pub notes: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    /// Inputs for which the provider did not supply a cache counter.
    #[serde(default)]
    pub cache_unreported_input_tokens: u64,
    #[serde(default)]
    pub interrupted_calls: usize,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub stage_calls: usize,
    pub code_mode_calls: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApproachGateMetrics {
    pub prod_added_loc: usize,
    pub prod_deleted_loc: usize,
    pub prod_net_loc: isize,
    pub max_file_added_loc: usize,
    pub max_branch_density: f64,
    pub custom_mechanism_hits: usize,
    pub surface_expansion_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachGateDecision {
    pub triggered: bool,
    pub override_mode: String, // "auto" | "force_on" | "force_off"
    pub reasons: Vec<String>,
    pub metrics: ApproachGateMetrics,
}

impl Default for ApproachGateDecision {
    fn default() -> Self {
        Self {
            triggered: false,
            override_mode: "auto".to_string(),
            reasons: Vec::new(),
            metrics: ApproachGateMetrics::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachMeta {
    pub status: String, // "ran" | "gated_out" | "disabled" | "skipped_error"
    pub gate: ApproachGateDecision,
    pub candidates_proposed: usize,
    pub candidates_upheld: usize,
    pub candidates_dropped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for ApproachMeta {
    fn default() -> Self {
        Self {
            status: "gated_out".to_string(),
            gate: ApproachGateDecision::default(),
            candidates_proposed: 0,
            candidates_upheld: 0,
            candidates_dropped: 0,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachCurrentCost {
    pub prod_loc: usize,
    pub files: Vec<String>,
    pub complexity_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachProposedAlternative {
    pub summary: String,
    pub abstraction_boundary: String,
    pub grounded_primitives: Vec<String>,
    pub implementation_sketch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachEstimatedReduction {
    pub loc_reduction_pct: u32,
    pub state_reduction_pct: u32,
    pub eliminates_failure_class: bool,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachSteelmanDefense {
    pub strongest_defense: String,
    pub why_alternative_still_wins: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproachFinding {
    pub id: String,
    pub blocking: bool,
    pub problem_statement: String,
    pub current_approach_cost: ApproachCurrentCost,
    pub failure_class_risk: String,
    pub proposed_alternative: ApproachProposedAlternative,
    pub tradeoffs: Vec<String>,
    pub estimated_reduction: ApproachEstimatedReduction,
    pub steelman_defense_considered: ApproachSteelmanDefense,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiFinding {
    pub id: String,
    pub kind: String, // "console_error" | "page_error" | "failed_request" | "horizontal_overflow" | "clipped_control" | "low_contrast" | a togi rule such as "stray-divider"
    pub severity: String,
    pub route: String,
    pub viewport: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// `path:line` in the repository, known for togi findings only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// What togi looked at in the head. Defects the base already has are only counted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TogiMeta {
    pub status: String, // "skipped_no_ui_changes" | "skipped_by_flag" | "ran"
    pub states_rendered: usize,
    pub states_partial: usize,
    pub states_blank: usize,
    pub states_failed: usize,
    pub existing_findings: usize,
    /// Why the base could not be compared; every finding is then reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiMeta {
    pub status: String, // "skipped_no_ui_changes" | "skipped_not_configured" | "skipped_by_flag" | "ran"
    pub routes_checked: usize,
    pub viewports_checked: usize,
    /// Present when `.kantei.toml` has a `[togi]` section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub togi: Option<TogiMeta>,
}

impl Default for UiMeta {
    fn default() -> Self {
        Self {
            status: "skipped_no_ui_changes".to_string(),
            routes_checked: 0,
            viewports_checked: 0,
            togi: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoutingInfo {
    #[serde(default)]
    pub backend: String,
    pub critic_model: String,
    pub critic_effort: String,
    pub falsifier_model: String,
    pub falsifier_effort: String,
    pub auditor_model: String,
    pub auditor_effort: String,
    pub service_tier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StageDiagnostic {
    pub stage: String,
    pub status: String, // "ok" | "error" | "skipped"
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_pct: Option<f64>,
}

impl StageDiagnostic {
    pub fn new(
        stage: impl Into<String>,
        status: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            stage: stage.into(),
            status: status.into(),
            message: message.into(),
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            cache_hit_pct: None,
        }
    }

    pub fn with_usage(
        stage: impl Into<String>,
        status: impl Into<String>,
        message: impl Into<String>,
        usage: &UsageSummary,
    ) -> Self {
        Self {
            stage: stage.into(),
            status: status.into(),
            message: message.into(),
            input_tokens: Some(usage.input_tokens),
            cached_input_tokens: (usage.cache_unreported_input_tokens == 0)
                .then_some(usage.cached_input_tokens),
            output_tokens: Some(usage.output_tokens),
            cache_hit_pct: usage.cache_hit_pct(),
        }
    }
}

impl UsageSummary {
    pub fn cache_hit_pct(&self) -> Option<f64> {
        if self.cache_unreported_input_tokens != 0 {
            return None;
        }
        calc_cache_hit_pct(self.input_tokens, self.cached_input_tokens)
    }

    pub fn merge(&mut self, other: &Self) {
        self.input_tokens += other.input_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.cache_unreported_input_tokens += other.cache_unreported_input_tokens;
        self.output_tokens += other.output_tokens;
        self.total_tokens += other.total_tokens;
        self.stage_calls += other.stage_calls;
        self.interrupted_calls += other.interrupted_calls;
        self.code_mode_calls += other.code_mode_calls;
    }
}

pub fn calc_cache_hit_pct(input_tokens: u64, cached_input_tokens: u64) -> Option<f64> {
    if input_tokens == 0 {
        None
    } else {
        Some(((cached_input_tokens as f64 / input_tokens as f64) * 1000.0).round() / 10.0)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CoverageSummary {
    pub shards_total: usize,
    pub shards_completed: usize,
    pub prod_files_included: usize,
    pub truncated_prod_files: Vec<String>,
    pub excluded_generated_files: Vec<String>,
    pub stage_diagnostics: Vec<StageDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReport {
    pub schema_version: String,
    pub target: TargetInfo,
    pub routing: RoutingInfo,
    pub verdict: Verdict,
    pub static_gates: StaticGateReport,
    pub diff_metrics: DiffMetrics,
    pub blocking_findings: Vec<BlockingFinding>,
    pub doc_and_wording_findings: Vec<DocWordingFinding>,
    pub perf_findings: Vec<PerfFinding>,
    pub test_quality_findings: Vec<TestQualityFinding>,
    pub bloat_candidates: Vec<BloatCandidate>,
    pub rejected_findings: Vec<RejectedFinding>,
    pub approach_findings: Vec<ApproachFinding>,
    pub approach_meta: ApproachMeta,
    pub ui_findings: Vec<UiFinding>,
    pub ui_meta: UiMeta,
    #[serde(default)]
    pub coverage: CoverageSummary,
    pub usage: UsageSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionEntry {
    pub round: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_repro: Option<ExternalRepro>,
    pub file: String,
    pub summary: String,
    pub outcome: String, // "reported" | "fixed" | "accepted_tradeoff" | "intentional_scope" | "dismissed_fp" | "superseded"
    pub had_repro: bool,
    pub prod_loc_added: usize,
    pub recorded_at: String,
}

/// Local audit links only. Commands and raw test output are not retained.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalRepro {
    pub test_id: String,
    pub before_sha: String,
    pub after_sha: String,
    pub before_run_id: String,
    pub after_run_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastReview {
    pub base_sha: String,
    pub head_sha: String,
    pub prod_lines_added: usize,
    pub prod_net_loc_delta: isize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewritten_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionLog {
    pub schema_version: String,
    pub rounds: usize,
    pub baseline_prod_loc_added: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_blocking_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_review: Option<LastReview>,
    pub entries: Vec<DecisionEntry>,
}

impl Default for DecisionLog {
    fn default() -> Self {
        Self {
            schema_version: "kantei.decision-log.v1".to_string(),
            rounds: 0,
            baseline_prod_loc_added: None,
            last_verdict: None,
            last_blocking_count: None,
            last_review: None,
            entries: Vec::new(),
        }
    }
}
