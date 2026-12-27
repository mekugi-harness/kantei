mod common;
#[path = "common/offline.rs"]
mod offline;

use common::{TempRepo, run_git, write_files};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const CARGO: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
const HELPER: &str = "pub fn score(x: i32, y: i32) -> i32 {\n    let mut sum = x * 2;\n    for i in 0..y {\n        if i % 3 == 0 {\n            sum += i + 7;\n        } else {\n            sum -= i * 2;\n        }\n    }\n    sum * 5\n}\n";

fn commit(root: &Path, message: &str) {
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", message]);
}

fn evidence(root: &Path, args: &[&str], code: i32) -> Value {
    offline::json("evidence", root, args, code)
}

fn markdown(root: &Path, args: &[&str], code: i32) -> String {
    let out = offline::run("evidence", root, args, code);
    assert!(out.stderr.is_empty(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn names(section: &Value) -> Vec<&str> {
    section["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["symbol"].as_str().unwrap())
        .collect()
}

#[cfg(unix)]
#[test]
fn pinned_evidence_includes_old_callers_documents_and_bridges_without_checks() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TempRepo::new("pinned-evidence");
    let root = repo.path();
    let marker = root.join(".git/invoked");
    let sentinel = format!("touch '{}'", marker.display());
    let provider = root.join(".git/claude");
    fs::write(&provider, format!("#!/bin/sh\n{sentinel}\nexit 1\n")).unwrap();
    fs::set_permissions(provider, fs::Permissions::from_mode(0o755)).unwrap();
    let config = format!(
        r#"
[inference]
backend = "claude"
[diff]
exclude_globs = ["skip/**"]
[kagami]
exclude_globs = ["ignored/**"]
[[static_gates.checks]]
name = "sentinel"
command = "{sentinel}"
[ui]
command = "{sentinel}"
ready_url = "http://127.0.0.1:5173"
routes = ["/"]
"#
    );
    let helpers = "fn already_dead() {}\nfn retired() {}\n";
    write_files(
        root,
        &[
            ("Cargo.toml", CARGO),
            ("README.md", "# Home\n\n[Setup](docs/guide.md#setup)\n"),
            ("docs/guide.md", "# Guide\n\n## Setup\n"),
            (
                "src/main.rs",
                "mod api;\nmod helper;\nmod doomed;\nfn main() {\n    api::run();\n    helper::live();\n    doomed::start();\n}\n",
            ),
            (
                "src/api.rs",
                &format!("{helpers}pub fn run() {{ retired(); }}\n"),
            ),
            (
                "src/doomed.rs",
                "use crate::helper;\npub fn start() {\n    helper::orphan();\n}\n",
            ),
            ("src/helper.rs", "pub fn live() {}\npub fn orphan() {}\n"),
            (
                "scripts/deploy.sh",
                "#!/bin/sh\nexport DEMO_BRIDGE_URL=local\n",
            ),
        ],
    );
    commit(root, "base");
    run_git(root, &["checkout", "-b", "topic"]);
    run_git(root, &["rm", "src/doomed.rs"]);
    write_files(
        root,
        &[
            (".kantei.toml", &config),
            ("docs/guide.md", "# Guide\n\n## Install\n"),
            (
                "src/main.rs",
                "mod api;\nmod helper;\nfn main() {\n    api::run();\n    helper::live();\n}\n",
            ),
            (
                "src/api.rs",
                &format!(
                    "fn fresh() {{}}\n{helpers}pub fn run() {{\n    let _ = std::env::var(\"DEMO_BRIDGE_URL\");\n}}\n"
                ),
            ),
            ("tests/case.rs", "fn only_test() {}\n"),
            ("skip/file.rs", "fn excluded() {}\n"),
            ("ignored/file.rs", "fn ignored() {}\n"),
            ("src/file.generated.rs", "fn generated() {}\n"),
            ("page.tsx", "// private patch text\n"),
        ],
    );
    commit(root, "head");
    let head = run_git(root, &["rev-parse", "HEAD"]);
    run_git(root, &["checkout", "main"]);
    write_files(root, &[(".kantei.toml", "invalid on disk")]);

    let args = ["--base", "main", "--head", "topic"];
    let result = evidence(root, &args, 0);
    assert_eq!(result["target"]["head_sha"], head);
    assert_eq!(result["diagnostic"]["status"], "ok");
    assert_eq!(names(&result["dead"]), ["fresh", "retired"]);
    assert_eq!(names(&result["unchanged_dead"]), ["orphan"]);
    let orphan = &result["unchanged_dead"]["symbols"][0];
    assert_eq!(orphan["file"], "src/helper.rs");
    assert_eq!(
        orphan["former_callers_in_diff"],
        json!([{
            "file":"src/doomed.rs", "symbol":"start", "base_line":2
        }])
    );
    assert!(
        result["doc_diagnostics"]["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["file"] == "README.md"
                && s["reason"] == "broken_anchor"
                && s["span"]["start_line"] == 3)
    );
    let run = result["boundaries"]["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["symbol"] == "run")
        .unwrap();
    assert_eq!(run["external_caller_files"], json!(["src/main.rs"]));
    assert_eq!(run["bridges"][0]["file"], "scripts/deploy.sh");
    assert!(result.get("verdict").is_none() && result.get("routing").is_none());
    assert!(!result.to_string().contains("private patch text"));
    let md = markdown(root, &args, 0);
    for text in [
        head.as_str(),
        "src/api.rs:1",
        "fresh",
        "src/helper.rs:2",
        "orphan",
        "src/doomed.rs:2",
        "start",
        "README.md:3",
        "broken_anchor",
        "scripts/deploy.sh",
        "DEMO_BRIDGE_URL",
    ] {
        assert!(md.contains(text), "{text} missing from {md}");
    }
    assert!(!marker.exists());
    assert!(!root.join(".kagami").exists());
    assert!(!root.join(".git/.cache/kantei").exists());
}

#[test]
fn similarity_needs_a_touched_span_and_can_predate_the_diff() {
    let repo = TempRepo::new("duplicates");
    let root = repo.path();
    let old = HELPER.replace("score", "legacy");
    write_files(root, &[("src/math.rs", HELPER), ("src/other.rs", &old)]);
    commit(root, "old duplicates");
    write_files(root, &[("src/other.rs", &format!("// header\n{old}"))]);
    run_git(root, &["add", "."]);
    write_files(
        root,
        &[(
            "src/other.rs",
            &old.replace("    let", "    // comment\n    let"),
        )],
    );
    let staged = evidence(root, &["--staged"], 0);
    assert_eq!(staged["similar"]["total_pairs"], 0);
    let args = ["--working-tree"];
    let result = evidence(root, &args, 0);
    assert_eq!(result["similar"]["total_pairs"], 1);
    let pair = &result["similar"]["pairs"][0];
    let mut files = [
        pair["file_a"].as_str().unwrap(),
        pair["file_b"].as_str().unwrap(),
    ];
    files.sort();
    assert_eq!(files, ["src/math.rs", "src/other.rs"]);
    let md = markdown(root, &args, 0);
    for text in [
        "may predate",
        "src/math.rs:1-11",
        "score",
        "src/other.rs:1-12",
        "legacy",
    ] {
        assert!(md.contains(text), "{md}");
    }
}

#[test]
fn only_an_eligible_function_can_trigger_a_similarity_match() {
    let repo = TempRepo::new("pair-scope");
    let root = repo.path();
    let old = HELPER.replace("score", "legacy");
    write_files(
        root,
        &[
            (".kantei.toml", "[diff]\nexclude_globs = ['legacy.rs']\n"),
            ("legacy.rs", &old),
            ("math.rs", HELPER),
        ],
    );
    commit(root, "old pair");
    write_files(
        root,
        &[
            ("legacy.rs", &old.replace("    let", "    // edit\n    let")),
            ("math.rs", &format!("// header\n{HELPER}")),
        ],
    );
    let args = ["--working-tree"];
    assert_eq!(evidence(root, &args, 0)["similar"]["total_pairs"], 0);

    // Both old functions are still valid comparison targets for a new copy.
    write_files(root, &[("new.rs", &HELPER.replace("score", "new_copy"))]);
    let result = evidence(root, &args, 0);
    let pairs = result["similar"]["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 2);
    assert!(
        pairs
            .iter()
            .all(|p| p["symbol_a"] == "new_copy" || p["symbol_b"] == "new_copy")
    );
}

#[test]
fn snapshot_contents_and_config_follow_the_private_index() {
    let repo = TempRepo::new("private-index");
    let root = repo.path();
    write_files(root, &[(".gitignore", "ignored.rs\n")]);
    commit(root, "base");
    let head = run_git(root, &["rev-parse", "HEAD"]);
    write_files(
        root,
        &[
            (
                ".kantei.toml",
                "[diff]\nexclude_globs = ['b.rs']\n[kagami]\ntimeout_secs = 9223372036854775807\n",
            ),
            ("a.rs", "fn staged() {}\n"),
            ("b.rs", "fn only_on_disk() {}\n"),
        ],
    );
    run_git(root, &["add", "."]);
    write_files(
        root,
        &[
            (".kantei.toml", "[diff]\nexclude_globs = ['a.rs']\n"),
            ("a.rs", "fn unstaged() {}\n"),
            ("c.rs", "fn untracked() {}\n"),
            ("ignored.rs", "fn ignored() {}\n"),
        ],
    );
    let index = root.join(".git/index");
    let before = fs::read(&index).unwrap();
    let staged = evidence(root, &["--staged"], 0);
    assert_eq!(staged["target"]["base_sha"], head);
    assert_eq!(names(&staged["dead"]), ["staged"]);
    assert_eq!(fs::read(&index).unwrap(), before);
    let work = evidence(root, &["--working-tree"], 0);
    assert_eq!(work["target"]["base_sha"], head);
    assert_eq!(names(&work["dead"]), ["only_on_disk", "untracked"]);
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(run_git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(root.join("a.rs")).unwrap(),
        "fn unstaged() {}\n"
    );
}

#[test]
fn empty_invalid_and_failed_targets_are_distinct() {
    let repo = TempRepo::new("empty");
    let root = repo.path();
    run_git(root, &["commit", "--allow-empty", "-m", "base"]);
    run_git(root, &["commit", "--allow-empty", "-m", "same tree"]);
    let args = ["--base", "HEAD~1", "--scip", "missing.scip"];
    let skipped = evidence(root, &args, 0);
    assert_eq!(skipped["diagnostic"]["status"], "skipped");
    assert!(markdown(root, &args, 0).contains("no changed files"));
    for bad in [["--head", "invalid"], ["--staged", "--working-tree"]] {
        let out = offline::run("evidence", root, &bad, 2);
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
    }
    write_files(root, &[(".kantei.toml", "[kagami]\nmin_similarity = 5")]);
    let out = offline::run("evidence", root, &["--working-tree"], 2);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("min_similarity"));
    fs::remove_file(root.join(".kantei.toml")).unwrap();
    write_files(root, &[(".kagami.toml", "[")]);
    let failed = evidence(root, &["--working-tree"], 3);
    assert_eq!(failed["diagnostic"]["status"], "error");
    assert!(
        failed["diagnostic"]["message"]
            .as_str()
            .unwrap()
            .contains(".kagami.toml")
    );
    assert!(failed["dead"].is_null());
    assert!(markdown(root, &["--working-tree"], 3).contains(".kagami.toml"));
    fs::write(root.join(".git/config"), "[invalid").unwrap();
    let out = offline::run("evidence", root, &["--base", "HEAD"], 3);
    assert!(out.stdout.is_empty() && !out.stderr.is_empty());
}

#[test]
fn scip_applies_valid_overlays_even_when_another_fails() {
    let repo = TempRepo::new("scip-evidence");
    let root = repo.path();
    write_files(root, &[("Cargo.toml", CARGO)]);
    commit(root, "base");
    write_files(
        root,
        &[
            (
                "src/main.rs",
                "mod plugin;\nfn main() {\n    // dynamic dispatch\n}\n",
            ),
            (
                "src/plugin.rs",
                "pub fn dynamic_entry() -> i32 { 7 }\nfn spare() {}\n",
            ),
        ],
    );
    commit(root, "head");
    let plain = evidence(root, &["--base", "HEAD~1"], 0);
    assert_eq!(names(&plain["dead"]), ["dynamic_entry", "spare"]);
    let index = json!({
        "metadata":{"project_root":format!("file://{}",root.display())},
        "documents":[
            {"relative_path":"src/plugin.rs","occurrences":[
                {"range":[0,7,20],"symbol":"rust-analyzer cargo demo 0.1.0 plugin/dynamic_entry().","symbol_roles":1}
            ]},
            {"relative_path":"src/main.rs","occurrences":[
                {"range":[1,3,7],"symbol":"rust-analyzer cargo demo 0.1.0 main().","symbol_roles":1},
                {"range":[2,4,17],"symbol":"rust-analyzer cargo demo 0.1.0 plugin/dynamic_entry().","symbol_roles":0}
            ]}
        ]
    });
    let path = root.join("index.scip.json");
    fs::write(&path, index.to_string()).unwrap();
    let args = [
        "--base",
        "HEAD~1",
        "--scip",
        path.to_str().unwrap(),
        "--scip",
        "missing.scip",
    ];
    let partial = evidence(root, &args, 3);
    assert_eq!(partial["diagnostic"]["status"], "error");
    assert!(
        partial["diagnostic"]["message"]
            .as_str()
            .unwrap()
            .contains("missing.scip")
    );
    assert_eq!(names(&partial["dead"]), ["spare"]);
    let md = markdown(root, &args, 3);
    assert!(md.contains("spare") && md.contains("missing.scip") && md.contains("incomplete"));
    write_files(
        root,
        &[(
            ".kantei.toml",
            "[kagami]\nscip_files = ['index.scip.json']\n",
        )],
    );
    let configured = evidence(root, &["--base", "HEAD~1"], 0);
    assert_eq!(names(&configured["dead"]), ["spare"]);
}

#[test]
fn caps_follow_matching_even_beyond_the_review_patch_budget() {
    let repo = TempRepo::new("limits");
    let root = repo.path();
    write_files(
        root,
        &[(
            ".kantei.toml",
            "[diff]\nmax_shard_bytes = 1024\nmax_truncated_prod_files = 0\n",
        )],
    );
    commit(root, "base");
    let mut code = String::new();
    for i in 0..6 {
        code.push_str(&HELPER.replace("score", &format!("score_{i}")));
    }
    write_files(root, &[("copies.rs", &code)]);
    run_git(root, &["add", "."]);
    let exact = evidence(root, &["--staged"], 0);
    assert_eq!(exact["similar"]["total_pairs"], 15);
    assert_ne!(exact["similar"]["truncated"], true);
    code.push_str(HELPER);
    let mut docs = String::from("# Home\n\n");
    for i in 0..30 {
        code.push_str(&format!("fn unused_{i}() {{}}\n"));
        docs.push_str(&format!("[Guide](missing_{i}.md)\n"));
    }
    write_files(root, &[("copies.rs", &code), ("README.md", &docs)]);
    let args = ["--working-tree"];
    let report = evidence(root, &args, 0);
    for (key, rows, total, count, limit) in [
        ("similar", "pairs", "total_pairs", 21, 15),
        ("dead", "symbols", "total_dead", 37, 25),
        ("doc_diagnostics", "symbols", "total_dead", 30, 25),
        ("boundaries", "symbols", "total_changed_symbols", 37, 30),
    ] {
        assert_eq!(report[key][total], count, "{key}");
        assert_eq!(report[key][rows].as_array().unwrap().len(), limit);
        assert_eq!(report[key]["truncated"], true);
    }
    assert!(markdown(root, &args, 0).contains("21 (truncated)"));
}

#[test]
fn excluded_deletions_do_not_suppress_orphans_from_an_eligible_move() {
    let repo = TempRepo::new("excluded-caller");
    let root = repo.path();
    let mut helpers = String::from("pub fn retired() {}\n");
    let mut excluded = String::from("use crate::helpers;\npub fn run() {\n");
    for i in 0..26 {
        helpers.push_str(&format!("pub fn helper_{i}() {{}}\n"));
        excluded.push_str(&format!("    helpers::helper_{i}();\n"));
    }
    excluded.push_str("}\n");
    let original = "use crate::helpers;\npub fn start() {\n    helpers::retired();\n}\n";
    write_files(
        root,
        &[
            (
                ".kantei.toml",
                "[diff]\nexclude_globs = ['src/legacy.rs']\n",
            ),
            ("Cargo.toml", CARGO),
            (
                "src/main.rs",
                "mod helpers;\nmod legacy;\nmod entry;\nfn main() { legacy::run(); entry::start(); }\n",
            ),
            ("src/entry.rs", original),
            ("src/helpers.rs", &helpers),
            ("src/legacy.rs", &excluded),
        ],
    );
    commit(root, "base");
    run_git(root, &["rm", "src/legacy.rs"]);
    run_git(root, &["mv", "src/entry.rs", "src/active.rs"]);
    write_files(
        root,
        &[
            (
                "src/main.rs",
                "mod helpers;\nmod active;\nfn main() { active::start(); }\n",
            ),
            (
                "src/active.rs",
                &original.replace("    helpers::retired();\n", ""),
            ),
        ],
    );
    let result = evidence(root, &["--working-tree"], 0);
    assert_eq!(result["files_changed"], 3);
    let orphans = &result["unchanged_dead"];
    assert_eq!(orphans["status"], "ok");
    assert_eq!(names(orphans), ["retired"]);
    assert_eq!(
        orphans["symbols"][0]["former_callers_in_diff"],
        json!([{"file":"src/entry.rs", "symbol":"start", "base_line":2}])
    );
}

#[test]
fn optional_orphan_pass_distinguishes_empty_skipped_limited_and_suppressed() {
    let repo = TempRepo::new("orphan-limits");
    let root = repo.path();
    let mut functions = String::new();
    let mut main = String::from("mod helpers;\nfn main() {\n");
    for i in 0..26 {
        functions.push_str(&format!("pub fn target_{i}() {{}}\n"));
        main.push_str(&format!("    helpers::target_{i}();\n"));
    }
    main.push_str("}\n");
    write_files(
        root,
        &[
            ("Cargo.toml", CARGO),
            ("src/main.rs", &main),
            ("src/helpers.rs", &functions),
        ],
    );
    commit(root, "base");
    let args = ["--working-tree"];
    write_files(
        root,
        &[("src/main.rs", &main.replace("    helpers", "  helpers"))],
    );
    let empty = evidence(root, &args, 0);
    assert_eq!(empty["unchanged_dead"]["status"], "empty");
    let mut edited = main.lines().take(16).collect::<Vec<_>>().join("\n");
    edited.push_str("\n}\n");
    write_files(root, &[("src/main.rs", &edited)]);
    let limited = evidence(root, &args, 0);
    assert_eq!(limited["unchanged_dead"]["total_unchanged_dead"], 12);
    assert_eq!(names(&limited["unchanged_dead"]).len(), 10);
    assert_eq!(limited["unchanged_dead"]["truncated"], true);
    write_files(root, &[(".ignore", "tmp/\n")]);
    let skipped = evidence(root, &args, 0);
    assert_eq!(skipped["unchanged_dead"]["status"], "skipped");
    assert!(
        skipped["unchanged_dead"]["reason"]
            .as_str()
            .unwrap()
            .contains("ignore")
    );
    fs::remove_file(root.join(".ignore")).unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    let suppressed = evidence(root, &args, 0);
    assert_eq!(suppressed["unchanged_dead"]["status"], "suppressed");
    assert_eq!(suppressed["unchanged_dead"]["raw_count"], 26);
    assert!(markdown(root, &args, 0).contains("Suppressed"));
}

#[test]
fn patch_stdin_produces_kagami_evidence() {
    let repo = TempRepo::new("evidence-patch");
    let root = repo.path();
    write_files(
        root,
        &[(
            "src/lib.rs",
            "fn helper() -> i32 { 1 }\npub fn entry() -> i32 { helper() }\n",
        )],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);

    let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n fn helper() -> i32 { 1 }\n-pub fn entry() -> i32 { helper() }\n+pub fn entry() -> i32 { 2 }\n";
    let report = offline::json_with_stdin("evidence", root, &["--patch", "-"], patch.as_bytes(), 0);
    assert_eq!(report["target"]["head_ref"], "PATCH");
    assert_eq!(report["files_changed"], 1);
    assert_eq!(report["boundaries"]["symbols"][0]["symbol"], "entry");
    assert_eq!(report["diagnostic"]["status"], "ok", "{report}");
}
