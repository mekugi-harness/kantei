use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Clean,
    Blocking,
    CircuitBreaker,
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
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub stage_calls: usize,
    pub code_mode_calls: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReport {
    pub schema_version: String,
    pub target: TargetInfo,
    pub verdict: Verdict,
    pub static_gates: StaticGateReport,
    pub diff_metrics: DiffMetrics,
    pub blocking_findings: Vec<BlockingFinding>,
    pub doc_and_wording_findings: Vec<DocWordingFinding>,
    pub bloat_candidates: Vec<BloatCandidate>,
    pub rejected_findings: Vec<RejectedFinding>,
    pub usage: UsageSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionEntry {
    pub round: usize,
    pub file: String,
    pub summary: String,
    pub outcome: String, // "fixed" | "accepted_tradeoff" | "intentional_scope" | "dismissed_fp" | "superseded"
    pub had_repro: bool,
    pub prod_loc_added: usize,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionLog {
    pub schema_version: String,
    pub rounds: usize,
    pub baseline_prod_loc_added: Option<usize>,
    pub entries: Vec<DecisionEntry>,
}

impl Default for DecisionLog {
    fn default() -> Self {
        Self {
            schema_version: "kantei.decision-log.v1".to_string(),
            rounds: 0,
            baseline_prod_loc_added: None,
            entries: Vec::new(),
        }
    }
}
