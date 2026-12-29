#![cfg(unix)]

mod common;

use common::{TempRepo, run_git, write_files};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn fixture(lines: usize) -> TempRepo {
    let repo = TempRepo::new("review");
    let dir = repo.path();
    write_files(
        dir,
        &[
            (".kantei.toml", "[diff]\nmax_shard_bytes = 16384\n"),
            ("one.rs", "pub fn total() -> u32 { 0 }\n"),
            (
                "driver.rs",
                "mod one;\nfn main() { println!(\"{}\", one::total()); }\n",
            ),
        ],
    );
    run_git(dir, &["add", ".kantei.toml", "one.rs", "driver.rs"]);
    run_git(dir, &["commit", "-m", "base"]);
    let body = (0..lines)
        .map(|i| format!("pub const EXPECTED_RESULT_{i}: u32 = {i};\n"))
        .collect::<String>();
    let changed = format!("pub fn total() -> u32 {{ {lines} }}\n{body}");
    write_files(
        dir,
        &[
            ("one.rs", &changed),
            ("two.rs", &body),
            ("one.test.ts", "const TEST_ONLY_EXPECTATION = 7;\n"),
            ("Cargo.lock", "# GENERATED_LOCK_CONTENT\n"),
        ],
    );
    run_git(
        dir,
        &["add", "one.rs", "two.rs", "one.test.ts", "Cargo.lock"],
    );
    run_git(dir, &["commit", "-m", "head"]);

    // Capture the real sidecar envelope, without starting an inference backend.
    write_files(
        dir,
        &[(
            "bun",
            r#"#!/bin/sh
IFS= read -r request
printf '%s\n' "$request" > "$HOME/request-$$"
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#,
        )],
    );
    fs::set_permissions(dir.join("bun"), fs::Permissions::from_mode(0o755)).unwrap();
    repo
}

fn invoke(repo: &TempRepo, args: &[&str]) -> std::process::Output {
    let dir = repo.path();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kantei"));
    cmd.current_dir(dir)
        .env_clear()
        .env(
            "PATH",
            format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
        )
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("OPENAI_API_KEY", "test")
        .env("ANTHROPIC_AUTH_TOKEN", "ambient-token")
        .env("ANTHROPIC_API_KEY", "ambient-key")
        .args(["run", "--head", "HEAD", "--base-url", "http://127.0.0.1:1"]);
    if !args.contains(&"--base") {
        cmd.args(["--base", "HEAD^"]);
    }
    if !args.contains(&"--approach") && !args.contains(&"--decision-log") {
        cmd.arg("--no-approach");
    }
    cmd.args(args).output().unwrap()
}

fn review(repo: &TempRepo, args: &[&str], exit: i32) -> Value {
    let out = invoke(repo, args);
    assert_eq!(out.status.code(), Some(exit), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn single_shard_reuses_the_catalog_without_granting_auditor_tools() {
    let repo = fixture(80);
    fs::write(repo.path().join("driver.rs"), "fn main() { dirty_call(); }").unwrap();
    let intent = "Retain legacy batch semantics";
    fs::write(repo.path().join("scope.md"), intent).unwrap();
    let report = review(&repo, &["--pr-context", "scope.md"], 0);
    assert_eq!(report["coverage"]["shards_completed"], 1);
    let mut inputs = std::collections::BTreeMap::new();
    for entry in fs::read_dir(repo.path()).unwrap().flatten() {
        if !entry.file_name().to_string_lossy().starts_with("request-") {
            continue;
        }
        let req: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
        if !req["cache_key"].as_str().unwrap().ends_with("-s0") {
            continue;
        }
        let (input, selector) = req["user_input"]
            .as_str()
            .unwrap()
            .trim_end()
            .rsplit_once('\n')
            .unwrap();
        let role = selector.split_whitespace().last().unwrap();
        assert_eq!(req["allow_tool_calls"], role != "AUDITOR");
        assert_eq!(input.contains("TEST_ONLY_EXPECTATION"), role == "ADVISORY");
        assert!(!input.contains("GENERATED_LOCK_CONTENT"));
        inputs.insert(role.to_owned(), input.to_owned());
    }
    assert_eq!(inputs.len(), 3);
    let blocking = &inputs["BLOCKING"];
    assert!(blocking.contains(intent));
    for role in ["ADVISORY", "AUDITOR"] {
        assert!(!inputs[role].contains(intent));
        let shared: String = blocking
            .chars()
            .zip(inputs[role].chars())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch)
            .collect();
        assert!(shared.contains("EXPECTED_RESULT_79"));
        // This unchanged caller can only arrive through graph evidence.
        assert!(shared.contains("driver.rs:2"));
        assert!(shared.contains("one::total()"));
        assert!(!shared.contains("dirty_call"));
        // The shared prefix must reach the auditor schema, not just the diff.
        assert!(shared.contains("estimated_loc_saved"));
    }
}

#[test]
fn auxiliary_calls_start_on_the_warm_prefix_not_the_final_verdict() {
    let repo = fixture(8);
    // Make the critic wait for both peers. Neither can get the routing
    // hint from the final result, and no success depends on wall time.
    fs::write(repo.path().join("bun"), r#"#!/bin/sh
IFS= read -r request
case "$request" in
  *'"initial_turn_state":"first-turn"'*)
    case "$request" in
      *'"allow_tool_calls":true'*) touch "$HOME/advisory";;
      *'"allow_tool_calls":false'*) touch "$HOME/auditor";;
      *) exit 1;;
    esac;;
  *)
    echo '{"type":"prefix_ready","turn_state":"first-turn"}'
    count=0
    until test -f "$HOME/advisory" && test -f "$HOME/auditor"; do
        count=$((count + 1))
        test "$count" -lt 300 || exit 1
        sleep 0.01
    done;;
esac
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#).unwrap();
    let report = review(&repo, &[], 0);
    assert_eq!(report["usage"]["stage_calls"], 3);
    assert!(repo.path().join("advisory").is_file());
    assert!(repo.path().join("auditor").is_file());
}

#[test]
fn repeated_reports_stop_before_inference_but_not_after_a_gap_or_repro() {
    let repo = fixture(20);
    let path = repo.path().join("log.json");
    for (rounds, last_repro, exit) in [(3, false, 1), (4, false, 0), (3, true, 0)] {
        let log = serde_json::json!({
            "schema_version": "kantei.decision-log.v1", "rounds": rounds,
            "entries": (1..=3).map(|round| serde_json::json!({
                "round": round, "file": "one.rs", "summary": "wrong result",
                "outcome": "reported", "had_repro": last_repro && round == 3,
                "prod_loc_added": 40, "recorded_at": "2026-11-27T00:00:00Z"
            })).collect::<Vec<_>>()
        });
        fs::write(&path, log.to_string()).unwrap();
        let report = review(&repo, &["--decision-log", "log.json"], exit);
        if exit == 1 {
            assert_eq!(report["verdict"], "circuit_breaker");
            assert_eq!(report["usage"]["stage_calls"], 0);
            assert_eq!(fs::read_to_string(&path).unwrap(), log.to_string());
        } else {
            assert_eq!(report["verdict"], "clean");
        }
    }
}

#[test]
fn shard_and_cross_boundary_critics_get_intent_and_turn_limits() {
    for (args, shard, cross) in [
        (vec![], 24, 36),
        (
            vec![
                "--pr-context",
                "scope.md",
                "--max-critic-steps",
                "4",
                "--max-xbound-steps",
                "2",
            ],
            4,
            2,
        ),
    ] {
        let repo = fixture(280);
        // 4095 bytes fit. Keeping the next character would exceed 4 KiB.
        let prefix = "例".repeat(1365);
        let scope = format!("{prefix}外");
        fs::write(repo.path().join("scope.md"), &scope).unwrap();
        let report = review(&repo, &args, 0);
        assert_eq!(report["coverage"]["shards_completed"], 2);
        let mut critics = Vec::new();
        for entry in fs::read_dir(repo.path()).unwrap().flatten() {
            if !entry.file_name().to_string_lossy().starts_with("request-") {
                continue;
            }
            let req: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            let role = req["user_input"].as_str().unwrap();
            let advisory = req["cache_key"].as_str().unwrap().ends_with("-advisory");
            assert_eq!(role.contains("TEST_ONLY_EXPECTATION"), advisory);
            assert!(!role.contains("GENERATED_LOCK_CONTENT"));
            let expected = if role.contains("Cross-Boundary Blocking Critic") {
                cross
            } else if role.contains("Shard Blocking Critic") {
                shard
            } else {
                continue;
            };
            // Only the owning shard and cross-boundary pass need this caller.
            let owns = role.contains("diff --git a/one.rs ");
            assert_eq!(role.contains("driver.rs:2"), owns);
            assert_eq!(role.contains("one::total()"), owns);
            assert_eq!(req["max_steps"], expected);
            assert_eq!(role.contains(&prefix), args.contains(&"--pr-context"));
            assert!(!role.contains(&scope));
            critics.push(expected);
        }
        assert_eq!(critics.len(), 3);
    }
}

#[test]
fn wide_previews_keep_both_sides_of_the_change_and_advisory_tests() {
    let repo = fixture(1400);
    let dir = repo.path();
    fs::write(
        dir.join("zzz.rs"),
        "pub fn last_consumer() -> u32 { one::total() }\n",
    )
    .unwrap();
    run_git(dir, &["add", "zzz.rs"]);
    run_git(dir, &["commit", "--amend", "--no-edit"]);
    let report = review(&repo, &[], 0);
    assert_eq!(
        report["coverage"]["truncated_prod_files"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let mut seen = 0;
    for entry in fs::read_dir(dir).unwrap().flatten() {
        if !entry.file_name().to_string_lossy().starts_with("request-") {
            continue;
        }
        let request: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
        let stage = request["cache_key"]
            .as_str()
            .unwrap()
            .rsplit('-')
            .next()
            .unwrap();
        let input = request["user_input"].as_str().unwrap();
        assert_eq!(input.contains("TEST_ONLY_EXPECTATION"), stage == "advisory");
        assert!(!input.contains("GENERATED_LOCK_CONTENT"));
        if matches!(stage, "advisory" | "auditor" | "xbound") {
            for path in ["one.rs", "two.rs", "zzz.rs"] {
                assert!(
                    input.contains(&format!("diff --git a/{path} ")),
                    "{stage}: {path}"
                );
            }
            assert!(input.contains("+pub fn last_consumer()"));
            if stage == "xbound" {
                // Thousands of earlier constants must not crowd out this edge.
                assert!(input.contains("zzz.rs:1-1"));
            }
            seen += 1;
        }
    }
    assert_eq!(seen, 3);
}

#[test]
fn approach_inventory_cannot_be_filled_by_tests_or_excluded_types() {
    let repo = fixture(8);
    let dir = repo.path();
    // Enough excluded changes to trigger a volume review on their own
    // and crowd the production change out of the bounded inventory.
    let generated: String = (0..260)
        .map(|i| format!("export class Mirror{i} {{}}\n"))
        .collect();
    write_files(
        dir,
        &[
            (
                ".kantei.toml",
                "[diff]\nexclude_globs = ['a.ts', '.kantei.toml']\n",
            ),
            ("a.ts", &generated),
            ("b.generated.ts", "export class Generated {}\n"),
            ("one.test.ts", "export class Fixture {}\n"),
            ("zzz.ts", "export class PublicAPI {}\n"),
        ],
    );
    run_git(
        dir,
        &[
            "add",
            ".kantei.toml",
            "a.ts",
            "b.generated.ts",
            "one.test.ts",
            "zzz.ts",
        ],
    );
    run_git(dir, &["commit", "-m", "add API and its mirrors"]);
    let review = review(&repo, &["--approach"], 0);
    let input = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("request-"))
        .find_map(|e| {
            let req: Value = serde_json::from_slice(&fs::read(e.path()).unwrap()).unwrap();
            req["cache_key"]
                .as_str()?
                .starts_with("kantei-approach-a-")
                .then(|| req["user_input"].as_str().unwrap().to_owned())
        })
        .unwrap();
    assert!(input.contains("export class PublicAPI"));
    assert!(!input.contains("export class Mirror"));
    assert!(!input.contains("export class Generated"));
    assert!(!input.contains("export class Fixture"));
    assert_eq!(
        review["approach_meta"]["gate"]["metrics"]["prod_added_loc"],
        1
    );
}

#[test]
fn abandoned_searches_end_with_their_request_or_stage() {
    let repo = fixture(8);
    let dir = repo.path();
    // Hold each search open, but give it a finite lifetime even on failure.
    fs::write(
        dir.join("git"),
        r#"#!/bin/sh
case " $* " in
  *" grep "*" pending-"*)
    case "$*" in *pending-one*) slot=one;; *) slot=two;; esac
    echo $$ > "$HOME/$slot"
    for i in $(seq 1 200); do sleep 0.02; done
    touch "$HOME/finished-$slot"
    exit 1;;
esac
PATH=${PATH#*:} exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(dir.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
search() {
  printf '{"type":"tool","id":%s,"name":"rg","args":{"pattern":"pending-%s"}}\n' "$1" "$2"
  for i in $(seq 1 100); do
    test -s "$HOME/$2" && return
    sleep 0.02
  done
  exit 1
}
case "$request" in *Shard\ Blocking\ Critic*)
  search 1 one
  echo '{"type":"cancel-tool","id":1}'
  echo '{"type":"tool","id":2,"name":"read_file","args":{"path":"one.rs","end_line":1}}'
  IFS= read -r reply
  printf '%s\n' "$reply" > "$HOME/read"
  pid=$(cat "$HOME/one")
  for i in $(seq 1 100); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.02
  done
  if kill -0 "$pid" 2>/dev/null; then touch "$HOME/still-running"; fi
  search 3 two;;
esac
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":3}'
"#).unwrap();
    review(&repo, &[], 0);
    let read: Value = serde_json::from_slice(&fs::read(dir.join("read")).unwrap()).unwrap();
    assert_eq!(read["id"], 2);
    assert_eq!(read["result"], "1: pub fn total() -> u32 { 8 }\n");
    assert!(
        !dir.join("still-running").exists(),
        "cancel-tool did not stop Git"
    );
    for slot in ["one", "two"] {
        assert!(dir.join(slot).exists());
        assert!(
            !dir.join(format!("finished-{slot}")).exists(),
            "search {slot} ran to completion"
        );
    }
}

#[test]
fn bounded_tool_reads_preserve_pinned_prefixes_and_search_errors() {
    let repo = fixture(320);
    let dir = repo.path();
    fs::write(dir.join("one.rs"), "dirty\n").unwrap();
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
case "$request" in *Shard\ Blocking\ Critic*'-s0"'*)
  printf '%s\n' \
    '{"type":"tool","id":1,"name":"rg","args":{"pattern":"EXPECTED_RESULT","path_glob":"one.rs","max_matches":2}}' \
    '{"type":"tool","id":2,"name":"rg","args":{"pattern":"-missing"}}' \
    '{"type":"tool","id":3,"name":"rg","args":{"pattern":"["}}' \
    '{"type":"tool","id":4,"name":"list_files","args":{"limit":1}}' \
    '{"type":"tool","id":5,"name":"read_file","args":{"path":"one.rs","start_line":10,"end_line":320}}'
  for id in 1 2 3 4 5; do
    IFS= read -r reply || exit 1
    printf '%s\n' "$reply" >> "$HOME/replies"
  done
  echo '{"type":"tool","id":6,"name":"git_diff","args":{}}'
  IFS= read -r reply || exit 1
  printf '%s\n' "$reply" >> "$HOME/replies"
  offset=$(printf '%s\n' "$reply" | sed -n 's/.*next offset_bytes=\([0-9][0-9]*\).*/\1/p')
  test -n "$offset" || exit 1
  printf '{"type":"tool","id":7,"name":"git_diff","args":{"offset_bytes":%s}}\n' "$offset"
  IFS= read -r reply || exit 1
  printf '%s\n' "$reply" >> "$HOME/replies";;
esac
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":7}'
"#).unwrap();
    review(&repo, &[], 0);
    let mut replies = std::collections::BTreeMap::new();
    for line in fs::read_to_string(dir.join("replies")).unwrap().lines() {
        let reply: Value = serde_json::from_str(line).unwrap();
        assert!(
            replies
                .insert(reply["id"].as_u64().unwrap(), reply)
                .is_none()
        );
    }
    // Pathless pages include generated files and preserve Git order, not shard order.
    let (first, _) = replies[&6]["result"]
        .as_str()
        .unwrap()
        .split_once("\n... [diff truncated;")
        .unwrap();
    let last = replies[&7]["result"].as_str().unwrap();
    assert_eq!(
        format!("{first}{last}"),
        run_git(dir, &["diff", "HEAD^..HEAD"]) + "\n"
    );
    let matches = replies[&1]["result"].as_str().unwrap();
    assert_eq!(matches.lines().count(), 2);
    assert!(matches.contains(":one.rs:2:pub const EXPECTED_RESULT_0:"));
    assert_eq!(replies[&2]["result"], "");
    assert!(replies[&3]["error"].as_str().is_some_and(|e| !e.is_empty()));
    assert_eq!(replies[&4]["result"], serde_json::json!([".kantei.toml"]));
    let page = replies[&5]["result"].as_str().unwrap();
    assert!(page.starts_with("10: pub const EXPECTED_RESULT_8:"));
    assert!(page.ends_with(
        "309: pub const EXPECTED_RESULT_307: u32 = 307;\n... [truncated to 300 lines] ...\n"
    ));
}

#[test]
fn omitted_rename_hunks_are_readable_without_repeating_the_prefix() {
    let repo = fixture(8);
    let dir = repo.path();
    let mut body = "unchanged record\n".repeat(6000);
    fs::write(dir.join("old.txt"), &body).unwrap();
    run_git(dir, &["add", "old.txt"]);
    run_git(dir, &["commit", "-m", "old name"]);
    run_git(dir, &["mv", "old.txt", "new.txt"]);
    body.push_str(&"例".repeat(24000));
    body.push_str("\nlast record\n");
    fs::write(dir.join("new.txt"), body).unwrap();
    run_git(dir, &["commit", "-am", "rename and append"]);
    // Follow the actual shard cursor. Recomputing a path-limited diff
    // would instead count the unchanged records as additions.
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
case "$request" in
  *Shard\ Blocking\ Critic*)
    printf '%s\n' "$request" > "$HOME/first"
    offset=0
    while true; do
      next=$(printf '%s\n' "$request" | sed -n 's/.*next offset_bytes=\([0-9][0-9]*\).*/\1/p')
      test -n "$next" || break
      test "$next" -gt "$offset" || exit 1
      offset=$next
      printf '{"type":"tool","id":1,"name":"git_diff","args":{"path":"new.txt","offset_bytes":%s}}\n' "$next"
      IFS= read -r request
      printf '%s\n' "$request" >> "$HOME/pages"
    done;;
esac
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#).unwrap();
    review(&repo, &[], 0);
    let first: Value = serde_json::from_slice(&fs::read(dir.join("first")).unwrap()).unwrap();
    let marker = "\n... [diff truncated;";
    let mut text = first["user_input"]
        .as_str()
        .unwrap()
        .split_once(marker)
        .unwrap()
        .0
        .to_owned();
    for row in fs::read_to_string(dir.join("pages")).unwrap().lines() {
        let packet: Value = serde_json::from_str(row).unwrap();
        let page = packet["result"].as_str().unwrap();
        // text(await tools.git_diff(...)) must fit a Code Mode turn.
        assert!(page.len() <= 20 * 1024, "page of {} bytes", page.len());
        text.push_str(page.split(marker).next().unwrap());
    }
    assert!(text.contains("rename from old.txt"));
    assert!(text.contains(&format!("+{}\n+last record", "例".repeat(24000))));
}

#[test]
fn preflight_does_not_spend_critic_or_review_time() {
    let repo = fixture(500);
    let dir = repo.path();
    // The independent job and graph read must both start before either
    // finishes. A rejected diff must run neither.
    fs::write(
        dir.join(".kantei.toml"),
        r#"
[diff]
max_shard_bytes = 16384
exclude_globs = [".kantei.toml"]
[[static_gates.checks]]
name = "gate"
command = 'sh "$HOME/meet" gate graph'
"#,
    )
    .unwrap();
    run_git(
        dir,
        &["commit", "-am", "configure independent gate", "--amend"],
    );
    fs::write(
        dir.join("meet"),
        r#"
touch "$HOME/$1"
n=0
until test -f "$HOME/$2"; do
    n=$((n+1))
    test "$n" -lt 300 || exit 1
    sleep 0.01
done
"#,
    )
    .unwrap();
    // Charge a known second to the last blocking prep operation.
    fs::write(
        dir.join("git"),
        r#"#!/bin/sh
if [ "$3 $4" = "ls-tree --full-tree" ]; then
    sh "$HOME/meet" graph gate || exit 1
fi
if [ "$3 $4" = "submodule status" ]; then
    sleep 1
    touch "$HOME/prepared"
fi
PATH="${PATH#*:}" exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(dir.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let blocked = invoke(
        &repo,
        &[
            "--static-gates",
            "--max-truncated-files",
            "0",
            "--sandbox",
            "worktree",
        ],
    );
    assert_eq!(blocked.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("truncated (limit: 0)"));
    assert!(!dir.join("graph").exists() && !dir.join("gate").exists());
    let report = review(
        &repo,
        &[
            "--static-gates",
            "--timeout-secs",
            "40",
            "--sandbox",
            "worktree",
        ],
        0,
    );
    assert_eq!(report["static_gates"]["status"], "passed");
    assert_eq!(report["coverage"]["stage_diagnostics"][0]["status"], "ok");
    let prepared = dir.join("prepared").metadata().unwrap().modified().unwrap();
    assert_eq!(report["coverage"]["shards_completed"], 2);
    let mut seen = std::collections::HashSet::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("request-") {
            let req: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            let stage = req["cache_key"]
                .as_str()
                .unwrap()
                .rsplit('-')
                .next()
                .unwrap();
            let budget = match stage {
                "s0" | "s1" | "xbound" => 26_000,
                "advisory" | "auditor" => 40_000,
                _ => continue,
            };
            // Allow all time since prep, including scheduling delays, plus clock granularity.
            let elapsed = entry
                .metadata()
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(prepared)
                .unwrap();
            let remaining = req["config"]["timeout_ms"].as_u64().unwrap();
            assert!(
                remaining <= budget && remaining + elapsed.as_millis() as u64 + 100 >= budget,
                "{stage} got {remaining} ms after {elapsed:?}"
            );
            seen.insert(stage.to_owned());
        }
    }
    assert!(seen.contains("s0") && seen.contains("s1") && seen.contains("xbound"));
    assert!(seen.contains("advisory") || seen.contains("auditor"));
}

#[test]
fn blocking_critics_take_the_first_six_slots() {
    let repo = fixture(280);
    let dir = repo.path();
    let body = fs::read_to_string(dir.join("two.rs")).unwrap();
    for name in ["three.rs", "four.rs", "five.rs"] {
        fs::write(dir.join(name), &body).unwrap();
        run_git(dir, &["add", name]);
    }
    run_git(dir, &["commit", "--amend", "--no-edit"]);
    // Hold each permit until all six slots have been occupied.
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
printf '%s\n' "$request" > "$HOME/request-$$"
test -s "$2" || exit 1
printf '%s\t%s\n' "$$" "$2" >> "$HOME/starts"
n=0
while [ "$(wc -l < "$HOME/starts")" -lt 6 ]; do
    n=$((n+1))
    [ "$n" -lt 300 ] || exit 1
    sleep 0.01
done
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#).unwrap();
    let report = review(&repo, &[], 0);
    assert_eq!(report["coverage"]["shards_completed"], 5);
    let starts = fs::read_to_string(dir.join("starts")).unwrap();
    let launches: Vec<_> = starts
        .lines()
        .map(|line| line.split_once('\t').unwrap())
        .collect();
    let bundle = launches[0].1;
    assert!(launches.iter().all(|(_, path)| *path == bundle));
    assert!(
        !std::path::Path::new(bundle).exists(),
        "review left its bundle behind"
    );
    let mut roles: Vec<_> = launches
        .iter()
        .take(6)
        .map(|(pid, _)| {
            let request = fs::read(dir.join(format!("request-{pid}"))).unwrap();
            let req: Value = serde_json::from_slice(&request).unwrap();
            req["cache_key"]
                .as_str()
                .unwrap()
                .rsplit('-')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect();
    roles.sort_unstable();
    assert_eq!(roles, ["s0", "s1", "s2", "s3", "s4", "xbound"]);
}

fn candidate_fixture() -> TempRepo {
    let repo = fixture(20);
    let dir = repo.path();
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
printf '%s\n' "$request" > "$HOME/request-$$"
case "$request" in
  *Candidate\ \#0:*) cat "$HOME/decision"; exit;;
  *ACTIVE\ STAGE:\ BLOCKING*)
    printf '%s\n' '{"type":"result","text":"{\"candidates\":[{\"file\":\"one.rs\",\"lines\":[1,1],\"channel\":\"cross_file_contract\",\"category\":\"logic\",\"severity\":\"high\",\"summary\":\"wrong result\",\"initial_evidence\":\"caller\"}]}","tool_calls":0}';;
  *) printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}';;
esac
"#).unwrap();
    repo
}

fn decide(repo: &TempRepo, response: Value, args: &[&str], exit: i32) -> Value {
    let event = json!({"type":"result","text":response.to_string(),"tool_calls":0});
    fs::write(repo.path().join("decision"), format!("{event}\n")).unwrap();
    review(repo, args, exit)
}

fn trace_proof() -> Value {
    json!({
        "decision":"survived", "proof_type":"reachability_trace", "test_patch":null,
        "rejection_reason":null, "repro_infeasible_reason":"cross_runtime_boundary",
        "evidence":"driver.rs:2 (main) -> one.rs:1 (total) -> failing_state: wrong result"
    })
}

#[test]
fn sparse_falsifier_responses_keep_their_verdicts() {
    let repo = candidate_fixture();
    let decide = |response, args: &[&str], exit| decide(&repo, response, args, exit);
    let rejection = decide(
        serde_json::json!({
            "decision":"rejected", "notes":null, "proof_type":null, "evidence":null,
            "repro_infeasible_reason":null, "rejection_reason":"intentional_pr_scope"
        }),
        &[],
        0,
    );
    assert_eq!(
        rejection["rejected_findings"][0]["rejection_reason"],
        "intentional_pr_scope"
    );

    let trace = decide(trace_proof(), &[], 1);
    assert_eq!(
        trace["blocking_findings"][0]["proof"]["type"],
        "reachability_trace"
    );

    let uncited = decide(
        serde_json::json!({
            "decision":"survived", "proof_type":"reachability_trace",
            "evidence":"caller receives the wrong value"
        }),
        &[],
        0,
    );
    assert_eq!(
        uncited["rejected_findings"][0]["rejection_reason"],
        "unverified_repro"
    );

    let invalid = decide(
        serde_json::json!({
            "decision":"survived", "proof_type":"repro_test", "evidence":"wrong result"
        }),
        &["--verify-repro", "never"],
        3,
    );
    assert!(
        invalid["rejected_findings"][0]["notes"]
            .as_str()
            .unwrap()
            .contains("test_patch")
    );
}

#[test]
fn growth_uses_adjacent_rounds_and_counts_same_file_rewrites_separately() {
    let repo = candidate_fixture();
    let dir = repo.path();
    let replace = |file: &str, prefix: &str, count: usize| {
        let body = (0..count)
            .map(|n| format!("pub const {prefix}_{n}: u32 = {n};\n"))
            .collect::<String>();
        write_files(dir, &[(file, &body)]);
        run_git(dir, &["commit", "-am", prefix]);
    };
    let first_body = format!("pub fn total() -> u32 {{ 1 }}\n{}", "// first\n".repeat(19));
    write_files(dir, &[("one.rs", &first_body)]);
    run_git(dir, &["commit", "-am", "first"]);
    let first = decide(&repo, trace_proof(), &["--decision-log", "log"], 1);
    let base = first["target"]["base_sha"].as_str().unwrap();
    let args = ["--base", base, "--decision-log", "log"];
    // Gross additions grow by 115%, net by exactly 15%. Neither replacing
    // 20 lines nor reaching (not exceeding) the limit should pause fixes.
    replace("two.rs", "SECOND", 23);
    let second = review(&repo, &args, 1);
    let delta = &second["diff_metrics"]["round_change"];
    assert_eq!(delta["prior_prod_lines_added"], 20);
    assert_eq!(delta["prod_net_loc_delta"], 3);
    assert_eq!(delta["replacement_lines"], 20);
    assert_eq!(delta["redesign_required"], false);
    assert_eq!(second["verdict"], "blocking");

    // +6 is over 15% of the first +20, but not of the preceding +43.
    replace("two.rs", "THIRD", 29);
    let third = review(&repo, &args, 1);
    let delta = &third["diff_metrics"]["round_change"];
    assert_eq!(delta["prior_prod_lines_added"], 43);
    assert_eq!(delta["prod_net_loc_delta"], 6);
    assert_eq!(delta["replacement_lines"], 23);
    assert_eq!(delta["repeated_rewrites"], json!(["two.rs"]));
    assert_eq!(third["verdict"], "blocking");
}

#[test]
fn growth_after_a_clean_round_does_not_pause_fixes() {
    let repo = fixture(20);
    let first = review(&repo, &["--decision-log", "log"], 0);
    let base = first["target"]["base_sha"].as_str().unwrap();
    write_files(repo.path(), &[("two.rs", &"// added\n".repeat(90))]);
    run_git(repo.path(), &["commit", "-am", "expand"]);
    let report = review(&repo, &["--base", base, "--decision-log", "log"], 0);
    let change = &report["diff_metrics"]["round_change"];
    assert_eq!(change["prod_net_loc_delta"], 70);
    assert_eq!(change["unverified_blockers"], 0);
    assert_eq!(change["redesign_required"], false);
}

fn pair(red: &str, green: &str) -> Value {
    let run = |sha: &str, id: &str, code: i32, outcome: &str| {
        json!({
            "test_id":"total_returns_one", "command":"touch should-not-run",
            "run_id":id, "head_sha":sha, "clean_revision":true, "tests_run":1,
            "exit_code":code, "outcome":outcome
        })
    };
    json!({
        "schema_version":"kantei.verification.v1", "round":1,
        "pairs":[{"finding_id":"F-001","test_path":"one.test.ts",
                  "before":run(red,"run-red",1,"failed"),
                  "after":run(green,"run-green",0,"passed")}]
    })
}

#[test]
fn private_review_inputs_cannot_enter_the_reviewed_snapshots() {
    let repo = fixture(2);
    let dir = repo.path();
    let log = r#"{"schema_version":"kantei.decision-log.v1","rounds":0,"entries":[]}"#;
    write_files(
        dir,
        &[("private/log", log), ("receipt", "not for inference")],
    );

    for (args, flag) in [
        (
            vec!["--working-tree", "--decision-log", "private/log"],
            "--decision-log",
        ),
        (
            vec![
                "--working-tree",
                "--decision-log",
                "new",
                "--evidence",
                "receipt",
            ],
            "--evidence",
        ),
    ] {
        let out = invoke(&repo, &args);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("{flag} is in the review")));
    }
    // Even an unchanged file can be read by the reviewer's lookup tools.
    run_git(dir, &["add", "private/log"]);
    run_git(dir, &["commit", "-m", "accidentally tracked log"]);
    run_git(dir, &["commit", "--allow-empty", "-m", "unchanged log"]);
    let tracked = invoke(
        &repo,
        &["--repo", "private", "--decision-log", "private/log"],
    );
    assert_eq!(tracked.status.code(), Some(2), "{tracked:?}");
    assert_eq!(fs::read_to_string(dir.join("private/log")).unwrap(), log);
    assert!(
        !fs::read_dir(dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("request-"))
    );
}

#[test]
fn unverified_expansion_still_runs_both_assessments_and_keeps_new_blockers() {
    let repo = candidate_fixture();
    let dir = repo.path();
    write_files(
        dir,
        &[(
            ".kantei.toml",
            r#"
[[static_gates.checks]]
name = "missing file"
command = "test -f fix.rs"
blocking = true
"#,
        )],
    );
    run_git(dir, &["commit", "-a", "--amend", "--no-edit"]);
    let first = decide(
        &repo,
        trace_proof(),
        &[
            "--decision-log",
            "log",
            "--static-gates",
            "--sandbox",
            "worktree",
        ],
        1,
    );
    assert_eq!(
        first["blocking_findings"][0]["proof"]["type"],
        "static_gate"
    );
    assert_eq!(first["blocking_findings"][1]["summary"], "wrong result");
    let base = first["target"]["base_sha"].as_str().unwrap();
    let old = first["target"]["head_sha"].as_str().unwrap();
    write_files(dir, &[("fix.rs", &"// expanded\n".repeat(20))]);
    run_git(dir, &["add", "fix.rs"]);
    run_git(dir, &["commit", "-m", "expand"]);
    let receipt = pair(old, &run_git(dir, &["rev-parse", "HEAD"]));
    fs::write(dir.join("proof"), receipt.to_string()).unwrap();

    // Proof for the static gate must not cover the other blocker.
    let log = fs::read(dir.join("log")).unwrap();
    let args = [
        "--base",
        base,
        "--decision-log",
        "log",
        "--evidence",
        "proof",
    ];
    let report = review(&repo, &args, 1);
    assert_eq!(report["verdict"], "redesign_required");
    assert_eq!(
        report["diff_metrics"]["round_change"]["unverified_blockers"],
        1
    );
    assert_eq!(report["blocking_findings"][0]["summary"], "wrong result");
    assert_eq!(report["coverage"]["shards_completed"], 1);
    assert_eq!(
        report["approach_meta"]["gate"]["reasons"],
        json!(["unverified_growth"])
    );
    let (mut auditor, mut challenger) = (false, false);
    for file in fs::read_dir(dir).unwrap().flatten() {
        if file.file_name().to_string_lossy().starts_with("request-") {
            let request: Value = serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            let prompt = request["user_input"].as_str().unwrap();
            assert!(!prompt.contains("run-green") && !prompt.contains("should-not-run"));
            // Read the metrics object independently of surrounding text
            // and layout. The auditor shares a schema catalog but has no tools.
            let Some((prefix, _)) = prompt.split_once("\"unverified_blockers\"") else {
                continue;
            };
            let start = prefix.rfind('{').unwrap();
            let mut objects =
                serde_json::Deserializer::from_str(&prompt[start..]).into_iter::<Value>();
            let growth = objects.next().unwrap().unwrap();
            assert_eq!(growth["prod_net_loc_delta"], 20);
            assert_eq!(growth["unverified_blockers"], 1);
            auditor |=
                prompt.contains("\"bloat_candidates\"") && request["allow_tool_calls"] == false;
            challenger |= prompt.contains("\"proposed_alternative\"");
        }
    }
    assert!(auditor && challenger);

    // An interrupted review must not consume this proof or advance the log.
    fs::write(dir.join("log"), &log).unwrap();
    let invalid = json!({"decision":"survived","proof_type":"repro_test"});
    let mut disabled = args.to_vec();
    disabled.extend(["--no-approach", "--no-cache"]);
    let incomplete = decide(&repo, invalid, &disabled, 3);
    assert_eq!(incomplete["verdict"], "incomplete");
    assert_eq!(incomplete["approach_meta"]["status"], "disabled");
    assert_eq!(fs::read(dir.join("log")).unwrap(), log);
}

#[test]
fn legacy_growth_is_labeled_and_reviewed_even_without_a_new_blocker() {
    let repo = fixture(20);
    let log = json!({"schema_version":"kantei.decision-log.v1","rounds":1,
        "baseline_prod_loc_added":20,"last_verdict":"blocking","entries":[]});
    fs::write(repo.path().join("log"), log.to_string()).unwrap();
    let out = invoke(&repo, &["--decision-log", "log", "--format", "markdown"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let md = String::from_utf8(out.stdout).unwrap();
    assert!(md.contains("verdict: RedesignRequired"));
    assert!(md.contains("net unavailable"));
    assert!(md.contains("Stop automatic fixes"));
    assert!(md.contains("1/1 shards"));
}

#[test]
fn rolling_back_the_entire_diff_records_the_resolved_round() {
    let repo = candidate_fixture();
    let dir = repo.path();
    write_files(dir, &[("one.rs", "pub fn total() -> u32 { 2 }\n")]);
    run_git(dir, &["commit", "-am", "bug"]);
    let first = decide(&repo, trace_proof(), &["--decision-log", "log"], 1);
    let base = first["target"]["base_sha"].as_str().unwrap();
    let old = first["target"]["head_sha"].as_str().unwrap();
    run_git(dir, &["revert", "--no-edit", "HEAD"]);
    let green = run_git(dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("proof"), pair(old, &green).to_string()).unwrap();
    let report = review(
        &repo,
        &[
            "--base",
            base,
            "--decision-log",
            "log",
            "--evidence",
            "proof",
        ],
        0,
    );
    assert_eq!(report["usage"]["stage_calls"], 0);
    let saved: Value = serde_json::from_slice(&fs::read(dir.join("log")).unwrap()).unwrap();
    assert_eq!(saved["rounds"], 2);
    assert_eq!(saved["last_verdict"], "clean");
    assert_eq!(saved["entries"][0]["had_repro"], true);
}

#[test]
fn changing_the_regression_case_is_not_evidence_of_a_fix() {
    let repo = candidate_fixture();
    let dir = repo.path();
    let test = "checks/total.case";
    write_files(dir, &[(test, "expect 1\n")]);
    run_git(dir, &["add", test]);
    run_git(dir, &["commit", "--amend", "--no-edit"]);
    let first = decide(&repo, trace_proof(), &["--decision-log", "log"], 1);
    let base = first["target"]["base_sha"].as_str().unwrap();
    let old = first["target"]["head_sha"].as_str().unwrap();
    let log = fs::read(dir.join("log")).unwrap();
    write_files(dir, &[(test, "expect 20\n")]);
    run_git(dir, &["commit", "-am", "weaken the assertion"]);
    let mut receipt = pair(old, &run_git(dir, &["rev-parse", "HEAD"]));
    receipt["pairs"][0]["test_path"] = json!(test);
    fs::write(dir.join("proof"), receipt.to_string()).unwrap();
    let out = invoke(
        &repo,
        &[
            "--base",
            base,
            "--decision-log",
            "log",
            "--evidence",
            "proof",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("test_path"));
    assert_eq!(fs::read(dir.join("log")).unwrap(), log);
}

#[test]
fn external_repros_are_pinned_to_the_finding_test_and_both_revisions() {
    let repo = candidate_fixture();
    let dir = repo.path();
    let first = decide(&repo, trace_proof(), &["--decision-log", "log"], 1);
    let base = first["target"]["base_sha"].as_str().unwrap();
    let old = first["target"]["head_sha"].as_str().unwrap();
    let original = fs::read(dir.join("log")).unwrap();

    let test = "src/test/java/ParserTest.java";
    write_files(dir, &[(test, "class ParserTest { }\n")]);
    run_git(dir, &["add", test]);
    run_git(dir, &["commit", "-m", "regression"]);
    let red = run_git(dir, &["rev-parse", "HEAD"]);
    write_files(dir, &[("fix.rs", &"// new production line\n".repeat(20))]);
    run_git(dir, &["add", "fix.rs"]);
    run_git(dir, &["commit", "-m", "fix"]);
    let green = run_git(dir, &["rev-parse", "HEAD"]);
    let mut receipt = pair(&red, &green);
    receipt["pairs"][0]["test_path"] = json!(test);
    let args = [
        "--base",
        base,
        "--decision-log",
        "log",
        "--evidence",
        "proof",
        "--verify-repro",
        "never",
    ];
    let reject = |bad: &Value| {
        fs::write(dir.join("proof"), bad.to_string()).unwrap();
        let out = invoke(&repo, &args);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --evidence"));
        assert_eq!(fs::read(dir.join("log")).unwrap(), original);
    };
    for (pointer, bad) in [
        ("/round", json!(2)),
        ("/pairs/0/finding_id", json!("F-002")),
        ("/pairs/0/test_path", json!("tests/absent.rs")),
        ("/pairs/0/test_path", json!("src/test")),
        ("/pairs/0/test_path", json!("../one.test.ts")),
        ("/pairs/0/before/head_sha", json!(base)),
        ("/pairs/0/before/head_sha", json!(old)), // changed test
        ("/pairs/0/after/head_sha", json!(red)),
        ("/pairs/0/before/clean_revision", json!(false)),
        ("/pairs/0/before/exit_code", json!(0)),
        ("/pairs/0/before/outcome", json!("skipped")),
        ("/pairs/0/after/exit_code", json!(1)),
        ("/pairs/0/after/test_id", json!("another_case")),
        ("/pairs/0/after/command", json!("other runner")),
        ("/pairs/0/after/tests_run", json!(2)),
        ("/pairs/0/after/run_id", json!("run-red")),
    ] {
        let mut invalid = receipt.clone();
        *invalid.pointer_mut(pointer).unwrap() = bad;
        reject(&invalid);
    }
    let mut duplicate = receipt.clone();
    duplicate["pairs"]
        .as_array_mut()
        .unwrap()
        .push(receipt["pairs"][0].clone());
    reject(&duplicate);

    fs::write(dir.join("proof"), receipt.to_string()).unwrap();
    let next = review(&repo, &args, 1);
    assert_eq!(next["verdict"], "blocking"); // a fresh finding still blocks
    assert_eq!(
        next["diff_metrics"]["verified_finding_ids"],
        json!(["F-001"])
    );
    assert!(!dir.join("should-not-run").exists());
    let saved: Value = serde_json::from_slice(&fs::read(dir.join("log")).unwrap()).unwrap();
    assert_eq!(
        saved["entries"][0]["external_repro"]["after_run_id"],
        "run-green"
    );
    assert_eq!(saved["entries"][0]["had_repro"], true);
    assert_eq!(saved["entries"][1]["had_repro"], false);
}

#[test]
fn repaired_patch_must_reproduce_on_head_but_not_base() {
    let repo = fixture(5);
    let dir = repo.path();
    write_files(
        dir,
        &[
            ("package.json", "{}"),
            ("value.js", "export const value = 1;\n"),
        ],
    );
    run_git(dir, &["add", "package.json", "value.js"]);
    run_git(dir, &["commit", "-m", "working value"]);
    fs::write(dir.join("value.js"), "export const value = 2;\n").unwrap();
    run_git(dir, &["commit", "-am", "regress value"]);

    // Pass test invocations through to Bun. Only inference is simulated.
    fs::write(dir.join("bun"), r#"#!/bin/sh
if [ "$1" != "--no-env-file" ]; then
    touch "$HOME/ran-test"
    PATH="${PATH#*:}" exec bun "$@"
fi
IFS= read -r request
case "$request" in
  *-f0-repair*) cat "$HOME/repair";;
  *Candidate\ \#0:*) cat "$HOME/proposal";;
  *ACTIVE\ STAGE:\ BLOCKING*)
    printf '%s\n' '{"type":"result","text":"{\"candidates\":[{\"file\":\"value.js\",\"lines\":[1,1],\"channel\":\"local_control_flow\",\"category\":\"logic\",\"severity\":\"high\",\"summary\":\"wrong value\",\"initial_evidence\":\"expected 1\"}]}","tool_calls":0}';;
  *) printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}';;
esac
"#).unwrap();
    let reply = |name: &str, patch: &str| {
        let body =
            serde_json::json!({"decision":"survived","proof_type":"repro_test","test_patch":patch});
        let event = serde_json::json!({"type":"result","text":body.to_string(),"tool_calls":0});
        fs::write(dir.join(name), format!("{event}\n")).unwrap();
    };
    let patch = concat!(
        "--- /dev/null\n+++ b/value.test.js\n@@ -0,0 +1,3 @@\n",
        "+import { test, expect } from 'bun:test';\n",
        "+import { value } from './value.js';\n",
        "+test('value', () => expect(value).toBe(1));\n",
    );
    // Even if the model proposes an executable patch, a plain review must
    // neither run it nor present it as a proven regression.
    reply("proposal", patch);
    let skipped = review(&repo, &[], 0);
    assert_eq!(
        skipped["rejected_findings"][0]["rejection_reason"],
        "unverified_repro"
    );
    assert!(!dir.join("ran-test").exists());

    let args = ["--sandbox", "worktree", "--verify-repro", "auto"];
    reply("proposal", "not a patch");
    reply("repair", patch);
    let report = review(&repo, &args, 1);
    assert_eq!(report["blocking_findings"][0]["proof"]["verified"], true);
    assert!(dir.join("ran-test").exists());

    reply("repair", &patch.replace("toBe(1)", "toBe(0)"));
    let preexisting = review(&repo, &args, 0);
    assert_eq!(
        preexisting["rejected_findings"][0]["rejection_reason"],
        "unverified_repro"
    );
    assert!(
        preexisting["rejected_findings"][0]["notes"]
            .as_str()
            .unwrap()
            .contains("base")
    );
}

#[test]
fn claude_checkpoints_follow_the_model_behind_the_alias() {
    let repo = fixture(8);
    let dir = repo.path();
    fs::write(dir.join("bun"), r#"#!/bin/sh
IFS= read -r request
test -z "$ANTHROPIC_AUTH_TOKEN$ANTHROPIC_API_KEY" || exit 1
case "$request" in
  *'"api_key":"test"'*) ;;
  *) exit 1;;
esac
case "$request" in
  *'"CLAUDE_CODE_USE_VERTEX":"1"'*) model=vertex;;
  *'"ANTHROPIC_DEFAULT_OPUS_MODEL":"second"'*) model=second;;
  *'"ANTHROPIC_DEFAULT_OPUS_MODEL":"first"'*) model=first;;
  *) exit 1;;
esac
printf '{"type":"result","text":"{\\"candidates\\":[],\\"bloat_candidates\\":[],\\"doc_and_wording_findings\\":[{\\"file\\":\\"one.rs\\",\\"lines\\":[1,1],\\"summary\\":\\"%s\\"}],\\"perf_findings\\":[],\\"test_quality_findings\\":[]}","tool_calls":0}\n' "$model"
"#).unwrap();
    let run = |alias: &str, vertex: &str, expected: &str, calls: usize| {
        let settings = serde_json::json!({
            "model": "opus",
            "env": {
                "ANTHROPIC_API_KEY": "test",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": alias,
                "CLAUDE_CODE_USE_VERTEX": vertex,
            }
        });
        write_files(
            dir,
            &[(".claude/review.settings.json", &settings.to_string())],
        );
        let report = review(
            &repo,
            &["--backend", "claude", "--claude-bin", "bun", "-p", "review"],
            0,
        );
        assert_eq!(report["doc_and_wording_findings"][0]["summary"], expected);
        assert_eq!(report["usage"]["stage_calls"], calls);
    };
    run("first", "0", "first", 3);
    run("first", "0", "first", 0);
    run("second", "0", "second", 3);
    run("second", "1", "vertex", 3);
}

#[test]
fn test_only_diff_needs_a_completed_advisory_review() {
    let repo = fixture(20);
    let dir = repo.path();
    write_files(
        dir,
        &[("one.test.ts", "const TEST_ONLY_EXPECTATION = 8;\n")],
    );
    run_git(dir, &["commit", "-am", "change test only"]);
    fs::write(
        dir.join("bun"),
        r#"#!/bin/sh
IFS= read -r request
case "$request" in
  *Advisory\ Critic*) reply=advisory;;
  *) reply=audit;;
esac
if test -f "$HOME/$reply"; then
  cat "$HOME/$reply"
else
  echo '{"type":"error","message":"HTTP 403 Forbidden"}'
  exit 1
fi
"#,
    )
    .unwrap();

    let failed = review(&repo, &[], 3);
    assert_eq!(failed["verdict"], "incomplete");
    assert_eq!(failed["coverage"]["shards_total"], 0);
    assert_eq!(failed["usage"]["interrupted_calls"], 2);

    // An auditor never sees the test hunks.
    let reply = |name: &str, text: &str| {
        let msg = serde_json::json!({"type":"result", "text":text, "tool_calls":0});
        fs::write(dir.join(name), format!("{msg}\n")).unwrap();
    };
    reply("audit", r#"{"bloat_candidates":[]}"#);
    assert_eq!(review(&repo, &[], 3)["usage"]["interrupted_calls"], 1);

    reply("advisory", "{}");
    assert_eq!(review(&repo, &[], 3)["verdict"], "incomplete");
    reply(
        "advisory",
        r#"{"doc_and_wording_findings":[],"perf_findings":[],"test_quality_findings":[]}"#,
    );
    assert_eq!(review(&repo, &[], 0)["verdict"], "clean");
    assert_eq!(review(&repo, &[], 0)["usage"]["stage_calls"], 0);
}

#[test]
fn invalid_advisory_reply_keeps_the_completed_audit() {
    let repo = fixture(20);
    fs::write(repo.path().join("bun"), r#"#!/bin/sh
IFS= read -r request
case "$request" in
  *ACTIVE\ STAGE:\ ADVISORY*) cat "$HOME/advisory"; exit;;
  *ACTIVE\ STAGE:\ AUDITOR*) text='{\"bloat_candidates\":[{\"file\":\"two.rs\",\"lines\":[1,1],\"source\":\"subtractive_auditor\",\"kind\":\"duplicate\",\"rationale\":\"unused copy\",\"estimated_loc_saved\":20}]}';;
  *) text='{\"candidates\":[]}';;
esac
printf '{"type":"result","text":"%s","tool_calls":0}\n' "$text"
"#).unwrap();
    let reply = |text: &str, exhausted: bool| {
        let msg = serde_json::json!({
            "type": "result", "text": text, "tool_calls": 0, "budget_exhausted": exhausted
        });
        fs::write(repo.path().join("advisory"), format!("{msg}\n")).unwrap();
    };
    reply("not JSON", false);
    let report = review(&repo, &[], 0);
    assert_eq!(report["bloat_candidates"][0]["file"], "two.rs");
    let rows = report["coverage"]["stage_diagnostics"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|d| d["stage"] == "advisory_critic" && d["status"] == "error")
    );

    // Keep successful peers, but ask again after invalid, partial or
    // exhausted output. The tolerant parser accepts a missing channel.
    reply(r#"{"perf_findings":[]}"#, false);
    assert_eq!(review(&repo, &[], 0)["usage"]["stage_calls"], 1);
    let complete = r#"{"doc_and_wording_findings":[{"file":"guide.md","lines":[1,1],"summary":"stale"}],"perf_findings":[],"test_quality_findings":[]}"#;
    for exhausted in [true, false] {
        reply(complete, exhausted);
        let retry = review(&repo, &[], 0);
        assert_eq!(retry["usage"]["stage_calls"], 1);
        assert_eq!(retry["bloat_candidates"], report["bloat_candidates"]);
    }
    let warm = review(&repo, &[], 0);
    assert_eq!(warm["usage"]["stage_calls"], 0);
    assert_eq!(warm["doc_and_wording_findings"][0]["summary"], "stale");
    assert_eq!(warm["bloat_candidates"], report["bloat_candidates"]);
    let stages = warm["coverage"]["stage_diagnostics"].as_array().unwrap();
    assert_eq!(
        stages
            .iter()
            .filter(|d| d["message"] == "reused from stage cache")
            .count(),
        3
    );

    assert_eq!(
        review(&repo, &["--max-critic-steps", "4"], 0)["usage"]["stage_calls"],
        1
    );
    assert_eq!(review(&repo, &["--no-cache"], 0)["usage"]["stage_calls"], 3);
    fs::write(repo.path().join("index.scip.json"), r#"{"documents":[]}"#).unwrap();
    let overlay = review(&repo, &["--scip", "index.scip.json"], 0);
    assert_eq!(overlay["coverage"]["stage_diagnostics"][0]["status"], "ok");
    assert_eq!(overlay["usage"]["stage_calls"], 3);
}

#[test]
fn interrupted_turns_keep_usage_without_guessing_cache_hits() {
    let repo = fixture(280);
    fs::write(repo.path().join("bun"), r#"#!/bin/sh
IFS= read -r request
case "$request" in
  *Shard\ Blocking\ Critic*)
    echo '{"type":"usage","usage":{"inputTokens":100,"inputTokensDetails":{"cachedTokens":50}}}'
    echo '{"type":"error","message":"interrupted"}'
    exit 1;;
  *Subtractive\ Auditor*)
    echo '{"type":"usage","usage":{"input_tokens":50}}';;
  *Advisory\ Critic*)
    echo '{"type":"usage","usage":{"input_tokens":25,"input_tokens_details":{"cached_tokens":0}}}';;
  *)
    echo '{"type":"usage","usage":{"input_tokens":10}}'
    echo '{"type":"usage","cumulative":true,"usage":{"input_tokens":80,"input_tokens_details":{"cached_tokens":30}}}';;
esac
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#).unwrap();
    let report = review(&repo, &[], 3);
    let usage = &report["usage"];
    assert_eq!(usage["interrupted_calls"], 2);
    assert_eq!(usage["input_tokens"], 355);
    assert_eq!(usage["cached_input_tokens"], 130);
    assert_eq!(usage["cache_unreported_input_tokens"], 50);
    let rows = report["coverage"]["stage_diagnostics"].as_array().unwrap();
    let stage = |name: &str| rows.iter().find(|d| d["stage"] == name).unwrap();
    assert_eq!(stage("shard_critic_0")["status"], "error");
    assert_eq!(stage("shard_critic_0")["cache_hit_pct"], 50.0);
    assert_eq!(stage("advisory_critic")["cache_hit_pct"], 0.0);
    assert!(
        stage("subtractive_auditor")
            .get("cached_input_tokens")
            .is_none()
    );
    assert!(stage("subtractive_auditor").get("cache_hit_pct").is_none());
}

#[test]
fn configured_commands_require_independent_opt_ins() {
    let repo = fixture(5);
    let dir = repo.path();
    let config = r#"
[[static_gates.checks]]
name = "suite"
command = 'touch "$HOME/ran-suite"'

[ui]
command = "false"
ready_url = "invalid"
"#;
    write_files(
        dir,
        &[(".kantei.toml", config), ("button.tsx", "export {}\n")],
    );
    run_git(dir, &["add", ".kantei.toml", "button.tsx"]);
    run_git(dir, &["commit", "-m", "configure checks"]);

    for args in [&[][..], &["--no-static-gates", "--skip-browser"]] {
        let report = review(&repo, args, 0);
        assert_eq!(report["static_gates"]["status"], "skipped");
        assert_eq!(report["ui_meta"]["status"], "skipped_by_flag");
        assert!(!dir.join("ran-suite").exists());
    }
    for pair in [
        ["--browser", "--skip-browser"],
        ["--static-gates", "--no-static-gates"],
    ] {
        assert_eq!(invoke(&repo, &pair).status.code(), Some(2));
    }
    let browser = invoke(&repo, &["--browser"]);
    assert!(!browser.status.success());
    assert!(String::from_utf8_lossy(&browser.stderr).contains("ready_url"));

    let gates = review(&repo, &["--static-gates", "--sandbox", "worktree"], 0);
    assert_eq!(gates["static_gates"]["status"], "passed");
    assert!(dir.join("ran-suite").exists());
}

#[test]
fn new_togi_findings_are_reported_without_blocking() {
    let repo = fixture(5);
    let dir = repo.path();
    let config =
        "[togi]\ndir = \"web\"\ncommand = \"mkdir -p dist\"\nbuild = \"dist\"\nsource = \"src\"\n";
    for (path, message) in [
        ("web/src/old.tsx", "old ui"),
        ("web/src/list.tsx", "new ui"),
    ] {
        write_files(dir, &[(".kantei.toml", config), (path, "export {}\n")]);
        run_git(dir, &["add", ".kantei.toml", "web"]);
        run_git(dir, &["commit", "-m", message]);
    }
    write_files(
        dir,
        &[(
            "togi",
            r#"#!/bin/sh
[ "$1" = --version ] && exit 0
[ -d dist ] || exit 2
[ -f src/list.tsx ] && new=',{"rule":"stray-divider","element":"li","message":"divider","source":"list.tsx:1","state":"list--one","width":390,"text":"","count":1}'
echo '{"coverage":{"rendered":4,"partial":[],"blank":[],"failed":[]},"findings":[
{"rule":"empty-box","element":"i","message":"empty","source":"old.tsx:1","state":"list--one","width":390,"text":"","count":1}'"$new"']}'
"#,
        )],
    );
    fs::set_permissions(dir.join("togi"), fs::Permissions::from_mode(0o755)).unwrap();

    let report = review(&repo, &["--static-gates"], 0);
    let findings = report["ui_findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["id"], "UI-001");
    assert_eq!(findings[0]["source"], "web/src/list.tsx:1");
    assert_eq!(report["ui_meta"]["togi"]["existing_findings"], 1);

    let skipped = review(&repo, &[], 0);
    assert_eq!(skipped["ui_meta"]["togi"]["status"], "skipped_by_flag");
    assert!(skipped["ui_findings"].as_array().unwrap().is_empty());
}
