mod approach;
mod approach_gate;
mod auth;
mod backend;
mod config;
mod decision_log;
mod doctor;
mod git;
mod kagami;
mod pipeline;
mod process;
mod prompts;
mod repro;
mod runner;
mod shard;
mod stage_cache;
mod static_gates;
mod togi;
mod types;
mod ui;
mod verification;
mod worktree_pool;

use crate::approach_gate::ApproachMode;
use crate::auth::ServiceTier;
use crate::backend::Backend;
use crate::config::InferenceConfig;
use crate::pipeline::evidence::Evidence;
use crate::pipeline::plan::{DiffOptions, ReviewPlan, TargetOptions};
use crate::pipeline::{PreflightError, RunOptions, VerifyReproMode};
use crate::repro::SandboxMode;
use crate::types::{ReviewReport, Verdict};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "kantei",
    version,
    about = "Proof-gated, anti-bloat code review harness"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Review a git diff range (base..head) read-only and emit a structured verdict
    Run(Box<RunArgs>),
    /// Preview blocking review coverage offline without running checks or inference
    Plan {
        #[command(flatten)]
        diff: DiffOptions,
        /// Output format for the coverage plan
        #[arg(long, value_enum, default_value = "markdown")]
        format: OutputFormat,
    },
    /// Inspect offline Kagami evidence for a diff without checks or inference
    Evidence {
        #[command(flatten)]
        target: TargetOptions,
        /// Overlay a local SCIP index (.scip or .scip.json) on the head graph (repeatable)
        #[arg(long = "scip")]
        scip_files: Vec<PathBuf>,
        /// Output format for the evidence report
        #[arg(long, value_enum, default_value = "markdown")]
        format: OutputFormat,
    },
    /// Check host prerequisites (git, bun, auth, docker, Playwright/Chromium)
    Doctor {
        /// Output format for the diagnostics report
        #[arg(long, value_enum, default_value = "markdown")]
        format: OutputFormat,
        /// Path to the target git repository (used to resolve local Playwright packages)
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Restrict backend readiness checks to a single inference backend (defaults to checking both)
        #[arg(long, value_enum)]
        backend: Option<Backend>,
        /// Harness profile name to validate (<profile>.config.toml on openai or <profile>.settings.json on claude)
        #[arg(short = 'p', long)]
        profile: Option<String>,
        /// Explicit path to the claude CLI executable for Claude backend diagnostics
        #[arg(long)]
        claude_bin: Option<String>,
    },
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    diff: DiffOptions,
    /// Task and scope file in JSON or Markdown (blocking critics read up to 4 KiB)
    #[arg(long)]
    pr_context: Option<PathBuf>,
    /// JSON decision log for this change (keep outside the repository)
    #[arg(long)]
    decision_log: Option<PathBuf>,
    /// Trusted red/green test results for the preceding round (outside the repo, never executed)
    #[arg(long, requires = "decision_log")]
    evidence: Option<PathBuf>,
    /// Output format for the review report
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,
    /// Policy for running reproduction tests to prove findings
    #[arg(long, value_enum, default_value = "never")]
    verify_repro: ReproArg,
    /// Seconds per differential repro attempt (head and base together), within the review deadline
    #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u64).range(10..))]
    repro_timeout: u64,
    /// Isolation mode for reproduction tests and static gates
    #[arg(long, value_enum, default_value = "auto")]
    sandbox: SandboxArg,
    /// Docker image used when running repro verification and static gates in container mode
    #[arg(long, default_value = "ubuntu:24.04")]
    sandbox_image: String,
    /// Run the repository's configured static gates and applicable [togi] builds
    #[arg(long)]
    static_gates: bool,
    /// Run the configured [ui] Playwright audit on production UI changes
    #[arg(long)]
    browser: bool,
    /// Explicitly skip repository static gates and [togi] (the default)
    #[arg(long, conflicts_with = "static_gates")]
    no_static_gates: bool,
    /// Explicitly skip browser checks (the default)
    #[arg(long, conflicts_with = "browser")]
    skip_browser: bool,
    /// Force the Approach Challenger architectural review stage on
    #[arg(long, conflicts_with = "no_approach")]
    approach: bool,
    /// Disable the Approach Challenger architectural review stage
    #[arg(long, conflicts_with = "approach")]
    no_approach: bool,
    /// Inference backend (overrides .kantei.toml [inference]; built-in default: openai)
    #[arg(long, value_enum)]
    backend: Option<Backend>,
    /// Fallback inference backend when the primary backend hits a 429 rate/usage limit before any shard completes (overrides [inference].fallback_backend)
    #[arg(long, value_enum)]
    fallback_backend: Option<Backend>,
    /// Harness profile name (reads ${CODEX_HOME:-~/.codex}/<profile>.config.toml on openai or ${CLAUDE_CONFIG_DIR:-~/.claude}/<profile>.settings.json on claude)
    #[arg(short = 'p', long)]
    profile: Option<String>,
    /// Primary model (overrides [inference].model; defaults to harness config or built-in fallback: gpt-6.3-astra or opus)
    #[arg(long)]
    model: Option<String>,
    /// Falsifier model (overrides [inference].falsifier_model; falls back to the primary model)
    #[arg(long)]
    falsifier_model: Option<String>,
    /// Subtractive Auditor model (overrides [inference].auditor_model; falls back to the primary model)
    #[arg(long)]
    auditor_model: Option<String>,
    /// Reasoning effort (overrides [inference].thinking_effort; built-in fallback: medium on openai, high on claude)
    #[arg(long)]
    thinking_effort: Option<String>,
    /// Provider tier (overrides [inference].service_tier; built-in fallback: fast on openai, default on claude)
    #[arg(long, value_enum)]
    service_tier: Option<ServiceTier>,
    /// Maximum evidence turns for the Critic before the final answer (overrides .kantei.toml [budgets]; default: 24)
    #[arg(long)]
    max_critic_steps: Option<usize>,
    /// Maximum evidence turns for the Cross-Boundary Critic before the final answer (overrides .kantei.toml [budgets]; default: max(max_critic_steps, 36))
    #[arg(long)]
    max_xbound_steps: Option<usize>,
    /// Maximum evidence turns per Falsifier before the final answer (overrides .kantei.toml [budgets]; default: 14)
    #[arg(long)]
    max_falsifier_steps: Option<usize>,
    /// Target wall-clock budget in seconds for the post-preflight review pipeline (minimum 30; overrides .kantei.toml [budgets].timeout_secs and sets the default static-gate budget when [budgets].static_gates_timeout_secs is unset; default: 420)
    #[arg(long)]
    timeout_secs: Option<u64>,
    /// Override the LLM API base URL (OpenAI/Codex base URL on openai, or ANTHROPIC_BASE_URL on claude)
    #[arg(long)]
    base_url: Option<String>,
    /// Explicit path to the claude CLI executable when using the Claude backend (overrides CLAUDE_CODE_EXECUTABLE and PATH)
    #[arg(long)]
    claude_bin: Option<String>,
    /// Optional SCIP index file(s) (.scip or .scip.json) overlaid onto the shared kagami graph (repeatable)
    #[arg(long = "scip")]
    scip_files: Vec<PathBuf>,
    /// Disable per-stage checkpoint cache (do not read or write cached stage outputs)
    #[arg(long)]
    no_cache: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    /// Machine-readable JSON output
    Json,
    /// Human-readable Markdown report
    Markdown,
}

#[derive(Clone, Copy, ValueEnum)]
enum ReproArg {
    /// Require repro tests for local control-flow findings; allow reachability traces for others
    Auto,
    /// Require an executed reproduction test for every blocking finding
    Always,
    /// Skip reproduction test execution and allow reachability traces
    Never,
}

#[derive(Clone, Copy, ValueEnum)]
enum SandboxArg {
    /// Use container mode in CI (CI=true/1) and isolated git worktrees locally
    Auto,
    /// Run reproduction tests and static gates in disposable locked git worktrees (under ./.worktrees when gitignored, else the kantei cache dir)
    Worktree,
    /// Run reproduction tests inside a network-isolated Docker container
    Container,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor {
            format,
            repo,
            backend,
            profile,
            claude_bin,
        } => {
            let report =
                doctor::run_doctor(&repo, backend, profile.as_deref(), claude_bin.as_deref());
            match format {
                OutputFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                }
                OutputFormat::Markdown => print!("{}", doctor::render_doctor_markdown(&report)),
            }
            if report.ok {
                ExitCode::from(0)
            } else {
                ExitCode::from(1)
            }
        }
        Commands::Plan { diff, format } => match ReviewPlan::build(diff) {
            Ok(plan) => {
                match format {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&plan).unwrap())
                    }
                    OutputFormat::Markdown => print!("{}", plan.markdown()),
                }
                if plan.blocked() {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(e) => report_error(e),
        },
        Commands::Evidence {
            target,
            scip_files,
            format,
        } => match Evidence::build(target, &scip_files) {
            Ok(report) => {
                match format {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap())
                    }
                    OutputFormat::Markdown => print!("{}", report.markdown()),
                }
                if report.failed() {
                    ExitCode::from(3)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(e) => report_error(e),
        },
        Commands::Run(args) => {
            let RunArgs {
                diff,
                pr_context,
                decision_log,
                evidence,
                format,
                verify_repro,
                repro_timeout,
                sandbox,
                sandbox_image,
                static_gates,
                browser,
                approach,
                no_approach,
                backend,
                fallback_backend,
                profile,
                model,
                falsifier_model,
                auditor_model,
                thinking_effort,
                service_tier,
                max_critic_steps,
                max_xbound_steps,
                max_falsifier_steps,
                timeout_secs,
                base_url,
                claude_bin,
                scip_files,
                no_cache,
                // The legacy skip flags only conflict with explicit opt-ins.
                ..
            } = *args;
            let approach_mode = if approach {
                ApproachMode::ForceOn
            } else if no_approach {
                ApproachMode::ForceOff
            } else {
                ApproachMode::Auto
            };
            let opts = RunOptions {
                diff,
                pr_context_path: pr_context,
                decision_log_path: decision_log,
                evidence_path: evidence,
                repro_timeout: std::time::Duration::from_secs(repro_timeout),
                verify_repro: match verify_repro {
                    ReproArg::Auto => VerifyReproMode::Auto,
                    ReproArg::Always => VerifyReproMode::Always,
                    ReproArg::Never => VerifyReproMode::Never,
                },
                sandbox: match sandbox {
                    SandboxArg::Auto => SandboxMode::Auto,
                    SandboxArg::Worktree => SandboxMode::Worktree,
                    SandboxArg::Container => SandboxMode::Container,
                },
                sandbox_image,
                no_static_gates: !static_gates,
                skip_browser: !browser,
                approach_mode,
                max_critic_steps,
                max_xbound_steps,
                max_falsifier_steps,
                timeout_secs,
                scip_files,
                no_cache,
                inference: InferenceConfig {
                    backend,
                    fallback_backend,
                    profile,
                    model,
                    falsifier_model,
                    auditor_model,
                    thinking_effort,
                    service_tier,
                },
                base_url,
                claude_bin,
            };
            match pipeline::run_review(opts).await {
                Ok(report) => {
                    match format {
                        OutputFormat::Json => println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        ),
                        OutputFormat::Markdown => print!("{}", render_markdown(&report)),
                    }
                    match report.verdict {
                        Verdict::Clean => ExitCode::from(0),
                        Verdict::Blocking | Verdict::CircuitBreaker | Verdict::RedesignRequired => {
                            ExitCode::from(1)
                        }
                        Verdict::Incomplete => ExitCode::from(3),
                    }
                }
                Err(e) => report_error(e),
            }
        }
    }
}

fn report_error(e: anyhow::Error) -> ExitCode {
    if let Some(pf) = e.downcast_ref::<PreflightError>() {
        eprintln!("{pf}");
        ExitCode::from(2)
    } else {
        eprintln!("kantei error: {e:#}");
        ExitCode::from(3)
    }
}

fn render_markdown(r: &ReviewReport) -> String {
    let mut out = String::new();
    let overall_cache_str = match r.usage.cache_hit_pct() {
        Some(pct) => format!("{} cached ({pct:.1}%)", r.usage.cached_input_tokens),
        None if r.usage.cache_unreported_input_tokens > 0 => format!(
            "cache unknown for {} input tokens",
            r.usage.cache_unreported_input_tokens
        ),
        None => format!("{} cached", r.usage.cached_input_tokens),
    };
    out.push_str(&format!(
        "# kantei verdict: {:?}\n\n- Target: {}..{} ({}..{})\n- Routing: backend={}, critic={} ({}), falsifier={} ({}), auditor={} ({}), tier={}\n- Diff: {} files, prod +{} -{} (net {}), test +{} -{}, branch delta {}\n- Coverage: {}/{} shards, {} prod files ({} truncated, {} generated excluded)\n- Usage: {} tokens ({}), {} stages, {} code-mode calls\n",
        r.verdict,
        r.target.base_ref,
        r.target.head_ref,
        &r.target.base_sha[..8.min(r.target.base_sha.len())],
        &r.target.head_sha[..8.min(r.target.head_sha.len())],
        if r.routing.backend.is_empty() { "openai" } else { r.routing.backend.as_str() },
        r.routing.critic_model,
        r.routing.critic_effort,
        r.routing.falsifier_model,
        r.routing.falsifier_effort,
        r.routing.auditor_model,
        r.routing.auditor_effort,
        r.routing.service_tier,
        r.diff_metrics.files_changed,
        r.diff_metrics.prod_lines_added,
        r.diff_metrics.prod_lines_deleted,
        r.diff_metrics.prod_net_loc_delta,
        r.diff_metrics.test_lines_added,
        r.diff_metrics.test_lines_deleted,
        r.diff_metrics.branch_delta,
        r.coverage.shards_completed,
        r.coverage.shards_total,
        r.coverage.prod_files_included,
        r.coverage.truncated_prod_files.len(),
        r.coverage.excluded_generated_files.len(),
        r.usage.total_tokens,
        overall_cache_str,
        r.usage.stage_calls,
        r.usage.code_mode_calls,
    ));
    if r.usage.interrupted_calls > 0 {
        out.push_str(&format!(
            "- Partial usage: {} interrupted calls; only reported tokens included.\n",
            r.usage.interrupted_calls
        ));
    }
    let stage_telemetry: Vec<_> = r
        .coverage
        .stage_diagnostics
        .iter()
        .filter(|d| d.input_tokens.is_some())
        .collect();
    if !stage_telemetry.is_empty() {
        out.push_str("- Stage Cache:\n");
        for d in stage_telemetry {
            let inp = d.input_tokens.unwrap_or(0);
            let cached = d
                .cached_input_tokens
                .map_or_else(|| "unknown".to_string(), |n| n.to_string());
            let out_tok = d.output_tokens.unwrap_or(0);
            let pct_str = d
                .cache_hit_pct
                .map(|p| format!(" ({p:.1}%)"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  - `{}` [{}]: {} in, {} cached{}, {} out\n",
                d.stage, d.status, inp, cached, pct_str, out_tok
            ));
        }
    }
    out.push('\n');
    if !r.diff_metrics.verified_finding_ids.is_empty() {
        out.push_str(&format!(
            "- External regression evidence (prior round): {}\n\n",
            r.diff_metrics.verified_finding_ids.join(", ")
        ));
    }
    if let Some(change) = &r.diff_metrics.round_change {
        out.push_str(&format!("- {}\n\n", change.summary()));
        if change.redesign_required {
            out.push_str("### Redesign required\n\nStop automatic fixes. Growth exceeded 15% without a repro for every prior blocker. Review the root cause and simpler alternatives before editing.\n\n");
        }
    }
    if r.diff_metrics.circuit_breaker_triggered {
        out.push_str("### Circuit Breaker Triggered\n\nStop automatic fixes. Reassess the requirement and evidence before another review.\n\n");
        if r.diff_metrics.circuit_breaker_files.is_empty() {
            out.push_str("- Triggered by prior decision-log spiral heuristic.\n\n");
        } else {
            for reason in &r.diff_metrics.circuit_breaker_files {
                out.push_str(&format!("- {reason}\n"));
            }
            out.push('\n');
        }
    }
    if !r.static_gates.checks.is_empty() {
        out.push_str(&format!("### Static Gates ({})\n\n", r.static_gates.status));
        for c in &r.static_gates.checks {
            let icon = if c.passed { "PASS" } else { "FAIL" };
            out.push_str(&format!(
                "- **[{}] {}** (`{}`) — exit {}\n",
                icon, c.name, c.command, c.exit_code
            ));
        }
        out.push('\n');
    }
    let non_ok_diags: Vec<_> = r
        .coverage
        .stage_diagnostics
        .iter()
        .filter(|d| d.status != "ok")
        .collect();
    if !r.coverage.truncated_prod_files.is_empty() || !non_ok_diags.is_empty() {
        out.push_str("### Coverage & Stage Diagnostics\n\n");
        if !r.coverage.truncated_prod_files.is_empty() {
            out.push_str(&format!(
                "- Truncated prod files: {}\n",
                r.coverage.truncated_prod_files.join(", ")
            ));
        }
        for d in non_ok_diags {
            out.push_str(&format!(
                "- **{} [{}]**: {}\n",
                d.stage, d.status, d.message
            ));
        }
        out.push('\n');
    }
    if !r.blocking_findings.is_empty() {
        out.push_str("## Blocking Findings\n\n");
        for f in &r.blocking_findings {
            out.push_str(&format!(
                "- **{} [{} / {}]** {}:{}-{} — {}\n  - Proof ({}, verified={}): {}\n",
                f.id,
                f.severity,
                f.channel,
                f.file,
                f.lines[0],
                f.lines[1],
                f.summary,
                f.proof.proof_type,
                f.proof.verified,
                f.proof.evidence
            ));
        }
        out.push('\n');
    }
    if !r.bloat_candidates.is_empty() {
        out.push_str("## Bloat Candidates (Non-Blocking)\n\n");
        for b in &r.bloat_candidates {
            out.push_str(&format!(
                "- **{} [{}]** {}:{}-{} (~{} LoC) — {}\n",
                b.id, b.kind, b.file, b.lines[0], b.lines[1], b.estimated_loc_saved, b.rationale
            ));
        }
        out.push('\n');
    }
    if !r.doc_and_wording_findings.is_empty() {
        out.push_str("## Doc & Wording Notes (Non-Blocking)\n\n");
        for d in &r.doc_and_wording_findings {
            out.push_str(&format!(
                "- **{}** {}:{}-{} — {}\n",
                d.id, d.file, d.lines[0], d.lines[1], d.summary
            ));
        }
        out.push('\n');
    }
    if !r.perf_findings.is_empty() {
        out.push_str("### Performance & Hot-Path Notes (Advisory — Non-Blocking)\n\n");
        for p in &r.perf_findings {
            out.push_str(&format!(
                "- **{} [{}]** {}:{}-{} ({}) — {}\n  - Suggested fix: {}\n",
                p.id,
                p.kind,
                p.file,
                p.lines[0],
                p.lines[1],
                p.hot_path,
                p.summary,
                p.suggested_fix
            ));
        }
        out.push('\n');
    }
    if !r.test_quality_findings.is_empty() {
        out.push_str("### Test Quality Notes (Advisory — Non-Blocking)\n\n");
        for t in &r.test_quality_findings {
            out.push_str(&format!(
                "- **{} [{}]** {}:{}-{} (`{}`) — {}\n  - Suggested fix: {}\n",
                t.id,
                t.kind,
                t.file,
                t.lines[0],
                t.lines[1],
                t.test_name,
                t.summary,
                t.suggested_fix
            ));
        }
        out.push('\n');
    }
    if !r.approach_findings.is_empty() {
        out.push_str("### Approach Challenges (Advisory — Non-Blocking)\n\n");
        for a in &r.approach_findings {
            out.push_str(&format!(
                "- **{}** — {}\n  - Current cost ({} prod LoC in {}): {}\n  - Failure class risk: {}\n  - Proposed alternative ({}): {} (primitives: {})\n  - Implementation sketch: {}\n  - Trade-offs: {}\n  - Estimated reduction: ~{}% LoC, ~{}% state, eliminates failure class={} — {}\n  - Steelman defense considered: {} -> {}\n",
                a.id,
                a.problem_statement,
                a.current_approach_cost.prod_loc,
                a.current_approach_cost.files.join(", "),
                a.current_approach_cost.complexity_summary,
                a.failure_class_risk,
                a.proposed_alternative.abstraction_boundary,
                a.proposed_alternative.summary,
                a.proposed_alternative.grounded_primitives.join(", "),
                a.proposed_alternative.implementation_sketch,
                if a.tradeoffs.is_empty() { "none stated".to_string() } else { a.tradeoffs.join("; ") },
                a.estimated_reduction.loc_reduction_pct,
                a.estimated_reduction.state_reduction_pct,
                a.estimated_reduction.eliminates_failure_class,
                a.estimated_reduction.rationale,
                a.steelman_defense_considered.strongest_defense,
                a.steelman_defense_considered.why_alternative_still_wins,
            ));
        }
        out.push('\n');
    }
    if !r.ui_findings.is_empty() {
        out.push_str("### UI & Browser Checks\n\n");
        for u in &r.ui_findings {
            out.push_str(&format!(
                "- **{} [{} / {}]** {} @ {} — {}\n",
                u.id, u.severity, u.kind, u.route, u.viewport, u.summary
            ));
            if let Some(source) = &u.source {
                out.push_str(&format!("  - Source: `{source}`\n"));
            }
            if let Some(sel) = &u.selector {
                out.push_str(&format!("  - Selector: `{sel}`\n"));
            }
            if let Some(det) = &u.details {
                out.push_str(&format!("  - Details: {det}\n"));
            }
        }
        out.push('\n');
    }
    if let Some(t) = r.ui_meta.togi.as_ref().filter(|t| t.status == "ran") {
        out.push_str(&format!(
            "- togi: {} states rendered, {} partly, {} blank, {} failed; {} finding(s) already in the base\n",
            t.states_rendered, t.states_partial, t.states_blank, t.states_failed, t.existing_findings
        ));
        if let Some(err) = &t.base_error {
            out.push_str(&format!(
                "- togi could not check the base, so all findings are listed: {err}\n"
            ));
        }
        out.push('\n');
    }
    if !r.rejected_findings.is_empty() {
        out.push_str("## Rejected by Falsifier\n\n");
        for rej in &r.rejected_findings {
            out.push_str(&format!(
                "- **{} [{}]** {} — {} ({})\n",
                rej.id, rej.rejection_reason, rej.file, rej.summary, rej.notes
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::resolve_run_settings;
    use crate::types::{DecisionEntry, DecisionLog, DiffMetrics};

    #[test]
    fn test_is_test_path() {
        assert!(git::is_test_path("src/foo_test.go"));
        assert!(git::is_test_path("tests/integration.rs"));
        assert!(git::is_test_path("app/src/lib/a.test.ts"));
        assert!(!git::is_test_path("codex-rs/core/src/lib.rs"));
    }

    #[test]
    fn test_circuit_breaker_triggers_after_three_non_repro_rounds() {
        let mut log = DecisionLog::default();
        for round in 1..=3 {
            decision_log::append_round_entries(
                &mut log,
                100,
                vec![DecisionEntry {
                    round,
                    finding_id: None,
                    external_repro: None,
                    file: "src/rewriter.rs".to_string(),
                    summary: "edge case".to_string(),
                    outcome: "fixed".to_string(),
                    had_repro: false,
                    prod_loc_added: 100 + round * 10,
                    recorded_at: "2026-11-27T00:00:00Z".to_string(),
                }],
            );
        }
        let flagged = decision_log::check_circuit_breaker(&log);
        assert!(flagged.iter().any(|f| f == "src/rewriter.rs"));
    }

    #[test]
    fn test_sandbox_auto_uses_container_in_ci() {
        assert_eq!(
            repro::resolve_effective_sandbox(SandboxMode::Auto, true),
            SandboxMode::Container
        );
        assert_eq!(
            repro::resolve_effective_sandbox(SandboxMode::Auto, false),
            SandboxMode::Worktree
        );
        assert_eq!(
            repro::resolve_effective_sandbox(SandboxMode::Worktree, true),
            SandboxMode::Worktree
        );
    }

    #[test]
    fn test_reachability_trace_policy_enforces_local_control_flow_repro() {
        assert!(!pipeline::is_reachability_trace_allowed(
            "local_control_flow",
            VerifyReproMode::Auto
        ));
        assert!(pipeline::is_reachability_trace_allowed(
            "cross_file_contract",
            VerifyReproMode::Auto
        ));
        assert!(!pipeline::is_reachability_trace_allowed(
            "cross_file_contract",
            VerifyReproMode::Always
        ));
        assert!(pipeline::is_reachability_trace_allowed(
            "local_control_flow",
            VerifyReproMode::Never
        ));
    }

    #[test]
    fn test_approach_flags_mutually_exclusive() {
        assert!(Cli::try_parse_from(["kantei", "run", "--approach"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "run", "--no-approach"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "run", "--approach", "--no-approach"]).is_err());
    }

    #[test]
    fn test_profile_short_and_long_flags() {
        let cli = Cli::try_parse_from(["kantei", "run", "-p", "gemini-web"]).unwrap();
        match cli.command {
            Commands::Run(args) => assert_eq!(args.profile.as_deref(), Some("gemini-web")),
            _ => panic!("expected run command"),
        }
        let doc = Cli::try_parse_from(["kantei", "doctor", "--profile", "gemini-web"]).unwrap();
        match doc.command {
            Commands::Doctor { profile, .. } => assert_eq!(profile.as_deref(), Some("gemini-web")),
            _ => panic!("expected doctor command"),
        }
    }

    #[test]
    fn test_staged_and_working_tree_flags_mutually_exclusive() {
        assert!(Cli::try_parse_from(["kantei", "run", "--staged"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "run", "--working-tree"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "run", "--patch", "-"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "plan", "--patch", "changes.diff"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "evidence", "--patch", "-"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "run", "--staged", "--working-tree"]).is_err());
        assert!(Cli::try_parse_from(["kantei", "run", "--staged", "--patch", "-"]).is_err());
        assert!(Cli::try_parse_from(["kantei", "run", "--working-tree", "--patch", "-"]).is_err());
    }

    #[test]
    fn test_render_markdown_includes_circuit_breaker_reasons() {
        use crate::types::*;
        let mut report = ReviewReport {
            schema_version: pipeline::SCHEMA_VERSION.to_string(),
            target: TargetInfo {
                repo: "repo".to_string(),
                base_ref: "main".to_string(),
                head_ref: "HEAD".to_string(),
                base_sha: "11111111".to_string(),
                head_sha: "22222222".to_string(),
            },
            routing: RoutingInfo::default(),
            verdict: Verdict::CircuitBreaker,
            static_gates: StaticGateReport {
                status: "not_configured".to_string(),
                checks: Vec::new(),
            },
            diff_metrics: DiffMetrics {
                circuit_breaker_triggered: true,
                circuit_breaker_files: vec!["src/parser.rs".to_string()],
                ..Default::default()
            },
            blocking_findings: Vec::new(),
            doc_and_wording_findings: Vec::new(),
            perf_findings: Vec::new(),
            test_quality_findings: Vec::new(),
            bloat_candidates: Vec::new(),
            rejected_findings: Vec::new(),
            approach_findings: Vec::new(),
            approach_meta: ApproachMeta::default(),
            ui_findings: Vec::new(),
            ui_meta: UiMeta::default(),
            coverage: CoverageSummary::default(),
            usage: UsageSummary::default(),
        };
        let md = render_markdown(&report);
        assert!(md.contains("### Circuit Breaker Triggered"), "md={md}");
        assert!(md.contains("src/parser.rs"), "md={md}");
        report.diff_metrics.circuit_breaker_triggered = false;
        let md_off = render_markdown(&report);
        assert!(!md_off.contains("### Circuit Breaker Triggered"));
    }

    #[test]
    fn test_cli_doctor_and_skip_browser_flags() {
        assert!(Cli::try_parse_from(["kantei", "doctor"]).is_ok());
        assert!(
            Cli::try_parse_from(["kantei", "doctor", "--format", "json", "--repo", "."]).is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "kantei",
                "doctor",
                "--backend",
                "claude",
                "--claude-bin",
                "/usr/bin/claude"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["kantei", "doctor", "--backend", "openai"]).is_ok());
        assert!(Cli::try_parse_from(["kantei", "doctor", "--ui"]).is_err());
        assert!(Cli::try_parse_from(["kantei", "run", "--skip-browser"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "kantei",
                "run",
                "--backend",
                "claude",
                "--claude-bin",
                "/usr/bin/claude"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["kantei", "run", "--kagami-bin", "/usr/bin/kagami"]).is_err());
        assert!(Cli::try_parse_from(["kantei", "run", "--repro-timeout", "9"]).is_err());
        let scip_cli = Cli::try_parse_from([
            "kantei",
            "run",
            "--scip",
            "a.scip",
            "--repro-timeout",
            "240",
            "--scip",
            "b.scip.json",
        ])
        .unwrap();
        match scip_cli.command {
            Commands::Run(args) => {
                assert_eq!(args.repro_timeout, 240);
                assert_eq!(
                    args.scip_files,
                    vec![PathBuf::from("a.scip"), PathBuf::from("b.scip.json")]
                );
            }
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn test_render_markdown_ui_section_only_when_non_empty() {
        let mut report = ReviewReport {
            schema_version: "0.9".to_string(),
            target: crate::types::TargetInfo {
                repo: ".".to_string(),
                base_ref: "main".to_string(),
                head_ref: "HEAD".to_string(),
                base_sha: "1234567890".to_string(),
                head_sha: "abcdef1234".to_string(),
            },
            routing: crate::types::RoutingInfo {
                backend: "openai".to_string(),
                critic_model: "gpt-6.1-terra".to_string(),
                critic_effort: "xhigh".to_string(),
                falsifier_model: "gpt-6.1-terra".to_string(),
                falsifier_effort: "xhigh".to_string(),
                auditor_model: "gpt-6.1-terra".to_string(),
                auditor_effort: "low".to_string(),
                service_tier: "fast".to_string(),
            },
            verdict: Verdict::Clean,
            static_gates: crate::types::StaticGateReport {
                status: "skipped".to_string(),
                checks: vec![],
            },
            diff_metrics: DiffMetrics::default(),
            blocking_findings: vec![],
            doc_and_wording_findings: vec![],
            perf_findings: vec![],
            test_quality_findings: vec![],
            bloat_candidates: vec![],
            rejected_findings: vec![],
            approach_findings: vec![],
            approach_meta: crate::types::ApproachMeta::default(),
            ui_findings: vec![],
            ui_meta: crate::types::UiMeta::default(),
            coverage: crate::types::CoverageSummary::default(),
            usage: crate::types::UsageSummary::default(),
        };
        assert!(!render_markdown(&report).contains("### UI & Browser Checks"));
        report.ui_findings.push(crate::types::UiFinding {
            id: "UI-001".to_string(),
            kind: "horizontal_overflow".to_string(),
            severity: "medium".to_string(),
            route: "/".to_string(),
            viewport: "mobile (390x844)".to_string(),
            summary: "Horizontal overflow detected".to_string(),
            selector: None,
            details: Some("scrollWidth=440px".to_string()),
            source: Some("web/src/list.tsx:7".to_string()),
        });
        let md = render_markdown(&report);
        assert!(md.contains("Source: `web/src/list.tsx:7`"));
        assert!(md.contains("### UI & Browser Checks"));
        assert!(md.contains("UI-001"));
    }

    #[test]
    fn test_render_markdown_perf_section_only_when_non_empty() {
        let mut report = ReviewReport {
            schema_version: "0.9".to_string(),
            target: crate::types::TargetInfo {
                repo: ".".to_string(),
                base_ref: "main".to_string(),
                head_ref: "HEAD".to_string(),
                base_sha: "1234567890".to_string(),
                head_sha: "abcdef1234".to_string(),
            },
            routing: crate::types::RoutingInfo {
                backend: "openai".to_string(),
                critic_model: "gpt-6.1-terra".to_string(),
                critic_effort: "xhigh".to_string(),
                falsifier_model: "gpt-6.1-terra".to_string(),
                falsifier_effort: "xhigh".to_string(),
                auditor_model: "gpt-6.1-terra".to_string(),
                auditor_effort: "low".to_string(),
                service_tier: "fast".to_string(),
            },
            verdict: Verdict::Clean,
            static_gates: crate::types::StaticGateReport {
                status: "skipped".to_string(),
                checks: vec![],
            },
            diff_metrics: DiffMetrics::default(),
            blocking_findings: vec![],
            doc_and_wording_findings: vec![],
            perf_findings: vec![],
            test_quality_findings: vec![],
            bloat_candidates: vec![],
            rejected_findings: vec![],
            approach_findings: vec![],
            approach_meta: crate::types::ApproachMeta::default(),
            ui_findings: vec![],
            ui_meta: crate::types::UiMeta::default(),
            coverage: crate::types::CoverageSummary::default(),
            usage: crate::types::UsageSummary::default(),
        };
        assert!(
            !render_markdown(&report)
                .contains("### Performance & Hot-Path Notes (Advisory — Non-Blocking)")
        );
        report.perf_findings.push(crate::types::PerfFinding {
            id: "P-001".to_string(),
            file: "src/stream.rs".to_string(),
            lines: [42, 55],
            kind: "redundant_allocation".to_string(),
            hot_path: "per-delta stream callback".to_string(),
            summary: "Allocates a fresh String on every delta".to_string(),
            suggested_fix: "Push directly into the existing buffer".to_string(),
        });
        let md = render_markdown(&report);
        assert!(md.contains("### Performance & Hot-Path Notes (Advisory — Non-Blocking)"));
        assert!(md.contains("P-001"));
        assert!(md.contains("per-delta stream callback"));
        assert!(md.contains("Suggested fix: Push directly into the existing buffer"));
    }

    #[test]
    fn test_cli_defaults_per_backend_and_overrides() {
        let cli_openai = Cli::try_parse_from(["kantei", "run"]).unwrap();
        match cli_openai.command {
            Commands::Run(args) => {
                assert_eq!(args.backend, None);
                let backend = args.backend.unwrap_or(Backend::Openai);
                let (model, effort, tier) = backend::resolve_run_settings_with_default(
                    backend,
                    args.model,
                    args.thinking_effort,
                    args.service_tier,
                    || backend.default_model().to_string(),
                )
                .unwrap();
                assert_eq!(model, "gpt-6.3-astra");
                assert_eq!(effort, None);
                assert_eq!(tier, ServiceTier::Fast);
                let routing = pipeline::build_routing_info(
                    backend,
                    &model,
                    args.falsifier_model.as_deref().unwrap_or(&model),
                    args.auditor_model.as_deref().unwrap_or(&model),
                    effort.as_deref(),
                    tier,
                );
                assert_eq!(routing.backend, "openai");
                assert_eq!(routing.critic_effort, "medium");
                assert_eq!(routing.falsifier_effort, "medium");
                assert_eq!(routing.auditor_effort, "medium");
                assert_eq!(routing.service_tier, "fast");
            }
            _ => panic!("expected Run command"),
        }

        let cli_claude = Cli::try_parse_from(["kantei", "run", "--backend", "claude"]).unwrap();
        match cli_claude.command {
            Commands::Run(args) => {
                assert_eq!(args.backend, Some(Backend::Claude));
                let backend = args.backend.unwrap_or(Backend::Openai);
                let (model, effort, tier) = backend::resolve_run_settings_with_default(
                    backend,
                    args.model,
                    args.thinking_effort,
                    args.service_tier,
                    || backend.default_model().to_string(),
                )
                .unwrap();
                assert_eq!(model, "opus");
                assert_eq!(effort, None);
                assert_eq!(tier, ServiceTier::Default);
                let routing = pipeline::build_routing_info(
                    backend,
                    &model,
                    args.falsifier_model.as_deref().unwrap_or(&model),
                    args.auditor_model.as_deref().unwrap_or(&model),
                    effort.as_deref(),
                    tier,
                );
                assert_eq!(routing.backend, "claude");
                assert_eq!(routing.critic_model, "opus");
                assert_eq!(routing.critic_effort, "high");
                assert_eq!(routing.falsifier_effort, "high");
                assert_eq!(routing.auditor_effort, "high");
                assert_eq!(routing.service_tier, "default");
            }
            _ => panic!("expected Run command"),
        }

        // Explicit overrides on Claude: --thinking-effort max, --service-tier fast, per-stage models
        let cli_claude_override = Cli::try_parse_from([
            "kantei",
            "run",
            "--backend",
            "claude",
            "--model",
            "sonnet",
            "--falsifier-model",
            "opus",
            "--auditor-model",
            "haiku",
            "--thinking-effort",
            "max",
            "--service-tier",
            "fast",
        ])
        .unwrap();
        match cli_claude_override.command {
            Commands::Run(args) => {
                let backend = args.backend.unwrap_or(Backend::Openai);
                let (model, effort, tier) = resolve_run_settings(
                    backend,
                    args.model,
                    args.thinking_effort,
                    args.service_tier,
                )
                .unwrap();
                assert_eq!(model, "sonnet");
                assert_eq!(effort.as_deref(), Some("max"));
                assert_eq!(tier, ServiceTier::Fast);
                let routing = pipeline::build_routing_info(
                    backend,
                    &model,
                    args.falsifier_model.as_deref().unwrap_or(&model),
                    args.auditor_model.as_deref().unwrap_or(&model),
                    effort.as_deref(),
                    tier,
                );
                assert_eq!(routing.backend, "claude");
                assert_eq!(routing.critic_model, "sonnet");
                assert_eq!(routing.falsifier_model, "opus");
                assert_eq!(routing.auditor_model, "haiku");
                assert_eq!(routing.critic_effort, "max");
                assert_eq!(routing.service_tier, "fast");
            }
            _ => panic!("expected Run command"),
        }

        // Fail-fast rejections
        assert!(
            resolve_run_settings(Backend::Claude, None, None, Some(ServiceTier::Flex)).is_err()
        );
        assert!(
            resolve_run_settings(Backend::Claude, None, Some("minimal".to_string()), None).is_err()
        );
        assert!(
            resolve_run_settings(Backend::Claude, None, Some("none".to_string()), None).is_err()
        );
        assert!(
            resolve_run_settings(Backend::Openai, None, Some("bogus".to_string()), None).is_err()
        );
        assert_eq!(
            resolve_run_settings(Backend::Openai, None, Some("max".to_string()), None)
                .unwrap()
                .1
                .as_deref(),
            Some("max")
        );

        assert_eq!(ServiceTier::Fast.as_openai_api_str(), "priority");
        assert_eq!(ServiceTier::Default.as_openai_api_str(), "default");
        assert_eq!(ServiceTier::Flex.as_openai_api_str(), "flex");
    }

    #[test]
    fn test_implicit_effort_respects_model_overrides_and_explicit_effort() {
        // Default OpenAI reasoning effort is medium across models when --thinking-effort is omitted
        let r_default = pipeline::build_routing_info(
            Backend::Openai,
            "gpt-6.3-astra",
            "gpt-5",
            "gpt-6.3-astra",
            None,
            ServiceTier::Fast,
        );
        assert_eq!(r_default.critic_effort, "medium");
        assert_eq!(r_default.falsifier_effort, "medium");
        assert_eq!(r_default.auditor_effort, "medium");

        // Explicit --thinking-effort overrides Critic, Falsifier, and Auditor uniformly
        let r_explicit = pipeline::build_routing_info(
            Backend::Openai,
            "gpt-5",
            "gpt-5",
            "gpt-5",
            Some("high"),
            ServiceTier::Flex,
        );
        assert_eq!(r_explicit.critic_effort, "high");
        assert_eq!(r_explicit.falsifier_effort, "high");
        assert_eq!(r_explicit.auditor_effort, "high");
    }

    #[test]
    fn test_review_report_v09_serialization_and_coverage_markdown() {
        let report = ReviewReport {
            schema_version: pipeline::SCHEMA_VERSION.to_string(),
            target: crate::types::TargetInfo {
                repo: ".".to_string(),
                base_ref: "main".to_string(),
                head_ref: "HEAD".to_string(),
                base_sha: "1234567890".to_string(),
                head_sha: "abcdef1234".to_string(),
            },
            routing: pipeline::build_routing_info(
                Backend::Claude,
                "opus",
                "opus",
                "opus",
                None,
                ServiceTier::Default,
            ),
            verdict: Verdict::Clean,
            static_gates: crate::types::StaticGateReport {
                status: "skipped".to_string(),
                checks: vec![],
            },
            diff_metrics: DiffMetrics::default(),
            blocking_findings: vec![],
            doc_and_wording_findings: vec![],
            perf_findings: vec![],
            test_quality_findings: vec![],
            bloat_candidates: vec![],
            rejected_findings: vec![],
            approach_findings: vec![],
            approach_meta: crate::types::ApproachMeta::default(),
            ui_findings: vec![],
            ui_meta: crate::types::UiMeta::default(),
            coverage: crate::types::CoverageSummary {
                shards_total: 2,
                shards_completed: 2,
                prod_files_included: 5,
                truncated_prod_files: vec![],
                excluded_generated_files: vec!["Cargo.lock".to_string()],
                stage_diagnostics: vec![
                    crate::types::StageDiagnostic::with_usage(
                        "shard_critic_0",
                        "ok",
                        "",
                        &crate::types::UsageSummary {
                            input_tokens: 10_000,
                            cached_input_tokens: 6_240,
                            output_tokens: 500,
                            total_tokens: 10_500,
                            stage_calls: 1,
                            code_mode_calls: 2,
                            ..Default::default()
                        },
                    ),
                    crate::types::StageDiagnostic::new("advisory_critic", "error", "timeout"),
                ],
            },
            usage: crate::types::UsageSummary {
                input_tokens: 10_000,
                cached_input_tokens: 6_240,
                output_tokens: 500,
                total_tokens: 10_500,
                stage_calls: 1,
                code_mode_calls: 2,
                ..Default::default()
            },
        };
        let json: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], "1.0");
        assert_eq!(json["routing"]["backend"], "claude");
        assert_eq!(json["routing"]["critic_model"], "opus");
        assert_eq!(json["routing"]["critic_effort"], "high");
        assert_eq!(json["routing"]["falsifier_effort"], "high");
        assert_eq!(json["routing"]["auditor_effort"], "high");
        assert_eq!(json["routing"]["service_tier"], "default");
        assert_eq!(json["coverage"]["shards_total"], 2);
        assert_eq!(json["coverage"]["shards_completed"], 2);
        assert_eq!(json["coverage"]["prod_files_included"], 5);
        assert_eq!(
            json["coverage"]["excluded_generated_files"][0],
            "Cargo.lock"
        );
        assert_eq!(
            json["coverage"]["stage_diagnostics"][0]["stage"],
            "shard_critic_0"
        );
        assert_eq!(
            json["coverage"]["stage_diagnostics"][0]["input_tokens"],
            10_000
        );
        assert_eq!(
            json["coverage"]["stage_diagnostics"][0]["cached_input_tokens"],
            6_240
        );
        assert_eq!(
            json["coverage"]["stage_diagnostics"][0]["output_tokens"],
            500
        );
        assert_eq!(
            json["coverage"]["stage_diagnostics"][0]["cache_hit_pct"],
            62.4
        );
        // Non-usage diagnostic omits optional telemetry fields
        assert!(
            json["coverage"]["stage_diagnostics"][1]
                .get("input_tokens")
                .is_none()
        );
        assert!(
            json["coverage"]["stage_diagnostics"][1]
                .get("cache_hit_pct")
                .is_none()
        );
        let md = render_markdown(&report);
        assert!(md.contains("- Routing: backend=claude, critic=opus (high), falsifier=opus (high), auditor=opus (high), tier=default"));
        assert!(
            md.contains("- Coverage: 2/2 shards, 5 prod files (0 truncated, 1 generated excluded)")
        );
        assert!(
            md.contains("- Usage: 10500 tokens (6240 cached (62.4%)), 1 stages, 2 code-mode calls")
        );
        assert!(md.contains("- Stage Cache:"));
        assert!(md.contains("shard_critic_0` [ok]: 10000 in, 6240 cached (62.4%), 500 out"));
        assert!(md.contains("### Coverage & Stage Diagnostics"));
        assert!(md.contains("advisory_critic [error]"));
    }

    #[test]
    fn test_render_markdown_test_quality_section_only_when_non_empty() {
        let mut report = ReviewReport {
            schema_version: "0.9".to_string(),
            target: crate::types::TargetInfo {
                repo: ".".to_string(),
                base_ref: "main".to_string(),
                head_ref: "HEAD".to_string(),
                base_sha: "1234567890".to_string(),
                head_sha: "abcdef1234".to_string(),
            },
            routing: pipeline::build_routing_info(
                Backend::Openai,
                "gpt-6.1-terra",
                "gpt-6.1-terra",
                "gpt-6.1-terra",
                None,
                ServiceTier::Fast,
            ),
            verdict: Verdict::Clean,
            static_gates: crate::types::StaticGateReport {
                status: "skipped".to_string(),
                checks: vec![],
            },
            diff_metrics: DiffMetrics::default(),
            blocking_findings: vec![],
            doc_and_wording_findings: vec![],
            perf_findings: vec![],
            test_quality_findings: vec![],
            bloat_candidates: vec![],
            rejected_findings: vec![],
            approach_findings: vec![],
            approach_meta: crate::types::ApproachMeta::default(),
            ui_findings: vec![],
            ui_meta: crate::types::UiMeta::default(),
            coverage: crate::types::CoverageSummary::default(),
            usage: crate::types::UsageSummary::default(),
        };
        assert!(
            !render_markdown(&report).contains("### Test Quality Notes (Advisory — Non-Blocking)")
        );
        report
            .test_quality_findings
            .push(crate::types::TestQualityFinding {
                id: "T-001".to_string(),
                file: "src/auth_test.rs".to_string(),
                lines: [12, 28],
                kind: "tautological_test".to_string(),
                test_name: "test_mock_returns_token".to_string(),
                summary: "Only asserts the stubbed mock return value".to_string(),
                suggested_fix: "Delete this test".to_string(),
            });
        let md = render_markdown(&report);
        assert!(md.contains("### Test Quality Notes (Advisory — Non-Blocking)"));
        assert!(md.contains("T-001"));
        assert!(md.contains("test_mock_returns_token"));
        assert!(md.contains("Suggested fix: Delete this test"));
    }

    #[test]
    fn test_all_cli_flags_and_values_have_help_descriptions() {
        use clap::CommandFactory;

        fn check_command(cmd: &clap::Command, path: &str) {
            assert!(
                cmd.get_about()
                    .is_some_and(|s| !s.to_string().trim().is_empty()),
                "command '{path}' is missing an about description"
            );
            for arg in cmd.get_arguments() {
                let id = arg.get_id().as_str();
                if matches!(id, "help" | "version") {
                    continue;
                }
                assert!(
                    arg.get_help()
                        .is_some_and(|h| !h.to_string().trim().is_empty()),
                    "argument '{id}' on '{path}' is missing a help description"
                );
                if arg.get_action().takes_values() {
                    for pv in arg.get_possible_values() {
                        assert!(
                            pv.get_help()
                                .is_some_and(|h| !h.to_string().trim().is_empty()),
                            "possible value '{}' for '{id}' on '{path}' is missing a help description",
                            pv.get_name()
                        );
                    }
                }
            }
            for sub in cmd.get_subcommands() {
                let sub_path = format!("{path} {}", sub.get_name());
                check_command(sub, &sub_path);
            }
        }

        check_command(&Cli::command(), "kantei");
    }
}
