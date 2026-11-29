// SPDX-License-Identifier: MIT OR Apache-2.0
// Bundle the extension into one file and write the notices of each bundled package.

import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import * as esbuild from 'esbuild';

const root = fileURLToPath(new URL('.', import.meta.url));
const ALLOWED_LICENCES = new Set(['MIT', 'Apache-2.0', 'BSD-2-Clause', 'BSD-3-Clause', '0BSD', 'ISC']);

const result = await esbuild.build({
  absWorkingDir: root,
  entryPoints: ['src/extension.ts'],
  outfile: 'dist/extension.js',
  bundle: true,
  platform: 'node',
  format: 'cjs',
  target: 'node18',
  external: ['vscode'],
  minify: true,
  metafile: true,
  logLevel: 'info',
});

const packages = new Set();
for (const input of Object.keys(result.metafile.inputs)) {
  const match = /^(.*node_modules\/(?:@[^/]+\/)?[^/]+)\//.exec(input);
  if (match) {
    packages.add(match[1]);
  }
}

const notices = [...packages].sort().map((directory) => {
  const base = join(root, directory);
  const manifest = JSON.parse(readFileSync(join(base, 'package.json'), 'utf8'));
  if (!ALLOWED_LICENCES.has(manifest.license)) {
    throw new Error(`Bundled package ${manifest.name} has a licence that is not allowed: ${manifest.license}`);
  }
  const files = readdirSync(base).filter((name) => /^(licen[cs]e|copying|notice|thirdpartynotices)/i.test(name));
  const text = files.map((name) => readFileSync(join(base, name), 'utf8').trim()).join('\n\n');
  return `${manifest.name} ${manifest.version} (${manifest.license})\n\n${text}`;
});

writeFileSync(join(root, 'dist/THIRD_PARTY_NOTICES.txt'), `${notices.join(`\n\n${'-'.repeat(72)}\n\n`)}\n`);
