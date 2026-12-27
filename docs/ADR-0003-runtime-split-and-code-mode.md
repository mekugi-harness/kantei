# ADR-0003: Rust Core + TypeScript Inference Sidecar with Read-Only Code Mode

> **Status:** Accepted (design phase; OAuth endpoint compatibility to be verified in v0.1 spike).

## Context

`kantei` needs two very different capabilities:
1. **Deterministic systems orchestration:** Git diff/worktree management, `kagami` static analysis queries, polyglot targeted repro execution in `./.worktrees` or `docker --network none`, diff/branch metrics, decision-log enforcement, and circuit-breaker checks.
2. **Cross-family LLM inference with existing credentials:** Running Critic, Falsifier, and Subtractive Auditor stages across OpenAI and Anthropic while reusing existing local OAuth credentials (e.g., `~/.codex/auth.json`, Claude Code OAuth) rather than requiring separate usage-billed API keys.

In addition, exposing raw single-call tools (`read_file`, `rg`, `kagami`) burns turns on sequential lookups, whereas exposing a full coding-agent shell violates read-only isolation and invites coding-agent prompt bias.

## Decision

### 1. Language Split: Rust Core + Thin TypeScript/Bun Inference Sidecar
- **Rust core (`kantei` binary):** Owns the CLI, git diff & LoC/branch metrics, `kagami` invocation, read-only Code Mode host, static gates, Tier-1/Tier-2 repro sandboxing (ADR-0002), decision log, spiral circuit breaker, and final JSON verdict assembly.
- **TypeScript / Bun inference sidecar (`inference/`):** A thin subprocess invoked by the Rust core over stdio NDJSON/JSON-RPC whose *only* job is running LLM stages via **OpenAI Agents SDK** (or Codex OAuth adapter) and **Claude Agent SDK**, reusing local OAuth credentials and enforcing per-stage token/turn budgets.

### 2. Single-Tool Interface: Read-Only Code Mode (Not Direct Tools)
- Instead of exposing individual filesystem/search tools or a shell, the Rust core exposes a **single read-only Code Mode tool** (`code_mode_exec`) to the TypeScript inference sidecar (via stdio MCP or JSON-RPC callback).
- Inside the sandboxed JS isolate, the model has access *only* to read-only, bounded helpers backed by Rust:
  - `tools.read_file({ path, start_line, end_line })` reads up to 300
    lines from the selected revision (`base` or `head`).
  - `tools.list_files({ prefix?, limit? })` lists up to 500 paths.
  - `tools.rg({ pattern, path_glob?, max_matches? })` stops after the
    requested matches (at most 100 total and 20 per file).
  - `tools.kagami_blast_radius({ file, symbol?, depth?, direction?, include_env?, no_tests?, no_docs?, no_cross_lang?, ref? })` (`symbol` optional for `.md`/`.markdown`, defaults to `<doc>`)
  - `tools.git_diff({ path?, offset_bytes? })` uses the byte offset shown
    at truncation to continue the same diff without splitting UTF-8.
    One page fits the 20 KiB Code Mode output limit.
- All stages share up to four concurrent reads per review. A cancelled
  request or a finished stage drops its pending reads and stops their
  Git processes. An in-progress Kagami query keeps its slot until it
  completes, but the runtime discards its reply.
- **Zero shell, zero filesystem write, zero network** exist inside the Code Mode runtime. A Critic or Falsifier can batch 5–10 cross-file contract lookups in a single turn with minimal token overhead while remaining read-only by construction.
- The **Subtractive Auditor** can run single-shot (0 Code Mode turns) when `diff` + `kagami dead`/`similar` already contains full context.

### 3. OAuth Credential Reuse & SDK Integration Constraints
- **Claude Agent SDK:** Reuses local Claude Code OAuth credentials natively; disable all built-in tools (`Bash`, `Edit`, `Write`, `WebFetch`, etc.) and attach only the Rust read-only Code Mode MCP server.
- **OpenAI (`~/.codex/auth.json`):** Standard `@openai/agents` targets `api.openai.com/v1/responses` with an API key by default, whereas Codex OAuth tokens in `~/.codex/auth.json` authenticate against the ChatGPT/Codex backend endpoint (with token refresh). The v0.1 spike must verify whether the TypeScript sidecar uses a custom Codex OAuth `ModelProvider` / fetch wrapper for `@openai/agents` or delegates OpenAI turns through a thin Codex SDK/OAuth client while preserving strict read-only Code Mode tool wiring.

## Trade-offs & Rejected Alternatives

- **Pure Rust (including LLM inference):** Rejected because official OpenAI/Claude Agent SDKs and OAuth session flows are TypeScript-first; reimplementing them in Rust slows iteration.
- **Pure TypeScript/Bun (including sandboxing & diff/metrics):** Rejected because Rust gives a single fast core binary aligned with `kagami` and `mekugi`, stronger process/signal/worktree cleanup guarantees, and direct reuse of Mekugi's Code Mode host architecture.
- **Exposing direct tools or raw coding-agent CLIs:** Rejected because direct tools burn turns on cross-file lookups and raw CLIs leak coding-agent system prompts and shell capabilities.

## Open Verification Before Coding
1. Confirm exact `~/.codex/auth.json` OAuth token format and endpoint compatibility with a custom `@openai/agents` provider on `netcup`.
2. Confirm whether the Rust Code Mode host should reuse Mekugi's V8 `codex-code-mode-host` crate/binary or embed a lightweight read-only JS runtime (e.g., `rquickjs` / `v8`).
