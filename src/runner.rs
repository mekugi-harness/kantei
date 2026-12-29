use crate::auth::{ResolvedAuth, ServiceTier};
use crate::git;
use crate::kagami::{BlastQuery, KagamiIndex};
use crate::types::{StageDiagnostic, UsageSummary};
use anyhow::{Context, Result, bail};
use kagami::graph::blast::Direction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

const EMBEDDED_RUNTIME: &str = include_str!("dist/runtime.mjs");

#[derive(Debug, Clone)]
pub struct StageConfig {
    pub stage: String,
    pub auth: ResolvedAuth,
    pub model: String,
    pub service_tier: ServiceTier,
    pub thinking_effort: String,
    pub max_steps: usize,
    pub timeout_ms: u64,
    pub initial_turn_state: Option<String>,
    pub prefix_ready: Option<tokio::sync::watch::Sender<Option<String>>>,
}

// The report owns these counters, not the stage futures. A deadline can
// cancel a whole group (including approach B) before it returns a result.
#[derive(Debug, Default)]
pub struct UsageLedger(std::sync::Mutex<Vec<(String, UsageSummary)>>);

impl UsageLedger {
    fn start(&self, stage: &str) -> usize {
        let mut calls = self.0.lock().unwrap();
        let index = calls.len();
        calls.push((
            stage.to_owned(),
            UsageSummary {
                stage_calls: 1,
                interrupted_calls: 1,
                ..Default::default()
            },
        ));
        index
    }

    pub fn summarize(&self, diagnostics: &mut [StageDiagnostic]) -> UsageSummary {
        let mut stages = BTreeMap::<&str, UsageSummary>::new();
        let mut total = UsageSummary::default();
        let calls = self.0.lock().unwrap();
        for (stage, usage) in calls.iter() {
            total.merge(usage);
            stages.entry(stage).or_default().merge(usage);
        }
        for diag in diagnostics {
            if let Some(usage) = stages.get(diag.stage.as_str())
                && usage.total_tokens > 0
            {
                *diag = StageDiagnostic::with_usage(
                    std::mem::take(&mut diag.stage),
                    std::mem::take(&mut diag.status),
                    std::mem::take(&mut diag.message),
                    usage,
                );
            }
        }
        total
    }
}

#[derive(Debug)]
pub struct RepoReadContext {
    pub usage: UsageLedger,
    pub repo: PathBuf,
    pub base_sha: String,
    pub head_sha: String,
    pub kagami: KagamiIndex,
    pub diffs: git::PinnedDiff,
    runtime: tokio::sync::OnceCell<TempRuntimeFile>,
    tool_slots: Arc<tokio::sync::Semaphore>,
}

impl RepoReadContext {
    pub fn new(
        repo: PathBuf,
        base_sha: String,
        head_sha: String,
        kagami: KagamiIndex,
        diffs: git::PinnedDiff,
    ) -> Self {
        Self {
            repo,
            base_sha,
            head_sha,
            kagami,
            diffs,
            usage: UsageLedger::default(),
            runtime: tokio::sync::OnceCell::new(),
            // All stages share the same allowance, including Promise.all batches.
            tool_slots: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, |n| n.get().min(4)),
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StageOutput {
    pub text: String,
    pub budget_exhausted: bool,
    pub turn_state: Option<String>,
}

#[derive(Serialize)]
struct RuntimeProviderConfig {
    backend: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_executable: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    provider_env: BTreeMap<String, String>,
    model: String,
    service_tier: String,
    thinking_effort: String,
    timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    initial_turn_state: Option<String>,
}

#[derive(Serialize)]
struct RuntimeToolDef {
    name: &'static str,
}

#[derive(Serialize)]
struct StartPayload {
    config: RuntimeProviderConfig,
    instructions: String,
    user_input: String,
    tools: Vec<RuntimeToolDef>,
    allow_tool_calls: bool,
    cache_key: String,
    max_steps: usize,
    final_prompt: String,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum RuntimeEvent {
    #[serde(rename = "tool")]
    Tool { id: u64, name: String, args: Value },
    #[serde(rename = "cancel-tool")]
    CancelTool { id: u64 },
    #[serde(rename = "prefix_ready")]
    PrefixReady { turn_state: Option<String> },
    #[serde(rename = "usage")]
    Usage {
        usage: Value,
        #[serde(default)]
        cumulative: bool,
    },
    #[serde(rename = "result")]
    Result {
        text: String,
        tool_calls: usize,
        #[serde(default)]
        budget_exhausted: bool,
        #[serde(default)]
        turn_state: Option<String>,
    },
    #[serde(rename = "error")]
    Error { message: String },
    #[serde(other)]
    Other,
}

#[derive(Debug)]
struct TempRuntimeFile(PathBuf);
impl Drop for TempRuntimeFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn resolve_abs_temp_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir();
    if dir.is_absolute() {
        return Ok(dir);
    }
    Ok(std::env::current_dir()
        .context("resolve current directory for temp dir")?
        .join(dir))
}

fn write_temp_runtime(temp_dir: &Path) -> Result<TempRuntimeFile> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = temp_dir.join(format!("kantei-runtime-{}-{nanos}.mjs", std::process::id()));
    std::fs::write(&path, EMBEDDED_RUNTIME)
        .with_context(|| format!("write runtime bundle to {}", path.display()))?;
    Ok(TempRuntimeFile(path))
}

struct SidecarGuard {
    child: tokio::process::Child,
    pid: Option<u32>,
    cleaned: bool,
}

impl SidecarGuard {
    fn new(child: tokio::process::Child) -> Self {
        let pid = child.id();
        Self {
            child,
            pid,
            cleaned: false,
        }
    }

    async fn terminate(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let pgid = format!("-{pid}");
            let _ = std::process::Command::new("kill")
                .args(["-TERM", "--", &pgid])
                .output();
            let exited = tokio::time::timeout(Duration::from_millis(200), self.child.wait()).await;
            if !matches!(exited, Ok(Ok(_))) {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &pgid])
                    .output();
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
            }
            return;
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

impl Drop for SidecarGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let pgid = format!("-{pid}");
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &pgid])
                .output();
        }
        let _ = self.child.start_kill();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProfile {
    FullReadOnly,
    ApproachStageA,
}

fn tool_defs_for_profile(profile: ToolProfile) -> Vec<RuntimeToolDef> {
    [
        "read_file",
        "rg",
        "kagami_blast_radius",
        "git_diff",
        "list_files",
    ]
    .into_iter()
    .filter(|name| profile == ToolProfile::FullReadOnly || *name != "git_diff")
    .map(|name| RuntimeToolDef { name })
    .collect()
}

fn build_runtime_provider_config(cfg: &StageConfig) -> RuntimeProviderConfig {
    match &cfg.auth {
        ResolvedAuth::Openai {
            api_key,
            auth_account_id,
            base_url,
        } => RuntimeProviderConfig {
            backend: "openai",
            api_key: Some(api_key.clone()),
            auth_token: None,
            auth_account_id: Some(auth_account_id.clone()),
            base_url: Some(base_url.clone()),
            claude_executable: None,
            provider_env: BTreeMap::new(),
            model: cfg.model.clone(),
            service_tier: cfg.service_tier.as_openai_api_str().to_string(),
            thinking_effort: cfg.thinking_effort.clone(),
            timeout_ms: cfg.timeout_ms,
            initial_turn_state: cfg.initial_turn_state.clone(),
        },
        ResolvedAuth::Claude {
            claude_executable,
            api_key,
            auth_token,
            base_url,
            provider_env,
            ..
        } => RuntimeProviderConfig {
            backend: "claude",
            api_key: api_key.clone(),
            auth_token: auth_token.clone(),
            auth_account_id: None,
            base_url: base_url.clone(),
            claude_executable: Some(claude_executable.to_string_lossy().to_string()),
            provider_env: provider_env.clone(),
            model: cfg.model.clone(),
            service_tier: cfg.service_tier.as_cli_str().to_string(),
            thinking_effort: cfg.thinking_effort.clone(),
            timeout_ms: cfg.timeout_ms,
            initial_turn_state: None,
        },
    }
}

/// Leave enough time for a useful attempt, including when all slots are busy.
pub async fn acquire_stage_slot(
    slots: &Arc<tokio::sync::Semaphore>,
    deadline: Instant,
    minimum: Duration,
) -> Result<Option<(tokio::sync::OwnedSemaphorePermit, u64)>> {
    let Some(latest_start) = deadline.checked_sub(minimum) else {
        return Ok(None);
    };
    let Ok(acquired) =
        tokio::time::timeout_at(latest_start.into(), Arc::clone(slots).acquire_owned()).await
    else {
        return Ok(None);
    };
    let permit = acquired.context("llm semaphore closed")?;
    // A ready permit can win the timeout even after the cutoff.
    let remaining = deadline.saturating_duration_since(Instant::now());
    Ok((remaining >= minimum).then_some((permit, remaining.as_millis() as u64)))
}

pub async fn run_stage(
    cfg: &StageConfig,
    ctx: Arc<RepoReadContext>,
    instructions: String,
    user_input: String,
    enable_code_mode: bool,
    profile: ToolProfile,
    cache_key: String,
) -> Result<StageOutput> {
    let temp_dir = resolve_abs_temp_dir()?;
    // Concurrent sidecars read the same immutable bundle. The review owns
    // its cleanup even if an individual stage is cancelled.
    let runtime_file = ctx
        .runtime
        .get_or_try_init(|| async {
            let dir = temp_dir.clone();
            tokio::task::spawn_blocking(move || write_temp_runtime(&dir)).await?
        })
        .await?;
    let mut cmd = Command::new("bun");
    cmd.arg("--no-env-file")
        .arg(&runtime_file.0)
        .current_dir(&temp_dir)
        .env("TMPDIR", &temp_dir)
        // The start payload carries the resolved Claude credential. An
        // inherited second credential can override it at the SDK boundary.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .context("spawn bun runtime (requires Bun >= 1.2.0)")?;
    let mut stdin = child.stdin.take().context("take child stdin")?;
    let stdout = child.stdout.take().context("take child stdout")?;
    let stderr = child.stderr.take().context("take child stderr")?;
    let mut guard = SidecarGuard::new(child);

    // Keep tool schema consistent per profile so (instructions + tools) prefix stays cache-identical across stages
    let start = StartPayload {
        config: build_runtime_provider_config(cfg),
        instructions, user_input, tools: tool_defs_for_profile(profile),
        allow_tool_calls: enable_code_mode, cache_key, max_steps: cfg.max_steps,
        final_prompt: "Turn budget reached. Emit your final strict JSON output now using only the evidence already gathered.".to_string(),
    };
    let start_line = serde_json::to_string(&start)? + "\n";
    stdin.write_all(start_line.as_bytes()).await?;
    stdin.flush().await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if stdin.write_all(msg.as_bytes()).await.is_err() {
                break;
            }
            if stdin.flush().await.is_err() {
                break;
            }
        }
    });
    let mut reader = BufReader::new(stdout).lines();
    let call = ctx.usage.start(&cfg.stage);
    let mut final_text: Option<String> = None;
    let mut budget_exhausted = false;
    let mut turn_state: Option<String> = None;
    let mut prefix_ready = cfg.prefix_ready.as_ref();
    let timeout = Duration::from_millis(cfg.timeout_ms.max(1_000));
    let loop_res = tokio::time::timeout(timeout, async {
        // Dropping the set also aborts work on result, timeout or stage cancellation.
        let mut tools = tokio::task::JoinSet::<(u64, Result<Value, String>)>::new();
        let mut pending = HashMap::new();
        loop {
            let line = tokio::select! {
                line = reader.next_line() => match line? {
                    Some(line) => line,
                    None => break,
                },
                Some(done) = tools.join_next(), if !tools.is_empty() => {
                    let (id, res) = match done {
                        Err(err) if err.is_cancelled() => continue,
                        other => other?,
                    };
                    if pending.remove(&id).is_some() {
                        let reply = match res {
                            Ok(val) => json!({ "id": id, "result": val }),
                            Err(err) => json!({ "id": id, "error": err }),
                        };
                        tx.send(serde_json::to_string(&reply)? + "\n")?;
                    }
                    continue;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<RuntimeEvent>(&line) else {
                continue;
            };
            match event {
                RuntimeEvent::Tool { id, name, args } => {
                    ctx.usage.0.lock().unwrap()[call].1.code_mode_calls += 1;
                    let ctx = Arc::clone(&ctx);
                    let task = tools.spawn(async move {
                        (id, dispatch_tool(&ctx, profile, &name, &args).await)
                    });
                    pending.insert(id, task);
                }
                RuntimeEvent::CancelTool { id } => {
                    if let Some(task) = pending.remove(&id) {
                        task.abort();
                    }
                }
                RuntimeEvent::PrefixReady { turn_state } => {
                    if let Some(tx) = prefix_ready.take() {
                        let _ = tx.send(turn_state.filter(|s| !s.is_empty()));
                    }
                }
                RuntimeEvent::Usage {
                    usage: u,
                    cumulative,
                } => {
                    let inp = u
                        .get("inputTokens")
                        .or_else(|| u.get("input_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let out = u
                        .get("outputTokens")
                        .or_else(|| u.get("output_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let tot = u
                        .get("totalTokens")
                        .or_else(|| u.get("total_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(inp + out);
                    let cached = u
                        .get("inputTokensDetails")
                        .or_else(|| u.get("input_tokens_details"))
                        .and_then(|d| d.get("cachedTokens").or_else(|| d.get("cached_tokens")))
                        .and_then(Value::as_u64);
                    let mut calls = ctx.usage.0.lock().unwrap();
                    let usage = &mut calls[call].1;
                    // Claude's final SDK totals replace provisional per-message usage.
                    if cumulative {
                        usage.input_tokens = 0;
                        usage.cached_input_tokens = 0;
                        usage.cache_unreported_input_tokens = 0;
                        usage.output_tokens = 0;
                        usage.total_tokens = 0;
                    }
                    usage.input_tokens += inp;
                    if let Some(n) = cached {
                        usage.cached_input_tokens += n;
                    } else {
                        usage.cache_unreported_input_tokens += inp;
                    }
                    usage.output_tokens += out;
                    usage.total_tokens += tot;
                }
                RuntimeEvent::Result {
                    text,
                    tool_calls,
                    budget_exhausted: exhausted,
                    turn_state: ts,
                } => {
                    let mut calls = ctx.usage.0.lock().unwrap();
                    calls[call].1.code_mode_calls = tool_calls;
                    calls[call].1.interrupted_calls = 0;
                    budget_exhausted = exhausted;
                    turn_state = ts.filter(|s| !s.is_empty());
                    if let Some(tx) = prefix_ready.take() {
                        let _ = tx.send(turn_state.clone());
                    }
                    final_text = Some(text);
                    break;
                }
                RuntimeEvent::Error { message } => bail!("inference runtime error: {message}"),
                RuntimeEvent::Other => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    drop(tx);
    writer_task.abort();
    guard.terminate().await;
    let mut stderr_buf = String::new();
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(stderr), &mut stderr_buf),
    )
    .await;
    match loop_res {
        Err(_) => bail!("stage timed out after {} ms", cfg.timeout_ms),
        Ok(Err(e)) => bail!("{e} (stderr: {})", stderr_buf.trim()),
        Ok(Ok(())) => {}
    }
    let text = final_text.ok_or_else(|| {
        anyhow::anyhow!(
            "runtime exited without result (stderr: {})",
            stderr_buf.trim()
        )
    })?;
    Ok(StageOutput {
        text,
        budget_exhausted,
        turn_state,
    })
}

fn parse_opt_bool(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("invalid {key}: expected boolean")),
    }
}

fn parse_blast_query(args: &Value) -> Result<BlastQuery, String> {
    let file = args
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing file")?;
    let symbol = match args.get("symbol") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err("invalid symbol: expected string".to_string()),
    };
    let depth = match args.get("depth") {
        None | Some(Value::Null) => 2,
        Some(v) => v
            .as_u64()
            .ok_or("invalid depth: expected non-negative integer")? as usize,
    };
    let direction = match args.get("direction") {
        None | Some(Value::Null) => Direction::Both,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" | "both" => Direction::Both,
            "callers" => Direction::Callers,
            "callees" => Direction::Callees,
            other => {
                return Err(format!(
                    "invalid direction '{other}': expected 'callers', 'callees', or 'both'"
                ));
            }
        },
        Some(_) => {
            return Err(
                "invalid direction: expected string ('callers', 'callees', or 'both')".to_string(),
            );
        }
    };
    let include_env = parse_opt_bool(args, "include_env", false)?;
    let no_tests = parse_opt_bool(args, "no_tests", false)?;
    let no_docs = parse_opt_bool(args, "no_docs", false)?;
    let no_cross_lang = parse_opt_bool(args, "no_cross_lang", false)?;
    let use_base = match args.get("ref") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" | "head" => false,
            "base" => true,
            other => return Err(format!("invalid ref '{other}': expected 'head' or 'base'")),
        },
        Some(_) => return Err("invalid ref: expected string ('head' or 'base')".to_string()),
    };
    Ok(BlastQuery {
        file: file.to_string(),
        symbol,
        depth,
        direction,
        include_env,
        include_tests: !no_tests,
        include_docs: !no_docs,
        cross_lang: !no_cross_lang,
        use_base,
    })
}

async fn dispatch_tool(
    ctx: &RepoReadContext,
    profile: ToolProfile,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    if profile == ToolProfile::ApproachStageA && name == "git_diff" {
        return Err("git_diff is disabled in Approach Challenger Stage A".to_string());
    }
    let slot = Arc::clone(&ctx.tool_slots).acquire_owned().await.unwrap();
    let git_ref = match args.get("ref").and_then(Value::as_str) {
        Some("base") => ctx.base_sha.as_str(),
        _ => ctx.head_sha.as_str(),
    };
    match name {
        "read_file" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or("missing path")?;
            let start = args
                .get("start_line")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let end = args
                .get("end_line")
                .and_then(Value::as_u64)
                .unwrap_or(start.saturating_add(119) as u64) as usize;
            git::read_file_at_ref(&ctx.repo, git_ref, path, start, end)
                .await
                .map(Value::String)
                .map_err(|e| e.to_string())
        }
        "rg" => {
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or("missing pattern")?;
            let path_glob = args.get("path_glob").and_then(Value::as_str);
            let max_matches = args
                .get("max_matches")
                .and_then(Value::as_u64)
                .unwrap_or(40) as usize;
            git::git_grep_at_ref(&ctx.repo, git_ref, pattern, path_glob, max_matches)
                .await
                .map(Value::String)
                .map_err(|e| e.to_string())
        }
        "kagami_blast_radius" => {
            let query = parse_blast_query(args)?;
            // A started in-memory query cannot be preempted. Keep its slot
            // until the shared index work actually finishes.
            let index = ctx.kagami.clone();
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                index.blast_radius(&query)
            })
            .await
            .map_err(|e| e.to_string())?
        }
        "git_diff" => {
            let path = args.get("path").and_then(Value::as_str);
            let offset = match args.get("offset_bytes") {
                None => 0,
                Some(n) => n
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .ok_or("offset_bytes must be a nonnegative integer")?,
            };
            // A path-limited git diff can turn a rename into an addition.
            // Page the exact section seen by the reviewer when possible.
            let fetched;
            let patch = match path {
                None => ctx.diffs.unified(),
                Some(path) => {
                    if let Some(section) = ctx.diffs.get(path) {
                        section
                    } else {
                        fetched = git::diff_text(&ctx.repo, &ctx.base_sha, &ctx.head_sha, path)
                            .await
                            .map_err(|e| e.to_string())?;
                        &fetched
                    }
                }
            };
            if !patch.is_char_boundary(offset) {
                return Err("use offset_bytes from the previous diff page".to_string());
            }
            let mut page = String::new();
            // A single page, including its cursor, must fit text(...) in
            // the Code Mode sandbox without losing the continuation.
            git::append_diff_page(&mut page, patch, offset, 20 * 1024);
            Ok(Value::String(page))
        }
        "list_files" => {
            let prefix = args.get("prefix").and_then(Value::as_str);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            git::list_files_at_ref(&ctx.repo, git_ref, prefix, limit)
                .await
                .map(|v| json!(v))
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown read-only tool: {other}")),
    }
}

pub fn repo_display(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stage_admission_reserves_work_time_even_under_contention() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let minimum = Duration::from_secs(5);
        let held = slots.acquire().await.unwrap();
        let deadline = Instant::now() + minimum + Duration::from_millis(20);
        let queued = acquire_stage_slot(&slots, deadline, minimum);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), queued)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        drop(held);

        // Even an immediately available slot cannot revive a stale repair.
        let deadline = Instant::now() + Duration::from_secs(15);
        assert!(
            acquire_stage_slot(&slots, deadline, Duration::from_secs(20))
                .await
                .unwrap()
                .is_none()
        );
        let (permit, time_ms) = acquire_stage_slot(&slots, deadline, minimum)
            .await
            .unwrap()
            .unwrap();
        assert!((5_000..=15_000).contains(&time_ms));
        assert_eq!(slots.available_permits(), 0);
        drop(permit);
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn test_runtime_provider_config_serialization_openai_vs_claude() {
        let openai_cfg = StageConfig {
            stage: "fixture".to_string(),
            auth: ResolvedAuth::Openai {
                api_key: "sk-test".to_string(),
                auth_account_id: "acct-1".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
            },
            model: "gpt-6.1-terra".to_string(),
            service_tier: ServiceTier::Fast,
            thinking_effort: "xhigh".to_string(),
            max_steps: 12,
            timeout_ms: 60_000,
            prefix_ready: None,
            initial_turn_state: Some("ts-1".to_string()),
        };
        let openai_json = serde_json::to_value(build_runtime_provider_config(&openai_cfg)).unwrap();
        assert_eq!(openai_json["backend"], "openai");
        assert_eq!(openai_json["service_tier"], "priority");
        assert_eq!(openai_json["initial_turn_state"], "ts-1");
        assert!(openai_json.get("claude_executable").is_none());

        let claude_cfg = StageConfig {
            stage: "fixture".to_string(),
            auth: ResolvedAuth::Claude {
                claude_executable: PathBuf::from("/usr/local/bin/claude"),
                api_key: None,
                auth_token: None,
                base_url: Some("https://anthropic.example.com".to_string()),
                provider_env: BTreeMap::new(),
                auth_source: "claude_oauth".to_string(),
            },
            model: "opus".to_string(),
            service_tier: ServiceTier::Fast,
            thinking_effort: "high".to_string(),
            max_steps: 12,
            timeout_ms: 60_000,
            prefix_ready: None,
            initial_turn_state: Some("should-not-forward".to_string()),
        };
        let claude_json = serde_json::to_value(build_runtime_provider_config(&claude_cfg)).unwrap();
        assert_eq!(claude_json["backend"], "claude");
        assert_eq!(claude_json["claude_executable"], "/usr/local/bin/claude");
        assert_eq!(claude_json["service_tier"], "fast");
        assert_eq!(claude_json["base_url"], "https://anthropic.example.com");
        assert!(claude_json.get("api_key").is_none());
        assert!(claude_json.get("initial_turn_state").is_none());
    }

    #[test]
    fn test_resolve_abs_temp_dir_always_absolute() {
        let dir = resolve_abs_temp_dir().unwrap();
        assert!(dir.is_absolute());
    }

    #[tokio::test]
    async fn test_dispatch_git_diff_and_kagami_blast_radius() {
        use crate::kagami::{DEFAULT_KAGAMI_TIMEOUT, KagamiAnalysisOptions, KagamiDiffScope};
        use std::process::Command as StdCommand;

        let dir =
            std::env::temp_dir().join(format!("kantei-runner-blast-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();

        let run_git = |args: &[&str]| -> String {
            let out = StdCommand::new("git")
                .arg("-C")
                .arg(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Kantei Test"]);
        run_git(&["config", "user.email", "test@kantei.local"]);
        run_git(&["config", "commit.gpgsign", "false"]);

        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"blastdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "mod lib;\nfn main() { let _ = lib::old_entry(); }\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn old_entry() -> i32 { 1 }\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "base"]);
        let base_sha = run_git(&["rev-parse", "HEAD"]);

        std::fs::write(
            dir.join("src/main.rs"),
            "mod lib;\nfn main() {\n    let _ = lib::prod_caller();\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            r#"pub fn prod_caller() -> i32 {
    target_fn()
}

pub fn target_fn() -> i32 {
    let _ = std::env::var("KANTEI_SHARED_TEST_ENV");
    callee_fn()
}

pub fn callee_fn() -> i32 {
    42
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_caller() {
        assert_eq!(target_fn(), 42);
    }
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts/run.sh"),
            "#!/usr/bin/env bash\nexport KANTEI_SHARED_TEST_ENV=1\necho ok\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("README.md"),
            "# Blast Demo\n\nSee [API](docs/api.md), [Tests](tests/integration.rs), and `target_fn` in `src/lib.rs`.\n",
        )
        .unwrap();
        std::fs::write(dir.join("docs/api.md"), "# API\n\nDetails.\n").unwrap();
        std::fs::write(
            dir.join("tests/integration.rs"),
            "#[test]\nfn it_works() {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/[id].ts"),
            "export const dynamicRoute = true;\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/i.ts"), "export const staticRoute = true;\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "head"]);
        let head_sha = run_git(&["rev-parse", "HEAD"]);

        let scope = KagamiDiffScope::from_paths(&["src/lib.rs".to_string()]);
        let (kagami, _pf) = KagamiIndex::build(
            dir.clone(),
            head_sha.clone(),
            base_sha.clone(),
            &scope,
            KagamiAnalysisOptions::default(),
            DEFAULT_KAGAMI_TIMEOUT,
        );
        let ctx = RepoReadContext::new(
            dir.clone(),
            base_sha,
            head_sha,
            kagami,
            git::PinnedDiff::default(),
        );

        // Git would also match src/i.ts if [id] were a pathspec character class.
        let diff = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "git_diff",
            &json!({ "path": "src/[id].ts" }),
        )
        .await
        .unwrap();
        let patch = diff.as_str().unwrap();
        assert!(patch.contains("+export const dynamicRoute"));
        assert!(!patch.contains("staticRoute"));

        // 1. Optional symbol on .md defaults to <doc>, and no_tests filters unanchored test file links
        let md_br = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "README.md", "direction": "callees" }),
        )
        .await
        .expect("omitting symbol on .md should default to <doc>");
        assert_eq!(md_br["target"]["name"], "<doc>");
        assert_eq!(md_br["target"]["file"], "README.md");
        assert!(
            md_br["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["file"].as_str() == Some("tests/integration.rs"))
        );
        let md_br_no_tests = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "README.md", "direction": "callees", "no_tests": true }),
        )
        .await
        .unwrap();
        assert!(
            md_br_no_tests["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["file"].as_str() != Some("tests/integration.rs")),
            "no_tests=true must exclude unanchored Markdown links to test files; got {:?}",
            md_br_no_tests["impacts"]
        );
        assert_eq!(
            md_br_no_tests["total_impacted"].as_u64().unwrap() as usize,
            md_br_no_tests["impacts"].as_array().unwrap().len()
        );

        // 2. Omitting symbol on non-Markdown file still fails with missing symbol
        let err = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs" }),
        )
        .await
        .unwrap_err();
        assert!(err.contains("missing symbol"), "err={err}");

        // 3. direction: callers vs callees
        let callers = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "callers" }),
        )
        .await
        .unwrap();
        let caller_syms: Vec<&str> = callers["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["symbol"].as_str())
            .collect();
        assert!(
            caller_syms.contains(&"prod_caller"),
            "callers={caller_syms:?}"
        );
        assert!(
            !caller_syms.contains(&"callee_fn"),
            "callers={caller_syms:?}"
        );

        let callees = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "callees" }),
        )
        .await
        .unwrap();
        let callee_syms: Vec<&str> = callees["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["symbol"].as_str())
            .collect();
        assert!(
            callee_syms.contains(&"callee_fn"),
            "callees={callee_syms:?}"
        );
        assert!(
            !callee_syms.contains(&"prod_caller"),
            "callees={callee_syms:?}"
        );

        // 4. no_tests filters test callers; default includes them
        assert!(
            caller_syms.contains(&"test_caller"),
            "callers={caller_syms:?}"
        );
        let no_tests = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "callers", "no_tests": true }),
        ).await
        .unwrap();
        let no_test_syms: Vec<&str> = no_tests["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["symbol"].as_str())
            .collect();
        assert!(
            !no_test_syms.contains(&"test_caller"),
            "no_tests={no_test_syms:?}"
        );

        // 5. no_docs & no_cross_lang filter Markdown DocRef impacts
        assert!(
            callers["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["file"].as_str() == Some("README.md")),
            "default should include README.md doc impact"
        );
        let no_docs = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "callers", "no_docs": true }),
        ).await
        .unwrap();
        assert!(
            no_docs["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["file"].as_str() != Some("README.md"))
        );
        let no_xlang = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "callers", "no_cross_lang": true }),
        ).await
        .unwrap();
        assert!(
            no_xlang["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["file"].as_str() != Some("README.md"))
        );

        // 6. include_env enables EnvKey bridges
        let without_env = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "depth": 3 }),
        )
        .await
        .unwrap();
        assert!(
            without_env["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["edge_kind"].as_str() != Some("env_ref"))
        );
        let with_env = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "target_fn", "depth": 3, "include_env": true }),
        ).await
        .unwrap();
        assert!(
            with_env["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["edge_kind"].as_str() == Some("env_ref")),
            "include_env=true should include env_ref bridge; impacts={:?}",
            with_env["impacts"]
        );

        // 7. ref: "base" queries base_sha
        let base_res = dispatch_tool(
            &ctx,
            ToolProfile::FullReadOnly,
            "kagami_blast_radius",
            &json!({ "file": "src/lib.rs", "symbol": "old_entry", "ref": "base" }),
        )
        .await
        .unwrap();
        assert_eq!(base_res["target"]["name"], "old_entry");

        // 8. Validation errors for bad direction / ref / bool flags
        assert!(
            dispatch_tool(
                &ctx,
                ToolProfile::FullReadOnly,
                "kagami_blast_radius",
                &json!({ "file": "src/lib.rs", "symbol": "target_fn", "direction": "sideways" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_tool(
                &ctx,
                ToolProfile::FullReadOnly,
                "kagami_blast_radius",
                &json!({ "file": "src/lib.rs", "symbol": "target_fn", "ref": "main" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_tool(
                &ctx,
                ToolProfile::FullReadOnly,
                "kagami_blast_radius",
                &json!({ "file": "src/lib.rs", "symbol": "target_fn", "no_tests": "yes" }),
            )
            .await
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
