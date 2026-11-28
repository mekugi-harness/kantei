import test from 'node:test';
import assert from 'node:assert/strict';
import { DOM_AUDIT_SCRIPT } from './ui_probe.ts';

test('DOM_AUDIT_SCRIPT preserves regex escapes for rgb/rgba contrast parsing', () => {
  // Extract parseRgba and execute it directly on computed RGB strings
  const match = DOM_AUDIT_SCRIPT.match(/function parseRgba\(str\) \{[\s\S]*?\n  \}/);
  assert.ok(match, 'parseRgba function should be present in DOM_AUDIT_SCRIPT');
  const parseRgba = new Function(`${match[0]}; return parseRgba;`)() as (s: string) => number[] | null;
  assert.deepEqual(parseRgba('rgb(200, 200, 200)'), [200, 200, 200, 1]);
  assert.deepEqual(parseRgba('rgba(10, 20, 30, 0.5)'), [10, 20, 30, 0.5]);
});
