use crate::git;
use crate::types::{
    DecisionEntry, DecisionLog, DiffMetrics, LastReview, ReviewReport, RoundChange, TargetInfo,
    Verdict,
};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub fn load(
    path: &Path,
    evidence: Option<&Path>,
    repo: &Path,
    target: &TargetInfo,
) -> Result<DecisionLog> {
    // Diff hunks and lookup tools can both read pinned trees, even for
    // snapshots of untracked files. Redacting the log prompt is not enough.
    let root = git::toplevel(repo)?;
    for (flag, file) in [("--decision-log", Some(path)), ("--evidence", evidence)] {
        let Some(file) = file else { continue };
        let absolute = if file.try_exists()? {
            file.canonicalize()?
        } else {
            std::path::absolute(file)?
        };
        if let Ok(relative) = absolute.strip_prefix(&root) {
            let name = relative
                .to_str()
                .context("expected UTF-8 review input path")?;
            for sha in [&target.base_sha, &target.head_sha] {
                ensure!(
                    git::tree_entry(repo, sha, name)?.is_empty(),
                    "{flag} is in the review; keep logs and evidence outside the repository"
                );
            }
        }
    }
    if !path.exists() {
        return Ok(DecisionLog::default());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read decision log {}", path.display()))?;
    let log: DecisionLog = serde_json::from_str(&raw)
        .with_context(|| format!("parse decision log {}", path.display()))?;
    Ok(log)
}

fn save(path: &Path, log: &DecisionLog) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(log)?;
    std::fs::write(path, data).with_context(|| format!("write decision log {}", path.display()))?;
    Ok(())
}

/// Only repeated non-repro rounds can stop review before inference.
pub fn check_circuit_breaker(log: &DecisionLog) -> Vec<String> {
    let mut non_repro: HashMap<_, HashSet<usize>> = HashMap::new();
    for entry in &log.entries {
        // Kantei records reports, not fixes. A round without a new report
        // breaks that streak; old reports must not poison future reviews.
        let recent_report = entry.outcome == "reported"
            && entry.round > log.rounds.saturating_sub(3)
            && entry.round <= log.rounds;
        if !entry.had_repro && (entry.outcome == "fixed" || recent_report) {
            non_repro
                .entry((&entry.file, &entry.outcome))
                .or_default()
                .insert(entry.round);
        }
    }

    let mut flagged: Vec<String> = non_repro
        .into_iter()
        .filter(|(_, rounds)| rounds.len() >= 3)
        .map(|((file, _), _)| file.clone())
        .collect();

    flagged.sort();
    flagged.dedup();
    flagged
}

fn unverified_blockers(log: &DecisionLog) -> usize {
    let mut reports = 0;
    let mut verified = 0;
    for entry in &log.entries {
        if entry.round == log.rounds && matches!(entry.outcome.as_str(), "reported" | "fixed") {
            reports += 1;
            verified += usize::from(entry.had_repro);
        }
    }
    // Older logs may not have entries for static-gate blockers. One
    // verified finding must not exempt the rest of the round.
    let blockers = log
        .last_blocking_count
        .unwrap_or_else(|| match &log.last_verdict {
            Some(v) if v.eq_ignore_ascii_case("blocking") => reports.max(1),
            Some(v) if v.eq_ignore_ascii_case("clean") => 0,
            _ => reports,
        });
    blockers.saturating_sub(verified)
}

pub fn compare_rounds(
    repo: &Path,
    target: &TargetInfo,
    log: &DecisionLog,
    metrics: &DiffMetrics,
) -> Result<Option<RoundChange>> {
    if log.rounds == 0 {
        return Ok(None);
    }
    let prior = log.last_review.as_ref();
    let baseline = prior
        .map(|r| r.prod_lines_added)
        .or_else(|| {
            log.entries
                .iter()
                .find(|e| e.round == log.rounds)
                .map(|e| e.prod_loc_added)
        })
        .or(log.baseline_prod_loc_added);
    let Some(baseline) = baseline else {
        return Ok(None);
    };
    let comparable = prior.filter(|r| r.base_sha == target.base_sha);
    let net = comparable.map(|r| {
        metrics
            .prod_net_loc_delta
            .saturating_sub(r.prod_net_loc_delta)
    });
    let mut rewritten_files = Vec::new();
    let mut repeated_rewrites = Vec::new();
    let mut replacement_lines = None;
    // A saved net still works if an ephemeral head was garbage-collected.
    if let Some(r) = comparable
        && git::rev_parse(repo, &r.head_sha)?.as_ref() == Some(&r.head_sha)
    {
        let previous: HashSet<_> = r.rewritten_files.iter().collect();
        let mut replaced = 0;
        for f in git::changed_files(repo, &r.head_sha, &target.head_sha)? {
            let overlap = f.added.min(f.deleted);
            if f.is_test || overlap == 0 {
                continue;
            }
            replaced += overlap;
            if previous.contains(f.old_path.as_ref().unwrap_or(&f.path)) {
                repeated_rewrites.push(f.path.clone());
            }
            rewritten_files.push(f.path);
        }
        replacement_lines = Some(replaced);
    }
    let unverified = unverified_blockers(log);
    // Unpinned v1 logs have no net count. Retain their conservative
    // additions warning for one transition, never label it net growth.
    let growth = net.map_or_else(
        || metrics.prod_lines_added.saturating_sub(baseline),
        |delta| delta.max(0) as usize,
    );
    let redesign_required =
        baseline >= 20 && unverified > 0 && growth as f64 / baseline as f64 > 0.15;
    Ok(Some(RoundChange {
        prior_prod_lines_added: baseline,
        prod_net_loc_delta: net,
        replacement_lines,
        rewritten_files,
        repeated_rewrites,
        unverified_blockers: unverified,
        redesign_required,
    }))
}

impl RoundChange {
    pub fn summary(&self) -> String {
        let baseline = self.prior_prod_lines_added;
        let net = match self.prod_net_loc_delta {
            Some(delta) if baseline > 0 => format!(
                "net {delta:+} ({:.1}% of prior +{baseline})",
                100.0 * delta as f64 / baseline as f64
            ),
            Some(delta) => format!("net {delta:+}"),
            None => format!("net unavailable; comparing additions only against +{baseline}"),
        };
        let replacement = self.replacement_lines.map_or_else(
            || "replacement count unavailable".to_owned(),
            |lines| {
                format!(
                    "{lines} lines replaced, {} files rewritten again",
                    self.repeated_rewrites.len()
                )
            },
        );
        format!(
            "Production since prior round: {net}; {replacement}; {} prior blockers without repro.",
            self.unverified_blockers
        )
    }
}

pub fn append_round_entries(
    log: &mut DecisionLog,
    prod_lines_added: usize,
    new_entries: Vec<DecisionEntry>,
) {
    if log.baseline_prod_loc_added.is_none() {
        log.baseline_prod_loc_added = Some(prod_lines_added);
    }
    log.rounds += 1;
    log.entries.extend(new_entries);
}

/// Only completed reviews advance the baseline. An empty diff can be
/// a complete rollback, and must still consume matched regression proof.
pub fn record(
    path: Option<&Path>,
    log: &mut DecisionLog,
    report: &ReviewReport,
    approach_entries: Vec<DecisionEntry>,
) -> Result<()> {
    let Some(path) = path else { return Ok(()) };
    let verdict = match report.verdict {
        Verdict::Clean => "clean",
        Verdict::Blocking => "blocking",
        Verdict::RedesignRequired => "redesign_required",
        Verdict::CircuitBreaker | Verdict::Incomplete => return Ok(()),
    };
    let target = &report.target;
    let metrics = &report.diff_metrics;
    // Use the final report so that every blocker, including a static
    // gate, has exactly the ID that the consumer received.
    let now = OffsetDateTime::now_utc().format(&Rfc3339)?;
    let mut entries: Vec<_> = report
        .blocking_findings
        .iter()
        .map(|f| DecisionEntry {
            round: log.rounds + 1,
            finding_id: Some(f.id.clone()),
            external_repro: None,
            file: f.file.clone(),
            summary: f.summary.clone(),
            outcome: "reported".to_string(),
            had_repro: f.proof.proof_type == "repro_test" && f.proof.verified,
            prod_loc_added: metrics.prod_lines_added,
            recorded_at: now.clone(),
        })
        .collect();
    entries.extend(approach_entries);
    append_round_entries(log, metrics.prod_lines_added, entries);
    log.last_verdict = Some(verdict.to_owned());
    log.last_blocking_count = Some(report.blocking_findings.len());
    log.last_review = Some(LastReview {
        base_sha: target.base_sha.clone(),
        head_sha: target.head_sha.clone(),
        prod_lines_added: metrics.prod_lines_added,
        prod_net_loc_delta: metrics.prod_net_loc_delta,
        rewritten_files: metrics
            .round_change
            .as_ref()
            .map(|change| change.rewritten_files.clone())
            .unwrap_or_default(),
    });
    save(path, log)
}
