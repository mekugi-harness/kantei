import os from 'node:os';
import { test, expect } from 'bun:test';
import { createSdkMcpServer, tool } from '@anthropic-ai/claude-agent-sdk/core';
import { z } from 'zod';
import { buildClaudeQueryOptions, normalizeClaudeUsage } from './claude_backend.ts';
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
  const cacheHitPct = (normalized.input_tokens_details.cached_tokens / normalized.input_tokens) * 100;
  expect(cacheHitPct).toBeLessThanOrEqual(100);
  expect(cacheHitPct).toBe(80);
});

test('normalizeClaudeUsage handles missing/zero fields safely', () => {
  expect(normalizeClaudeUsage(undefined)).toEqual({
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    input_tokens_details: { cached_tokens: 0 },
  });
  expect(normalizeClaudeUsage({ input_tokens: 50, cache_read_input_tokens: 500, output_tokens: 20 })).toEqual({
    input_tokens: 550,
    output_tokens: 20,
    total_tokens: 570,
    input_tokens_details: { cached_tokens: 500 },
  });
});

test('buildClaudeQueryOptions enforces read-only lockdown, fastMode, outputFormat, and env', () => {
  const config: ClaudeProviderConfig = {
    backend: 'claude',
    claude_executable: '/usr/local/bin/claude',
    api_key: 'sk-ant-test',
    base_url: 'https://anthropic-proxy.example.com',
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
  expect(opts.mcpServers).toEqual({ kantei: dummyServer });
  expect(opts.maxTurns).toBe(13);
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
    tools: [{ name: 'read_file', description: 'read file' }],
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
