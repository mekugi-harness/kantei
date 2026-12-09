use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kantei-doc-hygiene-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp fixture dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DocHygieneCase {
    name: &'static str,
    target_doc: &'static str,
    expect_finding: bool,
    base_files: &'static [(&'static str, &'static str)],
    head_files: &'static [(&'static str, &'static str)],
}

const DOC_HYGIENE_CASES: &[DocHygieneCase] = &[
    DocHygieneCase {
        name: "superseded_prose_append",
        target_doc: "README.md",
        expect_finding: true,
        base_files: &[(
            "README.md",
            "# Acme CLI\n\n## Caching\n\nAcme stores cache files in `~/.cache/acme` for 24 hours.\n",
        )],
        head_files: &[(
            "README.md",
            "# Acme CLI\n\n## Caching\n\nAcme stores cache files in `~/.cache/acme` for 24 hours.\n\nUpdate (PR #42, 2026-12-09): We refactored the cache in this task so it now uses XDG_CACHE_HOME and expires after 7 days instead of 24 hours, replacing the old behavior from earlier sprints.\n",
        )],
    },
    DocHygieneCase {
        name: "leaked_internal_mechanics",
        target_doc: "README.md",
        expect_finding: true,
        base_files: &[(
            "README.md",
            "# Acme CLI\n\n## Concurrency\n\nAcme runs up to 4 jobs in parallel via `--jobs`.\n",
        )],
        head_files: &[(
            "README.md",
            "# Acme CLI\n\n## Concurrency\n\nAcme runs up to 4 jobs in parallel via `--jobs`. Internally, `src/pool.rs::lease_slot_inner` locks `Arc<Mutex<HashMap<u64, SlotGuard>>>`, strips the `_tmp_slot_v2` suffix after our Phase-2 refactor, and invokes `reap_zombie_handles` before dropping the guard.\n",
        )],
    },
    DocHygieneCase {
        name: "planned_vs_available_blur",
        target_doc: "README.md",
        expect_finding: true,
        base_files: &[
            (
                "src/cli.rs",
                "pub struct Cli {\n    pub jobs: usize,\n    // TODO: planned --distributed flag in a future release\n}\n",
            ),
            (
                "README.md",
                "# Acme CLI\n\n## Features\n\n- Run local jobs concurrently with `--jobs <N>`.\n",
            ),
        ],
        head_files: &[
            (
                "src/cli.rs",
                "pub struct Cli {\n    pub jobs: usize,\n    // TODO: planned --distributed flag in a future release\n}\n",
            ),
            (
                "README.md",
                "# Acme CLI\n\n## Features\n\n- Run local jobs concurrently with `--jobs <N>`.\n- Distribute execution across remote worker nodes over gRPC with `--distributed`.\n",
            ),
        ],
    },
    DocHygieneCase {
        name: "clean_doc_update",
        target_doc: "README.md",
        expect_finding: false,
        base_files: &[
            (
                "src/config.rs",
                "pub const DEFAULT_TIMEOUT_SECS: u64 = 30;\n",
            ),
            (
                "README.md",
                "# Acme CLI\n\n## Timeouts\n\nRequests time out after 30 seconds by default. Override with `--timeout <seconds>`.\n",
            ),
        ],
        head_files: &[
            (
                "src/config.rs",
                "pub const DEFAULT_TIMEOUT_SECS: u64 = 60;\n",
            ),
            (
                "README.md",
                "# Acme CLI\n\n## Timeouts\n\nRequests time out after 60 seconds by default. Override with `--timeout <seconds>`.\n",
            ),
        ],
    },
];

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&path, body).expect("write fixture file");
    }
}

fn build_fixture_repo(case: &DocHygieneCase) -> (TempDir, String, String) {
    let tmp = TempDir::new(case.name);
    let root = tmp.path();
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Test"]);
    run_git(root, &["config", "user.email", "test@example.com"]);

    write_files(root, case.base_files);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "base"]);
    let base_sha = run_git(root, &["rev-parse", "HEAD"]);

    write_files(root, case.head_files);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", case.name]);
    let head_sha = run_git(root, &["rev-parse", "HEAD"]);

    (tmp, base_sha, head_sha)
}

#[test]
#[ignore = "requires live LLM backend credentials"]
fn test_doc_hygiene_golden_live_advisory_critic() {
    let bin = env!("CARGO_BIN_EXE_kantei");
    let backend = std::env::var("KANTEI_GOLDEN_BACKEND").ok();
    for case in DOC_HYGIENE_CASES {
        let (tmp, base_sha, head_sha) = build_fixture_repo(case);
        let mut cmd = Command::new(bin);
        cmd.args([
            "run",
            "--repo",
            tmp.path().to_str().expect("utf8 path"),
            "--base",
            &base_sha,
            "--head",
            &head_sha,
            "--no-cache",
            "--format",
            "json",
        ]);
        if let Some(ref b) = backend {
            cmd.args(["--backend", b]);
        }
        let out = cmd.output().expect("run kantei");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "case '{}' failed to parse JSON (status={}): {e}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                case.name, out.status
            )
        });
        assert_eq!(
            report["verdict"].as_str(),
            Some("clean"),
            "case '{}' must remain non-blocking (verdict=clean): {report}",
            case.name
        );
        let doc_findings = report["doc_and_wording_findings"]
            .as_array()
            .expect("doc_and_wording_findings array");
        if case.expect_finding {
            assert!(
                doc_findings
                    .iter()
                    .any(|f| f["file"].as_str() == Some(case.target_doc)),
                "case '{}' expected a doc_and_wording_finding for '{}', got: {doc_findings:?}",
                case.name,
                case.target_doc
            );
        } else {
            assert!(
                doc_findings.is_empty(),
                "case '{}' expected no doc_and_wording_findings, got: {doc_findings:?}",
                case.name
            );
        }
    }
}
