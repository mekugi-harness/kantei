#![cfg(unix)]

mod common;

use common::{TempRepo, run_git, write_files};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn fixture() -> TempRepo {
    let repo = TempRepo::new("review");
    let dir = repo.path();
    write_files(dir, &[(".kantei.toml", "[diff]\nmax_shard_bytes = 16384\n")]);
    run_git(dir, &["add", ".kantei.toml"]);
    run_git(dir, &["commit", "-m", "base"]);
    let body = (0..280).map(|i| format!("pub const EXPECTED_RESULT_{i}: u32 = {i};\n")).collect::<String>();
    write_files(dir, &[("one.rs", &body), ("two.rs", &body)]);
    run_git(dir, &["add", "one.rs", "two.rs"]);
    run_git(dir, &["commit", "-m", "head"]);

    // Capture the real sidecar envelope, without starting an inference backend.
    write_files(dir, &[("bun", r#"#!/bin/sh
IFS= read -r request
printf '%s\n' "$request" > "$HOME/request-$$"
printf '%s\n' '{"type":"result","text":"{\"candidates\":[],\"bloat_candidates\":[]}","tool_calls":0}'
"#)]);
    fs::set_permissions(dir.join("bun"), fs::Permissions::from_mode(0o755)).unwrap();
    repo
}

fn review(repo: &TempRepo, args: &[&str], exit: i32) -> Value {
    let dir = repo.path();
    let out = Command::new(env!("CARGO_BIN_EXE_kantei"))
        .current_dir(dir)
        .env_clear()
        .env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()))
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("OPENAI_API_KEY", "test")
        .args(["run", "--base", "HEAD^", "--head", "HEAD", "--no-approach",
               "--no-cache", "--format", "json", "--base-url", "http://127.0.0.1:1"])
        .args(args)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(exit), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn critic_turn_limits_reach_the_right_sidecars() {
    for (args, shard, cross) in [
        (vec![], 24, 36),
        (vec!["--max-critic-steps", "4", "--max-xbound-steps", "2"], 4, 2),
    ] {
        let repo = fixture();
        let report = review(&repo, &args, 0);
        assert_eq!(report["coverage"]["shards_completed"], 2);
        let mut critics = Vec::new();
        for entry in fs::read_dir(repo.path()).unwrap().flatten() {
            if !entry.file_name().to_string_lossy().starts_with("request-") {
                continue;
            }
            let req: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            let role = req["user_input"].as_str().unwrap();
            let expected = if role.contains("Cross-Boundary Blocking Critic") {
                cross
            } else if role.contains("Shard Blocking Critic") {
                shard
            } else {
                continue;
            };
            assert_eq!(req["max_steps"], expected);
            critics.push(expected);
        }
        assert_eq!(critics.len(), 3);
    }
}
