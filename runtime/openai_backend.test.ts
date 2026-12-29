import { expect, spyOn, test } from 'bun:test';
import { runOpenAIBackend } from './openai_backend.ts';
import type { OpenAIProviderConfig } from './provider.ts';

const config: OpenAIProviderConfig = {
  api_key: 'test', auth_account_id: 'fixture', base_url: 'https://chatgpt.com/test',
  model: 'fixture', service_tier: 'default', thinking_effort: 'medium', timeout_ms: 3000,
};

test('a streaming critic shares its routing hint before the first turn finishes', async () => {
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

for (const extraLookup of [false, true]) {
  test(extraLookup
    ? 'a lookup beyond the evidence budget is denied and marks the stage exhausted'
    : 'the last allowed lookup can inform a completed falsifier decision', async () => {
    const decision = '{"decision":"rejected","rejection_reason":"unreachable"}';
    const fetch = spyOn(globalThis, 'fetch').mockRejectedValue(new Error('unexpected turn'));
    const answerTurn = extraLookup ? 3 : 2;
    for (let turn = 1; turn <= answerTurn; turn++) {
      const item = turn < answerTurn ? {
        type: 'function_call', id: 'fc' + turn, call_id: 'call' + turn, name: 'exec',
        arguments: JSON.stringify({ code: 'text(await tools.read_file({path: "one.rs"}))' }),
      } : {
        type: 'message', id: 'msg', role: 'assistant',
        content: [{ type: 'output_text', text: decision, annotations: [] }],
      };
      const response = { id: 'resp' + turn, status: 'completed', output: [{ ...item, status: 'completed' }] };
      fetch.mockResolvedValueOnce(new Response('data: ' + JSON.stringify({ type: 'response.completed', response }) + '\n\n', {
        headers: { 'Content-Type': 'text/event-stream' },
      }));
    }
    const lookups: unknown[] = [];
    try {
      const result = await runOpenAIBackend({
        config, instructions: 'Review', user_input: 'Candidate #0', tools: [{ name: 'read_file' }],
        cache_key: 'fixture', max_steps: 1, final_prompt: 'Return final JSON now',
      }, config, {
        emit: () => {},
        rpc: async (type, value) => { lookups.push(value?.step); return 'guarded caller'; },
        sanitize: String, signal: AbortSignal.timeout(3000),
      });
      expect(lookups).toEqual([1]);
      expect(result).toMatchObject({
        text: decision, tool_calls: 1, steps: answerTurn, budget_exhausted: extraLookup,
      });
      const answerRequest = await new Request(...fetch.mock.calls[1]).text();
      expect(answerRequest).toContain('guarded caller');
      expect(answerRequest).toContain('Return final JSON now');
      if (extraLookup) {
        const extraction = await new Request(...fetch.mock.calls[2]).json();
        expect(extraction).toMatchObject({ tool_choice: 'none' });
      }
    } finally {
      fetch.mockRestore();
    }
  });
}
