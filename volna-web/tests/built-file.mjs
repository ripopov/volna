import { stat } from 'node:fs/promises';
import { isAbsolute, relative, resolve, sep } from 'node:path';

export const base = `/${(process.env.APP_BASE || '/').split('/').filter(Boolean).join('/')}`.replace(/\/$/, '') + '/';

export async function builtFile(root, path) {
  if (!path.startsWith(base)) throw new Error('outside base');
  let file = resolve(root, path.slice(base.length));
  const withinRoot = relative(root, file);
  if (isAbsolute(withinRoot) || withinRoot === '..' || withinRoot.startsWith('..' + sep)) {
    throw new Error('outside output');
  }
  if ((await stat(file)).isDirectory()) file += '/index.html';
  return file;
}
