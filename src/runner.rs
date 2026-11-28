use crate::auth::{ResolvedAuth, ServiceTier};
use crate::git;
use crate::kagami::KagamiClient;
use crate::types::UsageSummary;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

const EMBEDDED_RUNTIME: &str = include_str!("dist/runtime.mjs");

#[derive(Debug, Clone)]
pub struct StageConfig {
    pub auth: ResolvedAuth,
    pub model: String,
    pub service_tier: ServiceTier,
    pub thinking_effort: String,
    pub max_steps: usize,
    pub timeout_ms: u64,
    pub initial_turn_state: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RepoReadContext {
    pub repo: PathBuf,
    pub base_sha: String,
    pub head_sha: String,
    pub kagami: KagamiClient,
}

#[derive(Debug, Clone)]
pub struct StageOutput {
    pub text: String,
    pub usage: UsageSummary,
    pub budget_exhausted: bool,
    pub turn_state: Option<String>,
}

#[derive(Serialize)]
struct RuntimeProviderConfig {
    api_key: String, auth_account_id: String, base_url: String, model: String,
    service_tier: String, thinking_effort: String, timeout_ms: u64, max_steps: usize,
    #[serde(skip_serializing_if = "Option::is_none")] initial_turn_state: Option<String>,
}

#[derive(Serialize)]
struct RuntimeToolDef { name: &'static str, description: &'static str }

#[derive(Serialize)]
struct TextFormat { name: String, schema: Value, strict: bool }

#[derive(Serialize)]
struct StartPayload {
    config: RuntimeProviderConfig, instructions: String, user_input: String,
    tools: Vec<RuntimeToolDef>, allow_tool_calls: bool, cache_key: String, max_steps: usize, final_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")] text_format: Option<TextFormat>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum RuntimeEvent {
    #[serde(rename = "tool")] Tool { id: u64, name: String, args: Value },
    #[serde(rename = "usage")] Usage { usage: Value },
    #[serde(rename = "result")] Result {
        text: String,
        tool_calls: usize,
        #[serde(default)] budget_exhausted: bool,
        #[serde(default)] turn_state: Option<String>,
    },
    #[serde(rename = "error")] Error { message: String },
    #[serde(other)] Other,
}

struct TempRuntimeFile(PathBuf);
impl Drop for TempRuntimeFile { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }

fn write_temp_runtime() -> Result<TempRuntimeFile> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::env::temp_dir().join(format!("kantei-runtime-{}-{nanos}.mjs", std::process::id()));
    std::fs::write(&path, EMBEDDED_RUNTIME).with_context(|| format!("write runtime bundle to {}", path.display()))?;
    Ok(TempRuntimeFile(path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProfile {
    FullReadOnly,
    ApproachStageA,
}

pub fn tool_defs_for_profile(profile: ToolProfile) -> Vec<(&'static str, &'static str)> {
    match profile {
        ToolProfile::FullReadOnly => vec![
            ("read_file", "Read lines [start_line..end_line] of a file at ref ('head' or 'base'). Args: { path, start_line?, end_line?, ref? }"),
            ("rg", "Regex search across files at ref ('head' or 'base'). Args: { pattern, path_glob?, ref?, max_matches? }"),
            ("kagami_blast_radius", "Cross-language callers/callees/WireContract bridges via kagami. Args: { file, symbol, depth? }"),
            ("git_diff", "Unified diff between base and head, optionally scoped to one file. Args: { path? }"),
            ("list_files", "List tracked repo files at head under optional path prefix. Args: { prefix?, limit? }"),
        ],
        ToolProfile::ApproachStageA => vec![
            ("read_file", "Read lines [start_line..end_line] of a file at ref ('head' or 'base'). Args: { path, start_line?, end_line?, ref? }"),
            ("rg", "Regex search across files at ref ('head' or 'base'). Args: { pattern, path_glob?, ref?, max_matches? }"),
            ("kagami_blast_radius", "Cross-language callers/callees/WireContract bridges via kagami. Args: { file, symbol, depth? }"),
            ("list_files", "List tracked repo files at head under optional path prefix. Args: { prefix?, limit? }"),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_stage(
    cfg: &StageConfig, ctx: Arc<RepoReadContext>, instructions: String, user_input: String,
    enable_code_mode: bool, schema_name: Option<&str>, schema: Option<Value>, cache_key: String,
) -> Result<StageOutput> {
    run_stage_with_profile(cfg, ctx, instructions, user_input, enable_code_mode, ToolProfile::FullReadOnly, schema_name, schema, cache_key).await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_stage_with_profile(
    cfg: &StageConfig, ctx: Arc<RepoReadContext>, instructions: String, user_input: String,
    enable_code_mode: bool, profile: ToolProfile, schema_name: Option<&str>, schema: Option<Value>, cache_key: String,
) -> Result<StageOutput> {
    let runtime_file = write_temp_runtime()?;
    let mut child = Command::new("node").arg(&runtime_file.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("spawn node runtime (requires Node.js >= 22.12)")?;
    let mut stdin = child.stdin.take().context("take child stdin")?;
    let stdout = child.stdout.take().context("take child stdout")?;
    let stderr = child.stderr.take().context("take child stderr")?;
    // Keep tool schema consistent per profile so (instructions + tools) prefix stays cache-identical across stages
    let allowed_defs = tool_defs_for_profile(profile);
    let tools: Vec<RuntimeToolDef> = allowed_defs
        .into_iter()
        .map(|(name, description)| RuntimeToolDef { name, description })
        .collect();
    let start = StartPayload {
        config: RuntimeProviderConfig {
            api_key: cfg.auth.api_key.clone(), auth_account_id: cfg.auth.auth_account_id.clone(),
            base_url: cfg.auth.base_url.clone(), model: cfg.model.clone(),
            service_tier: cfg.service_tier.as_openai_api_str().to_string(),
            thinking_effort: cfg.thinking_effort.clone(), timeout_ms: cfg.timeout_ms, max_steps: cfg.max_steps,
            initial_turn_state: cfg.initial_turn_state.clone(),
        },
        instructions, user_input, tools, allow_tool_calls: enable_code_mode, cache_key, max_steps: cfg.max_steps,
        final_prompt: "Turn budget reached. Emit your final strict JSON output now using only the evidence already gathered.".to_string(),
        text_format: match (schema_name, schema) {
            (Some(name), Some(s)) => Some(TextFormat { name: name.to_string(), schema: s, strict: true }),
            _ => None,
        },
    };
    let start_line = serde_json::to_string(&start)? + "\n";
    stdin.write_all(start_line.as_bytes()).await?;
    stdin.flush().await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if stdin.write_all(msg.as_bytes()).await.is_err() { break; }
            if stdin.flush().await.is_err() { break; }
        }
    });
    let mut reader = BufReader::new(stdout).lines();
    let mut usage = UsageSummary { stage_calls: 1, ..Default::default() };
    let mut final_text: Option<String> = None;
    let mut budget_exhausted = false;
    let mut turn_state: Option<String> = None;
    let timeout = std::time::Duration::from_millis(cfg.timeout_ms.max(1_000));
    let loop_res = tokio::time::timeout(timeout, async {
        while let Some(line) = reader.next_line().await? {
            if line.trim().is_empty() { continue; }
            let Ok(event) = serde_json::from_str::<RuntimeEvent>(&line) else { continue; };
            match event {
                RuntimeEvent::Tool { id, name, args } => {
                    let ctx_clone = Arc::clone(&ctx);
                    let tx_clone = tx.clone();
                    tokio::spawn(async move {
                        let res = tokio::task::spawn_blocking(move || dispatch_tool(&ctx_clone, profile, &name, &args))
                            .await
                            .unwrap_or_else(|e| Err(format!("tool worker panicked: {e}")));
                        let reply = match res { Ok(val) => json!({ "id": id, "result": val }), Err(err) => json!({ "id": id, "error": err }) };
                        if let Ok(line) = serde_json::to_string(&reply) {
                            let _ = tx_clone.send(line + "\n");
                        }
                    });
                }
                RuntimeEvent::Usage { usage: u } => {
                    let inp = u.get("inputTokens").or_else(|| u.get("input_tokens")).and_then(Value::as_u64).unwrap_or(0);
                    let out = u.get("outputTokens").or_else(|| u.get("output_tokens")).and_then(Value::as_u64).unwrap_or(0);
                    let tot = u.get("totalTokens").or_else(|| u.get("total_tokens")).and_then(Value::as_u64).unwrap_or(inp + out);
                    let cached = u.get("inputTokensDetails").or_else(|| u.get("input_tokens_details"))
                        .and_then(|d| d.get("cachedTokens").or_else(|| d.get("cached_tokens")))
                        .and_then(Value::as_u64).unwrap_or(0);
                    usage.input_tokens += inp; usage.cached_input_tokens += cached; usage.output_tokens += out; usage.total_tokens += tot;
                }
                RuntimeEvent::Result { text, tool_calls, budget_exhausted: exhausted, turn_state: ts } => {
                    usage.code_mode_calls += tool_calls;
                    budget_exhausted = exhausted;
                    turn_state = ts.filter(|s| !s.is_empty());
                    final_text = Some(text);
                    break;
                }
                RuntimeEvent::Error { message } => bail!("inference runtime error: {message}"),
                RuntimeEvent::Other => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    }).await;
    drop(tx);
    writer_task.abort();
    let _ = child.kill().await;
    let mut stderr_buf = String::new();
    let _ = tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(stderr), &mut stderr_buf).await;
    match loop_res {
        Err(_) => bail!("stage timed out after {} ms", cfg.timeout_ms),
        Ok(Err(e)) => bail!("{e} (stderr: {})", stderr_buf.trim()),
        Ok(Ok(())) => {}
    }
    let text = final_text.ok_or_else(|| anyhow::anyhow!("runtime exited without result (stderr: {})", stderr_buf.trim()))?;
    Ok(StageOutput { text, usage, budget_exhausted, turn_state })
}

fn dispatch_tool(ctx: &RepoReadContext, profile: ToolProfile, name: &str, args: &Value) -> Result<Value, String> {
    if profile == ToolProfile::ApproachStageA && name == "git_diff" {
        return Err("git_diff is disabled in Approach Challenger Stage A".to_string());
    }
    let git_ref = match args.get("ref").and_then(Value::as_str) { Some("base") => ctx.base_sha.as_str(), _ => ctx.head_sha.as_str() };
    match name {
        "read_file" => {
            let path = args.get("path").and_then(Value::as_str).ok_or("missing path")?;
            let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
            let end = args.get("end_line").and_then(Value::as_u64).unwrap_or(start.saturating_add(119) as u64) as usize;
            git::read_file_at_ref(&ctx.repo, git_ref, path, start, end).map(Value::String).map_err(|e| e.to_string())
        }
        "rg" => {
            let pattern = args.get("pattern").and_then(Value::as_str).ok_or("missing pattern")?;
            let path_glob = args.get("path_glob").and_then(Value::as_str);
            let max_matches = args.get("max_matches").and_then(Value::as_u64).unwrap_or(40) as usize;
            git::git_grep_at_ref(&ctx.repo, git_ref, pattern, path_glob, max_matches).map(Value::String).map_err(|e| e.to_string())
        }
        "kagami_blast_radius" => {
            let file = args.get("file").and_then(Value::as_str).ok_or("missing file")?;
            let symbol = args.get("symbol").and_then(Value::as_str).ok_or("missing symbol")?;
            let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(2) as usize;
            ctx.kagami.blast_radius(&ctx.repo, file, symbol, depth)
        }
        "git_diff" => {
            let path = args.get("path").and_then(Value::as_str);
            git::diff_text(&ctx.repo, &ctx.base_sha, &ctx.head_sha, path, 48 * 1024).map(Value::String).map_err(|e| e.to_string())
        }
        "list_files" => {
            let prefix = args.get("prefix").and_then(Value::as_str);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            git::list_files_at_ref(&ctx.repo, git_ref, prefix, limit).map(|v| json!(v)).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown read-only tool: {other}")),
    }
}

pub fn repo_display(path: &Path) -> String {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().to_string()
}
