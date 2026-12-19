use crate::config::DiffConfig;
use crate::git::{self, ChangedFile};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub const MAX_SHARD_BYTES: usize = 80 * 1024;
pub const MIN_MERGE_BYTES: usize = 8 * 1024;
pub const MAX_SHARDS: usize = 6;
const MAX_EVIDENCE_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct DiffShard {
    pub id: usize,
    pub label: String,
    pub files: Vec<String>,
    #[serde(skip)]
    pub diff_text: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShardPlan {
    pub shards: Vec<DiffShard>,
    pub max_shard_bytes: usize,
    #[serde(rename = "excluded_generated_files")]
    pub generated_files: Vec<String>,
    pub test_files: Vec<String>,
    pub prod_files_included: usize,
    pub truncated_prod_files: Vec<String>,
    pub overflow_prod_files: Vec<String>,
    #[serde(skip)]
    pub has_schema_or_protocol_changes: bool,
}

#[derive(Debug, Clone)]
pub struct ShardCandidate {
    pub origin_shard_id: Option<usize>,
    pub sort_shard_id: usize,
    pub idx: usize,
    pub channel: String,
    pub category: String,
    pub severity: String,
    pub file: String,
    pub lines: [usize; 2],
    pub summary: String,
    pub initial_evidence: String,
}

pub fn normalize_repo_path(path: &str) -> String {
    let p = path.trim().replace('\\', "/");
    let p = p.strip_prefix("./").unwrap_or(&p);
    p.strip_prefix('/').unwrap_or(p).to_string()
}

pub fn is_interface_or_entry(path: &str) -> bool {
    let norm = normalize_repo_path(path);
    let lower = norm.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        base,
        "lib.rs"
            | "mod.rs"
            | "main.rs"
            | "types.rs"
            | "protocol.rs"
            | "schema.rs"
            | "api.rs"
            | "index.ts"
            | "index.js"
            | "types.ts"
            | "schema.ts"
            | "main.go"
            | "types.go"
            | "protocol.go"
            | "server.go"
            | "cargo.toml"
            | "go.mod"
            | "package.json"
    ) || lower.contains("/proto/")
        || lower.starts_with("proto/")
        || lower.contains("/protocol/")
        || lower.starts_with("protocol/")
        || lower.contains("/schema/")
        || lower.starts_with("schema/")
        || lower.contains("/types/")
        || lower.starts_with("types/")
        || lower.contains("/api/")
        || lower.starts_with("api/")
        || lower.contains("/rpc/")
        || lower.starts_with("rpc/")
        || lower.contains("/ipc/")
        || lower.starts_with("ipc/")
        || lower.ends_with(".proto")
        || lower.ends_with(".graphql")
        || lower.ends_with(".openapi.yaml")
        || lower.ends_with(".openapi.json")
        || lower.ends_with(".sql")
}

pub fn is_schema_or_protocol_path(path: &str) -> bool {
    let norm = normalize_repo_path(path);
    let lower = norm.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(base, "cargo.toml" | "go.mod" | "package.json") {
        return false;
    }
    matches!(
        base,
        "types.rs"
            | "protocol.rs"
            | "schema.rs"
            | "types.ts"
            | "schema.ts"
            | "types.go"
            | "protocol.go"
    ) || lower.contains("/schema/")
        || lower.starts_with("schema/")
        || lower.contains("/proto/")
        || lower.starts_with("proto/")
        || lower.contains("/protocol/")
        || lower.starts_with("protocol/")
        || lower.contains("/rpc/")
        || lower.starts_with("rpc/")
        || lower.contains("/ipc/")
        || lower.starts_with("ipc/")
        || lower.ends_with(".proto")
        || lower.ends_with(".graphql")
        || lower.ends_with(".sql")
}

pub fn build_shards(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
    files: &[ChangedFile],
    config: &DiffConfig,
) -> anyhow::Result<(HashMap<String, String>, ShardPlan)> {
    let diffs = git::diff_by_file(repo, base_sha, head_sha)?;
    let mut cache: HashMap<String, bool> = HashMap::new();
    let plan = build_shards_with_probe(
        files,
        &diffs,
        &config.exclude_globs,
        config.max_shard_bytes,
        |rel_path| {
            *cache
                .entry(rel_path.to_string())
                .or_insert_with(|| git::file_exists_at_ref(repo, head_sha, rel_path))
        },
    );
    Ok((diffs, plan))
}

#[derive(Debug, Clone)]
struct ProdItem {
    path: String,
    diff: String,
    bytes: usize,
    is_interface: bool,
}

#[derive(Debug, Clone)]
struct WorkingShard {
    labels: Vec<String>,
    items: Vec<ProdItem>,
    bytes: usize,
}

impl WorkingShard {
    fn new(label: String) -> Self {
        Self {
            labels: vec![label],
            items: Vec::new(),
            bytes: 0,
        }
    }

    fn push(&mut self, item: ProdItem) {
        self.bytes += item.bytes;
        self.items.push(item);
    }

    fn merge_from(&mut self, mut other: WorkingShard) {
        for l in other.labels {
            if !self.labels.contains(&l) {
                self.labels.push(l);
            }
        }
        self.bytes += other.bytes;
        self.items.append(&mut other.items);
    }

    fn label_string(&self) -> String {
        self.labels.join(" + ")
    }

    fn interface_count(&self) -> usize {
        self.items.iter().filter(|i| i.is_interface).count()
    }
}

fn find_subsystem_root<F>(path: &str, marker_exists: &mut F) -> String
where
    F: FnMut(&str) -> bool,
{
    let norm = normalize_repo_path(path);
    let segs: Vec<&str> = norm.split('/').collect();
    // Walk ancestor directories from deepest parent up to depth 1 (excluding repo root "")
    if segs.len() > 1 {
        for depth in (1..segs.len()).rev() {
            let dir = segs[..depth].join("/");
            for marker in ["Cargo.toml", "go.mod", "package.json"] {
                let cand = format!("{dir}/{marker}");
                if marker_exists(&cand) {
                    return dir;
                }
            }
        }
        return segs[0].to_string();
    }
    "(root)".to_string()
}

fn two_level_prefix(path: &str) -> String {
    let norm = normalize_repo_path(path);
    let mut parts = norm.split('/');
    match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => format!("{a}/{b}"),
        (Some(a), None) => a.to_string(),
        _ => "(root)".to_string(),
    }
}

fn truncate_diff_utf8(raw: &str, max_bytes: usize) -> String {
    let marker = "\n... [diff truncated; use tools.read_file({ path, start_line, end_line }) to inspect omitted ranges] ...\n";
    let cap = max_bytes.saturating_sub(marker.len());
    let mut cut = cap.min(raw.len());
    while cut > 0 && !raw.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = raw[..cut].to_string();
    out.push_str(marker);
    out
}

fn sort_prod_items(items: &mut [ProdItem]) {
    items.sort_by(|a, b| {
        b.is_interface
            .cmp(&a.is_interface)
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| a.path.cmp(&b.path))
    });
}

pub fn build_shards_with_probe<F>(
    files: &[ChangedFile],
    diffs: &HashMap<String, String>,
    extra_exclude_globs: &[String],
    max_shard_bytes: Option<usize>,
    mut marker_exists: F,
) -> ShardPlan
where
    F: FnMut(&str) -> bool,
{
    let max_bytes = max_shard_bytes.unwrap_or(MAX_SHARD_BYTES).max(1024);
    let mut generated_files = Vec::new();
    let mut test_files = Vec::new();
    let mut prod_files = Vec::new();
    let mut has_schema_or_protocol_changes = false;

    for f in files {
        if is_schema_or_protocol_path(&f.path) {
            has_schema_or_protocol_changes = true;
        }
        if git::is_generated_or_artifact(&f.path, extra_exclude_globs) {
            generated_files.push(f.path.clone());
        } else if f.is_test {
            test_files.push(f.path.clone());
        } else {
            prod_files.push(f);
        }
    }

    generated_files.sort();
    test_files.sort();

    let mut groups: BTreeMap<String, Vec<ProdItem>> = BTreeMap::new();
    let mut truncated_prod_files = Vec::new();
    let mut overflow_prod_files = Vec::new();

    for f in prod_files {
        let root = find_subsystem_root(&f.path, &mut marker_exists);
        let raw_diff = diffs.get(&f.path).cloned().unwrap_or_default();
        let (diff, was_truncated) = if raw_diff.len() > max_bytes {
            (truncate_diff_utf8(&raw_diff, max_bytes), true)
        } else {
            (raw_diff, false)
        };
        if was_truncated {
            truncated_prod_files.push(f.path.clone());
        }
        let bytes = diff.len();
        groups.entry(root).or_default().push(ProdItem {
            is_interface: is_interface_or_entry(&f.path),
            path: f.path.clone(),
            diff,
            bytes,
        });
    }

    let mut ordered_groups: Vec<(String, Vec<ProdItem>, usize)> = groups
        .into_iter()
        .map(|(root, mut items)| {
            sort_prod_items(&mut items);
            let total: usize = items.iter().map(|i| i.bytes).sum();
            (root, items, total)
        })
        .collect();
    ordered_groups.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    // Step 1: Build initial shards, splitting oversized groups by 2-level path prefix and bin-packing
    let mut working: Vec<WorkingShard> = Vec::new();
    for (root, items, total) in ordered_groups {
        if total <= max_bytes {
            let mut ws = WorkingShard::new(root);
            for it in items {
                ws.push(it);
            }
            working.push(ws);
            continue;
        }

        let mut sub_map: BTreeMap<String, Vec<ProdItem>> = BTreeMap::new();
        for it in items {
            let pref = two_level_prefix(&it.path);
            sub_map.entry(pref).or_default().push(it);
        }
        let mut subgroups: Vec<(String, Vec<ProdItem>, usize)> = sub_map
            .into_iter()
            .map(|(pref, mut sub_items)| {
                sort_prod_items(&mut sub_items);
                let sub_total: usize = sub_items.iter().map(|i| i.bytes).sum();
                (pref, sub_items, sub_total)
            })
            .collect();
        subgroups.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

        let mut bins: Vec<WorkingShard> = Vec::new();
        for (pref, sub_items, sub_total) in subgroups {
            if sub_total <= max_bytes {
                if let Some(bin) = bins.iter_mut().find(|b| b.bytes + sub_total <= max_bytes) {
                    if !bin.labels.contains(&pref) {
                        bin.labels.push(pref);
                    }
                    for it in sub_items {
                        bin.push(it);
                    }
                } else {
                    let mut ws = WorkingShard::new(pref);
                    for it in sub_items {
                        ws.push(it);
                    }
                    bins.push(ws);
                }
            } else {
                // Subgroup itself exceeds max_bytes: bin-pack individual files in priority order
                for it in sub_items {
                    if let Some(bin) = bins.iter_mut().find(|b| b.bytes + it.bytes <= max_bytes) {
                        if !bin.labels.contains(&pref) {
                            bin.labels.push(pref.clone());
                        }
                        bin.push(it);
                    } else {
                        let mut ws = WorkingShard::new(pref.clone());
                        ws.push(it);
                        bins.push(ws);
                    }
                }
            }
        }
        working.extend(bins);
    }

    // Step 2: Merge sub-MIN_MERGE_BYTES shards when they fit under max_bytes
    loop {
        if working.len() <= 1 {
            break;
        }
        let mut small_idx: Option<usize> = None;
        for (idx, ws) in working.iter().enumerate() {
            if ws.bytes < MIN_MERGE_BYTES {
                small_idx = match small_idx {
                    None => Some(idx),
                    Some(best) => {
                        if ws.bytes < working[best].bytes {
                            Some(idx)
                        } else {
                            Some(best)
                        }
                    }
                };
            }
        }
        let Some(src_idx) = small_idx else {
            break;
        };
        let src_bytes = working[src_idx].bytes;
        let target_idx = working
            .iter()
            .enumerate()
            .filter(|(idx, ws)| *idx != src_idx && ws.bytes + src_bytes <= max_bytes)
            .min_by_key(|(_, ws)| ws.bytes)
            .map(|(idx, _)| idx);
        let Some(dst_idx) = target_idx else {
            break;
        };
        let src = working.remove(src_idx);
        let adj_dst = if src_idx < dst_idx {
            dst_idx - 1
        } else {
            dst_idx
        };
        working[adj_dst].merge_from(src);
    }

    // Step 3: Cap at MAX_SHARDS, packing overflow items if space remains, else recording truncated_prod_files
    if working.len() > MAX_SHARDS {
        working.sort_by(|a, b| {
            b.interface_count()
                .cmp(&a.interface_count())
                .then_with(|| b.bytes.cmp(&a.bytes))
                .then_with(|| a.label_string().cmp(&b.label_string()))
        });
        let overflow = working.split_off(MAX_SHARDS);
        let mut overflow_items: Vec<ProdItem> =
            overflow.into_iter().flat_map(|ws| ws.items).collect();
        sort_prod_items(&mut overflow_items);
        for it in overflow_items {
            if let Some(bin) = working
                .iter_mut()
                .filter(|b| b.bytes + it.bytes <= max_bytes)
                .min_by_key(|b| b.bytes)
            {
                bin.push(it);
            } else {
                if !overflow_prod_files.contains(&it.path) {
                    overflow_prod_files.push(it.path.clone());
                }
                if !truncated_prod_files.contains(&it.path) {
                    truncated_prod_files.push(it.path);
                }
            }
        }
    }

    // Final deterministic shard ordering & assembly
    working.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.label_string().cmp(&b.label_string()))
    });
    truncated_prod_files.sort();
    truncated_prod_files.dedup();
    overflow_prod_files.sort();
    overflow_prod_files.dedup();

    let mut prod_files_included = 0;
    let shards: Vec<DiffShard> = working
        .into_iter()
        .enumerate()
        .map(|(id, mut ws)| {
            sort_prod_items(&mut ws.items);
            prod_files_included += ws.items.len();
            let label = ws.label_string();
            let mut diff_text = String::with_capacity(ws.bytes + ws.items.len());
            let mut shard_files = Vec::with_capacity(ws.items.len());
            for item in ws.items {
                shard_files.push(item.path);
                if !item.diff.is_empty() {
                    diff_text.push_str(&item.diff);
                    if !diff_text.ends_with('\n') {
                        diff_text.push('\n');
                    }
                }
            }
            let bytes = diff_text.len();
            DiffShard {
                id,
                label,
                files: shard_files,
                diff_text,
                bytes,
            }
        })
        .collect();

    ShardPlan {
        shards,
        max_shard_bytes: max_bytes,
        generated_files,
        test_files,
        prod_files_included,
        truncated_prod_files,
        overflow_prod_files,
        has_schema_or_protocol_changes,
    }
}

fn severity_rank(sev: &str) -> u8 {
    match sev {
        "P0" => 0,
        "P1" => 1,
        _ => 2,
    }
}

fn channel_specificity_rank(channel: &str) -> u8 {
    match channel {
        "security" => 0,
        "cross_file_contract" => 1,
        "concurrency_lifecycle" => 2,
        "ci_build_or_config" => 3,
        "local_control_flow" => 4,
        _ => 5,
    }
}

fn lines_overlap_or_near(a: [usize; 2], b: [usize; 2], margin: usize) -> bool {
    let (a_min, a_max) = (a[0].min(a[1]), a[0].max(a[1]));
    let (b_min, b_max) = (b[0].min(b[1]), b[0].max(b[1]));
    a_min <= b_max.saturating_add(margin) && b_min <= a_max.saturating_add(margin)
}

fn tokenize_summary(s: &str) -> HashSet<String> {
    s.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 2)
        .map(str::to_string)
        .collect()
}

pub fn summary_token_jaccard(a: &str, b: &str) -> f64 {
    let set_a = tokenize_summary(a);
    let set_b = tokenize_summary(b);
    if set_a.is_empty() && set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

fn candidate_rank(c: &ShardCandidate) -> (u8, u8, usize, usize) {
    (
        severity_rank(&c.severity),
        channel_specificity_rank(&c.channel),
        c.sort_shard_id,
        c.idx,
    )
}

fn append_distinct_evidence(dst: &mut String, extra: &str) {
    let trimmed = extra.trim();
    if trimmed.is_empty() || dst.contains(trimmed) {
        return;
    }
    if !dst.is_empty() {
        dst.push_str("\n---\n");
    }
    dst.push_str(trimmed);
    if dst.len() > MAX_EVIDENCE_BYTES {
        let mut cut = MAX_EVIDENCE_BYTES;
        while cut > 0 && !dst.is_char_boundary(cut) {
            cut -= 1;
        }
        dst.truncate(cut);
    }
}

pub fn deduplicate_candidates(mut candidates: Vec<ShardCandidate>) -> Vec<ShardCandidate> {
    // Deterministic input order before clustering
    candidates.sort_by_key(|c| (c.sort_shard_id, c.idx));
    let mut merged: Vec<ShardCandidate> = Vec::new();

    for mut cand in candidates {
        cand.file = normalize_repo_path(&cand.file);
        let dup_idx = merged.iter().position(|existing| {
            if existing.file != cand.file || !lines_overlap_or_near(existing.lines, cand.lines, 5) {
                return false;
            }
            let jaccard_match = summary_token_jaccard(&existing.summary, &cand.summary) >= 0.45;
            // Same-critic nearby defects are distinct unless their summaries describe the same failure.
            // Cross-shard / cross-boundary duplicates also merge on same channel.
            jaccard_match
                || (existing.sort_shard_id != cand.sort_shard_id && existing.channel == cand.channel)
        });
        if let Some(idx) = dup_idx {
            let existing = &mut merged[idx];
            if candidate_rank(&cand) < candidate_rank(existing) {
                let prev_evidence = existing.initial_evidence.clone();
                let prev_origin = existing.origin_shard_id;
                let mut winner = cand;
                append_distinct_evidence(&mut winner.initial_evidence, &prev_evidence);
                if winner.origin_shard_id.is_none() {
                    winner.origin_shard_id = prev_origin;
                }
                *existing = winner;
            } else {
                append_distinct_evidence(&mut existing.initial_evidence, &cand.initial_evidence);
                if existing.origin_shard_id.is_none() {
                    existing.origin_shard_id = cand.origin_shard_id;
                }
            }
        } else {
            if cand.initial_evidence.len() > MAX_EVIDENCE_BYTES {
                let mut cut = MAX_EVIDENCE_BYTES;
                while cut > 0 && !cand.initial_evidence.is_char_boundary(cut) {
                    cut -= 1;
                }
                cand.initial_evidence.truncate(cut);
            }
            merged.push(cand);
        }
    }

    merged.sort_by_key(|c| (c.sort_shard_id, c.idx));
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf(path: &str, is_test: bool) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            old_path: None,
            status: "M".to_string(),
            is_test,
            added: 10,
            deleted: 2,
        }
    }

    #[test]
    fn test_build_shards_partitions_groups_merges_and_caps() {
        let files = vec![
            cf("Cargo.lock", false),
            cf("crates/a/src/lib.rs", false),
            cf("crates/a/src/helper.rs", false),
            cf("crates/a/tests/int.rs", true),
            cf("server/main.go", false),
            cf("web/src/index.ts", false),
        ];
        let mut diffs = HashMap::new();
        diffs.insert("Cargo.lock".to_string(), "x".repeat(50_000));
        diffs.insert("crates/a/src/lib.rs".to_string(), "a".repeat(20_000));
        diffs.insert("crates/a/src/helper.rs".to_string(), "b".repeat(15_000));
        diffs.insert("crates/a/tests/int.rs".to_string(), "t".repeat(10_000));
        diffs.insert("server/main.go".to_string(), "g".repeat(12_000));
        diffs.insert("web/src/index.ts".to_string(), "w".repeat(2_000)); // < 8KB, should merge

        let plan = build_shards_with_probe(&files, &diffs, &[], None, |p| {
            matches!(p, "crates/a/Cargo.toml" | "server/go.mod" | "web/package.json")
        });
        assert_eq!(plan.generated_files, vec!["Cargo.lock"]);
        assert_eq!(plan.test_files, vec!["crates/a/tests/int.rs"]);
        assert_eq!(plan.prod_files_included, 4);
        assert!(plan.truncated_prod_files.is_empty());
        // web (2KB) merges into server (12KB), crates/a stays 35KB -> 2 shards total
        assert_eq!(plan.shards.len(), 2);
        // Within crates/a shard, lib.rs (interface) is ordered before helper.rs
        let a_shard = plan
            .shards
            .iter()
            .find(|s| s.files.contains(&"crates/a/src/lib.rs".to_string()))
            .unwrap();
        assert_eq!(a_shard.files[0], "crates/a/src/lib.rs");
    }

    #[test]
    fn test_build_shards_caps_at_max_shards_and_records_overflow() {
        let mut files = Vec::new();
        let mut diffs = HashMap::new();
        for i in 0..8 {
            let p = format!("sub{i}/mod.rs");
            files.push(cf(&p, false));
            diffs.insert(p, "x".repeat(70 * 1024));
        }
        let plan = build_shards_with_probe(&files, &diffs, &[], Some(80 * 1024), |_| false);
        assert_eq!(plan.shards.len(), MAX_SHARDS);
        assert_eq!(plan.prod_files_included, MAX_SHARDS);
        assert_eq!(plan.truncated_prod_files.len(), 2);
        assert_eq!(plan.overflow_prod_files.len(), 2);
    }

    #[test]
    fn test_deduplicate_candidates_prefers_severity_then_channel_and_merges_evidence() {
        let cands = vec![
            ShardCandidate {
                origin_shard_id: Some(0),
                sort_shard_id: 0,
                idx: 0,
                channel: "local_control_flow".to_string(),
                category: "correctness".to_string(),
                severity: "P1".to_string(),
                file: "./src/auth.rs".to_string(),
                lines: [40, 48],
                summary: "Auth token check bypassed when header empty".to_string(),
                initial_evidence: "evidence from shard 0".to_string(),
            },
            ShardCandidate {
                origin_shard_id: Some(1),
                sort_shard_id: 1,
                idx: 0,
                channel: "security".to_string(),
                category: "security".to_string(),
                severity: "P0".to_string(),
                file: "src/auth.rs".to_string(),
                lines: [45, 52],
                summary: "Auth token check bypassed when header is empty".to_string(),
                initial_evidence: "evidence from shard 1".to_string(),
            },
            ShardCandidate {
                origin_shard_id: Some(0),
                sort_shard_id: 0,
                idx: 1,
                channel: "local_control_flow".to_string(),
                category: "correctness".to_string(),
                severity: "P1".to_string(),
                file: "src/auth.rs".to_string(),
                lines: [100, 110],
                summary: "Unrelated panic on index out of bounds".to_string(),
                initial_evidence: "other evidence".to_string(),
            },
        ];
        let deduped = deduplicate_candidates(cands);
        assert_eq!(deduped.len(), 2);
        let winner = deduped.iter().find(|c| c.lines[0] == 45).unwrap();
        assert_eq!(winner.severity, "P0");
        assert_eq!(winner.channel, "security");
        assert_eq!(winner.origin_shard_id, Some(1));
        assert!(winner.initial_evidence.contains("evidence from shard 1"));
        assert!(winner.initial_evidence.contains("evidence from shard 0"));
    }

    #[test]
    fn test_deduplicate_candidates_keeps_distinct_nearby_same_shard_defects() {
        let cands = vec![
            ShardCandidate {
                origin_shard_id: Some(0),
                sort_shard_id: 0,
                idx: 0,
                channel: "concurrency_lifecycle".to_string(),
                category: "concurrency".to_string(),
                severity: "P1".to_string(),
                file: "src/worker.rs".to_string(),
                lines: [40, 44],
                summary: "Lock acquisition order deadlock between queue and registry".to_string(),
                initial_evidence: "deadlock trace".to_string(),
            },
            ShardCandidate {
                origin_shard_id: Some(0),
                sort_shard_id: 0,
                idx: 1,
                channel: "concurrency_lifecycle".to_string(),
                category: "concurrency".to_string(),
                severity: "P1".to_string(),
                file: "src/worker.rs".to_string(),
                lines: [46, 48],
                summary: "Use-after-close on shutdown channel drops pending receipts".to_string(),
                initial_evidence: "shutdown race trace".to_string(),
            },
        ];
        let deduped = deduplicate_candidates(cands);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn test_is_schema_or_protocol_path_excludes_package_manifests() {
        for manifest in [
            "Cargo.toml",
            "crates/core/Cargo.toml",
            "crates/protocol/Cargo.toml",
            "go.mod",
            "server/go.mod",
            "package.json",
            "web/package.json",
            "packages/protocol/package.json",
        ] {
            assert!(
                !is_schema_or_protocol_path(manifest),
                "expected package manifest {manifest} not to trigger schema/protocol path"
            );
        }

        for schema_path in [
            "proto/api.proto",
            "crates/core/proto/service.proto",
            "api/schema.graphql",
            "migrations/001_init.sql",
            "src/schema/v1.rs",
            "crates/wire/src/protocol/mod.rs",
            "src/rpc/handler.rs",
            "src/ipc/bridge.rs",
            "crates/core/src/types.rs",
            "crates/core/src/schema.rs",
            "crates/core/src/protocol.rs",
            "web/src/types.ts",
            "web/src/schema.ts",
            "pkg/types.go",
            "pkg/protocol.go",
        ] {
            assert!(
                is_schema_or_protocol_path(schema_path),
                "expected schema/protocol path {schema_path} to return true"
            );
        }

        let files = vec![cf("Cargo.toml", false), cf("src/lib.rs", false)];
        let plan = build_shards_with_probe(&files, &HashMap::new(), &[], None, |_| false);
        assert!(!plan.has_schema_or_protocol_changes);
    }
}
