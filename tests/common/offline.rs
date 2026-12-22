use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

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

pub fn run_with_stdin(
    command: &str,
    root: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
    code: i32,
) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kantei"))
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_bytes);
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    out
}

pub fn json(command: &str, root: &Path, args: &[&str], code: i32) -> Value {
    let out = run(command, root, &[args, &["--format", "json"]].concat(), code);
    assert!(out.stderr.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[allow(dead_code)]
pub fn json_with_stdin(
    command: &str,
    root: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
    code: i32,
) -> Value {
    let out = run_with_stdin(
        command,
        root,
        &[args, &["--format", "json"]].concat(),
        stdin_bytes,
        code,
    );
    assert!(out.stderr.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}
