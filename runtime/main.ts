import { createInterface } from 'node:readline';
import {
  Agent,
  Runner,
  MemorySession,
  OpenAIProvider,
  MaxTurnsExceededError,
  tool,
  setTracingDisabled,
  type AgentInputItem,
} from '@openai/agents';
import { z } from 'zod';
import { createClient, type ProviderConfig } from './provider.ts';
import { executeJavaScript } from './sandbox.ts';

interface ToolDef {
  name: string;
  description: string;
}

interface StartMessage {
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

const lines = createInterface({ input: process.stdin });
const controller = new AbortController();
const pending = new Map<number, { resolve: (value: unknown) => void; reject: (error: Error) => void }>();
let sequence = 0;
let activeConfig: ProviderConfig | undefined;

const emit = (value: unknown) => process.stdout.write(JSON.stringify(value) + '\n');
const sanitize = (value: unknown) =>
  [activeConfig?.api_key, activeConfig?.auth_account_id]
    .filter(Boolean)
    .reduce<string>((text, secret) => text.replaceAll(secret!, '[REDACTED]'), String(value));

function rpc(type: string, value: Record<string, unknown> = {}, signal = controller.signal): Promise<unknown> {
  signal.throwIfAborted();
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    const abort = () => {
      pending.delete(id);
      emit({ type: 'cancel-tool', id });
      reject(new Error('Operation canceled'));
    };
    signal.addEventListener('abort', abort, { once: true });
    pending.set(id, {
      resolve: result => {
        signal.removeEventListener('abort', abort);
        resolve(result);
      },
      reject: error => {
        signal.removeEventListener('abort', abort);
        reject(error);
      },
    });
    emit({ type, id, ...value });
  });
}

async function run(start: StartMessage) {
  activeConfig = start.config;
  setTracingDisabled(true);
  const { client, getTurnState } = createClient(start.config, start.cache_key);
  const session = new MemorySession();
  let calls = 0;
  let step = 0;
  let budgetExhausted = false;

  const execTool = tool({
    name: 'exec',
    description:
      'Run raw JavaScript in a fresh QuickJS async sandbox (no Node, filesystem, network, imports, subprocesses, or console; unawaited promises are discarded) to compose the enabled read-only tools.* functions. Locate relevant symbols before reading bodies, read only needed line ranges, batch independent calls with await Promise.all(...) or await Promise.allSettled(...), and filter/slice/select fields in JS before calling text(value) to stay within the 20 KiB per-turn output cap.',
    parameters: z.object({ code: z.string() }),
    errorFunction: (_context, error) => sanitize(error instanceof Error ? error.message : error),
    execute: async ({ code }) => {
      return executeJavaScript(
        code,
        start.tools.map(t => t.name),
        async (name, args, signal) => {
          calls++;
          return rpc('tool', { name, args, step }, signal);
        },
        controller.signal,
      );
    },
  });

  const outputType = start.text_format
    ? {
        type: 'json_schema' as const,
        name: start.text_format.name,
        schema: start.text_format.schema as any,
        strict: start.text_format.strict,
      }
    : undefined;

  const makeAgent = (withTools: boolean) =>
    new Agent({
      name: 'kantei',
      model: start.config.model,
      instructions: start.instructions,
      tools: start.tools.length > 0 ? [execTool] : [],
      outputType,
      modelSettings: {
        store: false,
        parallelToolCalls: false,
        ...(!withTools && start.tools.length > 0 ? { toolChoice: 'none' as const } : {}),
        reasoning: start.config.thinking_effort
          ? { effort: start.config.thinking_effort as any, summary: 'auto' }
          : undefined,
        providerData: {
          ...(start.cache_key ? { prompt_cache_key: start.cache_key } : {}),
          ...(start.config.service_tier ? { service_tier: start.config.service_tier } : {}),
        },
      },
    });

  const runner = new Runner({
    modelProvider: new OpenAIProvider({ openAIClient: client }),
    tracingDisabled: true,
  });

  async function generate(input: AgentInputItem[], withTools: boolean, maxTurns: number): Promise<string> {
    try {
      const result = await runner.run(makeAgent(withTools), input, {
        session,
        stream: true,
        maxTurns,
        signal: controller.signal,
        callModelInputFilter: async ({ modelData }) => {
          step++;
          return modelData;
        },
      });
      for await (const event of result) {
        if (event.type === 'raw_model_stream_event' && event.data.type === 'response_done') {
          emit({ type: 'usage', step, usage: event.data.response.usage });
        }
      }
      await result.completed;
      return typeof result.finalOutput === 'string' ? result.finalOutput : JSON.stringify(result.finalOutput);
    } catch (error) {
      if (!withTools || !(error instanceof MaxTurnsExceededError) || !error.state) throw error;
      budgetExhausted = true;
      await session.clearSession();
      await session.addItems(error.state.history);
      return generate([{ type: 'message', role: 'user', content: start.final_prompt }], false, 1);
    }
  }

  const initial: AgentInputItem[] = [{ type: 'message', role: 'user', content: start.user_input }];
  const allowTools = (start.allow_tool_calls ?? true) && start.tools.length > 0;
  const text = await generate(initial, allowTools, Math.max(1, start.max_steps));
  const turnState = getTurnState();
  emit({
    type: 'result',
    text,
    tool_calls: calls,
    steps: step,
    budget_exhausted: budgetExhausted,
    ...(turnState ? { turn_state: turnState } : {}),
  });
}

let started = false;
lines.on('line', line => {
  try {
    const message = JSON.parse(line);
    if (!started) {
      started = true;
      void run(message)
        .catch(error => emit({ type: 'error', message: sanitize(error?.message ?? error) }))
        .finally(() => {
          controller.abort();
          lines.close();
          process.stdin.destroy();
        });
    } else {
      const callback = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) callback?.reject(new Error(message.error));
      else callback?.resolve(message.result);
    }
  } catch {
    controller.abort(new Error('Invalid runtime protocol'));
  }
});
lines.on('close', () => controller.abort(new Error('Runtime input closed')));
