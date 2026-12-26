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
    cached_tokens: number | null;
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
      cached_tokens: usage?.cache_read_input_tokens == null ? null : cacheRead,
    },
  };
}

export interface ClaudeTurnBudgetGuard {
  recordAssistantMessage: (messageId: string | undefined, content: unknown) => void;
  evaluatePreToolUse: (toolUseId: string | undefined) => {
    decision: 'allow' | 'deny';
    reason?: string;
  };
  isBudgetExhausted: () => boolean;
  assistantTurnCount: () => number;
}

/**
 * Enforces the model-turn evidence budget per assistant turn rather than per individual
 * tool call. Multiple Code Mode calls in the same assistant turn share one turn key, and
 * up to maxSteps assistant turns may execute tools before any further tool turn is denied
 * with finalPrompt so the model can emit its final JSON in the reserved extraction turn.
 */
export function createClaudeTurnBudgetGuard(
  maxSteps: number,
  finalPrompt: string,
): ClaudeTurnBudgetGuard {
  const limit = Math.max(1, maxSteps);
  const seenAssistantIds = new Set<string>();
  const toolUseToTurnId = new Map<string, string>();
  const allowedTurnIds = new Set<string>();
  let fallbackCounter = 0;
  let budgetExhausted = false;

  return {
    recordAssistantMessage(messageId, content) {
      if (messageId) seenAssistantIds.add(messageId);
      if (!messageId || !Array.isArray(content)) return;
      for (const block of content) {
        if (
          block &&
          typeof block === 'object' &&
          (block as { type?: unknown }).type === 'tool_use' &&
          typeof (block as { id?: unknown }).id === 'string'
        ) {
          toolUseToTurnId.set((block as { id: string }).id, messageId);
        }
      }
    },
    evaluatePreToolUse(toolUseId) {
      const turnId =
        (toolUseId ? toolUseToTurnId.get(toolUseId) : undefined) ??
        `fallback-turn-${++fallbackCounter}`;
      if (allowedTurnIds.has(turnId)) {
        return { decision: 'allow' };
      }
      if (allowedTurnIds.size >= limit) {
        budgetExhausted = true;
        return { decision: 'deny', reason: finalPrompt };
      }
      allowedTurnIds.add(turnId);
      return { decision: 'allow' };
    },
    isBudgetExhausted: () => budgetExhausted,
    assistantTurnCount: () => seenAssistantIds.size,
  };
}

export function buildClaudeQueryOptions(
  start: StartMessage,
  config: ClaudeProviderConfig,
  mcpServer: McpSdkServerConfigWithInstance | undefined,
  abortController: AbortController,
  preToolUseHook?: HookCallback,
): Options {
  const hasTools = start.tools.length > 0;
  const allowTools = (start.allow_tool_calls ?? true) && hasTools;
  const includeMcpTools = hasTools && Boolean(mcpServer);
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
    allowedTools: includeMcpTools ? ['mcp__kantei__exec'] : [],
    ...(includeMcpTools && mcpServer ? { mcpServers: { kantei: mcpServer } } : {}),
    ...(includeMcpTools && preToolUseHook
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
    // Allow up to maxSteps evidence turns plus a final answer turn (and 1 extra turn if a
    // tool call on turn maxSteps+1 is denied by PreToolUse to elicit final JSON cleanly).
    // When tools are registered only for prompt-cache prefix parity (allowTools=false), keep
    // at least 2 turns so a denied tool attempt still has a turn to emit final JSON.
    maxTurns: allowTools ? maxSteps + 2 : hasTools ? Math.max(2, maxSteps) : maxSteps,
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
  const hasTools = start.tools.length > 0;
  const allowTools = (start.allow_tool_calls ?? true) && hasTools;
  const maxSteps = Math.max(1, start.max_steps);
  const budgetGuard = createClaudeTurnBudgetGuard(maxSteps, start.final_prompt);
  let calls = 0;
  let lastAssistantText = '';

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
      if (!allowTools) {
        return {
          content: [
            {
              type: 'text' as const,
              text: 'Tool calls are disabled for this stage. Emit your final strict JSON output directly.',
            },
          ],
          isError: true,
        };
      }
      try {
        const step = Math.max(1, budgetGuard.assistantTurnCount());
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

  // Register the MCP server whenever tools are configured so stages with allow_tool_calls=false
  // (e.g. subtractive_auditor) keep the exact same Anthropic prompt-cache prefix as critic stages.
  const mcpServer = hasTools
    ? createSdkMcpServer({
        name: 'kantei',
        alwaysLoad: true,
        tools: [execTool],
      })
    : undefined;

  const preToolUseHook: HookCallback | undefined = hasTools
    ? async input => {
        if (!allowTools) {
          return {
            hookSpecificOutput: {
              hookEventName: 'PreToolUse' as const,
              permissionDecision: 'deny' as const,
              permissionDecisionReason:
                'Tool calls are disabled for this stage. Emit your final strict JSON output directly.',
            },
          };
        }
        // Yield a macrotask so any already-buffered assistant message in the SDK stream
        // is consumed by the for-await loop before evaluating per-turn tool budgets.
        await new Promise<void>(resolve => setImmediate(resolve));
        const toolUseId =
          input && typeof input === 'object' && 'tool_use_id' in input
            ? String((input as { tool_use_id?: unknown }).tool_use_id ?? '')
            : undefined;
        const verdict = budgetGuard.evaluatePreToolUse(toolUseId || undefined);
        if (verdict.decision === 'deny') {
          return {
            hookSpecificOutput: {
              hookEventName: 'PreToolUse' as const,
              permissionDecision: 'deny' as const,
              permissionDecisionReason: verdict.reason ?? start.final_prompt,
            },
          };
        }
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
  const meteredMessages = new Set<string>();

  try {
    for await (const msg of q) {
      if (msg.type === 'assistant') {
        budgetGuard.recordAssistantMessage(msg.message?.id, msg.message?.content);
        // SDK assistant blocks can repeat the same message's counters.
        const { id, usage } = msg.message;
        if (id && usage && !meteredMessages.has(id)) {
          meteredMessages.add(id);
          ctx.emit({ type: 'usage', usage: normalizeClaudeUsage(usage) });
        }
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

  const steps = resultMessage.num_turns || budgetGuard.assistantTurnCount() || 1;
  if (resultMessage.usage) {
    ctx.emit({
      type: 'usage',
      step: steps,
      cumulative: true,
      usage: normalizeClaudeUsage(resultMessage.usage),
    });
  }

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
      budget_exhausted: budgetGuard.isBudgetExhausted(),
    };
  }

  if (resultMessage.subtype === 'error_max_turns') {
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
