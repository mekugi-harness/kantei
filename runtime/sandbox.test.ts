import test from 'node:test';
import assert from 'node:assert/strict';
import { executeJavaScript } from './sandbox.ts';

test('executes concurrent read-only tool calls via Promise.all', async () => {
  const seen: string[] = [];
  const out = await executeJavaScript(
    `
      const [a, b] = await Promise.all([
        tools.read_file({ path: 'a.rs' }),
        tools.read_file({ path: 'b.rs' }),
      ]);
      text({ a, b });
    `,
    ['read_file'],
    async (name, args) => {
      seen.push(`${name}:${(args as { path: string }).path}`);
      return { ok: true, path: (args as { path: string }).path };
    },
    new AbortController().signal,
  );
  assert.deepEqual(seen.sort(), ['read_file:a.rs', 'read_file:b.rs']);
  assert.deepEqual(JSON.parse(out), {
    a: { ok: true, path: 'a.rs' },
    b: { ok: true, path: 'b.rs' },
  });
});

test('rejects unknown tools', async () => {
  await assert.rejects(
    executeJavaScript(
      `await tools.read_file({}); await __call('shell', '{}');`,
      ['read_file'],
      async () => ({ ok: true }),
      new AbortController().signal,
    ),
    /Unknown tool: shell/,
  );
});

test('enforces default 20 KiB output cap', async () => {
  const ok = await executeJavaScript(
    `text('a'.repeat(20 * 1024 - 1));`,
    [],
    async () => ({ ok: true }),
    new AbortController().signal,
  );
  assert.equal(ok.length, 20 * 1024 - 1);

  await assert.rejects(
    executeJavaScript(
      `text('a'.repeat(20 * 1024));`,
      [],
      async () => ({ ok: true }),
      new AbortController().signal,
    ),
    /JavaScript output limit exceeded \(20480 bytes\); filter\/slice results in JS before calling text\(\.\.\.\)/,
  );
});
