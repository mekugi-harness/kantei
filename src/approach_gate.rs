use crate::git::{self, ChangedFile};
use crate::types::{ApproachGateDecision, ApproachGateMetrics};
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproachMode {
    Auto,
    ForceOn,
    ForceOff,
}

impl ApproachMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ForceOn => "force_on",
            Self::ForceOff => "force_off",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileGateSummary {
    pub path: String,
    pub status: String,
    pub added: usize,
    pub deleted: usize,
    pub branch_density: f64,
    pub new_state_types: Vec<String>,
    pub triggered_signals: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GateEvaluation {
    pub decision: ApproachGateDecision,
    pub file_summaries: Vec<FileGateSummary>,
    pub added_lines_by_file: HashMap<String, Vec<String>>,
}

/// Returns true when a changed file should be excluded before computing Approach Gate signals.
/// Pure R100 renames are excluded; edited renames (e.g. R085) keep their added/deleted hunks.
pub fn is_excluded_from_gate(file: &ChangedFile) -> bool {
    if file.is_test || file.status == "R100" {
        return true;
    }
    let p = file.path.to_ascii_lowercase();
    let file_name = p.rsplit('/').next().unwrap_or(&p);
    if p.ends_with(".lock")
        || matches!(
            file_name,
            "package-lock.json"
                | "yarn.lock"
                | "pnpm-lock.yaml"
                | "go.sum"
                | "poetry.lock"
                | "gemfile.lock"
                | "composer.lock"
                | "license"
        )
    {
        return true;
    }
    if p.ends_with(".md")
        || p.ends_with(".mdx")
        || p.ends_with(".rst")
        || p.ends_with(".txt")
        || p.ends_with(".min.js")
        || p.ends_with(".min.css")
        || p.ends_with("dist/runtime.mjs")
        || p.ends_with(".snap")
        || p.ends_with(".pb.go")
        || p.ends_with(".pb.rs")
        || p.contains(".generated.")
        || p.starts_with("vendor/")
        || p.contains("/vendor/")
        || p.starts_with("node_modules/")
        || p.contains("/node_modules/")
    {
        return true;
    }
    false
}

/// Parses git diff --unified=0 base..head into per-file lists of added lines (without leading '+').
pub fn extract_added_lines_by_file(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let range = format!("{base_sha}..{head_sha}");
    let raw = git::git_stdout(repo, &["diff", "--unified=0", &range])?;
    Ok(parse_added_lines_from_diff(&raw))
}

pub fn parse_added_lines_from_diff(raw_diff: &str) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_file: Option<String> = None;
    let mut in_hunk = false;
    for line in raw_diff.lines() {
        if line.starts_with("diff --git ") {
            current_file = None;
            in_hunk = false;
            continue;
        }
        if !in_hunk && let Some(path) = parse_diff_plus_header(line) {
            current_file = Some(path);
            continue;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            continue;
        }
        if !in_hunk && (line.starts_with("+++ ") || line.starts_with("--- ")) {
            continue;
        }
        if let Some(code) = line.strip_prefix('+')
            && let Some(file) = &current_file
        {
            map.entry(file.clone()).or_default().push(code.to_string());
        }
    }
    map
}

fn parse_diff_plus_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix("+++ ")?;
    if rest == "/dev/null" {
        return None;
    }
    if let Some(quoted) = rest.strip_prefix('"') {
        let unquoted = unescape_git_quoted_path(quoted)?;
        return Some(unquoted.strip_prefix("b/").unwrap_or(&unquoted).to_string());
    }
    let cleaned = rest.trim_end_matches('\t');
    Some(cleaned.strip_prefix("b/").unwrap_or(cleaned).to_string())
}

fn unescape_git_quoted_path(s: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'"' => return String::from_utf8(bytes).ok(),
            b'\\' if i + 1 < raw.len() => {
                i += 1;
                match raw[i] {
                    b'n' => bytes.push(b'\n'),
                    b't' => bytes.push(b'\t'),
                    b'r' => bytes.push(b'\r'),
                    b'\\' => bytes.push(b'\\'),
                    b'"' => bytes.push(b'"'),
                    b'0'..=b'7' if i + 2 < raw.len() => {
                        let oct = std::str::from_utf8(&raw[i..i + 3]).ok()?;
                        let val = u8::from_str_radix(oct, 8).ok()?;
                        bytes.push(val);
                        i += 2;
                    }
                    other => bytes.push(other),
                }
            }
            other => bytes.push(other),
        }
        i += 1;
    }
    None
}

pub fn evaluate_gate_for_repo(
    repo: &Path,
    base_sha: &str,
    head_sha: &str,
    mode: ApproachMode,
    files: &[ChangedFile],
) -> Result<GateEvaluation> {
    if mode == ApproachMode::ForceOff {
        return Ok(GateEvaluation {
            decision: ApproachGateDecision {
                triggered: false,
                override_mode: mode.as_str().to_string(),
                reasons: Vec::new(),
                metrics: ApproachGateMetrics::default(),
            },
            file_summaries: Vec::new(),
            added_lines_by_file: HashMap::new(),
        });
    }
    let added_lines_by_file = extract_added_lines_by_file(repo, base_sha, head_sha)?;
    let (decision, file_summaries) = evaluate_gate_detailed(mode, files, &added_lines_by_file);
    Ok(GateEvaluation {
        decision,
        file_summaries,
        added_lines_by_file,
    })
}

#[cfg(test)]
pub fn evaluate_gate(
    mode: ApproachMode,
    files: &[ChangedFile],
    added_lines_by_file: &HashMap<String, Vec<String>>,
) -> ApproachGateDecision {
    evaluate_gate_detailed(mode, files, added_lines_by_file).0
}

pub fn evaluate_gate_detailed(
    mode: ApproachMode,
    files: &[ChangedFile],
    added_lines_by_file: &HashMap<String, Vec<String>>,
) -> (ApproachGateDecision, Vec<FileGateSummary>) {
    if mode == ApproachMode::ForceOff {
        return (
            ApproachGateDecision {
                triggered: false,
                override_mode: mode.as_str().to_string(),
                reasons: Vec::new(),
                metrics: ApproachGateMetrics::default(),
            },
            Vec::new(),
        );
    }

    let prod_files: Vec<&ChangedFile> = files
        .iter()
        .filter(|f| !is_excluded_from_gate(f))
        .collect();

    let prod_added_loc: usize = prod_files.iter().map(|f| f.added).sum();
    let prod_deleted_loc: usize = prod_files.iter().map(|f| f.deleted).sum();
    let prod_net_loc: isize = prod_added_loc as isize - prod_deleted_loc as isize;
    let max_file_added_loc: usize = prod_files.iter().map(|f| f.added).max().unwrap_or(0);

    let mut reasons_set: HashSet<&'static str> = HashSet::new();
    let mut max_branch_density: f64 = 0.0;
    let mut custom_mechanism_hits: usize = 0;
    let mut surface_expansion_candidates: Vec<String> = Vec::new();
    let mut file_summaries: Vec<FileGateSummary> = Vec::new();

    if prod_added_loc >= 500 {
        reasons_set.insert("volume_concentration");
    }

    for f in &prod_files {
        let lines = added_lines_by_file
            .get(&f.path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut file_signals: Vec<String> = Vec::new();

        // Signal 1: Single-file net-new subsystem concentration
        let ratio = f.added as f64 / f.deleted.max(1) as f64;
        if f.added >= 250 && ratio >= 2.0 {
            reasons_set.insert("volume_concentration");
            file_signals.push("volume_concentration".to_string());
        }

        // Signal 2: High branch density OR stateful enum (>=6 variants) + match/switch loop
        let branch_tokens: usize = lines.iter().map(|l| git::count_branches(l)).sum();
        let density = if f.added > 0 {
            branch_tokens as f64 / f.added as f64
        } else {
            0.0
        };
        if density > max_branch_density {
            max_branch_density = density;
        }
        let has_state_machine_enum = detect_state_machine_enum(lines);
        if (f.added >= 150 && density >= 0.14) || has_state_machine_enum {
            reasons_set.insert("branch_density");
            file_signals.push("branch_density".to_string());
        }

        // Signal 3: Hand-rolled parser/lexer, low-level OS/FD traversal, or custom infra
        if f.added >= 60 && detect_custom_mechanism_pattern(lines) {
            custom_mechanism_hits += 1;
            reasons_set.insert("custom_mechanism_pattern");
            file_signals.push("custom_mechanism_pattern".to_string());
        }

        // Collect stateful struct/enum definitions (each with >= 3 fields/variants)
        let new_state_types = extract_stateful_types(lines);
        if f.status == "A" && new_state_types.len() >= 3 {
            surface_expansion_candidates.push(f.path.clone());
        }

        file_summaries.push(FileGateSummary {
            path: f.path.clone(),
            status: f.status.clone(),
            added: f.added,
            deleted: f.deleted,
            branch_density: (density * 1000.0).round() / 1000.0,
            new_state_types,
            triggered_signals: file_signals,
        });
    }

    // Signal 4: >= 3 new stateful struct/enum definitions in a new file while changing <= 2 external caller files
    let external_changed_prod_files = prod_files
        .len()
        .saturating_sub(surface_expansion_candidates.len());
    let surface_expansion_files =
        if !surface_expansion_candidates.is_empty() && external_changed_prod_files <= 2 {
            reasons_set.insert("surface_expansion");
            for summary in &mut file_summaries {
                if surface_expansion_candidates.contains(&summary.path) {
                    summary.triggered_signals.push("surface_expansion".to_string());
                }
            }
            surface_expansion_candidates.len()
        } else {
            0
        };

    let mut reasons: Vec<String> = reasons_set.into_iter().map(str::to_string).collect();
    reasons.sort();

    let metrics = ApproachGateMetrics {
        prod_added_loc,
        prod_deleted_loc,
        prod_net_loc,
        max_file_added_loc,
        max_branch_density: (max_branch_density * 1000.0).round() / 1000.0,
        custom_mechanism_hits,
        surface_expansion_files,
    };

    let triggered = match mode {
        ApproachMode::ForceOff => false,
        ApproachMode::ForceOn => {
            if reasons.is_empty() {
                reasons.push("forced_by_flag".to_string());
            }
            true
        }
        ApproachMode::Auto => {
            if prod_added_loc == 0 || (prod_net_loc < 0 && custom_mechanism_hits == 0) {
                reasons.clear();
                false
            } else {
                !reasons.is_empty()
            }
        }
    };

    file_summaries.sort_by(|a, b| b.added.cmp(&a.added).then_with(|| a.path.cmp(&b.path)));

    (
        ApproachGateDecision {
            triggered,
            override_mode: mode.as_str().to_string(),
            reasons,
            metrics,
        },
        file_summaries,
    )
}

fn detect_state_machine_enum(lines: &[String]) -> bool {
    const STATE_KEYWORDS: [&str; 6] = ["State", "Mode", "Token", "Lexer", "Parser", "Phase"];
    let mut has_big_state_enum = false;
    let mut has_match_or_switch = false;

    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.contains("match ") || trimmed.contains("switch ") || trimmed.contains("switch(") {
            has_match_or_switch = true;
        }
        if let Some(name) = parse_type_decl_name(trimmed, "enum ") {
            let (members, next_i) = count_brace_block_members(lines, i);
            if members >= 6 && STATE_KEYWORDS.iter().any(|kw| name.contains(kw)) {
                has_big_state_enum = true;
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    has_big_state_enum && has_match_or_switch
}

fn detect_custom_mechanism_pattern(lines: &[String]) -> bool {
    // Each category fires when >= 2 distinct indicator groups match within that category.
    let parser_groups: &[&[&str]] = &[
        &[".as_bytes()"],
        &[".chars()"],
        &["peek(", "peek_byte", "peek_char"],
        &["advance(", "next_byte", "next_char"],
        &["heredoc", "delimiter"],
        &[
            "in_quote",
            "in_single_quote",
            "in_double_quote",
            "skip_quoted",
            "skip_double_quoted",
            "escaped",
        ],
        &["lexer", "tokenize", "next_token", "scanner"],
    ];
    let os_fd_groups: &[&[&str]] = &[
        &["openat"],
        &["O_PATH"],
        &["O_SEARCH"],
        &["O_NOFOLLOW"],
        &["readlink"],
        &["lstat"],
        &["libc::"],
        &["Component::ParentDir", "symlink_metadata", "follow_symlinks"],
    ];
    let cache_groups: &[&[&str]] = &[
        &["evict", "lru"],
        &["ttl", "expires_at", "max_entries"],
        &["eviction", "evict_oldest"],
    ];
    let retry_groups: &[&[&str]] = &[
        &["backoff"],
        &["max_retries", "retry_after", "retry_count", "RetryState"],
    ];
    let framing_groups: &[&[&str]] = &[
        &["encode_frame", "decode_frame", "wire_frame"],
        &["frame_header", "frame_len", "magic_bytes"],
    ];

    let code_lines: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|t| !t.is_empty() && !t.starts_with("//") && !t.starts_with('#') && !t.starts_with('*'))
        .map(str::to_string)
        .collect();

    let count_category = |groups: &[&[&str]], case_insensitive: bool| -> usize {
        groups
            .iter()
            .filter(|alts| {
                code_lines.iter().any(|line| {
                    if case_insensitive {
                        let lower = line.to_ascii_lowercase();
                        alts.iter().any(|pat| lower.contains(&pat.to_ascii_lowercase()))
                    } else {
                        alts.iter().any(|pat| line.contains(pat))
                    }
                })
            })
            .count()
    };

    count_category(parser_groups, true) >= 2
        || count_category(os_fd_groups, false) >= 2
        || count_category(cache_groups, true) >= 2
        || count_category(retry_groups, true) >= 2
        || count_category(framing_groups, true) >= 2
}

fn extract_stateful_types(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let decl = parse_type_decl_name(trimmed, "struct ")
            .or_else(|| parse_type_decl_name(trimmed, "enum "));
        if let Some(name) = decl {
            let (members, next_i) = count_brace_block_members(lines, i);
            if members >= 3 {
                out.push(name);
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    out
}

fn parse_type_decl_name(trimmed: &str, keyword: &str) -> Option<String> {
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return None;
    }
    let idx = trimmed.find(keyword)?;
    // Ensure keyword is at start or preceded by whitespace (avoid matching identifiers like my_struct)
    if idx > 0 && !trimmed.as_bytes()[idx - 1].is_ascii_whitespace() {
        return None;
    }
    let after = trimmed[idx + keyword.len()..].trim_start();
    let name: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Counts top-level fields/variants inside a { ... } block starting at start_idx.
/// Returns (member_count, next_index_after_block).
fn count_brace_block_members(lines: &[String], start_idx: usize) -> (usize, usize) {
    let mut brace_depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    let mut seen_open = false;
    let mut members: usize = 0;
    let mut has_token_in_member = false;

    for (offset, line) in lines[start_idx..].iter().enumerate() {
        let trimmed = line.trim();
        let is_comment_or_attr = trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("#[");
        if is_comment_or_attr && seen_open {
            continue;
        }

        // Strip trailing line comment for member scanning
        let code = trimmed.split("//").next().unwrap_or(trimmed);
        for ch in code.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    seen_open = true;
                }
                '}' => {
                    if brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 && has_token_in_member {
                        members += 1;
                        has_token_in_member = false;
                    }
                    brace_depth -= 1;
                }
                '(' if seen_open => {
                    if brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 {
                        has_token_in_member = true;
                    }
                    paren_depth += 1;
                }
                ')' if seen_open => {
                    paren_depth = (paren_depth - 1).max(0);
                }
                '[' if seen_open => {
                    if brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 {
                        has_token_in_member = true;
                    }
                    bracket_depth += 1;
                }
                ']' if seen_open => {
                    bracket_depth = (bracket_depth - 1).max(0);
                }
                '<' if seen_open => {
                    if brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 {
                        has_token_in_member = true;
                    }
                    angle_depth += 1;
                }
                '>' if seen_open => {
                    angle_depth = (angle_depth - 1).max(0);
                }
                ',' | ';' if seen_open && brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 => {
                    if has_token_in_member {
                        members += 1;
                        has_token_in_member = false;
                    }
                }
                c if seen_open && brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 && !c.is_whitespace() => {
                    has_token_in_member = true;
                }
                _ => {}
            }
        }

        if seen_open && brace_depth <= 0 {
            return (members, start_idx + offset + 1);
        }
        // Single-line tuple/unit struct/enum without braces
        if !seen_open && trimmed.ends_with(';') {
            return (0, start_idx + offset + 1);
        }
    }
    (members, lines.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prod_file(path: &str, status: &str, added: usize, deleted: usize) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            old_path: None,
            status: status.to_string(),
            is_test: git::is_test_path(path),
            added,
            deleted,
        }
    }

    #[test]
    fn test_clean_and_test_only_short_circuit() {
        let files = vec![
            prod_file("tests/foo_test.rs", "A", 800, 0),
            prod_file("README.md", "M", 600, 10),
            prod_file("Cargo.lock", "M", 1200, 50),
            prod_file("src/dist/runtime.mjs", "M", 900, 0),
        ];
        let decision = evaluate_gate(ApproachMode::Auto, &files, &HashMap::new());
        assert!(!decision.triggered);
        assert_eq!(decision.metrics.prod_added_loc, 0);
        assert!(decision.reasons.is_empty());
    }

    #[test]
    fn test_r100_pure_rename_excluded_vs_edited_rename_kept() {
        let pure_rename = vec![prod_file("src/moved.rs", "R100", 600, 600)];
        let d1 = evaluate_gate(ApproachMode::Auto, &pure_rename, &HashMap::new());
        assert!(!d1.triggered);
        assert_eq!(d1.metrics.prod_added_loc, 0);

        let edited_rename = vec![prod_file("src/moved_and_grown.rs", "R085", 520, 100)];
        let d2 = evaluate_gate(ApproachMode::Auto, &edited_rename, &HashMap::new());
        assert!(d2.triggered);
        assert!(d2.reasons.contains(&"volume_concentration".to_string()));
    }

    #[test]
    fn test_signal_1_volume_concentration_single_file_ratio() {
        let files = vec![prod_file("src/new_engine.rs", "A", 260, 10)];
        let d = evaluate_gate(ApproachMode::Auto, &files, &HashMap::new());
        assert!(d.triggered);
        assert!(d.reasons.contains(&"volume_concentration".to_string()));

        // Mechanical rewrite (260 added, 200 deleted -> ratio 1.3 < 2.0, total < 500) should NOT trigger Signal 1
        let rewrite = vec![prod_file("src/refactor.rs", "M", 260, 200)];
        let d2 = evaluate_gate(ApproachMode::Auto, &rewrite, &HashMap::new());
        assert!(!d2.triggered);
    }

    #[test]
    fn test_signal_2_branch_density_and_state_machine_enum() {
        let mut added = HashMap::new();
        let mut lines = Vec::new();
        for _ in 0..30 {
            lines.push("if a && b { do_x(); }".to_string());
        }
        for _ in 0..130 {
            lines.push("let x = 1;".to_string());
        }
        added.insert("src/branchy.rs".to_string(), lines);
        let files = vec![prod_file("src/branchy.rs", "M", 160, 10)];
        let d = evaluate_gate(ApproachMode::Auto, &files, &added);
        assert!(d.triggered);
        assert!(d.reasons.contains(&"branch_density".to_string()));

        // Enum with >= 6 variants + match over State
        let mut enum_added = HashMap::new();
        enum_added.insert(
            "src/fsm.rs".to_string(),
            vec![
                "enum LexerState {".to_string(),
                "    Init,".to_string(),
                "    SingleQuote,".to_string(),
                "    DoubleQuote,".to_string(),
                "    HeredocHeader,".to_string(),
                "    HeredocBody,".to_string(),
                "    Escape,".to_string(),
                "}".to_string(),
                "match state { _ => {} }".to_string(),
            ],
        );
        let files2 = vec![prod_file("src/fsm.rs", "A", 40, 0)];
        let d2 = evaluate_gate(ApproachMode::Auto, &files2, &enum_added);
        assert!(d2.triggered);
        assert!(d2.reasons.contains(&"branch_density".to_string()));
    }

    #[test]
    fn test_signal_3_custom_mechanism_patterns() {
        // Parser/lexer indicators on >= 60 LOC
        let mut added = HashMap::new();
        added.insert(
            "src/rewriter.rs".to_string(),
            vec![
                "let bytes = input.as_bytes();".to_string(),
                "let mut in_single_quote = false;".to_string(),
            ],
        );
        let files = vec![prod_file("src/rewriter.rs", "M", 65, 10)];
        let d = evaluate_gate(ApproachMode::Auto, &files, &added);
        assert!(d.triggered);
        assert!(d.reasons.contains(&"custom_mechanism_pattern".to_string()));

        // Low-level syscall indicators even when net LoC < 0
        let mut syscall_added = HashMap::new();
        syscall_added.insert(
            "src/http_resources.rs".to_string(),
            vec![
                "unsafe { libc::openat(fd, path, libc::O_PATH | libc::O_NOFOLLOW) }".to_string(),
            ],
        );
        let net_neg = vec![prod_file("src/http_resources.rs", "M", 70, 200)];
        let d2 = evaluate_gate(ApproachMode::Auto, &net_neg, &syscall_added);
        assert!(d2.triggered);
        assert!(d2.reasons.contains(&"custom_mechanism_pattern".to_string()));
    }

    #[test]
    fn test_signal_4_surface_expansion() {
        let mut added = HashMap::new();
        added.insert(
            "src/shell_edit_stream.rs".to_string(),
            vec![
                "pub struct Projector { a: u8, b: u8, c: u8 }".to_string(),
                "struct InnerA {".to_string(),
                "    f1: usize,".to_string(),
                "    f2: usize,".to_string(),
                "    f3: usize,".to_string(),
                "}".to_string(),
                "struct InnerB {".to_string(),
                "    x: String,".to_string(),
                "    y: String,".to_string(),
                "    z: String,".to_string(),
                "}".to_string(),
                "enum ModeKind {".to_string(),
                "    One,".to_string(),
                "    Two,".to_string(),
                "    Three,".to_string(),
                "}".to_string(),
            ],
        );
        let files = vec![
            prod_file("src/shell_edit_stream.rs", "A", 80, 0),
            prod_file("src/handler.rs", "M", 10, 2),
        ];
        let d = evaluate_gate(ApproachMode::Auto, &files, &added);
        assert!(d.triggered);
        assert!(d.reasons.contains(&"surface_expansion".to_string()));
        assert_eq!(d.metrics.surface_expansion_files, 1);
    }

    #[test]
    fn test_override_modes() {
        let small = vec![prod_file("src/lib.rs", "M", 5, 1)];
        let on = evaluate_gate(ApproachMode::ForceOn, &small, &HashMap::new());
        assert!(on.triggered);
        assert_eq!(on.override_mode, "force_on");
        assert!(on.reasons.contains(&"forced_by_flag".to_string()));

        let big = vec![prod_file("src/big.rs", "A", 1000, 0)];
        let off = evaluate_gate(ApproachMode::ForceOff, &big, &HashMap::new());
        assert!(!off.triggered);
        assert_eq!(off.override_mode, "force_off");
    }

    #[test]
    fn test_diff_header_with_spaces_and_quotes() {
        let raw = "diff --git a/src/Preview Engine.ts b/src/Preview Engine.ts\n\
+++ b/src/Preview Engine.ts\t\n\
@@ -0,0 +1,2 @@\n\
+const bytes = input.as_bytes();\n\
+const in_quote = false;\n\
diff --git \"a/src/dir\\tquoted.rs\" \"b/src/dir\\tquoted.rs\"\n\
+++ \"b/src/dir\\tquoted.rs\"\n\
@@ -0,0 +1,1 @@\n\
+let x = 1;\n";
        let parsed = parse_added_lines_from_diff(raw);
        assert_eq!(parsed.get("src/Preview Engine.ts").map(Vec::len), Some(2));
        assert_eq!(parsed.get("src/dir\tquoted.rs").map(Vec::len), Some(1));
    }

    #[test]
    fn test_compact_single_line_types_trigger_surface_expansion() {
        let mut added = HashMap::new();
        added.insert(
            "src/compact.ts".to_string(),
            vec![
                "enum A { One, Two, Three }".to_string(),
                "enum B { Alpha, Beta, Gamma }".to_string(),
                "struct C { x: u8, y: u8, z: u8 }".to_string(),
            ],
        );
        let files = vec![
            prod_file("src/compact.ts", "A", 30, 0),
            prod_file("src/caller.ts", "M", 5, 1),
        ];
        let d = evaluate_gate(ApproachMode::Auto, &files, &added);
        assert!(d.triggered);
        assert!(d.reasons.contains(&"surface_expansion".to_string()));
        assert_eq!(d.metrics.surface_expansion_files, 1);
    }
}
