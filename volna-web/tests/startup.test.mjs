import assert from 'node:assert/strict';
import { test } from 'node:test';
import { brotliCompressSync } from 'node:zlib';
import { viewerResponse, selectViewer } from '../public/viewer/startup.js';

const source = new TextEncoder().encode('Volna viewer test payload');
const compressed = brotliCompressSync(source);
const assets = { native: { size: source.length }, brotli: { size: compressed.length } };

for (const ranges of [true, false]) {
  test(`an interrupted viewer download recovers when the server ${ranges ? 'supports' : 'ignores'} ranges`, async t => {
    const asset = await selectViewer(assets);
    const bytes = asset.decoder ? compressed : source;
    let first = true;
    t.mock.method(globalThis, 'fetch', async (_, { headers }) => {
      if (first) {
        first = false;
        return new Response(bytes.slice(0, 5));
      }
      if (ranges && headers.Range) {
        const start = Number(headers.Range.match(/\d+/)[0]);
        return new Response(bytes.slice(start), {
          status: 206,
          headers: { 'Content-Range': `bytes ${start}-${bytes.length - 1}/${bytes.length}` },
        });
      }
      return new Response(bytes);
    });
    const events = [];
    const response = viewerResponse('viewer', asset, (count, total) => events.push(count / total),
      () => events.push('retry'), () => events.push('starting'));
    assert.equal(response.headers.get('content-type'), 'application/wasm');
    assert.deepEqual(new Uint8Array(await response.arrayBuffer()), source);
    assert.deepEqual(events, [5 / bytes.length, 'retry', 1, 'starting']);
  });
}

test('a missing viewer reports the HTTP failure after retries', async t => {
  t.mock.method(globalThis, 'fetch', async () => new Response(null, { status: 404 }));
  const response = viewerResponse('viewer', assets.native, () => {}, () => {}, () => {});
  await assert.rejects(response.arrayBuffer(), /404/);
});
