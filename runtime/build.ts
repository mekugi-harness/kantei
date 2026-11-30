import { mkdir, readFile } from 'node:fs/promises';
import { dirname } from 'node:path';

const check = process.argv.includes('--check');
const bundles = [
  {
    entry: 'runtime/main.ts',
    outfile: 'src/dist/runtime.mjs',
    external: ['bufferutil', 'utf-8-validate'],
  },
  {
    entry: 'runtime/ui_probe.ts',
    outfile: 'src/dist/ui_probe.mjs',
    external: ['playwright-core'],
  },
];

for (const spec of bundles) {
  const result = await Bun.build({
    entrypoints: [spec.entry],
    target: 'bun',
    format: 'esm',
    minify: true,
    external: spec.external,
  });
  if (!result.success) {
    for (const log of result.logs) console.error(log);
    throw new Error(`Bun.build failed for ${spec.entry}`);
  }
  const artifact = result.outputs[0];
  if (!artifact) {
    throw new Error(`Bun.build produced no output for ${spec.entry}`);
  }
  const built = Buffer.from(await artifact.arrayBuffer());
  if (check) {
    let existing: Buffer;
    try {
      existing = await readFile(spec.outfile);
    } catch {
      throw new Error(`Missing ${spec.outfile}; run bun run build`);
    }
    if (!built.equals(existing)) {
      throw new Error(`Stale ${spec.outfile}; run bun run build`);
    }
  } else {
    await mkdir(dirname(spec.outfile), { recursive: true });
    await Bun.write(spec.outfile, built);
  }
}
