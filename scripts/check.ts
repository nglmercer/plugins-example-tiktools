/**
 * Repository-level checks that need no TikTools checkout: every package has
 * a well-formed manifest with a unique id, and ids/versions keep the shapes
 * TikTools accepts. Full manifest validation runs in TikTools itself
 * (`tiktools-plugin validate`) or through the host loader.
 */
import { readdir, readFile, stat } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { metaDriftFromHost, PLUGIN_UI_CSP, policiesEqual } from './lib/plugin-csp.ts';

const root = resolve(import.meta.dir, '..');
// Same contract as TikTools' is_valid_plugin_id and plugin.schema.json.
const ID = /^[a-z][a-z0-9._-]{1,127}$/;
const SEMVER = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;
const RUNTIMES = new Set(['native', 'process', 'wasm', 'napi-vm', 'declarative']);

const seen = new Map<string, string>();
const problems: string[] = [];
for (const entry of await readdir(join(root, 'plugins'), { withFileTypes: true })) {
  if (!entry.isDirectory()) continue;
  const manifestPath = join(root, 'plugins', entry.name, 'plugin.json');
  if (!(await stat(manifestPath).catch(() => null))) {
    problems.push(`plugins/${entry.name} has no plugin.json`);
    continue;
  }
  const manifest = JSON.parse(await readFile(manifestPath, 'utf8')) as Record<string, unknown>;
  const id = String(manifest.id ?? '');
  if (!ID.test(id)) problems.push(`plugins/${entry.name}: invalid id ${JSON.stringify(id)}`);
  if (!SEMVER.test(String(manifest.version ?? ''))) problems.push(`plugins/${entry.name}: invalid version`);
  if (!RUNTIMES.has(String(manifest.runtime ?? ''))) problems.push(`plugins/${entry.name}: unknown runtime`);
  const previous = seen.get(id);
  if (previous) problems.push(`plugins/${entry.name}: id ${id} already used by plugins/${previous}`);
  seen.set(id, entry.name);
}
// The installed SDK is for authoring; the installer still rewrites imports
// to the app's host-owned modules. Do not reintroduce a checked-in copy.
for (const copy of ['vendor/tiktools-plugin-ui', 'types/tiktools-plugin-ui']) {
  if (await stat(join(root, copy)).catch(() => null)) {
    problems.push(`${copy} must not exist; install the pinned SDK package`);
  }
}
const rootPackage = JSON.parse(await readFile(join(root, 'package.json'), 'utf8')) as {
  devDependencies?: Record<string, unknown>;
};
const uiDependency = rootPackage.devDependencies?.['@tiktools/plugin-ui'];
const uiArtifact = /^https:\/\/raw\.githubusercontent\.com\/RemakeLive\/tiktools-plugin-sdk\/[0-9a-f]{40}\/distribution\/tiktools-plugin-ui-[0-9]+\.[0-9]+\.[0-9]+\.tgz$/;
if (typeof uiDependency !== 'string' || !uiArtifact.test(uiDependency)) {
  problems.push('@tiktools/plugin-ui must use an immutable SDK repository tarball pin');
}

// Webview plugin documents must carry the canonical CSP meta: a hand-written
// `'self'`-only policy silently breaks production because framed plugin
// documents carry an opaque origin. See scripts/lib/plugin-csp.ts.
// The content value holds single quotes inside a double-quoted attribute
// (or vice versa), so capture per delimiter instead of excluding both.
const META_CSP = /<meta[^>]*http-equiv=["']Content-Security-Policy["'][^>]*content=(?:"([^"]+)"|'([^']+)')/i;
for (const [id, dir] of [...seen.entries()].sort()) {
  const indexPath = join(root, 'plugins', dir, 'ui', 'index.html');
  if (!(await stat(indexPath).catch(() => null))) continue;
  const html = await readFile(indexPath, 'utf8');
  const match = META_CSP.exec(html);
  if (!match) {
    problems.push(`plugins/${dir}/ui/index.html: missing the canonical CSP meta (copy it verbatim from scripts/lib/plugin-csp.ts)`);
    continue;
  }
  const meta = (match[1] ?? match[2] ?? '').trim();
  if (!policiesEqual(meta, PLUGIN_UI_CSP)) {
    problems.push(`plugins/${dir}/ui/index.html: CSP meta diverges from the canonical plugin policy — copy it verbatim from scripts/lib/plugin-csp.ts; hand-written 'self'-only policies break the opaque-origin plugin frame`);
  }
}

// Anti-drift cross-check: when a TikTools checkout is available, verify the
// canonical meta still matches the host's served asset-server policy.
const hostCandidates = process.env.TIKTOOLS_APP_DIR
  ? [resolve(root, process.env.TIKTOOLS_APP_DIR)]
  : [resolve(root, '../TikTools-app'), resolve(root, '../Tiktok-Live-APPv3')];
let hostPolicy: string | null = null;
for (const candidate of hostCandidates) {
  const assetsPath = join(candidate, 'crates', 'tiktools-desktop', 'src', 'plugin_webview', 'assets.rs');
  if (!(await stat(assetsPath).catch(() => null))) continue;
  const rust = await readFile(assetsPath, 'utf8');
  // The concat! body holds semicolons inside its string literals, so match
  // up to the closing paren line instead of a bare `[^;]+` span.
  const block = /PLUGIN_CONTENT_SECURITY_POLICY: &str = concat!\(([\s\S]*?)\n\);/.exec(rust);
  if (block) {
    const parts = [...block[1].matchAll(/"((?:[^"\\]|\\.)*)"/g)].map((m) => JSON.parse(`"${m[1]}"`) as string);
    hostPolicy = parts.join('');
  }
  break;
}
if (hostPolicy) {
  const drift = metaDriftFromHost(hostPolicy, PLUGIN_UI_CSP);
  if (drift) problems.push(`canonical plugin CSP drifted from the host asset-server policy:\n${drift}`);
}

if (problems.length) {
  console.error(problems.join('\n'));
  process.exit(1);
}
console.log(`${seen.size} plugin manifests OK: ${[...seen.keys()].sort().join(', ')}`);
