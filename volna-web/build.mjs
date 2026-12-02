import { cp, mkdir, rm } from 'node:fs/promises';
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

await buildWebViewer(fileURLToPath(new URL('viewer/pkg/', dist)));
await buildWebConverter(fileURLToPath(new URL('viewer/converter/', dist)));
