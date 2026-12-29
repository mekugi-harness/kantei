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
import {
  createClient,
  type BackendContext,
  type BackendRunResult,
  type OpenAIProviderConfig,
  type StartMessage,
} from './provider.ts';
import { executeJavaScript } from './sandbox.ts';

export const EXEC_TOOL_DESCRIPTION =
  'Run raw JavaScript in a fresh QuickJS async sandbox (no Node, filesystem, network, imports, subprocesses, or console; unawaited promises are discarded) to compose the enabled read-only tools.* functions. Locate relevant symbols before reading bodies, read only needed line ranges, batch independent calls with await Promise.all(...) or await Promise.allSettled(...), and filter/slice/select fields in JS before calling text(value) to stay within the 20 KiB per-turn output cap.';

export async function runOpenAIBackend(
  start: StartMessage,
  config: OpenAIProviderConfig,
  ctx: BackendContext,
): Promise<BackendRunResult> {
  setTracingDisabled(true);
  const { client, getTurnState } = createClient(config, start.cache_key);
  const session = new MemorySession();
  const allowTools = (start.allow_tool_calls ?? true) && start.tools.length > 0;
  const maxSteps = Math.max(1, start.max_steps);
  const finalPrompt: AgentInputItem = { type: 'message', role: 'user', content: start.final_prompt };
  let calls = 0;
  let step = 0;
  let budgetExhausted = false;
  let prefixReady = false;

  const execTool = tool({
    name: 'exec',
    description: EXEC_TOOL_DESCRIPTION,
    parameters: z.object({ code: z.string() }),
    errorFunction: (_context, error) => ctx.sanitize(error instanceof Error ? error.message : error),
    execute: async ({ code }) => {
      // The reserved answer turn may consume the last lookup, not run another.
      if (!allowTools || step > maxSteps) return start.final_prompt;
      return executeJavaScript(
        code,
        start.tools.map(t => t.name),
        async (name, args, signal) => {
          calls++;
          return ctx.rpc('tool', { name, args, step }, signal);
        },
        ctx.signal,
      );
    },
  });

  const makeAgent = (withTools: boolean) =>
    new Agent({
      name: 'kantei',
      model: config.model,
      instructions: start.instructions,
      tools: start.tools.length > 0 ? [execTool] : [],
      modelSettings: {
        store: false,
        parallelToolCalls: false,
        ...(!withTools && start.tools.length > 0 ? { toolChoice: 'none' as const } : {}),
        reasoning: config.thinking_effort
          ? { effort: config.thinking_effort as any, summary: 'auto' }
          : undefined,
        providerData: {
          ...(start.cache_key ? { prompt_cache_key: start.cache_key } : {}),
          ...(config.service_tier ? { service_tier: config.service_tier } : {}),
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
        signal: ctx.signal,
        callModelInputFilter: async ({ modelData }) => {
          step++;
          if (withTools && step > maxSteps) {
            return { ...modelData, input: [...modelData.input, finalPrompt] };
          }
          return modelData;
        },
      });
      for await (const event of result) {
        if (event.type !== 'raw_model_stream_event') continue;
        // Once decoding starts, peers can reuse the prefix and routing
        // hint without waiting for the rest of this reviewer's tool loop.
        if (!prefixReady && (
          (event.data.type === 'model' && event.data.event?.type === 'response.output_item.added') ||
          event.data.type === 'output_text_delta' || event.data.type === 'response_done'
        )) {
          prefixReady = true;
          ctx.emit({ type: 'prefix_ready', turn_state: getTurnState() || undefined });
        }
        if (event.data.type === 'response_done') {
          ctx.emit({ type: 'usage', step, usage: event.data.response.usage });
        }
      }
      await result.completed;
      return typeof result.finalOutput === 'string' ? result.finalOutput : JSON.stringify(result.finalOutput);
    } catch (error) {
      if (!withTools || !(error instanceof MaxTurnsExceededError) || !error.state) throw error;
      budgetExhausted = true;
      await session.clearSession();
      await session.addItems(error.state.history);
      return generate([finalPrompt], false, 1);
    }
  }

  const initial: AgentInputItem[] = [{ type: 'message', role: 'user', content: start.user_input }];
  const text = await generate(initial, allowTools, allowTools ? maxSteps + 1 : maxSteps);
  const turnState = getTurnState();
  return {
    text,
    tool_calls: calls,
    steps: step,
    budget_exhausted: budgetExhausted,
    ...(turnState ? { turn_state: turnState } : {}),
  };
}
