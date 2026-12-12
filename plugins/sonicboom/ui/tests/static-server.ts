/**
 * Minimal host-shaped static server for the staged no-build SonicBoom UI.
 * It reproduces the desktop asset server's `__tiktools` virtual namespace;
 * browser traffic never reaches the real host.
 */

import { createServer } from 'node:http';
import { createReadStream, existsSync, statSync } from 'node:fs';
import { extname, join, normalize } from 'node:path';
import { pluginId, stagedPluginRoot, tiktoolsCheckout } from './stage-paths.ts';

const port = 4173;
const host = tiktoolsCheckout();
const hostVendor = join(host, 'crates', 'tiktools-core', 'vendor');
const cache = join(stagedPluginRoot, '.devcache');
const uiAssetRoot = join(stagedPluginRoot, 'ui');

const types = new Map([
  ['.html', 'text/html; charset=utf-8'],
  ['.js', 'text/javascript; charset=utf-8'],
  ['.css', 'text/css; charset=utf-8'],
  ['.json', 'application/json; charset=utf-8'],
  ['.svg', 'image/svg+xml'],
  ['.png', 'image/png'],
  ['.woff2', 'font/woff2'],
]);

function sendFile(response: import('node:http').ServerResponse, path: string): boolean {
  if (!existsSync(path) || !statSync(path).isFile()) return false;
  response.writeHead(200, {
    'content-type': types.get(extname(path)) ?? 'application/octet-stream',
    'access-control-allow-origin': '*',
    'cache-control': 'no-store',
  });
  createReadStream(path).pipe(response);
  return true;
}

function inside(root: string, relative: string): string | null {
  const path = normalize(join(root, relative));
  return path.startsWith(normalize(root)) ? path : null;
}

const server = createServer((request, response) => {
  const url = new URL(request.url ?? '/', 'http://127.0.0.1');
  let pathname = decodeURIComponent(url.pathname);
  if (pathname === '/') {
    response.writeHead(302, {
      location: `/${pluginId}/index.html`,
      'access-control-allow-origin': '*',
    });
    response.end();
    return;
  }
  if (pathname.startsWith(`/${pluginId}/`)) pathname = pathname.slice(pluginId.length + 1);

  if (pathname.startsWith('/__tiktools/')) {
    const resource = pathname.slice('/__tiktools/'.length);
    const candidates: string[] = [];
    if (resource === 'vue.js') candidates.push(join(hostVendor, 'vue.esm-browser.prod.js'));
    if (resource === 'broker.js') candidates.push(join(hostVendor, 'broker.js'));
    if (resource === 'sfc.css') candidates.push(join(cache, 'sfc.css'));
    if (resource === 'style.css') candidates.push(join(cache, 'style.css'));
    if (resource.startsWith('sfc/')) candidates.push(join(cache, resource));
    if (resource.startsWith('plugin-ui/')) candidates.push(join(hostVendor, resource));
    for (const candidate of candidates) {
      const path = inside(candidate.startsWith(cache) ? cache : hostVendor, candidate.slice((candidate.startsWith(cache) ? cache : hostVendor).length + 1));
      if (path && sendFile(response, path)) return;
    }
    response.writeHead(404).end('not found');
    return;
  }

  const packagePath = inside(uiAssetRoot, pathname.slice(1));
  if (packagePath && sendFile(response, packagePath)) return;
  response.writeHead(404).end('not found');
});

server.listen(port, '127.0.0.1', () => {
  console.log(`SonicBoom staged UI server listening on http://127.0.0.1:${port}`);
});
