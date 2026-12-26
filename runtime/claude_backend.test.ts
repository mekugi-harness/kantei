import { chmod, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { test, expect } from 'bun:test';
import { createSdkMcpServer, tool } from '@anthropic-ai/claude-agent-sdk/core';
import { z } from 'zod';
import {
  buildClaudeQueryOptions,
  createClaudeTurnBudgetGuard,
  normalizeClaudeUsage,
} from './claude_backend.ts';
import type { ClaudeProviderConfig, StartMessage } from './provider.ts';

test('normalizeClaudeUsage sums uncached, cache_read, and cache_creation into total input_tokens', () => {
  const normalized = normalizeClaudeUsage({
    input_tokens: 1_200,
    cache_read_input_tokens: 8_000,
    cache_creation_input_tokens: 800,
    output_tokens: 450,
  });

  expect(normalized).toEqual({
    input_tokens: 10_000,
    output_tokens: 450,
    total_tokens: 10_450,
    input_tokens_details: { cached_tokens: 8_000 },
  });
  const cacheHitPct = (normalized.input_tokens_details.cached_tokens! / normalized.input_tokens) * 100;
  expect(cacheHitPct).toBeLessThanOrEqual(100);
  expect(cacheHitPct).toBe(80);
});

test('normalizeClaudeUsage handles missing/zero fields safely', () => {
  expect(normalizeClaudeUsage(undefined)).toEqual({
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    input_tokens_details: { cached_tokens: null },
  });
  expect(normalizeClaudeUsage({ input_tokens: 50, cache_read_input_tokens: 0 }).input_tokens_details.cached_tokens).toBe(0);
  expect(normalizeClaudeUsage({ input_tokens: 50, cache_read_input_tokens: 500, output_tokens: 20 })).toEqual({
    input_tokens: 550,
    output_tokens: 20,
    total_tokens: 570,
    input_tokens_details: { cached_tokens: 500 },
  });
});

test('createClaudeTurnBudgetGuard allows first turn at max_steps=1 and groups parallel tool calls in one turn', () => {
  const guard = createClaudeTurnBudgetGuard(1, 'Emit final JSON now');

  // Assistant turn 1 requests two Code Mode calls in a single turn
  guard.recordAssistantMessage('msg_1', [
    { type: 'tool_use', id: 'tu_1' },
    { type: 'tool_use', id: 'tu_2' },
  ]);
  expect(guard.evaluatePreToolUse('tu_1')).toEqual({ decision: 'allow' });
  expect(guard.evaluatePreToolUse('tu_2')).toEqual({ decision: 'allow' });
  expect(guard.isBudgetExhausted()).toBe(false);

  // Assistant turn 2 tries another tool call -> denied with finalPrompt and marks budgetExhausted
  guard.recordAssistantMessage('msg_2', [{ type: 'tool_use', id: 'tu_3' }]);
  expect(guard.evaluatePreToolUse('tu_3')).toEqual({
    decision: 'deny',
    reason: 'Emit final JSON now',
  });
  expect(guard.isBudgetExhausted()).toBe(true);
});

test('buildClaudeQueryOptions enforces read-only lockdown, fastMode, outputFormat, and env', () => {
  const config: ClaudeProviderConfig = {
    backend: 'claude',
    claude_executable: '/usr/local/bin/claude',
    api_key: 'sk-ant-test',
    auth_token: 'tok-test',
    base_url: 'https://anthropic-proxy.example.com',
    provider_env: { ANTHROPIC_DEFAULT_HAIKU_MODEL: 'custom-haiku' },
    model: 'opus',
    service_tier: 'fast',
    thinking_effort: 'xhigh',
    timeout_ms: 60_000,
    max_steps: 12,
  };
  const start: StartMessage = {
    config,
    instructions: 'kantei system prompt',
    user_input: 'diff payload',
    tools: [{ name: 'read_file', description: 'read file' }],
    allow_tool_calls: true,
    cache_key: 'kantei-abc-s0',
    max_steps: 12,
    final_prompt: 'Emit final JSON',
    text_format: {
      name: 'critic',
      schema: { type: 'object', properties: { candidates: { type: 'array' } } },
      strict: true,
    },
  };
  const dummyServer = createSdkMcpServer({
    name: 'kantei',
    alwaysLoad: true,
    tools: [
      tool('exec', 'exec', { code: z.string() }, async () => ({
        content: [{ type: 'text', text: 'ok' }],
      })),
    ],
  });
  const abortController = new AbortController();
  const opts = buildClaudeQueryOptions(start, config, dummyServer, abortController);

  expect(opts.tools).toEqual([]);
  expect(opts.settingSources).toEqual([]);
  expect(opts.permissionMode).toBe('dontAsk');
  expect(opts.allowedTools).toEqual(['mcp__kantei__exec']);
  expect(opts.persistSession).toBe(false);
  expect(opts.cwd).toBe(os.tmpdir());
  expect(opts.systemPrompt).toBe('kantei system prompt');
  expect(opts.model).toBe('opus');
  expect(opts.effort).toBe('xhigh');
  expect(opts.pathToClaudeCodeExecutable).toBe('/usr/local/bin/claude');
  expect(opts.settings).toEqual({ fastMode: true });
  expect(opts.outputFormat).toEqual({
    type: 'json_schema',
    schema: start.text_format!.schema,
  });
  expect(opts.env?.ANTHROPIC_BASE_URL).toBe('https://anthropic-proxy.example.com');
  expect(opts.env?.ANTHROPIC_API_KEY).toBe('sk-ant-test');
  expect(opts.env?.ANTHROPIC_AUTH_TOKEN).toBe('tok-test');
  expect(opts.env?.ANTHROPIC_DEFAULT_HAIKU_MODEL).toBe('custom-haiku');
  expect(opts.mcpServers).toEqual({ kantei: dummyServer });
  expect(opts.maxTurns).toBe(14);
});

test('buildClaudeQueryOptions omits fastMode, MCP server, and allowedTools for tool-less default-tier stages', () => {
  const config: ClaudeProviderConfig = {
    backend: 'claude',
    claude_executable: '/usr/local/bin/claude',
    model: 'opus',
    service_tier: 'default',
    thinking_effort: 'high',
    timeout_ms: 60_000,
    max_steps: 2,
  };
  const start: StartMessage = {
    config,
    instructions: 'auditor system prompt',
    user_input: 'diff payload',
    tools: [],
    allow_tool_calls: false,
    cache_key: 'kantei-abc-auditor',
    max_steps: 2,
    final_prompt: 'Emit final JSON',
  };
  const opts = buildClaudeQueryOptions(start, config, undefined, new AbortController());

  expect(opts.tools).toEqual([]);
  expect(opts.settingSources).toEqual([]);
  expect(opts.permissionMode).toBe('dontAsk');
  expect(opts.allowedTools).toEqual([]);
  expect(opts.mcpServers).toBeUndefined();
  expect(opts.settings).toBeUndefined();
  expect(opts.outputFormat).toBeUndefined();
  expect(opts.persistSession).toBe(false);
  expect(opts.maxTurns).toBe(2);
});

test('buildClaudeQueryOptions preserves MCP server, allowedTools, and PreToolUse hook when allow_tool_calls is false with tools', () => {
  const config: ClaudeProviderConfig = {
    backend: 'claude',
    claude_executable: '/usr/local/bin/claude',
    model: 'opus',
    service_tier: 'default',
    thinking_effort: 'high',
    timeout_ms: 60_000,
    max_steps: 2,
  };
  const start: StartMessage = {
    config,
    instructions: 'kantei system prompt',
    user_input: 'diff payload',
    tools: [{ name: 'read_file', description: 'read file' }],
    allow_tool_calls: false,
    cache_key: 'kantei-abc-s0',
    max_steps: 2,
    final_prompt: 'Emit final JSON',
  };
  const dummyServer = createSdkMcpServer({
    name: 'kantei',
    alwaysLoad: true,
    tools: [
      tool('exec', 'exec', { code: z.string() }, async () => ({
        content: [{ type: 'text', text: 'ok' }],
      })),
    ],
  });
  const preHook = async () => ({});
  const opts = buildClaudeQueryOptions(start, config, dummyServer, new AbortController(), preHook);

  expect(opts.allowedTools).toEqual(['mcp__kantei__exec']);
  expect(opts.mcpServers).toEqual({ kantei: dummyServer });
  expect(opts.hooks?.PreToolUse?.[0]?.hooks).toEqual([preHook]);
  expect(opts.maxTurns).toBe(2);
});

test('bundled runtime launches fake claude CLI from temp dir, delivers structured result, and cleans up on abort', async () => {
  const tmpDir = await mkdtemp(path.join(os.tmpdir(), 'kantei-claude-test-'));
  try {
    const bundlePath = path.join(tmpDir, 'runtime.mjs');
    const bundleBytes = await readFile(path.resolve('src/dist/runtime.mjs'));
    // Verify bundle contains no host checkout path
    expect(bundleBytes.toString('utf8').includes(path.resolve('.'))).toBe(false);
    await writeFile(bundlePath, bundleBytes);

    // 1. Fake claude CLI that completes initialize + emits structured result & usage
    const fakeClaudeSuccess = path.join(tmpDir, 'fake-claude-ok');
    await writeFile(
      fakeClaudeSuccess,
      `#!/usr/bin/env bun
import { createInterface } from 'node:readline';
const rl = createInterface({ input: process.stdin });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'control_request') {
    process.stdout.write(JSON.stringify({
      type: 'control_response',
      response: { subtype: 'success', request_id: msg.request_id, response: {} },
    }) + '\\n');
  } else if (msg.type === 'user') {
    process.stdout.write(JSON.stringify({
      type: 'result',
      subtype: 'success',
      is_error: false,
      duration_ms: 5,
      duration_api_ms: 4,
      num_turns: 1,
      result: '',
      structured_output: { ok: true },
      stop_reason: 'end_turn',
      total_cost_usd: 0,
      usage: { input_tokens: 100, cache_read_input_tokens: 400, cache_creation_input_tokens: 0, output_tokens: 25 },
      modelUsage: {},
      permission_denials: [],
      uuid: '00000000-0000-0000-0000-000000000001',
      session_id: 'test-session',
    }) + '\\n');
    rl.close();
    process.exit(0);
  }
});
`,
    );
    await chmod(fakeClaudeSuccess, 0o755);

    const startPayload: StartMessage = {
      config: {
        backend: 'claude',
        claude_executable: fakeClaudeSuccess,
        model: 'opus',
        service_tier: 'default',
        thinking_effort: 'high',
        timeout_ms: 15_000,
        max_steps: 2,
      },
      instructions: 'system prompt',
      user_input: 'hello',
      tools: [],
      allow_tool_calls: false,
      cache_key: 'test-key',
      max_steps: 2,
      final_prompt: 'Emit final JSON',
    };

    const proc = Bun.spawn(['bun', '--no-env-file', bundlePath], {
      cwd: tmpDir,
      stdin: 'pipe',
      stdout: 'pipe',
      stderr: 'pipe',
    });
    proc.stdin.write(JSON.stringify(startPayload) + '\n');
    proc.stdin.flush();

    const stdoutText = await new Response(proc.stdout).text();
    const exitCode = await proc.exited;
    expect(exitCode).toBe(0);

    const events = stdoutText
      .trim()
      .split('\n')
      .filter(Boolean)
      .map(line => JSON.parse(line));
    const usageEvt = events.find(e => e.type === 'usage');
    expect(usageEvt?.cumulative).toBe(true);
    const resultEvt = events.find(e => e.type === 'result');
    expect(usageEvt?.usage).toEqual({
      input_tokens: 500,
      output_tokens: 25,
      total_tokens: 525,
      input_tokens_details: { cached_tokens: 400 },
    });
    expect(resultEvt?.text).toBe('{"ok":true}');
    expect(resultEvt?.budget_exhausted).toBe(false);

    // 2. Fake claude CLI that hangs after init; verify SIGTERM tears down child cleanly
    const pidFile = path.join(tmpDir, 'hang.pid');
    const fakeClaudeHang = path.join(tmpDir, 'fake-claude-hang');
    await writeFile(
      fakeClaudeHang,
      `#!/usr/bin/env bun
import { writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
const rl = createInterface({ input: process.stdin });
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'control_request') {
    process.stdout.write(JSON.stringify({
      type: 'control_response',
      response: { subtype: 'success', request_id: msg.request_id, response: {} },
    }) + '\\n');
  }
});
setInterval(() => {}, 10_000);
`,
    );
    await chmod(fakeClaudeHang, 0o755);

    const hangPayload: StartMessage = {
      ...startPayload,
      config: { ...startPayload.config, backend: 'claude', claude_executable: fakeClaudeHang },
    };
    const hangProc = Bun.spawn(['bun', '--no-env-file', bundlePath], {
      cwd: tmpDir,
      stdin: 'pipe',
      stdout: 'pipe',
      stderr: 'pipe',
    });
    hangProc.stdin.write(JSON.stringify(hangPayload) + '\n');
    hangProc.stdin.flush();

    // Wait for fake claude child to record its PID
    let childPid = 0;
    for (let i = 0; i < 40; i++) {
      try {
        const raw = (await readFile(pidFile, 'utf8')).trim();
        if (raw) {
          childPid = Number(raw);
          break;
        }
      } catch {}
      await Bun.sleep(50);
    }
    expect(childPid).toBeGreaterThan(0);

    // Abort runtime via SIGTERM and verify both runtime and spawned claude child terminate
    hangProc.kill('SIGTERM');
    await hangProc.exited;
    let alive = true;
    for (let i = 0; i < 30; i++) {
      try {
        process.kill(childPid, 0);
        await Bun.sleep(50);
      } catch {
        alive = false;
        break;
      }
    }
    expect(alive).toBe(false);

    // 3. Fake claude CLI with allow_tool_calls=true and max_steps=1 verifying real SDK
    // PreToolUse hook_callback ordering: 2 parallel calls in turn 1 allowed, turn 2 denied.
    const fakeClaudeHooks = path.join(tmpDir, 'fake-claude-hooks');
    await writeFile(
      fakeClaudeHooks,
      `#!/usr/bin/env bun
import { createInterface } from 'node:readline';
const rl = createInterface({ input: process.stdin });
let hookCallbackId = '';
const decisions = [];
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'control_request' && msg.request?.subtype === 'initialize') {
    const preHooks = msg.request?.hooks?.PreToolUse ?? [];
    hookCallbackId = preHooks[0]?.hookCallbackIds?.[0] ?? '';
    process.stdout.write(JSON.stringify({
      type: 'control_response',
      response: { subtype: 'success', request_id: msg.request_id, response: {} },
    }) + '\\n');
  } else if (msg.type === 'user') {
    // Emit assistant turn 1 with two tool_use blocks AND immediately send PreToolUse for both
    process.stdout.write(JSON.stringify({
      type: 'assistant',
      message: {
        id: 'msg_1',
        role: 'assistant',
        content: [
          { type: 'tool_use', id: 'tu_1', name: 'mcp__kantei__exec', input: { code: 'text(1)' } },
          { type: 'tool_use', id: 'tu_2', name: 'mcp__kantei__exec', input: { code: 'text(2)' } },
        ],
      },
      parent_tool_use_id: null,
      uuid: '00000000-0000-0000-0000-000000000010',
      session_id: 'hook-session',
    }) + '\\n');
    process.stdout.write(JSON.stringify({
      type: 'control_request',
      request_id: 'req_tu_1',
      request: {
        subtype: 'hook_callback',
        callback_id: hookCallbackId,
        input: { hook_event_name: 'PreToolUse', tool_name: 'mcp__kantei__exec', tool_input: {}, tool_use_id: 'tu_1' },
      },
    }) + '\\n');
    process.stdout.write(JSON.stringify({
      type: 'control_request',
      request_id: 'req_tu_2',
      request: {
        subtype: 'hook_callback',
        callback_id: hookCallbackId,
        input: { hook_event_name: 'PreToolUse', tool_name: 'mcp__kantei__exec', tool_input: {}, tool_use_id: 'tu_2' },
      },
    }) + '\\n');
  } else if (msg.type === 'control_response') {
    const dec = msg.response?.response?.hookSpecificOutput?.permissionDecision;
    decisions.push([msg.response?.request_id, dec]);
    if (decisions.length === 2) {
      // Emit assistant turn 2 requesting another tool call -> must be denied at max_steps=1
      process.stdout.write(JSON.stringify({
        type: 'assistant',
        message: {
          id: 'msg_2',
          role: 'assistant',
          content: [{ type: 'tool_use', id: 'tu_3', name: 'mcp__kantei__exec', input: { code: 'text(3)' } }],
        },
        parent_tool_use_id: null,
        uuid: '00000000-0000-0000-0000-000000000011',
        session_id: 'hook-session',
      }) + '\\n');
      process.stdout.write(JSON.stringify({
        type: 'control_request',
        request_id: 'req_tu_3',
        request: {
          subtype: 'hook_callback',
          callback_id: hookCallbackId,
          input: { hook_event_name: 'PreToolUse', tool_name: 'mcp__kantei__exec', tool_input: {}, tool_use_id: 'tu_3' },
        },
      }) + '\\n');
    } else if (decisions.length === 3) {
      process.stdout.write(JSON.stringify({
        type: 'result',
        subtype: 'success',
        is_error: false,
        duration_ms: 5,
        duration_api_ms: 4,
        num_turns: 2,
        result: JSON.stringify({ decisions }),
        stop_reason: 'end_turn',
        total_cost_usd: 0,
        usage: { input_tokens: 10, cache_read_input_tokens: 0, cache_creation_input_tokens: 0, output_tokens: 5 },
        modelUsage: {},
        permission_denials: [],
        uuid: '00000000-0000-0000-0000-000000000012',
        session_id: 'hook-session',
      }) + '\\n');
      rl.close();
      process.exit(0);
    }
  }
});
`,
    );
    await chmod(fakeClaudeHooks, 0o755);

    const hooksPayload: StartMessage = {
      ...startPayload,
      config: { ...startPayload.config, backend: 'claude', claude_executable: fakeClaudeHooks, max_steps: 1 },
      tools: [{ name: 'read_file', description: 'read file' }],
      allow_tool_calls: true,
      max_steps: 1,
    };
    const hooksProc = Bun.spawn(['bun', '--no-env-file', bundlePath], {
      cwd: tmpDir,
      stdin: 'pipe',
      stdout: 'pipe',
      stderr: 'pipe',
    });
    hooksProc.stdin.write(JSON.stringify(hooksPayload) + '\n');
    hooksProc.stdin.flush();

    const hooksStdout = await new Response(hooksProc.stdout).text();
    const hooksExit = await hooksProc.exited;
    expect(hooksExit).toBe(0);
    const hooksEvents = hooksStdout
      .trim()
      .split('\n')
      .filter(Boolean)
      .map(line => JSON.parse(line));
    const hooksResult = hooksEvents.find(e => e.type === 'result');
    expect(hooksResult?.budget_exhausted).toBe(true);
    expect(JSON.parse(hooksResult.text)).toEqual({
      decisions: [
        ['req_tu_1', 'allow'],
        ['req_tu_2', 'allow'],
        ['req_tu_3', 'deny'],
      ],
    });

    // 4. Fake claude CLI with allow_tool_calls=false and non-empty tools keeps MCP + PreToolUse
    // registered for cache parity, denies tool calls, and returns budget_exhausted=false.
    const fakeClaudeDisabledTools = path.join(tmpDir, 'fake-claude-disabled-tools');
    await writeFile(
      fakeClaudeDisabledTools,
      `#!/usr/bin/env bun
import { createInterface } from 'node:readline';
const rl = createInterface({ input: process.stdin });
let hookCallbackId = '';
let hasMcpConfig = false;
rl.on('line', line => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'control_request' && msg.request?.subtype === 'initialize') {
    const preHooks = msg.request?.hooks?.PreToolUse ?? [];
    hookCallbackId = preHooks[0]?.hookCallbackIds?.[0] ?? '';
    hasMcpConfig = Boolean(msg.request?.sdkMcpServers?.includes?.('kantei') || hookCallbackId);
    process.stdout.write(JSON.stringify({
      type: 'control_response',
      response: { subtype: 'success', request_id: msg.request_id, response: {} },
    }) + '\\n');
  } else if (msg.type === 'user') {
    process.stdout.write(JSON.stringify({
      type: 'control_request',
      request_id: 'req_disabled',
      request: {
        subtype: 'hook_callback',
        callback_id: hookCallbackId,
        input: { hook_event_name: 'PreToolUse', tool_name: 'mcp__kantei__exec', tool_input: {}, tool_use_id: 'tu_disabled' },
      },
    }) + '\\n');
  } else if (msg.type === 'control_response') {
    const dec = msg.response?.response?.hookSpecificOutput?.permissionDecision;
    process.stdout.write(JSON.stringify({
      type: 'result',
      subtype: 'success',
      is_error: false,
      duration_ms: 5,
      duration_api_ms: 4,
      num_turns: 2,
      result: JSON.stringify({ hasMcpConfig, dec }),
      stop_reason: 'end_turn',
      total_cost_usd: 0,
      usage: { input_tokens: 10, cache_read_input_tokens: 0, cache_creation_input_tokens: 0, output_tokens: 5 },
      modelUsage: {},
      permission_denials: [],
      uuid: '00000000-0000-0000-0000-000000000013',
      session_id: 'disabled-tools-session',
    }) + '\\n');
    rl.close();
    process.exit(0);
  }
});
`,
    );
    await chmod(fakeClaudeDisabledTools, 0o755);

    const disabledPayload: StartMessage = {
      ...startPayload,
      config: { ...startPayload.config, backend: 'claude', claude_executable: fakeClaudeDisabledTools, max_steps: 2 },
      tools: [{ name: 'read_file', description: 'read file' }],
      allow_tool_calls: false,
      max_steps: 2,
    };
    const disabledProc = Bun.spawn(['bun', '--no-env-file', bundlePath], {
      cwd: tmpDir,
      stdin: 'pipe',
      stdout: 'pipe',
      stderr: 'pipe',
    });
    disabledProc.stdin.write(JSON.stringify(disabledPayload) + '\n');
    disabledProc.stdin.flush();

    const disabledStdout = await new Response(disabledProc.stdout).text();
    const disabledExit = await disabledProc.exited;
    expect(disabledExit).toBe(0);
    const disabledEvents = disabledStdout
      .trim()
      .split('\n')
      .filter(Boolean)
      .map(line => JSON.parse(line));
    const disabledResult = disabledEvents.find(e => e.type === 'result');
    expect(disabledResult?.budget_exhausted).toBe(false);
    expect(JSON.parse(disabledResult.text)).toEqual({
      hasMcpConfig: true,
      dec: 'deny',
    });
  } finally {
    await rm(tmpDir, { recursive: true, force: true });
  }
}, 30_000);
