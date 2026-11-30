import os from 'node:os';
import {
  query,
  tool,
  createSdkMcpServer,
  type EffortLevel,
  type HookCallback,
  type McpSdkServerConfigWithInstance,
  type Options,
  type SDKResultMessage,
} from '@anthropic-ai/claude-agent-sdk/core';
import { z } from 'zod';
import { EXEC_TOOL_DESCRIPTION } from './openai_backend.ts';
import type {
  BackendContext,
  BackendRunResult,
  ClaudeProviderConfig,
  StartMessage,
} from './provider.ts';
import { executeJavaScript } from './sandbox.ts';

export interface AnthropicUsageLike {
  input_tokens?: number | null;
  output_tokens?: number | null;
  cache_read_input_tokens?: number | null;
  cache_creation_input_tokens?: number | null;
}

export interface NormalizedUsage {
  input_tokens: number;
  output_tokens: number;
  total_tokens: number;
  input_tokens_details: {
    cached_tokens: number;
  };
}

/**
 * Anthropic reports uncached input_tokens separately from cache_read_input_tokens and
 * cache_creation_input_tokens, whereas OpenAI includes cached tokens inside input_tokens.
 * Normalize so kantei's calc_cache_hit_pct stays in [0, 100]% across both backends.
 */
export function normalizeClaudeUsage(usage: AnthropicUsageLike | undefined | null): NormalizedUsage {
  const uncached = Math.max(0, usage?.input_tokens ?? 0);
  const cacheRead = Math.max(0, usage?.cache_read_input_tokens ?? 0);
  const cacheCreate = Math.max(0, usage?.cache_creation_input_tokens ?? 0);
  const totalInput = uncached + cacheRead + cacheCreate;
  const output = Math.max(0, usage?.output_tokens ?? 0);
  return {
    input_tokens: totalInput,
    output_tokens: output,
    total_tokens: totalInput + output,
    input_tokens_details: {
      cached_tokens: cacheRead,
    },
  };
}

export function buildClaudeQueryOptions(
  start: StartMessage,
  config: ClaudeProviderConfig,
  mcpServer: McpSdkServerConfigWithInstance | undefined,
  abortController: AbortController,
  preToolUseHook?: HookCallback,
): Options {
  const allowTools = (start.allow_tool_calls ?? true) && start.tools.length > 0;
  const maxSteps = Math.max(1, start.max_steps);

  const env: Record<string, string | undefined> = { ...process.env };
  if (config.provider_env) {
    for (const [k, v] of Object.entries(config.provider_env)) {
      if (!env[k] && v) env[k] = v;
    }
  }
  if (config.base_url) env.ANTHROPIC_BASE_URL = config.base_url;
  if (config.api_key) env.ANTHROPIC_API_KEY = config.api_key;
  if (config.auth_token) env.ANTHROPIC_AUTH_TOKEN = config.auth_token;

  return {
    tools: [],
    settingSources: [],
    permissionMode: 'dontAsk',
    allowedTools: allowTools ? ['mcp__kantei__exec'] : [],
    ...(allowTools && mcpServer ? { mcpServers: { kantei: mcpServer } } : {}),
    ...(allowTools && preToolUseHook
      ? { hooks: { PreToolUse: [{ hooks: [preToolUseHook] }] } }
      : {}),
    persistSession: false,
    cwd: os.tmpdir(),
    systemPrompt: start.instructions,
    model: config.model,
    effort: (config.thinking_effort || 'high') as EffortLevel,
    pathToClaudeCodeExecutable: config.claude_executable,
    ...(config.service_tier === 'fast' ? { settings: { fastMode: true } } : {}),
    env,
    ...(start.text_format
      ? {
          outputFormat: {
            type: 'json_schema' as const,
            schema: start.text_format.schema,
          },
        }
      : {}),
    // Reserve 1 extra turn when tools are enabled so a PreToolUse budget-exhaustion denial
    // can cleanly elicit the final tool-less JSON output within the active ephemeral session.
    maxTurns: allowTools ? maxSteps + 1 : maxSteps,
    abortController,
  };
}

function extractTextFromAssistantBlocks(content: unknown): string {
  if (!Array.isArray(content)) return '';
  const parts: string[] = [];
  for (const block of content) {
    if (block && typeof block === 'object' && (block as { type?: unknown }).type === 'text') {
      const text = (block as { text?: unknown }).text;
      if (typeof text === 'string') parts.push(text);
    }
  }
  return parts.join('');
}

export async function runClaudeBackend(
  start: StartMessage,
  config: ClaudeProviderConfig,
  ctx: BackendContext,
): Promise<BackendRunResult> {
  const allowTools = (start.allow_tool_calls ?? true) && start.tools.length > 0;
  const maxSteps = Math.max(1, start.max_steps);
  let calls = 0;
  let execInvocations = 0;
  let budgetExhausted = false;
  let lastAssistantText = '';
  const seenAssistantIds = new Set<string>();

  const queryAbort = new AbortController();
  const forwardAbort = () => queryAbort.abort(ctx.signal.reason);
  if (ctx.signal.aborted) {
    queryAbort.abort(ctx.signal.reason);
  } else {
    ctx.signal.addEventListener('abort', forwardAbort, { once: true });
  }

  const execTool = tool(
    'exec',
    EXEC_TOOL_DESCRIPTION,
    { code: z.string() },
    async ({ code }) => {
      try {
        const step = Math.max(1, seenAssistantIds.size || execInvocations);
        const text = await executeJavaScript(
          code,
          start.tools.map(t => t.name),
          async (name, args, signal) => {
            calls++;
            return ctx.rpc('tool', { name, args, step }, signal);
          },
          queryAbort.signal,
        );
        return { content: [{ type: 'text' as const, text }] };
      } catch (error) {
        const message = ctx.sanitize(error instanceof Error ? error.message : error);
        return { content: [{ type: 'text' as const, text: message }], isError: true };
      }
    },
    {
      alwaysLoad: true,
      annotations: { readOnlyHint: true },
    },
  );

  const mcpServer = allowTools
    ? createSdkMcpServer({
        name: 'kantei',
        alwaysLoad: true,
        tools: [execTool],
      })
    : undefined;

  const preToolUseHook: HookCallback | undefined = allowTools
    ? async () => {
        if (execInvocations >= maxSteps - 1) {
          budgetExhausted = true;
          return {
            hookSpecificOutput: {
              hookEventName: 'PreToolUse' as const,
              permissionDecision: 'deny' as const,
              permissionDecisionReason: start.final_prompt,
            },
          };
        }
        execInvocations++;
        return {
          hookSpecificOutput: {
            hookEventName: 'PreToolUse' as const,
            permissionDecision: 'allow' as const,
          },
        };
      }
    : undefined;

  const options = buildClaudeQueryOptions(start, config, mcpServer, queryAbort, preToolUseHook);
  const q = query({ prompt: start.user_input, options });
  const closeOnAbort = () => q.close();
  queryAbort.signal.addEventListener('abort', closeOnAbort, { once: true });

  let resultMessage: SDKResultMessage | undefined;

  try {
    for await (const msg of q) {
      if (msg.type === 'assistant') {
        if (msg.message?.id) seenAssistantIds.add(msg.message.id);
        const text = extractTextFromAssistantBlocks(msg.message?.content);
        if (text) lastAssistantText = text;
      } else if (msg.type === 'result') {
        resultMessage = msg;
      }
    }
  } finally {
    queryAbort.signal.removeEventListener('abort', closeOnAbort);
    ctx.signal.removeEventListener('abort', forwardAbort);
    q.close();
  }

  if (!resultMessage) {
    throw new Error('Claude Agent SDK exited without a result message');
  }

  const steps = resultMessage.num_turns || seenAssistantIds.size || 1;
  ctx.emit({
    type: 'usage',
    step: steps,
    usage: normalizeClaudeUsage(resultMessage.usage),
  });

  if (resultMessage.subtype === 'success') {
    if (resultMessage.is_error) {
      throw new Error(ctx.sanitize(resultMessage.result || 'Claude Agent SDK reported an error'));
    }
    const text =
      resultMessage.structured_output !== undefined
        ? JSON.stringify(resultMessage.structured_output)
        : resultMessage.result || lastAssistantText;
    return {
      text,
      tool_calls: calls,
      steps,
      budget_exhausted: budgetExhausted,
    };
  }

  if (resultMessage.subtype === 'error_max_turns') {
    budgetExhausted = true;
    if (lastAssistantText) {
      return {
        text: lastAssistantText,
        tool_calls: calls,
        steps,
        budget_exhausted: true,
      };
    }
    throw new Error('Claude Agent SDK reached max turns without emitting final output');
  }

  const detail = resultMessage.errors.length > 0 ? resultMessage.errors.join('; ') : resultMessage.subtype;
  throw new Error(ctx.sanitize(`Claude Agent SDK failed (${resultMessage.subtype}): ${detail}`));
}
