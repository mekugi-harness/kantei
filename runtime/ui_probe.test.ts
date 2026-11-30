import { test, expect } from 'bun:test';
import { DOM_AUDIT_SCRIPT } from './ui_probe.ts';

test('DOM_AUDIT_SCRIPT preserves regex escapes for rgb/rgba contrast parsing', () => {
  // Extract parseRgba and execute it directly on computed RGB strings
  const match = DOM_AUDIT_SCRIPT.match(/function parseRgba\(str\) \{[\s\S]*?\n  \}/);
  expect(match).toBeTruthy();
  const parseRgba = new Function(`${match![0]}; return parseRgba;`)() as (s: string) => number[] | null;
  expect(parseRgba('rgb(200, 200, 200)')).toEqual([200, 200, 200, 1]);
  expect(parseRgba('rgba(10, 20, 30, 0.5)')).toEqual([10, 20, 30, 0.5]);
});
