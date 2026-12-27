use crate::types::{DecisionEntry, DecisionLog, DiffMetrics};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub fn load(path: &Path) -> Result<DecisionLog> {
    if !path.exists() {
        return Ok(DecisionLog::default());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read decision log {}", path.display()))?;
    let log: DecisionLog = serde_json::from_str(&raw)
        .with_context(|| format!("parse decision log {}", path.display()))?;
    Ok(log)
}

pub fn save(path: &Path, log: &DecisionLog) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(log)?;
    std::fs::write(path, data).with_context(|| format!("write decision log {}", path.display()))?;
    Ok(())
}

/// Evaluates the heuristic/parser spiral circuit breaker from prior rounds.
/// Triggers when:
/// - Any file has 3 non-repro fixes or non-repro reports in all of the last 3 rounds, OR
/// - Production LoC grew > 15% over baseline_prod_loc_added during review fixes without repro tests.
pub fn check_circuit_breaker(log: &DecisionLog, metrics: &DiffMetrics) -> Vec<String> {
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

    if let Some(baseline) = log.baseline_prod_loc_added
        && baseline >= 20
        && log.rounds >= 1
    {
        let prior_round_had_blocking = match (log.last_blocking_count, log.last_verdict.as_deref())
        {
            (Some(cnt), _) => cnt > 0,
            (None, Some(v)) => v.eq_ignore_ascii_case("blocking"),
            (None, None) => log
                .entries
                .iter()
                .any(|e| e.round == log.rounds && e.outcome == "fixed"),
        };
        let growth = metrics.prod_lines_added.saturating_sub(baseline);
        let ratio = growth as f64 / baseline as f64;
        let has_repro_in_last_round = log
            .entries
            .iter()
            .any(|e| e.round == log.rounds && e.had_repro);
        if prior_round_had_blocking && ratio > 0.15 && !has_repro_in_last_round {
            let marker = format!(
                "<overall: prod_lines_added grew {:.1}% ({} -> {}) without repro>",
                ratio * 100.0,
                baseline,
                metrics.prod_lines_added
            );
            flagged.push(marker);
        }
    }

    flagged.sort();
    flagged.dedup();
    flagged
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

pub fn append_round_outcome(
    log: &mut DecisionLog,
    prod_lines_added: usize,
    new_entries: Vec<DecisionEntry>,
    verdict: &str,
    blocking_count: usize,
) {
    append_round_entries(log, prod_lines_added, new_entries);
    log.last_verdict = Some(verdict.to_string());
    log.last_blocking_count = Some(blocking_count);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_circuit_breaker_skips_loc_growth_check_after_clean_round() {
        let mut log = DecisionLog::default();
        append_round_outcome(&mut log, 336, Vec::new(), "clean", 0);
        let metrics = DiffMetrics {
            prod_lines_added: 417,
            ..Default::default()
        };
        let flagged = check_circuit_breaker(&log, &metrics);
        assert!(
            flagged.is_empty(),
            "clean prior round must not false-trigger LOC growth circuit breaker: {flagged:?}"
        );
    }

    #[test]
    fn test_circuit_breaker_triggers_loc_growth_after_blocking_round_without_repro() {
        let mut log = DecisionLog::default();
        append_round_outcome(&mut log, 200, Vec::new(), "blocking", 1);
        let metrics = DiffMetrics {
            prod_lines_added: 260,
            ..Default::default()
        };
        let flagged = check_circuit_breaker(&log, &metrics);
        assert!(
            flagged
                .iter()
                .any(|s| s.contains("prod_lines_added grew 30.0%")),
            "expected LOC growth circuit breaker after blocking round, got {flagged:?}"
        );
    }
}
