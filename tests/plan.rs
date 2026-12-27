mod common;
#[path = "common/offline.rs"]
mod offline;

use common::{TempRepo, run_git, write_files};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn plan(root: &Path, args: &[&str], code: i32) -> Output {
    offline::run("plan", root, args, code)
}

fn json_plan(root: &Path, args: &[&str], code: i32) -> Value {
    offline::json("plan", root, args, code)
}

#[cfg(unix)]
#[test]
fn pinned_plan_uses_head_markers_and_config_without_executing_checks() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TempRepo::new("pinned");
    let root = repo.path();
    let marker = root.join(".git/invoked");
    let provider = root.join(".git/claude");
    let sentinel = format!("touch '{}'", marker.display());
    fs::write(&provider, format!("#!/bin/sh\n{sentinel}\nexit 1\n")).unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();

    write_files(root, &[("tools/api/old.rs", "old\n")]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    run_git(root, &["checkout", "-b", "topic"]);
    run_git(root, &["rm", "tools/api/old.rs"]);
    let config = format!(
        r#"
[inference]
backend = "claude"
[diff]
exclude_globs = ["skip/**", "tools/api/package.json", ".kantei.toml"]
[[static_gates.checks]]
name = "sentinel"
command = "{sentinel}"
[ui]
command = "{sentinel}"
ready_url = "http://127.0.0.1:5173"
routes = ["/"]
"#
    );
    write_files(
        root,
        &[
            (".kantei.toml", &config),
            ("tools/api/package.json", "{}\n"),
            ("tools/api/page.tsx", "private patch text\n"),
            ("skip/example.rs", "skip\n"),
            ("Cargo.lock", "generated\n"),
            ("tests/page.tsx", "test\n"),
        ],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "head"]);
    let head = run_git(root, &["rev-parse", "HEAD"]);
    run_git(root, &["checkout", "main"]);
    let report = json_plan(root, &["--base", "main", "--head", "topic"], 0);
    assert_eq!(report["target"]["head_sha"], head);
    assert_eq!(report["files_changed"], 7);
    assert_eq!(report["deleted_files"], json!(["tools/api/old.rs"]));
    assert_eq!(
        report["excluded_generated_files"],
        json!([
            ".kantei.toml",
            "Cargo.lock",
            "skip/example.rs",
            "tools/api/package.json"
        ])
    );
    assert_eq!(report["test_files"], json!(["tests/page.tsx"]));
    assert_eq!(report["prod_files_included"], 2);
    let shard = &report["shards"][0];
    assert_eq!(shard["label"], "tools/api");
    assert!(
        shard["files"]
            .as_array()
            .unwrap()
            .contains(&json!("tools/api/old.rs"))
    );
    assert!(shard["bytes"].as_u64().unwrap() > 0);
    assert!(!report.to_string().contains("private patch text"));
    assert!(!marker.exists());
    assert_eq!(run_git(root, &["status", "--porcelain"]), "");
}

#[test]
fn plans_follow_snapshot_content_and_leave_index_and_checkout_untouched() {
    let repo = TempRepo::new("snapshots");
    let root = repo.path();
    write_files(root, &[(".gitignore", "ignored\n")]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    let head = run_git(root, &["rev-parse", "HEAD"]);
    let staged_config = "[diff]\nmax_shard_bytes = 100\nmax_truncated_prod_files = 0\nexclude_globs = ['.kantei.toml']\n";
    write_files(
        root,
        &[
            (".kantei.toml", staged_config),
            ("large.rs", &"x".repeat(2048)),
        ],
    );
    run_git(root, &["add", "."]);
    let disk_config = "[diff]\nmax_shard_bytes = 4096\nexclude_globs = ['.kantei.toml']\n";
    write_files(
        root,
        &[
            (".kantei.toml", disk_config),
            ("untracked.rs", "new\n"),
            ("ignored", "ignored\n"),
        ],
    );
    let index = root.join(".git/index");
    let before = fs::read(&index).unwrap();

    let empty = json_plan(root, &["--base", "HEAD"], 0);
    assert_eq!(empty["files_changed"], 0);
    assert_eq!(empty["shards"], json!([]));
    assert_eq!(empty["max_shard_bytes"], 4096);

    let staged = json_plan(root, &["--staged"], 2);
    assert_eq!(staged["target"]["base_sha"], head);
    assert_eq!(staged["target"]["head_ref"], "STAGED");
    assert_eq!(staged["max_shard_bytes"], 1024);
    assert_eq!(staged["shards"][0]["bytes"], 1024);
    assert_eq!(staged["files_changed"], 2);
    assert_eq!(staged["truncated_prod_files"], json!(["large.rs"]));
    assert_eq!(staged["guard"]["status"], "blocked");
    let md = plan(root, &["--staged", "--max-truncated-files", "1"], 0);
    let text = String::from_utf8(md.stdout).unwrap();
    assert!(text.contains("2 files · 1 shard · 1 truncated file"));
    assert!(text.contains("large.rs"));
    assert!(text.contains("(truncated)"));
    assert_eq!(fs::read(&index).unwrap(), before);

    let working = json_plan(root, &["--working-tree"], 0);
    assert_eq!(working["target"]["base_sha"], head);
    assert_eq!(working["target"]["head_ref"], "WORKTREE");
    assert_eq!(working["files_changed"], 3);
    assert_eq!(
        working["shards"][0]["files"],
        json!(["large.rs", "untracked.rs"])
    );
    assert_eq!(working["truncated_prod_files"], json!([]));
    assert_eq!(working["guard"]["status"], "pass");
    assert_eq!(fs::read(index).unwrap(), before);
    assert_eq!(run_git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(root.join(".kantei.toml")).unwrap(),
        disk_config
    );
}

#[test]
fn overflow_still_leaves_unassigned_files_when_the_guard_is_bypassed() {
    let repo = TempRepo::new("overflow");
    let root = repo.path();
    write_files(
        root,
        &[(".kantei.toml", "[diff]\nmax_shard_bytes = 1024\n")],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    for i in 0..7 {
        fs::write(root.join(format!("file{i}.rs")), "x".repeat(2000)).unwrap();
    }
    let blocked = json_plan(root, &["--working-tree"], 2);
    assert_eq!(blocked["guard"]["status"], "blocked");
    assert_eq!(blocked["shards"].as_array().unwrap().len(), 6);
    assert_eq!(blocked["prod_files_included"], 6);
    assert_eq!(blocked["truncated_prod_files"].as_array().unwrap().len(), 7);
    assert_eq!(blocked["overflow_prod_files"].as_array().unwrap().len(), 1);

    let args = ["--working-tree", "--allow-oversized-diff"];
    let allowed = json_plan(root, &args, 0);
    assert_eq!(allowed["guard"]["status"], "warning");
    assert!(
        allowed["guard"]["message"]
            .as_str()
            .unwrap()
            .contains("7 of 7")
    );
    assert_eq!(
        allowed["overflow_prod_files"],
        blocked["overflow_prod_files"]
    );
    let md = String::from_utf8(plan(root, &args, 0).stdout).unwrap();
    assert!(md.contains("Incomplete coverage"));
    assert!(md.contains("Unassigned production files"));

    // A file that fits individually can still exceed total shard capacity.
    for i in 0..7 {
        fs::write(root.join(format!("file{i}.rs")), "y".repeat(700)).unwrap();
    }
    let overflow_only = json_plan(root, &args, 0);
    assert_eq!(overflow_only["guard"]["status"], "pass");
    assert_eq!(overflow_only["coverage_incomplete"], true);
    assert_eq!(
        overflow_only["overflow_prod_files"],
        overflow_only["truncated_prod_files"]
    );
}

#[test]
fn rename_settings_do_not_change_review_coverage() {
    let repo = TempRepo::new("moves");
    let root = repo.path();
    let original = "fn original() {}\n".repeat(100);
    let first = "fn first() {}\n".repeat(100);
    let second = "fn second() {}\n".repeat(100);
    write_files(
        root,
        &[
            (".kantei.toml", "[diff]\nmax_shard_bytes = 1024\n"),
            ("old.rs", "fn moved() {}\n"),
            ("one.rs", &first),
            ("two.rs", &second),
            ("original.rs", &original),
        ],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    run_git(root, &["mv", "old.rs", "moved.rs"]);
    run_git(root, &["rm", "one.rs", "two.rs"]);
    write_files(
        root,
        &[
            ("first.rs", &format!("{first}// edit\n")),
            ("second.rs", &format!("{second}// edit\n")),
            ("copy.rs", &original),
            ("original.rs", &format!("{original}// edit\n")),
        ],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "moves and a copy"]);
    for (renames, limit) in [("false", "1000"), ("copies", "1000"), ("true", "1")] {
        run_git(root, &["config", "diff.renames", renames]);
        run_git(root, &["config", "diff.renameLimit", limit]);
        let report = json_plan(root, &["--base", "HEAD~1"], 0);
        assert_eq!(report["files_changed"], 5);
        assert_eq!(report["deleted_files"], json!([]));
        // Only the copy needs a full-file patch. The edits fit in the budget.
        assert_eq!(report["truncated_prod_files"], json!(["copy.rs"]));
    }
}

#[cfg(unix)]
#[test]
fn partial_clone_uses_local_objects_and_never_fetches_to_plan() {
    let source = TempRepo::new("source");
    let config = "[diff]\nmax_shard_bytes = 2048\n";
    let path = "tools/api/src/lib.rs";
    let code = "pub fn example() {}\n";
    write_files(
        source.path(),
        &[
            (".kantei.toml", config),
            ("tools/api/Cargo.toml", "[package]\n"),
        ],
    );
    run_git(source.path(), &["add", "."]);
    run_git(source.path(), &["commit", "-m", "base"]);
    write_files(source.path(), &[(path, code)]);
    run_git(source.path(), &["add", "."]);
    run_git(source.path(), &["commit", "-m", "head"]);
    run_git(source.path(), &["config", "uploadpack.allowFilter", "true"]);

    let repo = TempRepo::new("partial");
    let root = repo.path();
    let marker = root.join(".git/fetched");
    let url = format!("file://{}", source.path().display());
    let upload = format!("touch '{}'; git-upload-pack", marker.display());
    run_git(root, &["remote", "add", "origin", &url]);
    run_git(root, &["config", "remote.origin.promisor", "true"]);
    run_git(root, &["config", "remote.origin.uploadpack", &upload]);
    run_git(root, &["fetch", "--filter=blob:none", "origin", "main"]);
    run_git(root, &["update-ref", "HEAD", "FETCH_HEAD"]);
    fs::remove_file(&marker).expect("initial fetch invoked the local upload service");

    // Even an empty diff needs the committed config. The disk version is unrelated.
    write_files(
        root,
        &[(".kantei.toml", "[diff]\nmax_shard_bytes = 8192\n")],
    );
    let out = plan(root, &["--base", "HEAD"], 3);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains(".kantei.toml"));
    assert!(!marker.exists());

    // Supply the config, then the changed blob. Leave the manifest unavailable.
    write_files(root, &[(".kantei.toml", config)]);
    run_git(root, &["hash-object", "-w", ".kantei.toml"]);
    let out = plan(root, &["--base", "HEAD~1"], 3);
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("diff"),
        "{out:?}"
    );
    assert!(!marker.exists());

    write_files(root, &[(path, code)]);
    run_git(root, &["hash-object", "-w", path]);
    let report = json_plan(root, &["--base", "HEAD~1"], 0);
    assert_eq!(report["max_shard_bytes"], 2048);
    assert_eq!(report["shards"][0]["label"], "tools/api");
    assert!(!marker.exists());
}

#[test]
fn malformed_committed_config_is_invalid_input() {
    let repo = TempRepo::new("malformed");
    let root = repo.path();
    fs::write(root.join(".kantei.toml"), b"# \xff\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "invalid config encoding"]);
    let out = plan(root, &["--base", "HEAD"], 2);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("UTF-8"));
}

#[test]
fn missing_git_is_a_runtime_failure() {
    let out = Command::new(env!("CARGO_BIN_EXE_kantei"))
        .env_clear()
        .env("PATH", "/dev/null")
        .args(["plan", "--base", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("run git"));
}

#[test]
fn git_repository_errors_are_runtime_failures() {
    let repo = TempRepo::new("broken-repository");
    let root = repo.path();
    run_git(root, &["commit", "--allow-empty", "-m", "base"]);
    fs::write(root.join(".git/config"), "[invalid\n").unwrap();
    let out = plan(root, &["--base", "HEAD"], 3);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("resolve base ref"));
}

#[test]
fn invalid_inputs_do_not_emit_a_plan() {
    let repo = TempRepo::new("invalid");
    let root = repo.path();
    run_git(root, &["commit", "--allow-empty", "-m", "base"]);
    write_files(root, &[(".kantei.toml", "[diff]\nmax_shard_bytes = 0\n")]);
    for (args, reason) in [
        (["--staged", "--working-tree"], "cannot be used with"),
        (["--base", "missing"], "resolve base ref"),
        (["--base", "HEAD"], "max_shard_bytes"),
    ] {
        let out = plan(root, &args, 2);
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{out:?}"
        );
    }
}

#[test]
fn patch_stdin_and_file_plan_clean_head_and_dirty_worktree_reverse() {
    let repo = TempRepo::new("patch-input");
    let root = repo.path();
    write_files(
        root,
        &[(
            "src/lib.rs",
            "pub fn a() -> i32 { 1 }
pub fn b() -> i32 { 2 }
",
        )],
    );
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    let head = run_git(root, &["rev-parse", "HEAD"]);

    // Produce a patch against HEAD (e.g. mchanges amber1) without mutating HEAD
    write_files(
        root,
        &[(
            "src/lib.rs",
            "pub fn a() -> i32 { 10 }
pub fn b() -> i32 { 2 }
",
        )],
    );
    let patch_amber1 = run_git(root, &["diff"]);
    let patch_file = root.join(".git/amber1.patch");
    fs::write(&patch_file, &patch_amber1).unwrap();

    // Reset working tree to HEAD and test --patch - (stdin) and --patch <file>
    run_git(root, &["checkout", "--", "src/lib.rs"]);
    let from_stdin =
        offline::json_with_stdin("plan", root, &["--patch", "-"], patch_amber1.as_bytes(), 0);
    assert_eq!(from_stdin["target"]["base_ref"], "HEAD");
    assert_eq!(from_stdin["target"]["head_ref"], "PATCH");
    assert_eq!(from_stdin["target"]["base_sha"], head);
    assert_eq!(from_stdin["files_changed"], 1);
    assert_eq!(from_stdin["prod_files_included"], 1);
    assert_eq!(run_git(root, &["status", "--porcelain"]), "");

    let from_file = json_plan(root, &["--patch", patch_file.to_str().unwrap()], 0);
    assert_eq!(from_file["target"]["head_ref"], "PATCH");
    assert_eq!(from_file["files_changed"], 1);

    // Simulate mid-session mchanges amber2 on top of uncommitted amber1 in the working tree:
    // amber1 edited line 1, then amber2 edits line 1 again so amber2 cannot apply directly to HEAD.
    write_files(
        root,
        &[(
            "src/lib.rs",
            "pub fn a() -> i32 { 10 }
pub fn b() -> i32 { 2 }
",
        )],
    );
    let before_amber2 = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    write_files(
        root,
        &[(
            "src/lib.rs",
            "pub fn a() -> i32 { 20 }
pub fn b() -> i32 { 2 }
",
        )],
    );
    let patch_amber2 = "diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,2 @@
-pub fn a() -> i32 { 10 }
+pub fn a() -> i32 { 20 }
 pub fn b() -> i32 { 2 }
";
    assert!(before_amber2.contains("10"));

    let from_dirty =
        offline::json_with_stdin("plan", root, &["--patch", "-"], patch_amber2.as_bytes(), 0);
    assert_eq!(from_dirty["target"]["base_ref"], "PATCH_BASE");
    assert_eq!(from_dirty["target"]["head_ref"], "WORKTREE");
    assert_eq!(from_dirty["files_changed"], 1);
    assert_eq!(from_dirty["prod_files_included"], 1);
    let reverse_base = from_dirty["target"]["base_sha"].as_str().unwrap();
    let reverse_head = from_dirty["target"]["head_sha"].as_str().unwrap();
    let actual_diff = run_git(root, &["diff", reverse_base, reverse_head]);
    assert!(
        actual_diff.contains("-pub fn a() -> i32 { 10 }"),
        "{actual_diff}"
    );
    assert!(
        actual_diff.contains("+pub fn a() -> i32 { 20 }"),
        "{actual_diff}"
    );

    // Empty patch and mchanges empty sentinel succeed with 0 files
    for empty in [
        "",
        "   \n",
        "No matching changes.\n",
        "No captured changes.\n",
    ] {
        let res = offline::json_with_stdin("plan", root, &["--patch", "-"], empty.as_bytes(), 0);
        assert_eq!(res["files_changed"], 0);
    }

    // Invalid patch exits with preflight code 2
    let bad = offline::run_with_stdin(
        "plan",
        root,
        &["--patch", "-"],
        b"not a valid patch
",
        2,
    );
    assert!(bad.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("apply patch"));
}
