# ADR-0002: Executable Proof (Repro Test) Sandboxing & Polyglot Test Discovery

> **Status:** Proposed
> **Date:** 2026-11-27
> **Context:** [SPEC-0001](SPEC-0001-product-and-architecture.md), [CONTRACT: CLI & Output Schema](CONTRACT-cli-and-output.md), `codex-setup-ab` (`container.ts`, `isolation.ts`, `judge-boundary.ts`), and `netcup-dev` host inventory.

## 1. Context & Problem

`CONTRACT-cli-and-output.md` enforces two hard guarantees:

1. **No proof, no block:** Blocking findings must be backed by a verified `repro_test` (or a strictly scoped `reachability_trace`).
2. **Read-only working tree:** `kantei run` must never mutate the user's working tree, git index, or uncommitted files.

Inspecting the real `netcup-dev` environment surfaces concrete constraints that rule out naive designs:

- **Host resources & storage:** Debian 13 (`6.12.117+deb13-amd64`), 12 cores, 31 GiB RAM. `/tmp` is a 16 GiB `tmpfs` (currently ~57% used, 6.8 GiB free), while `/home/yusing/projects` is disk-backed (`/dev/vda4`). Placing Rust `target/` directories or Go/Node build outputs in `/tmp` tmpfs would exhaust RAM and trigger OOM kills on workspaces like `mekugi`.
- **Available isolation primitives:** Docker `29.10.0` (cgroup v2, AppArmor, seccomp, cgroupns), `bwrap` (bubblewrap), `unshare`, `timeout`, and `sbx` (Docker Sandboxes) are installed.
- **Available polyglot toolchains:** `cargo`, `cargo-nextest`, `go`, `bun`, `npx`, `uv`, and `python3` are on `PATH`, whereas `vitest` and `pytest` are **not** globally on `PATH` and must be resolved from project-local environments (`node_modules/.bin/vitest`, `.venv/bin/pytest`, or `uv run --offline`).
- **Two distinct threat models:** Local pre-PR checks run on the developer's own trusted repo where sub-30s warm-cache iteration is essential, whereas CI / external-fork PR reviews execute untrusted `build.rs`, `go generate`, `postinstall`, or `conftest.py` code that must never touch host files or the network.

This ADR defines a two-tier sandbox architecture, deterministic polyglot targeted test discovery, and the differential proof verification contract.

## 2. Decision: Two-Tier Isolation Architecture

`kantei` supports two explicit execution tiers selected via `--sandbox <auto|worktree|container>` (with `auto` resolving to `worktree` for local interactive runs on owned repos and `container` whenever `CI=true` or `--untrusted` is set).

### 2.1 Tier 1 — Fast Isolated Git Worktree (Trusted Local Repos)

- **Location (never tmpfs/RAM):** Detached worktrees use locked reusable slots on disk-backed storage:
  `<repo>/.worktrees/kantei-<kind>-slot-<n>` when `.worktrees/` is already gitignored, or `$XDG_CACHE_HOME/kantei/worktrees/<repo-hash>/kantei-<kind>-slot-<n>` otherwise (falling back to ephemeral `<repo>/.worktrees/kantei-<kind>-tmp-<pid>-<nanos>` only when all slots are busy or no cache directory is available). Repro slots (`repro-head`, `repro-base`) run `git reset --hard` + `git clean -fdx` between runs so no stale ignored files contaminate differential proof checks while keeping the checkout path stable for external caches; static-gate and UI slots run `git clean -fd` to retain gitignored dependency/build caches.
- **Disk-headroom preflight:** Before creating a worktree, check available disk space on the target filesystem; if below a configurable floor (default `2 GiB` — critical on `netcup` where `/` runs near 98%), fail cleanly with `verdict: "incomplete"` (exit code `3`) rather than filling the disk.
- **Warm cache reuse:** Reuse local dependency/build caches without polluting the user's primary checkout:
  - Rust: shared repo-local `CARGO_TARGET_DIR=<repo>/.worktrees/.cache/target` (locked per-package or isolated per worktree if concurrent) + read-only `CARGO_HOME`.
  - Go: host `GOCACHE` and `GOMODCACHE` (with `-count=1` to bypass test-result caching).
  - TS/JS: read-only symlink/copy of `node_modules` (or `bun` cache) without running install scripts.
  - Python: existing project `.venv` or `UV_CACHE_DIR` with `--offline --no-sync`.
- **Host-level containment:** Execute the test command inside a dedicated process group (`setsid`), wrapped with `timeout --kill-after=5s <budget>`. When `bwrap` is present and compatible with the target toolchain, optionally run with `--unshare-net` to prevent accidental external network calls during repro execution.

### 2.2 Tier 2 — Hardened Container Sandbox (CI & Untrusted Diffs)

Directly adopts the proven container invariants from `codex-setup-ab` (`container.ts`, `isolation.ts`, `judge-boundary.ts`):

- **Network isolation:** `--network none` (strictly offline; repro execution performs zero LLM calls and needs no egress proxy).
- **Capability & privilege stripping:** `--cap-drop ALL` and `--security-opt no-new-privileges`.
- **Process & resource limits:** `--pids-limit 512` (matching `codex-setup-ab`'s `DEFAULT_PIDS_LIMIT`), `--cpus 4`, and `--memory 4g` (configurable via CLI).
- **Filesystem discipline:** `--read-only` container root with disk-backed bind mounts for the prepared worktree checkout and build scratch (never unbounded tmpfs; at most a capped `--tmpfs /tmp:size=256m,noexec,nosuid` for transient sockets/locks).
- **Trusted host-side checkout:** Materialize `base` and `head` trees on the host with git config/hooks/filters disabled (`git -c core.hooksPath=/dev/null -c filter.*.smudge= -c filter.*.clean=`, mirroring `codex-setup-ab`'s trusted candidate capture) before mounting into the container.
- **Ownership & OOM classification:** Tag every container with `--label kantei.owner=<run-id>` (mirroring `codex-ab.owner`). Omit `--rm` during execution so the harness can inspect `State.OOMKilled` and exit status before unconditionally running `docker rm --force` and verifying absence (mirroring `codex-setup-ab/container.ts`).
- **Direct Docker CLI over `sbx`:** v0.1 invokes `docker` directly rather than `sbx` (Docker Sandboxes) to avoid daemon/template overhead, preserve exact `--network none` / `--cap-drop ALL` / `OOMKilled` introspection, and keep CI portable.

## 3. Polyglot Targeted Test Runner Discovery

Repros MUST execute only the single generated test case (completing in seconds), never the repository's full test suite. Discovery walks upward from the finding's `file` to the nearest project manifest (overridable via `.kantei.toml`):

| Ecosystem | Manifest / Signal | Targeted Command (Single Repro) | Notes Grounded in `netcup` |
| --- | --- | --- | --- |
| **Rust** | `Cargo.toml` (workspace member) | `cargo nextest run -p <pkg> --test <target> <repro_fn> --status-level pass` (fallback: `cargo test -p <pkg> --test <target> -- <repro_fn> --exact --nocapture`) | `cargo-nextest` is installed on `netcup`; pass `--offline` in Tier 2. |
| **Go** | `go.mod` | `go test -race -count=1 -v -run '^TestRepro_<id>$' ./<pkg_dir>` | `-race` catches concurrency bugs; `-count=1` disables test result cache. |
| **TS / JS / Svelte (Bun)** | `bun.lock` or `bunfig.toml` | `bun test <repro_file> -t "<repro_name>"` | `bun` is on `PATH`; matches `codex-setup-ab` convention. |
| **TS / JS / Svelte (Vitest)** | `vitest.config.*` or `vitest` in `package.json` | `./node_modules/.bin/vitest run <repro_file> -t "<repro_name>"` | `vitest` is not globally on `PATH`; never download packages at runtime. |
| **Python** | `pyproject.toml`, `pytest.ini`, `uv.lock` | `.venv/bin/pytest -q -k "<repro_name>" <repro_file>` or `uv run --offline --no-sync pytest -q -k "<repro_name>" <repro_file>` | `pytest` is not globally on `PATH`; `uv` and `python3` are installed. |

### Repro Placement & Invariant Rules

1. Repro code is written exclusively inside the isolated worktree as a uniquely named test (`review_harness_repro_<id>`), never modifying tracked production files.
2. Repros must exercise real public/module entry points and respect caller invariants (never using reflection, `unsafe`, or test-only backdoors to fabricate states unreachable from real callers).

## 4. Strict Proof Verification Contract

### 4.1 Differential Base vs. Head Oracle

A candidate `repro_test` is marked `proof.verified = true` **if and only if**:

1. **`head` execution (mandatory):** The repro compiles/loads cleanly and **fails** with the claimed assertion, panic, data race, or error signature.
   - Compile errors, import errors, missing fixtures, timeouts, or `OOMKilled` are classified as `unverified_repro` (borrowing `codex-setup-ab`'s rule that setup/wiring failures stay unassessed and never count as a defect).
2. **`base` differential execution:**
   - **Modified behavior (symbol/interface exists on `base`):** The identical repro MUST **pass on `base`**, proving the PR introduced a regression rather than flagging a pre-existing behavior or broken test.
   - **New code (`inapplicable_new_code`):** If `base..head` diff + `kagami` confirm the target symbol/endpoint did not exist on `base`, the `base` check is recorded as `inapplicable_new_code` and the verified `head` failure suffices.
3. **Post-fix verification (when paired with a fixer round):** The identical repro MUST **pass** on the patched tree without weakening or editing the repro assertion.

### 4.2 Timeouts & Guaranteed Cleanup

- **Default wall-clock timeouts:** `60s` per repro execution (`120s` for Rust crates requiring initial compilation), configurable via `--repro-timeout`.
- **Termination sequence:** `SIGTERM` to the entire process group (or `docker stop --time 5`), followed by `SIGKILL` / `docker kill` after `5s`.
- **Guaranteed teardown:** `SIGINT`, `SIGTERM`, and normal exit handlers MUST:
  1. Kill any remaining child process groups.
  2. Remove all run-owned containers (`docker rm --force`) and verify absence.
  3. Remove all ephemeral run-owned worktrees (`git worktree remove --force` + directory unlink + `git worktree prune`), and reset/clean retained reusable slots (`git reset --hard HEAD` + `git clean -fdx` for repro slots or `git clean -fd` for static-gate/UI slots) before releasing their OS file lock.
  Leftover ephemeral worktrees or containers from a crashed run are swept on the next startup only if their owner PID is dead and their name matches `kantei-*`.

### 4.3 Fallback Rules: When `reachability_trace` Is Accepted

`repro_test` is the default bar and is **mandatory** for `local_control_flow` and deterministic single-runtime `correctness` / parser / validation defects.

`proof.type = "reachability_trace"` is permitted in `blocking_findings` **only when ALL three conditions hold**:

1. **Eligible defect class:** The finding falls into an inherently non-unit-testable category:
   - Cross-process / cross-language wire contract (`Rust <-> Go <-> Svelte` where no single test runner spans both sides).
   - Non-deterministic OS/signal/PTY/seccomp/TOCTOU lifecycle race.
   - CI workflow, Dockerfile, or supply-chain/configuration defect.
   - External-boundary security gap requiring infrastructure unavailable offline.
2. **Grounded hop-by-hop trace:** The trace gives an explicit `entry_point -> call_path -> failing_state` with exact `file:line` citations corroborated by `kagami blast-radius` where every hop exists on `head` and no intermediate guard blocks the path.
3. **Explicit reason:** Either `--verify-repro never` was passed by the caller, or the Falsifier emitted a schema-valid `repro_infeasible_reason` (`cross_runtime_boundary | non_deterministic_os_race | ci_or_infra_config | missing_local_toolchain`).

If `--verify-repro always` is set, findings lacking an executed, verified `repro_test` are never promoted to `blocking_findings` (they are recorded in `rejected_findings` with `unverified_repro`).

## 5. Rejected Alternatives

1. **Worktrees in `/tmp` tmpfs:** Rejected because `netcup`'s `/tmp` is a 16 GiB RAM-backed tmpfs (6.8 GiB free); a single Rust `target/` build can exhaust RAM and OOM-kill the host.
2. **In-place execution via `git stash`:** Rejected because it violates the read-only working-tree contract, breaks concurrent IDE/language-server locks, and risks data loss on crash.
3. **Running full test suites for repros:** Rejected because full Rust/Go/WebUI suites take minutes per candidate and destroy pre-PR latency; targeted single-test invocation keeps verification in the 5–30s range.
4. **Requiring `sbx` daemon for v0.1:** Rejected because direct `docker` CLI already provides deterministic `--network none`, `--cap-drop ALL`, `--pids-limit`, and `OOMKilled` inspection with zero extra daemon dependency.
5. **Allowing `reachability_trace` on `local_control_flow`:** Rejected because unexecuted local control-flow reasoning is the primary source of defensive bloat (33.3% noise in the `mekugi` audit).

## 6. Concrete Invariants

1. **Zero working-tree mutation:** User checkout, git index, and untracked files are never modified; all worktrees live under `<repo>/.worktrees/` on disk, never tmpfs.
2. **No silent offline network leaks:** Tier 2 containers always run with `--network none --cap-drop ALL --security-opt no-new-privileges --pids-limit 512`.
3. **Compile/setup errors are never defect proofs:** Only a clean assertion/panic/race failure on `head` (paired with `base` pass or `inapplicable_new_code`) sets `proof.verified = true`.
4. **No leaked worktrees or containers:** Owned containers and worktrees are forcibly cleaned up and verified absent on normal exit, timeout, or signal.
5. **Single-test execution only:** Repro commands must always pass a targeted package/file/test filter; full-suite execution is forbidden in the proof gate.
6. **Strict fallback gate:** `local_control_flow` findings cannot bypass `repro_test` with a `reachability_trace`.

