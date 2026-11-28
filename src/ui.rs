use crate::git::{self, ChangedFile};
use crate::types::{UiFinding, UiMeta};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const EMBEDDED_UI_PROBE: &str = include_str!("dist/ui_probe.mjs");
const UI_EXTENSIONS: &[&str] = &[".svelte", ".tsx", ".jsx", ".vue", ".css", ".scss", ".html"];

pub const PLAYWRIGHT_INSTALL_REMEDIATION: &str =
    "npx playwright install chromium && npx playwright install-deps chromium";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewport {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ViewportSpec {
    Shorthand(String),
    Table {
        name: Option<String>,
        width: u32,
        height: u32,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct KanteiToml {
    ui: Option<RawUiConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawUiConfig {
    command: String,
    ready_url: String,
    #[serde(default = "default_ready_timeout_secs")]
    ready_timeout_secs: u64,
    #[serde(default = "default_routes")]
    routes: Vec<String>,
    #[serde(default)]
    viewports: Option<Vec<ViewportSpec>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    pub command: String,
    pub ready_url: String,
    pub ready_timeout_secs: u64,
    pub routes: Vec<String>,
    pub viewports: Vec<Viewport>,
}

fn default_ready_timeout_secs() -> u64 {
    30
}

fn default_routes() -> Vec<String> {
    vec!["/".to_string()]
}

pub fn default_viewports() -> Vec<Viewport> {
    vec![
        Viewport {
            name: "desktop".to_string(),
            width: 1440,
            height: 900,
        },
        Viewport {
            name: "mobile".to_string(),
            width: 390,
            height: 844,
        },
    ]
}

pub fn parse_kantei_toml(raw: &str) -> Result<Option<UiConfig>> {
    let parsed: KanteiToml = toml::from_str(raw).context("parse .kantei.toml")?;
    let Some(ui) = parsed.ui else {
        return Ok(None);
    };
    if ui.command.trim().is_empty() {
        bail!("[ui].command in .kantei.toml must not be empty");
    }
    let ready_url = ui.ready_url.trim().to_string();
    if !ready_url.starts_with("http://") && !ready_url.starts_with("https://") {
        bail!("[ui].ready_url in .kantei.toml must start with http:// or https://");
    }
    let routes = if ui.routes.is_empty() {
        default_routes()
    } else {
        ui.routes
    };
    let viewports = match ui.viewports {
        None => default_viewports(),
        Some(specs) if specs.is_empty() => default_viewports(),
        Some(specs) => {
            let mut out = Vec::with_capacity(specs.len());
            for (idx, spec) in specs.into_iter().enumerate() {
                match spec {
                    ViewportSpec::Shorthand(s) => {
                        let (w, h) = parse_viewport_shorthand(&s)?;
                        let name = match (w, h) {
                            (1440, 900) => "desktop".to_string(),
                            (390, 844) => "mobile".to_string(),
                            _ => format!("viewport-{}", idx + 1),
                        };
                        out.push(Viewport {
                            name,
                            width: w,
                            height: h,
                        });
                    }
                    ViewportSpec::Table {
                        name,
                        width,
                        height,
                    } => {
                        if width == 0 || height == 0 {
                            bail!("[ui].viewports dimensions must be > 0");
                        }
                        out.push(Viewport {
                            name: name.unwrap_or_else(|| format!("{width}x{height}")),
                            width,
                            height,
                        });
                    }
                }
            }
            out
        }
    };
    Ok(Some(UiConfig {
        command: ui.command.trim().to_string(),
        ready_url,
        ready_timeout_secs: ui.ready_timeout_secs.max(1),
        routes,
        viewports,
    }))
}

fn parse_viewport_shorthand(s: &str) -> Result<(u32, u32)> {
    let lower = s.trim().to_ascii_lowercase();
    let Some((w_str, h_str)) = lower.split_once('x') else {
        bail!("invalid viewport '{s}'; expected WIDTHxHEIGHT (e.g. 1440x900)");
    };
    let w: u32 = w_str
        .trim()
        .parse()
        .with_context(|| format!("invalid viewport width in '{s}'"))?;
    let h: u32 = h_str
        .trim()
        .parse()
        .with_context(|| format!("invalid viewport height in '{s}'"))?;
    if w == 0 || h == 0 {
        bail!("viewport dimensions must be > 0 in '{s}'");
    }
    Ok((w, h))
}

pub fn load_ui_config(repo: &Path, head_sha: &str) -> Result<Option<UiConfig>> {
    if let Ok(raw) = git::git_stdout(repo, &["show", &format!("{head_sha}:.kantei.toml")]) {
        return parse_kantei_toml(&raw);
    }
    // Only fall back to working-tree .kantei.toml when reviewing the checked-out HEAD commit
    let head_is_checked_out = git::rev_parse(repo, "HEAD")
        .map(|h| h == head_sha)
        .unwrap_or(false);
    if head_is_checked_out {
        let disk_path = repo.join(".kantei.toml");
        if disk_path.exists() {
            let raw = std::fs::read_to_string(&disk_path)
                .with_context(|| format!("read {}", disk_path.display()))?;
            return parse_kantei_toml(&raw);
        }
    }
    Ok(None)
}

pub fn is_ui_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    UI_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

pub fn has_prod_ui_changes(files: &[ChangedFile]) -> bool {
    files.iter().any(|f| !f.is_test && is_ui_file(&f.path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiRequirement {
    SkippedNoUiChanges,
    SkippedNotConfigured,
    SkippedByFlag,
    Required(UiConfig),
}

pub fn evaluate_ui_requirement(
    files: &[ChangedFile],
    ui_config: Option<UiConfig>,
    skip_browser: bool,
) -> UiRequirement {
    if !has_prod_ui_changes(files) {
        return UiRequirement::SkippedNoUiChanges;
    }
    let Some(cfg) = ui_config else {
        return UiRequirement::SkippedNotConfigured;
    };
    if skip_browser {
        return UiRequirement::SkippedByFlag;
    }
    UiRequirement::Required(cfg)
}

impl UiRequirement {
    pub fn skipped_meta(&self) -> UiMeta {
        let status = match self {
            UiRequirement::SkippedNoUiChanges => "skipped_no_ui_changes",
            UiRequirement::SkippedNotConfigured => "skipped_not_configured",
            UiRequirement::SkippedByFlag => "skipped_by_flag",
            UiRequirement::Required(_) => "ran",
        };
        UiMeta {
            status: status.to_string(),
            routes_checked: 0,
            viewports_checked: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowserCheckItem {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    pub remediation: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BrowserPreflight {
    pub checks: Vec<BrowserCheckItem>,
    pub playwright_path: Option<String>,
    pub chromium_path: Option<String>,
}

impl BrowserPreflight {
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|c| c.passed)
    }

    pub fn format_stage0_error(&self) -> String {
        let mut lines = vec![
            "Stage-0 browser preflight failed (UI changes detected and [ui] configured in .kantei.toml; aborted before spending LLM tokens):".to_string(),
        ];
        let mut remediations = Vec::new();
        for c in &self.checks {
            if !c.passed {
                lines.push(format!("  - {}: {}", c.name, c.detail));
                if let Some(rem) = &c.remediation
                    && !remediations.contains(rem)
                {
                    remediations.push(rem.clone());
                }
            }
        }
        if !remediations.is_empty() {
            lines.push(format!("Remediation: {}", remediations.join(" && ")));
        }
        lines.push(
            "Hint: pass --skip-browser to skip headless-browser UI checks and run code review only."
                .to_string(),
        );
        lines.join("\n")
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct ProbeCacheEntry {
    chromium_path: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    ldd_hash: String,
    ok: bool,
}

#[derive(Deserialize)]
struct ResolveOutput {
    ok: bool,
    playwright_path: Option<String>,
    chromium_path: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct LaunchProbeOutput {
    ok: bool,
    elapsed_ms: Option<u64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct RawAuditFinding {
    kind: String,
    severity: String,
    route: String,
    viewport: String,
    summary: String,
    selector: Option<String>,
    details: Option<String>,
}

#[derive(Deserialize)]
struct AuditOutput {
    ok: bool,
    #[serde(default)]
    findings: Vec<RawAuditFinding>,
    error: Option<String>,
}

struct TempProbeFile(PathBuf);
impl Drop for TempProbeFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_probe() -> Result<TempProbeFile> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "kantei-ui-probe-{}-{nanos}.mjs",
        std::process::id()
    ));
    std::fs::write(&path, EMBEDDED_UI_PROBE)
        .with_context(|| format!("write ui_probe bundle to {}", path.display()))?;
    Ok(TempProbeFile(path))
}

fn invoke_ui_probe(payload: &serde_json::Value) -> Result<String> {
    let probe_file = write_temp_probe()?;
    let mut child = Command::new("node")
        .arg(&probe_file.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn node ui_probe")?;
    if let Some(mut stdin) = child.stdin.take() {
        let body = serde_json::to_vec(payload)?;
        stdin.write_all(&body)?;
    }
    let out = child.wait_with_output().context("wait node ui_probe")?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if stdout.trim().is_empty() && !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("ui_probe failed ({}): {}", out.status, stderr.trim());
    }
    Ok(stdout)
}

fn default_probe_cache_path() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(xdg)
            .join("kantei")
            .join("browser-probe-cache.json");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("kantei")
            .join("browser-probe-cache.json");
    }
    std::env::temp_dir().join("kantei-browser-probe-cache.json")
}

fn fnv1a_64_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn normalize_ldd_output(stdout: &str) -> String {
    let mut lines: Vec<&str> = stdout
        .lines()
        .map(|l| {
            let trimmed = l.trim();
            match trimmed.rfind(" (0x") {
                Some(idx) => trimmed[..idx].trim_end(),
                None => trimmed,
            }
        })
        .filter(|l| !l.is_empty())
        .collect();
    lines.sort_unstable();
    lines.join("\n")
}

fn chromium_mtime(path: &Path) -> Option<(u64, u32)> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some((dur.as_secs(), dur.subsec_nanos()))
}

fn check_probe_cache(
    cache_path: &Path,
    chromium_path: &str,
    mtime: (u64, u32),
    ldd_hash: &str,
) -> bool {
    let Ok(raw) = std::fs::read_to_string(cache_path) else {
        return false;
    };
    let Ok(entry) = serde_json::from_str::<ProbeCacheEntry>(&raw) else {
        return false;
    };
    entry.ok
        && entry.chromium_path == chromium_path
        && entry.mtime_secs == mtime.0
        && entry.mtime_nanos == mtime.1
        && entry.ldd_hash == ldd_hash
}

fn write_probe_cache(
    cache_path: &Path,
    chromium_path: &str,
    mtime: (u64, u32),
    ldd_hash: &str,
) {
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let entry = ProbeCacheEntry {
        chromium_path: chromium_path.to_string(),
        mtime_secs: mtime.0,
        mtime_nanos: mtime.1,
        ldd_hash: ldd_hash.to_string(),
        ok: true,
    };
    if let Ok(json) = serde_json::to_string(&entry) {
        let tmp = cache_path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, cache_path);
        }
    }
}

fn check_ldd_shared_libs(chromium_path: &str) -> (bool, String, String, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        match Command::new("ldd").arg(chromium_path).output() {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                let combined = format!("{stdout}{stderr}");
                let missing: Vec<String> = combined
                    .lines()
                    .filter(|l| l.contains("not found"))
                    .map(|l| l.trim().to_string())
                    .collect();
                let hash = fnv1a_64_hex(&normalize_ldd_output(&stdout));
                if !missing.is_empty() {
                    (
                        false,
                        format!("missing shared libraries: {}", missing.join("; ")),
                        hash,
                        Some("npx playwright install-deps chromium".to_string()),
                    )
                } else if !out.status.success() {
                    (
                        false,
                        format!("ldd failed: {}", stderr.trim()),
                        hash,
                        Some("npx playwright install-deps chromium".to_string()),
                    )
                } else {
                    (
                        true,
                        "all Chromium shared libraries resolved (ldd clean)".to_string(),
                        hash,
                        None,
                    )
                }
            }
            Err(e) => (
                false,
                format!("failed to run ldd: {e}"),
                "ldd-err".to_string(),
                Some("npx playwright install-deps chromium".to_string()),
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = chromium_path;
        (
            true,
            "skipped (ldd check is Linux-only)".to_string(),
            "non-linux".to_string(),
            None,
        )
    }
}

pub fn preflight_browser(repo: &Path) -> BrowserPreflight {
    let mut checks = Vec::new();
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut extra_dirs = Vec::new();
    let manifest_node_modules = Path::new(env!("CARGO_MANIFEST_DIR")).join("node_modules");
    if manifest_node_modules.exists() {
        extra_dirs.push(manifest_node_modules.to_string_lossy().to_string());
    }

    let resolve_payload = serde_json::json!({
        "mode": "resolve",
        "repo_dir": repo_abs.to_string_lossy(),
        "extra_search_dirs": extra_dirs,
    });

    let resolved = match invoke_ui_probe(&resolve_payload)
        .and_then(|s| serde_json::from_str::<ResolveOutput>(&s).context("parse resolve JSON"))
    {
        Ok(r) if r.ok => r,
        Ok(r) => {
            let err = r
                .error
                .unwrap_or_else(|| "playwright-core not resolvable".to_string());
            checks.push(BrowserCheckItem {
                name: "playwright_core".to_string(),
                passed: false,
                detail: err,
                remediation: Some(format!(
                    "npm install -D playwright-core && {PLAYWRIGHT_INSTALL_REMEDIATION}"
                )),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_binary".to_string(),
                passed: false,
                detail: "skipped (playwright-core not found)".to_string(),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_libs".to_string(),
                passed: false,
                detail: "skipped (chromium binary unavailable)".to_string(),
                remediation: Some("npx playwright install-deps chromium".to_string()),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_launch".to_string(),
                passed: false,
                detail: "skipped (prerequisites failed)".to_string(),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
            return BrowserPreflight {
                checks,
                playwright_path: None,
                chromium_path: None,
            };
        }
        Err(e) => {
            checks.push(BrowserCheckItem {
                name: "playwright_core".to_string(),
                passed: false,
                detail: format!("failed to probe playwright-core: {e}"),
                remediation: Some(format!(
                    "npm install -D playwright-core && {PLAYWRIGHT_INSTALL_REMEDIATION}"
                )),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_binary".to_string(),
                passed: false,
                detail: "skipped (playwright-core probe failed)".to_string(),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_libs".to_string(),
                passed: false,
                detail: "skipped (chromium binary unavailable)".to_string(),
                remediation: Some("npx playwright install-deps chromium".to_string()),
            });
            checks.push(BrowserCheckItem {
                name: "chromium_launch".to_string(),
                passed: false,
                detail: "skipped (prerequisites failed)".to_string(),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
            return BrowserPreflight {
                checks,
                playwright_path: None,
                chromium_path: None,
            };
        }
    };

    let pw_path = resolved.playwright_path.unwrap_or_default();
    let chromium_path = resolved.chromium_path.unwrap_or_default();
    checks.push(BrowserCheckItem {
        name: "playwright_core".to_string(),
        passed: true,
        detail: pw_path.clone(),
        remediation: None,
    });

    if chromium_path.is_empty() || !Path::new(&chromium_path).exists() {
        checks.push(BrowserCheckItem {
            name: "chromium_binary".to_string(),
            passed: false,
            detail: format!("Chromium executable not found at '{chromium_path}'"),
            remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
        });
        checks.push(BrowserCheckItem {
            name: "chromium_libs".to_string(),
            passed: false,
            detail: "skipped (chromium binary missing)".to_string(),
            remediation: Some("npx playwright install-deps chromium".to_string()),
        });
        checks.push(BrowserCheckItem {
            name: "chromium_launch".to_string(),
            passed: false,
            detail: "skipped (chromium binary missing)".to_string(),
            remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
        });
        return BrowserPreflight {
            checks,
            playwright_path: Some(pw_path),
            chromium_path: None,
        };
    }

    checks.push(BrowserCheckItem {
        name: "chromium_binary".to_string(),
        passed: true,
        detail: chromium_path.clone(),
        remediation: None,
    });

    let (ldd_ok, ldd_detail, ldd_hash, ldd_rem) = check_ldd_shared_libs(&chromium_path);
    checks.push(BrowserCheckItem {
        name: "chromium_libs".to_string(),
        passed: ldd_ok,
        detail: ldd_detail,
        remediation: ldd_rem,
    });

    if !ldd_ok {
        checks.push(BrowserCheckItem {
            name: "chromium_launch".to_string(),
            passed: false,
            detail: "skipped (missing shared libraries detected by ldd)".to_string(),
            remediation: Some("npx playwright install-deps chromium".to_string()),
        });
        return BrowserPreflight {
            checks,
            playwright_path: Some(pw_path),
            chromium_path: Some(chromium_path),
        };
    }

    let cache_path = default_probe_cache_path();
    let mtime = chromium_mtime(Path::new(&chromium_path));
    if let Some(mt) = mtime
        && check_probe_cache(&cache_path, &chromium_path, mt, &ldd_hash)
    {
        checks.push(BrowserCheckItem {
            name: "chromium_launch".to_string(),
            passed: true,
            detail: "about:blank probe passed (cached)".to_string(),
            remediation: None,
        });
        return BrowserPreflight {
            checks,
            playwright_path: Some(pw_path),
            chromium_path: Some(chromium_path),
        };
    }

    let launch_payload = serde_json::json!({
        "mode": "launch_probe",
        "playwright_path": pw_path,
        "chromium_path": chromium_path,
        "timeout_ms": 5000,
    });
    match invoke_ui_probe(&launch_payload)
        .and_then(|s| serde_json::from_str::<LaunchProbeOutput>(&s).context("parse launch JSON"))
    {
        Ok(res) if res.ok => {
            if let Some(mt) = mtime {
                write_probe_cache(&cache_path, &chromium_path, mt, &ldd_hash);
            }
            checks.push(BrowserCheckItem {
                name: "chromium_launch".to_string(),
                passed: true,
                detail: format!(
                    "about:blank headless launch succeeded ({}ms)",
                    res.elapsed_ms.unwrap_or(0)
                ),
                remediation: None,
            });
        }
        Ok(res) => {
            checks.push(BrowserCheckItem {
                name: "chromium_launch".to_string(),
                passed: false,
                detail: res
                    .error
                    .unwrap_or_else(|| "headless Chromium launch failed".to_string()),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
        }
        Err(e) => {
            checks.push(BrowserCheckItem {
                name: "chromium_launch".to_string(),
                passed: false,
                detail: format!("launch probe error: {e}"),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            });
        }
    }

    BrowserPreflight {
        checks,
        playwright_path: Some(pw_path),
        chromium_path: Some(chromium_path),
    }
}

struct UiWorktreeGuard {
    repo: PathBuf,
    path: PathBuf,
    symlinked_node_modules: bool,
}

impl Drop for UiWorktreeGuard {
    fn drop(&mut self) {
        if self.symlinked_node_modules {
            let _ = std::fs::remove_file(self.path.join("node_modules"));
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

struct ProcessGroupGuard {
    child: Child,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let pid = self.child.id();
        #[cfg(unix)]
        {
            let pgid = format!("-{pid}");
            let _ = Command::new("kill").args(["-TERM", "--", &pgid]).output();
            std::thread::sleep(Duration::from_millis(150));
            let _ = Command::new("kill").args(["-KILL", "--", &pgid]).output();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn create_ui_worktree(repo: &Path, head_sha: &str) -> Result<UiWorktreeGuard> {
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let wt_root = repo_abs.join(".worktrees");
    std::fs::create_dir_all(&wt_root)
        .with_context(|| format!("create {}", wt_root.display()))?;
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let wt_path = wt_root.join(format!("kantei-ui-{}-{run_id}", std::process::id()));
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo_abs)
        .args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--detach"])
        .arg(&wt_path)
        .arg(head_sha)
        .output()
        .context("spawn git worktree add for UI probe")?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut symlinked_node_modules = false;
    #[cfg(unix)]
    {
        let src_nm = repo_abs.join("node_modules");
        let dst_nm = wt_path.join("node_modules");
        if src_nm.exists() && !dst_nm.exists()
            && std::os::unix::fs::symlink(&src_nm, &dst_nm).is_ok()
        {
            symlinked_node_modules = true;
        }
    }

    Ok(UiWorktreeGuard {
        repo: repo_abs,
        path: wt_path,
        symlinked_node_modules,
    })
}

fn spawn_preview_server(worktree: &Path, command: &str) -> Result<ProcessGroupGuard> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command])
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd
        .spawn()
        .with_context(|| format!("spawn preview server '{command}'"))?;
    Ok(ProcessGroupGuard { child })
}

fn http_status_ok(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("http://") {
        let (host_port, path) = match rest.split_once('/') {
            Some((hp, p)) => (hp, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let addr = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let Ok(mut addrs) = addr.to_socket_addrs() else {
            return false;
        };
        let Some(sock) = addrs.next() else {
            return false;
        };
        let Ok(mut stream) = TcpStream::connect_timeout(&sock, Duration::from_secs(1)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_err() {
            return false;
        }
        let mut buf = [0u8; 64];
        let Ok(n) = stream.read(&mut buf) else {
            return false;
        };
        let head = String::from_utf8_lossy(&buf[..n]);
        return head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200");
    }
    Command::new("node")
        .args([
            "-e",
            "fetch(process.argv[1],{signal:AbortSignal.timeout(1500)}).then(r=>process.exit(r.status===200?0:1)).catch(()=>process.exit(1))",
            url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn wait_for_ready(guard: &mut ProcessGroupGuard, ready_url: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = guard.child.try_wait() {
            let mut stderr_buf = String::new();
            if let Some(mut err) = guard.child.stderr.take() {
                let _ = err.read_to_string(&mut stderr_buf);
            }
            bail!(
                "preview server exited prematurely ({status}) before {ready_url} became ready: {}",
                stderr_buf.trim()
            );
        }
        if http_status_ok(ready_url) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!(
        "timed out after {}s waiting for {ready_url} to return HTTP 200",
        timeout.as_secs()
    );
}

pub fn run_ui_audit(
    repo: &Path,
    head_sha: &str,
    cfg: &UiConfig,
    playwright_path: &str,
    chromium_path: Option<&str>,
    audit_timeout: Duration,
) -> Result<(Vec<UiFinding>, UiMeta)> {
    if http_status_ok(&cfg.ready_url) {
        bail!(
            "{} is already returning HTTP 200 before preview server launch; stop the existing server or use a dedicated port in .kantei.toml",
            cfg.ready_url
        );
    }
    let stage_deadline = Instant::now() + audit_timeout;
    let wt_guard = create_ui_worktree(repo, head_sha)?;
    let mut server_guard = spawn_preview_server(&wt_guard.path, &cfg.command)?;
    let ready_budget = Duration::from_secs(cfg.ready_timeout_secs)
        .min(stage_deadline.saturating_duration_since(Instant::now()));
    wait_for_ready(
        &mut server_guard,
        &cfg.ready_url,
        ready_budget,
    )?;

    let probe_budget = stage_deadline.saturating_duration_since(Instant::now());
    if probe_budget < Duration::from_secs(2) {
        bail!("Stage-0 UI audit budget exhausted while waiting for preview server readiness");
    }

    let payload = serde_json::json!({
        "mode": "audit",
        "playwright_path": playwright_path,
        "chromium_path": chromium_path,
        "ready_url": cfg.ready_url,
        "routes": cfg.routes,
        "viewports": cfg.viewports,
        "timeout_ms": probe_budget.as_millis().min(120_000) as u64,
    });
    let raw = invoke_ui_probe(&payload)?;
    let parsed: AuditOutput = serde_json::from_str(&raw).context("parse ui_probe audit JSON")?;
    if !parsed.ok {
        bail!(
            "Playwright UI audit failed: {}",
            parsed.error.unwrap_or_else(|| "unknown error".to_string())
        );
    }

    let findings = parsed
        .findings
        .into_iter()
        .enumerate()
        .map(|(i, f)| UiFinding {
            id: format!("UI-{:03}", i + 1),
            kind: f.kind,
            severity: f.severity,
            route: f.route,
            viewport: f.viewport,
            summary: f.summary,
            selector: f.selector,
            details: f.details,
        })
        .collect();

    let meta = UiMeta {
        status: "ran".to_string(),
        routes_checked: cfg.routes.len(),
        viewports_checked: cfg.viewports.len(),
    };
    Ok((findings, meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_file(path: &str, is_test: bool) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            status: "M".to_string(),
            is_test,
            added: 10,
            deleted: 2,
        }
    }

    #[test]
    fn test_ui_file_detection() {
        for p in [
            "src/App.svelte",
            "web/Button.tsx",
            "web/Card.jsx",
            "web/Modal.vue",
            "styles/main.css",
            "styles/theme.scss",
            "public/index.html",
            "WEB/HERO.TSX",
        ] {
            assert!(is_ui_file(p), "expected {p} to be a UI file");
        }
        for p in [
            "src/main.rs",
            "runtime/main.ts",
            "Cargo.toml",
            "README.md",
            "server/handler.go",
        ] {
            assert!(!is_ui_file(p), "expected {p} NOT to be a UI file");
        }
        assert!(!has_prod_ui_changes(&[mk_file("web/Button.test.tsx", true)]));
        assert!(has_prod_ui_changes(&[mk_file("web/Button.tsx", false)]));
    }

    #[test]
    fn test_parse_kantei_toml_defaults_and_custom() {
        let minimal = r#"
[ui]
command = "npm run preview -- --port 4173"
ready_url = "http://127.0.0.1:4173"
"#;
        let cfg = parse_kantei_toml(minimal).unwrap().expect("expected [ui]");
        assert_eq!(cfg.command, "npm run preview -- --port 4173");
        assert_eq!(cfg.ready_url, "http://127.0.0.1:4173");
        assert_eq!(cfg.ready_timeout_secs, 30);
        assert_eq!(cfg.routes, vec!["/"]);
        assert_eq!(cfg.viewports.len(), 2);
        assert_eq!(cfg.viewports[0].width, 1440);
        assert_eq!(cfg.viewports[0].height, 900);
        assert_eq!(cfg.viewports[1].width, 390);
        assert_eq!(cfg.viewports[1].height, 844);

        let custom = r#"
[ui]
command = "vite preview"
ready_url = "http://localhost:4173"
ready_timeout_secs = 45
routes = ["/", "/settings"]
viewports = ["1280x720", { name = "iphone", width = 375, height = 812 }]
"#;
        let cfg2 = parse_kantei_toml(custom).unwrap().expect("expected [ui]");
        assert_eq!(cfg2.ready_timeout_secs, 45);
        assert_eq!(cfg2.routes, vec!["/", "/settings"]);
        assert_eq!(cfg2.viewports[0].width, 1280);
        assert_eq!(cfg2.viewports[1].name, "iphone");
        assert_eq!(cfg2.viewports[1].width, 375);

        assert!(parse_kantei_toml("").unwrap().is_none());
        assert!(parse_kantei_toml("[ui]\ncommand = \"x\"\nready_url = \"ftp://bad\"").is_err());
    }

    #[test]
    fn test_stage0_fail_fast_vs_skip_browser() {
        let ui_cfg = parse_kantei_toml(
            "[ui]\ncommand = \"npm run preview\"\nready_url = \"http://127.0.0.1:4173\"\n",
        )
        .unwrap()
        .unwrap();

        let rust_only = vec![mk_file("src/main.rs", false)];
        let ui_files = vec![mk_file("src/App.svelte", false)];

        assert_eq!(
            evaluate_ui_requirement(&rust_only, Some(ui_cfg.clone()), false),
            UiRequirement::SkippedNoUiChanges
        );
        assert_eq!(
            evaluate_ui_requirement(&ui_files, None, false),
            UiRequirement::SkippedNotConfigured
        );
        assert_eq!(
            evaluate_ui_requirement(&ui_files, Some(ui_cfg.clone()), true),
            UiRequirement::SkippedByFlag
        );
        assert_eq!(
            evaluate_ui_requirement(&ui_files, Some(ui_cfg.clone()), false),
            UiRequirement::Required(ui_cfg)
        );

        let failed = BrowserPreflight {
            checks: vec![BrowserCheckItem {
                name: "chromium_binary".to_string(),
                passed: false,
                detail: "missing".to_string(),
                remediation: Some(PLAYWRIGHT_INSTALL_REMEDIATION.to_string()),
            }],
            playwright_path: None,
            chromium_path: None,
        };
        assert!(!failed.all_ok());
        let msg = failed.format_stage0_error();
        assert!(msg.contains(PLAYWRIGHT_INSTALL_REMEDIATION));
        assert!(msg.contains("--skip-browser"));
    }

    #[test]
    fn test_probe_cache_hit_and_invalidation() {
        let tmp = std::env::temp_dir().join(format!(
            "kantei-test-probe-cache-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        write_probe_cache(&tmp, "/bin/chrome", (1700000000, 123), "deadbeef");
        assert!(check_probe_cache(&tmp, "/bin/chrome", (1700000000, 123), "deadbeef"));
        assert!(!check_probe_cache(&tmp, "/bin/chrome", (1700000001, 123), "deadbeef"));
        assert!(!check_probe_cache(&tmp, "/bin/chrome", (1700000000, 123), "cafebabe"));
        let _ = std::fs::remove_file(&tmp);
    }
}
