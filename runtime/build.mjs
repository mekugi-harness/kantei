import { build } from 'esbuild';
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
  await mkdir(dirname(spec.outfile), { recursive: true });
  const result = await build({
    entryPoints: [spec.entry],
    bundle: true,
    platform: 'node',
    target: 'node22',
    format: 'esm',
    minify: true,
    external: spec.external,
    banner: {
      js: 'import {createRequire} from "node:module"; const require=createRequire(import.meta.url);',
    },
    outfile: spec.outfile,
    write: !check,
  });
  if (check && !Buffer.from(result.outputFiles[0].contents).equals(await readFile(spec.outfile))) {
    throw new Error(`Stale ${spec.outfile}; run npm run build`);
  }
}
