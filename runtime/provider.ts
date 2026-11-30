import OpenAI from 'openai';
import { Stream } from 'openai/core/streaming';

export interface ToolDef {
  name: string;
  description: string;
}

export interface OpenAIProviderConfig {
  backend?: 'openai';
  api_key: string;
  auth_account_id: string;
  base_url: string;
  model: string;
  service_tier: string;
  thinking_effort: string;
  timeout_ms: number;
  max_steps: number;
  initial_turn_state?: string;
}

export interface ClaudeProviderConfig {
  backend: 'claude';
  claude_executable: string;
  api_key?: string;
  auth_token?: string;
  base_url?: string;
  provider_env?: Record<string, string>;
  model: string;
  service_tier: string;
  thinking_effort: string;
  timeout_ms: number;
  max_steps: number;
}

export type ProviderConfig = OpenAIProviderConfig | ClaudeProviderConfig;

export interface StartMessage {
  config: ProviderConfig;
  instructions: string;
  user_input: string;
  tools: ToolDef[];
  allow_tool_calls?: boolean;
  cache_key: string;
  max_steps: number;
  final_prompt: string;
  text_format?: {
    name: string;
    schema: Record<string, unknown>;
    strict: boolean;
  };
}

export interface BackendContext {
  emit: (value: unknown) => void;
  rpc: (type: string, value?: Record<string, unknown>, signal?: AbortSignal) => Promise<unknown>;
  sanitize: (value: unknown) => string;
  signal: AbortSignal;
}

export interface BackendRunResult {
  text: string;
  tool_calls: number;
  steps: number;
  budget_exhausted: boolean;
  turn_state?: string;
}

function normalizeUsage(response: { usage?: unknown }) {
  const usage = response.usage;
  if (!usage || typeof usage !== 'object') return;
  for (const key of ['input_tokens_details', 'output_tokens_details'] as const) {
    if (!(key in usage)) continue;
    const details = (usage as Record<string, unknown>)[key];
    if (!details || typeof details !== 'object') continue;
    (usage as Record<string, unknown>)[key] = Object.fromEntries(
      Object.entries(details).filter(([, value]) => typeof value === 'number' && Number.isFinite(value)),
    );
  }
}

export function createClient(config: OpenAIProviderConfig, cacheKey: string) {
  const codex = Boolean(config.auth_account_id) && new URL(config.base_url).origin === 'https://chatgpt.com';
  let turnState = config.initial_turn_state ?? '';
  const client: OpenAI = new OpenAI({
    apiKey: config.api_key,
    baseURL: config.base_url,
    ...(config.timeout_ms > 0 ? { timeout: config.timeout_ms } : {}),
    defaultHeaders: config.auth_account_id
      ? {
          'ChatGPT-Account-ID': config.auth_account_id,
          originator: 'codex_cli_rs',
          'User-Agent': 'codex_cli_rs',
          ...(codex && cacheKey ? { 'session-id': cacheKey, 'thread-id': cacheKey } : {}),
        }
      : {},
    fetch: async (url, init) => {
      const headers = new Headers(init?.headers);
      if (codex && turnState) headers.set('x-codex-turn-state', turnState);
      const response = await fetch(url, { ...init, headers });
      if (codex) turnState = response.headers.get('x-codex-turn-state') || turnState;
      return response;
    },
  });
  const create = client.responses.create.bind(client.responses);
  client.responses.create = ((...args: Parameters<typeof create>) =>
    create(...args)._thenUnwrap(result => {
      if (result instanceof Stream) {
        return new Stream(async function* () {
          for await (const event of result) {
            if ('response' in event) normalizeUsage(event.response);
            yield event;
          }
        }, result.controller);
      }
      normalizeUsage(result);
      return result;
    })) as typeof client.responses.create;
  return { client, getTurnState: () => turnState };
}
