async function brotliDecoder() {
  try {
    return new DecompressionStream('brotli');
  } catch {
    const brotli = await import('./brotli/pkg/brotli_dec_wasm.js');
    await brotli.default();
    const stream = new brotli.DecompressStream();
    const codes = brotli.BrotliStreamResultCode;
    let code;
    return new TransformStream({
      transform(chunk, controller) {
        do {
          const result = stream.decompress(chunk, 128 * 1024);
          controller.enqueue(result.buf);
          chunk = chunk.subarray(result.input_offset);
          code = result.code;
          result.free();
        } while (code === codes.NeedsMoreOutput);
      },
      flush() {
        stream.free();
        if (code !== codes.ResultSuccess) throw new Error('Incomplete Brotli stream.');
      },
    });
  }
}

export async function selectViewer(assets) {
  try {
    return { ...assets.brotli, decoder: await brotliDecoder() };
  } catch {
    return assets.native;
  }
}

// Resume only the explicitly compressed file. HTTP ranges on a gzip response
// count encoded bytes, while fetch exposes decoded bytes to JavaScript.
async function* download(url, asset, onProgress, onRetry) {
  let received = 0;
  for (let attempt = 0; ; attempt++) {
    const offset = asset.decoder ? received : 0;
    const abort = new AbortController();
    let timer;
    function watch() {
      clearTimeout(timer);
      timer = setTimeout(() => abort.abort(), 60000);
    }
    watch();
    try {
      const response = await fetch(url, {
        signal: abort.signal,
        headers: offset ? { Range: `bytes=${offset}-` } : {},
      });
      if (response.status === 206) {
        if (response.headers.get('Content-Range') !== `bytes ${offset}-${asset.size - 1}/${asset.size}`) {
          throw new Error('Unexpected viewer download range.');
        }
      } else if (response.status !== 200) {
        throw new Error(`Viewer download failed (${response.status}).`);
      }
      let skip = response.status === 200 ? received : 0;
      for await (const chunk of response.body) {
        watch();
        const bytes = chunk.subarray(skip);
        skip = Math.max(0, skip - chunk.length);
        if (!bytes.length) continue;
        received += bytes.length;
        if (received > asset.size) throw new Error('Unexpected viewer download size.');
        onProgress(received, asset.size);
        yield bytes;
      }
      if (received !== asset.size) throw new Error('Incomplete viewer download.');
      return;
    } catch (error) {
      if (attempt >= 2) throw error;
      onRetry(attempt + 1);
    } finally {
      clearTimeout(timer);
    }
    await new Promise(resolve => setTimeout(resolve, 500 * 2 ** attempt));
  }
}

export function viewerResponse(url, asset, onProgress, onRetry, onComplete, onFailure) {
  const chunks = download(url, asset, onProgress, onRetry);
  const body = new ReadableStream({
    async pull(controller) {
      // Streaming WebAssembly compilation hides the HTTP error behind a generic stream failure.
      const { done, value } = await chunks.next().catch(error => {
        onFailure?.(error);
        throw error;
      });
      if (done) {
        controller.close();
        onComplete();
      } else {
        controller.enqueue(value);
      }
    },
    cancel: () => chunks.return(),
  });
  return new Response(asset.decoder ? body.pipeThrough(asset.decoder) : body, {
    headers: { 'Content-Type': 'application/wasm' },
  });
}
