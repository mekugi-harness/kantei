import { expect, spyOn, test } from 'bun:test';
import { runOpenAIBackend } from './openai_backend.ts';
import type { OpenAIProviderConfig } from './provider.ts';

test('a streaming critic shares its routing hint before the first turn finishes', async () => {
  const config: OpenAIProviderConfig = {
    api_key: 'test', auth_account_id: 'fixture', base_url: 'https://chatgpt.com/test',
    model: 'fixture', service_tier: 'default', thinking_effort: 'medium', timeout_ms: 3000,
  };
  const stream = new TransformStream<Uint8Array>();
  const writer = stream.writable.getWriter();
  const send = (event: object) =>
    writer.write(new TextEncoder().encode(`data: ${JSON.stringify(event)}\n\n`));
  const fetch = spyOn(globalThis, 'fetch').mockResolvedValue(new Response(stream.readable, {
    headers: { 'Content-Type': 'text/event-stream', 'x-codex-turn-state': 'route' },
  }));
  const events: unknown[] = [];
  const ready = Promise.withResolvers<void>();
  try {
    const run = runOpenAIBackend({
      config, instructions: 'Review', user_input: 'input', tools: [],
      cache_key: 'fixture', max_steps: 1, final_prompt: '',
    }, config, {
      emit: event => { events.push(event); ready.resolve(); },
      rpc: async () => { throw new Error('unexpected RPC'); },
      sanitize: String, signal: AbortSignal.timeout(3000),
    });
    const item = { type: 'message', role: 'assistant', id: 'msg', content: [] };
    await send({ type: 'response.created', response: { id: 'one' } });
    await send({ type: 'response.output_item.added', output_index: 0, item });
    await ready.promise;
    expect(events).toEqual([{ type: 'prefix_ready', turn_state: 'route' }]);

    await send({ type: 'response.completed', response: {
      id: 'one', status: 'completed', usage: { input_tokens: 10, output_tokens: 1 },
      output: [{ ...item, status: 'completed', content: [{ type: 'output_text', text: 'ok', annotations: [] }] }],
    } });
    await writer.close();
    expect((await run).text).toBe('ok');
    expect(events).toHaveLength(2);
    expect(events[1]).toMatchObject({ type: 'usage' });
  } finally {
    fetch.mockRestore();
  }
});
