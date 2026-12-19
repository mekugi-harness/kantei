use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

pub fn run(command: &str, root: &Path, args: &[&str], code: i32) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_kantei"))
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root.join(".git"))
        .env("CLAUDE_CODE_EXECUTABLE", root.join(".git/claude"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args([command, "--repo"])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    out
}

pub fn json(command: &str, root: &Path, args: &[&str], code: i32) -> Value {
    let out = run(command, root, &[args, &["--format", "json"]].concat(), code);
    assert!(out.stderr.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}
