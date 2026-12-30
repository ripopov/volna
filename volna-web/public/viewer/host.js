import { ensureIsolation } from '../isolation.js';
import { Conversion, conversionStatus } from './conversion.js';
import { assets } from './assets.js';
import { selectViewer, viewerResponse } from './startup.js';

const base = new URL('../', import.meta.url);
const status = document.getElementById('viewer-status');
const statusText = document.getElementById('viewer-message');
const startupProgress = document.getElementById('startup-progress');
const importProgress = document.getElementById('import-progress');
const error = document.getElementById('viewer-error');
const fileInput = document.getElementById('recording-file');
const workspaceInput = document.createElement('input');
workspaceInput.type = 'file';
workspaceInput.accept = '.volna.json,application/json';
workspaceInput.hidden = true;
workspaceInput.setAttribute('aria-label', 'Open a Volna workspace');
document.body.append(workspaceInput);
const sampleUrl = new URL('examples/landing.vtr', base);
const sampleWorkspaceUrl = new URL('examples/landing-page.volna.json', base);
let viewer;
let pendingLocal = null;
let pendingSample = false;
let currentTraceUri = null;
const conversion = new Conversion();
const cancelImport = document.getElementById('cancel-import');
let openRequest = 0;
let openAbort;
const labelViewerInputs = () => {
  document.querySelectorAll('textarea:not([aria-label])').forEach(input => {
    input.setAttribute('aria-label', 'Viewer text input');
  });
};
new MutationObserver(labelViewerInputs).observe(document.body, { childList: true, subtree: true });
let startupTimer;
function startupStage(message) {
  clearTimeout(startupTimer);
  if (statusText.textContent !== message) statusText.textContent = message;
  startupTimer = setTimeout(() => {
    statusText.textContent = message + ' Taking longer than usual. You can keep waiting or reload.';
  }, 30000);
}

function showError(message) {
  startupProgress.hidden = true;
  importProgress.hidden = true;
  error.textContent = message;
  error.hidden = false;
  status.hidden = true;
}

function bytesContent(bytes) {
  return { status: 'bytes', value: Array.from(bytes) };
}

function candidates(traceUri, sidecarBytes, workspaceUri = `${traceUri}.volna.json`) {
  const key = `volna.workspace.${traceUri}`;
  let saved = null;
  if (!sidecarBytes) {
    try { saved = localStorage.getItem(key); } catch {}
  }
  return {
    sidecar: {
      target: { kind: 'file', uri: workspaceUri },
      content: sidecarBytes ? bytesContent(sidecarBytes) : { status: 'missing' },
      writable: false,
    },
    fallback: {
      target: { kind: 'storage', key },
      content: saved ? bytesContent(new TextEncoder().encode(saved)) : { status: 'missing' },
      writable: true,
    },
  };
}

function beginOpen() {
  conversion.cancel();
  openAbort?.abort();
  openAbort = new AbortController();
  pendingLocal = null;
  pendingSample = false;
  cancelImport.hidden = true;
  importProgress.hidden = true;
  delete document.body.dataset.localTraceOpened;
  delete document.body.dataset.workspaceRestored;
  window.volnaCurrentState = '';
  error.hidden = true;
  return ++openRequest;
}

async function openSample() {
  const request = beginOpen();
  statusText.textContent = 'Loading the sample recording and workspace…';
  status.hidden = false;
  error.hidden = true;
  try {
    const [traceResponse, workspaceResponse] = await Promise.all([
      fetch(sampleUrl, { signal: openAbort.signal }), fetch(sampleWorkspaceUrl, { signal: openAbort.signal }),
    ]);
    if (!traceResponse.ok || !workspaceResponse.ok) throw new Error('Sample files are unavailable.');
    const [trace, workspace] = await Promise.all([
      traceResponse.arrayBuffer(), workspaceResponse.arrayBuffer(),
    ]);
    if (request !== openRequest) return;
    currentTraceUri = sampleUrl.href;
    viewer.open_resource('landing.vtr', new Uint8Array(trace), JSON.stringify({
      traceUri: sampleUrl.href,
      candidates: candidates(sampleUrl.href, new Uint8Array(workspace), sampleWorkspaceUrl.href),
    }));
    pendingSample = true;
    statusText.textContent = 'Opening the sample workspace…';
  } catch (cause) {
    if (request !== openRequest) return;
    pendingSample = false;
    showError(`Could not load the sample: ${cause.message}`);
  }
}

function showConversion(name, snapshot) {
  statusText.textContent = `${name}: ${conversionStatus(snapshot)}`;
  importProgress.hidden = false;
  const fraction = snapshot.phase === 'complete' ? 1 : snapshot.total ? snapshot.completed / snapshot.total : null;
  if (fraction === null) {
    importProgress.removeAttribute('aria-valuenow');
    importProgress.style.removeProperty('--progress');
  } else {
    importProgress.setAttribute('aria-valuenow', String(Math.floor(fraction * 100)));
    importProgress.style.setProperty('--progress', `${fraction * 100}%`);
  }
}

async function openFile(file) {
  if (!file) return;
  const request = beginOpen();
  statusText.textContent = `Opening ${file.name}…`;
  status.hidden = false;
  error.hidden = true;
  try {
    const waveform = /\.(fst|vcd)(\.gz)?$/i.test(file.name);
    const direct = waveform || /\.vtr$/i.test(file.name);
    if (waveform && file.size > 256 * 1024 * 1024) {
      throw new Error('The recording exceeds the browser input limit (256 MiB). Use the native app for larger recordings.');
    }
    if (!direct && !/\.(kanata|log)(\.gz)?$/i.test(file.name)) {
      throw new Error('Choose a VTR, FST, Kanata, LOG, or VCD recording.');
    }
    cancelImport.hidden = direct;
    if (!direct) showConversion(file.name, {
      version: 1, phase: 'preparing', completed: 0, total: null, input_bytes: file.size, output_bytes: 0,
    });
    const bytes = direct ? new Uint8Array(await file.arrayBuffer()) : await conversion.run(file, snapshot => {
      if (request === openRequest) showConversion(file.name, snapshot);
    });
    if (request !== openRequest) return;
    cancelImport.hidden = true;
    importProgress.hidden = true;
    statusText.textContent = `Opening ${file.name}…`;
    const traceUri = new URL(`local/${encodeURIComponent(file.name)}`, base).href;
    pendingLocal = file.name;
    currentTraceUri = traceUri;
    viewer.open_resource(file.name, bytes, JSON.stringify({
      traceUri, candidates: candidates(traceUri),
    }));
  } catch (cause) {
    if (request !== openRequest) return;
    pendingLocal = null;
    cancelImport.hidden = true;
    showError(`Could not open ${file.name}: ${cause.message}`);
  }
}

cancelImport.addEventListener('click', () => {
  beginOpen();
  statusText.textContent = 'Import cancelled.';
  status.hidden = false;
});
window.addEventListener('pagehide', () => { beginOpen(); });

window.volnaOpen = () => fileInput.click();
fileInput.addEventListener('change', () => {
  void openFile(fileInput.files[0]);
  fileInput.value = '';
});
workspaceInput.addEventListener('change', async () => {
  const file = workspaceInput.files[0];
  workspaceInput.value = '';
  if (!file || !currentTraceUri) return;
  try {
    viewer.workspace_message(JSON.stringify({
      type: 'workspace',
      candidate: {
        target: { kind: 'file', uri: `${currentTraceUri}.volna.json` },
        content: bytesContent(new Uint8Array(await file.arrayBuffer())),
        writable: false,
      },
    }));
  } catch (cause) { showError(`Could not open workspace: ${cause.message}`); }
});
document.getElementById('open-recording')?.addEventListener('click', window.volnaOpen);
document.getElementById('load-sample')?.addEventListener('click', () => void openSample());

window.volnaWorkspace = json => {
  const message = JSON.parse(json);
  if (message.type === 'workspace') {
    let failure = null;
    try {
      if (message.ticket.target.kind === 'storage') {
        localStorage.setItem(message.ticket.target.key, message.json);
      } else {
        const url = URL.createObjectURL(new Blob([message.json], { type: 'application/json' }));
        const link = document.createElement('a');
        link.href = url;
        link.download = `${decodeURIComponent(new URL(message.ticket.target.uri).pathname.split('/').pop())}`;
        link.click();
        setTimeout(() => URL.revokeObjectURL(url), 60000);
      }
    } catch (cause) { failure = `Workspace storage failed: ${cause.message}`; }
    viewer.workspace_message(JSON.stringify({ type: 'saved', ticket: message.ticket, error: failure }));
  } else if (message.type === 'traceOpened' && pendingLocal && message.traceUri === currentTraceUri) {
    document.body.dataset.localTraceOpened = pendingLocal;
    pendingLocal = null;
    status.hidden = true;
  } else if (message.type === 'closeTrace' && message.traceUri === currentTraceUri) {
    pendingLocal = null;
    currentTraceUri = null;
    status.hidden = true;
    delete document.body.dataset.localTraceOpened;
  } else if (message.type === 'openError' && pendingLocal) {
    showError(`Could not open ${pendingLocal}: ${message.text}`);
    pendingLocal = null;
    currentTraceUri = null;
  } else if (message.type === 'notice') {
    showError(message.text);
  } else if (message.type === 'openWorkspace') {
    if (currentTraceUri) workspaceInput.click();
    else showError('Open a recording before opening its workspace.');
  } else if (message.type === 'saveWorkspaceAs') {
    if (currentTraceUri) viewer.workspace_message(JSON.stringify({
      type: 'workspaceDestination',
      target: { kind: 'file', uri: `${currentTraceUri}.volna.json` },
    }));
    else showError('Open a recording before saving its workspace.');
  }
};

window.volnaReady = () => {
  navigator.serviceWorker?.controller?.postMessage('viewer-ready');
  clearTimeout(startupTimer);
  startupProgress.hidden = true;
  status.hidden = true;
  const actions = document.getElementById('viewer-actions');
  actions.querySelectorAll('button').forEach(button => { button.disabled = false; });
  new ResizeObserver(([entry]) => {
    const inline = status.hidden && error.hidden;
    viewer.set_statusbar_inset(inline ? entry.borderBoxSize[0].inlineSize : 0);
  }).observe(actions, { box: 'border-box' });
  if (document.body.dataset.sample === 'true') void openSample();
};

window.volnaViewerState = state => {
  window.volnaCurrentState = state;
  if (pendingSample && /^panel=\d+ pipeline .* ready /m.test(state)
      && /^panel=\d+ transaction .* ready /m.test(state)
      && /^panel=\d+ table .*rows=[1-9]\d*/m.test(state)) {
    pendingSample = false;
    status.hidden = true;
    document.body.dataset.workspaceRestored = 'true';
  }
};

let downloadFailure;
try {
  startupStage('Preparing the Volna viewer…');
  await ensureIsolation(new URL(assets.brotli.path, base).href);
  if (!crossOriginIsolated || typeof SharedArrayBuffer === 'undefined') {
    throw new Error('Background workers require HTTPS and cross-origin isolation. Configure Cross-Origin-Opener-Policy: same-origin and Cross-Origin-Embedder-Policy: require-corp.');
  }
  if (typeof Atomics.waitAsync !== 'function') {
    throw new Error('Background workers require Atomics.waitAsync. Update to a browser that supports it.');
  }
  startupStage('Preparing the viewer download…');
  const [module, asset] = await Promise.all([
    import(new URL('viewer/pkg/volna.js', base)),
    selectViewer(assets),
  ]);
  viewer = module;
  const downloading = `Downloading the Volna viewer… ${(asset.size / 1e6).toFixed(2)} MB`;
  startupStage(downloading);
  const url = new URL(asset.path, base);
  const start = performance.now();
  let lastProgress = -1;
  const wasm = viewerResponse(url, asset, (received, total) => {
    const progress = Math.floor(received / total * 100);
    if (lastProgress === progress) return;
    lastProgress = progress;
    const elapsed = (performance.now() - start) / 1000;
    const rate = received / elapsed;
    const estimate = elapsed > 1 && received > 0.05 * total
      ? ` · ${(rate / 1e6).toFixed(2)} MB/s · ~${Math.ceil((total - received) / rate)} s left` : '';
    startupStage(`${downloading} · ${progress}%${estimate}`);
    startupProgress.setAttribute('aria-valuenow', String(progress));
    startupProgress.style.setProperty('--progress', `${progress}%`);
  }, attempt => {
    lastProgress = -1;
    startupStage(`Download interrupted. Retrying (${attempt}/2)…`);
  }, () => {
    startupStage('Starting the Volna viewer…');
    startupProgress.removeAttribute('aria-valuenow');
    startupProgress.style.removeProperty('--progress');
  }, error => { downloadFailure = error; });
  await viewer.default({ module_or_path: wasm });
} catch (cause) {
  clearTimeout(startupTimer);
  const retry = document.getElementById('retry-startup');
  retry.hidden = false;
  retry.onclick = () => location.reload();
  showError(`The viewer could not start: ${(downloadFailure ?? cause).message}`);
}
