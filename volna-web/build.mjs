import { createHash } from 'node:crypto';
import { brotliCompressSync, constants } from 'node:zlib';
import { cp, mkdir, readFile, readdir, rename, rm, stat, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { buildWebConverter, buildWebViewer } from '../volna/tools/build-web.mjs';

const dist = new URL('./dist/', import.meta.url);
await rm(dist, { recursive: true, force: true });
await cp(new URL('./public/', import.meta.url), dist, { recursive: true });
await cp(new URL('../docs/design-system/', import.meta.url), new URL('design-system/', dist), {
  recursive: true,
  filter: source => !source.endsWith('.md'),
});

await mkdir(new URL('examples/', dist), { recursive: true });
for (const name of ['landing.vtr', 'landing-page.volna.json']) {
  await cp(new URL(`../volna/examples/${name}`, import.meta.url), new URL(`examples/${name}`, dist));
}

await buildWebViewer(fileURLToPath(new URL('viewer/pkg/', dist)), { optimizeForSize: true });
await buildWebConverter(fileURLToPath(new URL('viewer/converter/', dist)));

const decoder = new URL('node_modules/brotli-dec-wasm/', import.meta.url);
for (const path of ['LICENSE-MIT.txt', 'pkg/brotli_dec_wasm.js', 'pkg/brotli_dec_wasm_bg.wasm']) {
  await cp(new URL(path, decoder), new URL('viewer/brotli/' + path, dist));
}

const wasmPath = new URL('viewer/pkg/volna_bg.wasm', dist);
const wasm = await readFile(wasmPath);
const brotli = brotliCompressSync(wasm, { params: { [constants.BROTLI_PARAM_QUALITY]: 8 } });
function asset(bytes, extension) {
  const digest = createHash('sha256').update(bytes).digest('hex').slice(0, 20);
  return { path: `viewer/pkg/volna-${digest}.${extension}`, size: bytes.length };
}
const assets = { native: asset(wasm, 'wasm'), brotli: asset(brotli, 'bin') };
await rename(wasmPath, new URL(assets.native.path, dist));
await writeFile(new URL(assets.brotli.path, dist), brotli);
await writeFile(new URL('viewer/assets.js', dist), `export const assets = ${JSON.stringify(assets)};\n`);
console.log(`Viewer: ${wasm.length} bytes, ${brotli.length} bytes with Brotli`);

// Changing any shipped file must trigger the browser's service worker update check.
const release = createHash('sha256');
const paths = [];
for (const path of (await readdir(dist, { recursive: true })).sort()) {
  const file = new URL(path, dist);
  if (!(await stat(file)).isFile()) continue;
  release.update(path).update(await readFile(file));
  paths.push(path);
}
const worker = new URL('isolation-worker.js', dist);
const config = { version: release.digest('hex').slice(0, 20), paths, assets };
await writeFile(worker, `const release = ${JSON.stringify(config)};\n${await readFile(worker, 'utf8')}`);
