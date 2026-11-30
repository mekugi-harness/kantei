# SPEC-0003: `kantei doctor` & Fail-Fast Playwright Browser UI/UX Phase

> **Status:** Implemented (v0.3 schema)

## 1. Motivation

Two operational failure modes undermine code review harnesses on frontend/full-stack repositories:

1. **Late host-environment failures:** Missing binaries, outdated Bun versions, unreachable Docker daemons, or missing Playwright/Chromium shared libraries surface *after* LLM stages have already consumed tokens.
2. **Blind spots on rendered UI regressions:** Static diff review cannot reliably observe runtime console errors, uncaught page exceptions, broken asset requests, mobile horizontal overflow, clipped interactive controls, or WCAG AA text contrast regressions.

`kantei` addresses both with a single-pass `kantei doctor` diagnostic command and a fail-fast Stage-0 headless-browser UI/UX audit phase.

## 2. `kantei doctor`

`kantei doctor` verifies **all** host prerequisites in a single pass (no separate `--ui` flag):

```bash
kantei doctor [--format <markdown|json>] [--repo <path>] [--backend <openai|claude>] [--claude-bin <path>]
```

Defaults: `--format markdown`, `--repo .`. When `--backend` is omitted, `doctor` inspects both `openai` and `claude` and passes backend readiness (`auth`) if at least one backend is ready.

### Checks Performed

| Check | Requirement | Failure Remediation |
| --- | --- | --- |
| `git` | `git --version` succeeds | Install `git` on `PATH` |
| `bun` | `bun --version` >= `1.2.0` | Install or upgrade Bun to >= `1.2.0` |
| `auth_openai` | `~/.codex/auth.json` tokens or `OPENAI_API_KEY` (never prints tokens/secrets) | Run `codex login` or export `OPENAI_API_KEY` |
| `claude_bin` | `claude --version` succeeds via `--claude-bin`, `CLAUDE_CODE_EXECUTABLE`, or `PATH` | Install Claude Code CLI or pass `--claude-bin` |
| `auth_claude` | `ANTHROPIC_API_KEY`, cloud provider env, or `claude auth status` logged in (never prints tokens/secrets) | Run `claude auth login` or export `ANTHROPIC_API_KEY` |
| `auth` | Omitted `--backend` only: passes when `openai` is ready OR `claude` (`claude_bin` + `auth_claude`) is ready | Configure either OpenAI or Claude auth |
| `kagami` | `kagami --version` succeeds | Install `kagami` on `PATH` |
| `docker` | `docker --version` + daemon reachable via `docker info` | Install Docker and start the daemon |
| `playwright_core` | `playwright-core` resolvable from Bun | `npm install -D playwright-core && npx playwright install chromium && npx playwright install-deps chromium` |
| `chromium_binary` | Chromium executable path from `playwright-core` exists on disk | `npx playwright install chromium && npx playwright install-deps chromium` |
| `chromium_libs` | On Linux, `ldd <chromium_bin>` reports zero `"not found"` shared libraries | `npx playwright install-deps chromium` |
| `chromium_launch` | 5-second headless `about:blank` launch probe (cached on disk by `(chromium_mtime, ldd_hash)` for `<10ms` repeat checks) | `npx playwright install chromium && npx playwright install-deps chromium` |

### Exit Codes

- `0`: all checks passed.
- `1`: one or more checks failed.

## 3. `.kantei.toml` `[ui]` Configuration

Repositories opt into headless-browser UI checks by defining a `[ui]` table in `.kantei.toml`:

```toml
[ui]
command = "npm run preview -- --port 4173"
ready_url = "http://127.0.0.1:4173"
ready_timeout_secs = 30
routes = ["/", "/settings"]
viewports = ["1440x900", "390x844"]
```

- `command` (required): preview server shell command executed inside an isolated detached worktree.
- `ready_url` (required): `http://` or `https://` URL polled for HTTP `200` before launching Playwright.
- `ready_timeout_secs` (default `30`): maximum seconds to wait for `ready_url`.
- `routes` (default `["/"]`): relative paths or URLs resolved against `ready_url`.
- `viewports` (default desktop `1440x900` and mobile `390x844`): accepts `"WIDTHxHEIGHT"` strings or `{ name?, width, height }` tables.

## 4. Stage-0 Fail-Fast Policy & `--skip-browser`

Browser UI checks are required on `kantei run` if and only if:

1. At least one changed **production** file in `base..head` matches a UI extension (`*.svelte`, `*.tsx`, `*.jsx`, `*.vue`, `*.css`, `*.scss`, `*.html`), **and**
2. `.kantei.toml` defines `[ui]`.

When required:

- **Default (fail-fast):** Stage 0 runs the full browser preflight (`playwright-core` + Chromium binary + Linux `ldd` + cached `about:blank` launch probe) **before spending any LLM tokens**. If preflight fails, `kantei run` exits immediately with **exit code `2`**, printing exact remediation commands and a `--skip-browser` hint.
- **`--skip-browser`:** Explicitly bypasses the browser preflight and UI audit, recording `ui_meta.status = "skipped_by_flag"` and proceeding with code review.

## 5. Isolated Preview Server & Playwright Stdio Probe

- **Isolation & cleanup:** The preview server runs in an isolated detached worktree under `<repo>/.worktrees/` with RAII worktree removal and Unix process-group (`process_group(0)`) teardown (`SIGTERM` followed by `SIGKILL` on Drop/exit).
- **Deterministic audit (`runtime/ui_probe.ts`):** Bundled to `src/dist/ui_probe.mjs` via `Bun.build` with `playwright-core` kept external (optional peer dependency so CI `bun install --frozen-lockfile` / `bun run check` stay green without downloading Chromium). Visits each `route x viewport` with `reducedMotion: 'reduce'` and disabled CSS animations/transitions (`animations: 'disabled'`), collecting:
  - `console_error`: browser `console.error` messages
  - `page_error`: uncaught page exceptions
  - `failed_request`: HTTP responses with status `>= 400` or failed network requests
  - `horizontal_overflow`: `document.documentElement.scrollWidth > document.documentElement.clientWidth`
  - `clipped_control`: visible interactive controls that are zero-sized, off-viewport, clipped by an `overflow: hidden|clip` ancestor, or overlapping another interactive control
  - `low_contrast`: WCAG 2.1 AA text contrast violations (`< 4.5:1` normal text, `< 3.0:1` large text)

## 6. Report Schema (`0.3`)

`ReviewReport` bumps `schema_version` to `"0.3"` and adds:

- `ui_findings: Vec<UiFinding>`
- `ui_meta: UiMeta` (`status`: `"skipped_no_ui_changes" | "skipped_not_configured" | "skipped_by_flag" | "ran"`, `routes_checked`, `viewports_checked`)

Markdown output renders `### UI & Browser Checks` only when `ui_findings` is non-empty.
