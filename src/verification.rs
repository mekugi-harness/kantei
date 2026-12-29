//! Validate trusted CI receipts. No receipt field is a command to execute.
use crate::git;
use crate::types::{DecisionLog, ExternalRepro, TargetInfo};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    schema_version: String,
    round: usize,
    pairs: Vec<Pair>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    finding_id: String,
    test_path: String,
    before: TestRun,
    after: TestRun,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestRun {
    test_id: String,
    command: String,
    run_id: String,
    head_sha: String,
    clean_revision: bool,
    tests_run: usize,
    exit_code: i32,
    outcome: String,
}

fn check_revisions(repo: &Path, previous: &str, red: &str, green: &str) -> Result<()> {
    ensure!(
        git::rev_parse(repo, red)?.as_deref() == Some(red),
        "before.head_sha must name a local commit by its full SHA"
    );
    if red != previous {
        // A new regression test can be committed on the old implementation.
        // Reject merges and cross-boundary renames, not just edited sources.
        let parents = git::git_stdout(repo, &["rev-list", "--parents", "-1", red])?;
        ensure!(
            parents.trim() == format!("{red} {previous}"),
            "before must use the reviewed head or its direct test-only child"
        );
        let paths = git::changed_paths(repo, previous, red)?;
        ensure!(
            !paths.is_empty() && paths.iter().all(|p| git::is_test_path(p)),
            "before changed more than tests on the reviewed head"
        );
    }
    let changes = git::changed_paths(repo, red, green)?;
    ensure!(
        !changes.is_empty() && !changes.iter().any(|p| git::is_test_path(p)),
        "before and after must change the implementation and keep tests identical"
    );
    Ok(())
}

pub fn apply(
    path: &Path,
    repo: &Path,
    target: &TargetInfo,
    log: &mut DecisionLog,
) -> Result<Vec<String>> {
    let raw = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let proof: Verification = serde_json::from_slice(&raw)?;
    ensure!(
        proof.schema_version == "kantei.verification.v1" && !proof.pairs.is_empty(),
        "expected kantei.verification.v1 with at least one pair"
    );
    let prior = log
        .last_review
        .as_ref()
        .context("decision log has no pinned review")?;
    ensure!(
        log.schema_version == "kantei.decision-log.v1"
            && proof.round > 0
            && proof.round == log.rounds
            && prior.base_sha == target.base_sha
            && prior.head_sha != target.head_sha,
        "expected the preceding round, the same base and a new head"
    );
    let mut runs = HashSet::new();
    let mut tests = HashSet::new();
    let mut checked_revisions = HashSet::new();
    let mut ids = Vec::new();
    for pair in &proof.pairs {
        let (id, red, green) = (&pair.finding_id, &pair.before, &pair.after);
        let entry = log
            .entries
            .iter_mut()
            .find(|e| {
                e.round == proof.round
                    && e.outcome == "reported"
                    && e.finding_id.as_ref() == Some(id)
                    && !e.had_repro
            })
            .context("expected an unverified prior finding; unknown or duplicate ID")?;
        ensure!(
            !red.test_id.trim().is_empty()
                && red.test_id == green.test_id
                && !red.command.trim().is_empty()
                && red.command == green.command
                && red.tests_run == 1
                && green.tests_run == 1
                && red.clean_revision
                && green.clean_revision
                && red.exit_code > 0
                && red.outcome == "failed"
                && green.exit_code == 0
                && green.outcome == "passed",
            "{id}: expected one identical named test and command, failing then passing on clean revisions"
        );
        ensure!(
            [red, green]
                .iter()
                .all(|r| !r.run_id.trim().is_empty() && runs.insert(&r.run_id))
                && tests.insert(&red.test_id),
            "{id}: missing or reused run or test identity"
        );
        ensure!(
            green.head_sha == target.head_sha,
            "{id}: after must match the review head"
        );
        if checked_revisions.insert(&red.head_sha) {
            check_revisions(repo, &prior.head_sha, &red.head_sha, &green.head_sha)?;
        }
        // Test names do not pin file contents. Check the CI-declared case
        // even in layouts not recognized by the general test classifier.
        let test = &pair.test_path;
        ensure!(
            test.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "{id}: test_path must be relative to the repository root"
        );
        let before = git::tree_entry(repo, &red.head_sha, test)?;
        ensure!(
            matches!(before.split_whitespace().next(), Some("100644" | "100755"))
                && before == git::tree_entry(repo, &green.head_sha, test)?,
            "{id}: test_path must name an unchanged regular file"
        );
        entry.had_repro = true;
        entry.external_repro = Some(ExternalRepro {
            test_id: red.test_id.clone(),
            before_sha: red.head_sha.clone(),
            after_sha: green.head_sha.clone(),
            before_run_id: red.run_id.clone(),
            after_run_id: green.run_id.clone(),
        });
        ids.push(id.clone());
    }
    Ok(ids)
}
