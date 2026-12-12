# plugins-example-tiktools

Example and first-party plugins for [TikTools](https://github.com/nglmercer/TikTools-app),
extracted from the TikTools repository with their history. Each directory under
`plugins/` is an independent plugin package; TikTools itself builds, runs and
ships without any of them, and installs them like any other plugin (registry,
`.plugin` file, or development staging).

| Directory | Plugin id | Runtime | Notes |
| --- | --- | --- | --- |
| `plugins/sonicboom` | `sonicboom.server` | process + WebView UI | SonicBoom TTS: Rust backend (`backend/`), no-build Vue UI (`ui/`), UI-confined shared TS policy (`ui/src/shared/`) |
| `plugins/tts` | `tts` | process | CLI-first local TTS embedded directly in the plugin; no server, HTTP, WebSocket, or auth |
| `plugins/audio-process` | `audio.play.process` | process | Minimal Rust process plugin |
| `plugins/event-gateway` | `tiktools.event-gateway` | process | Loopback HTTP/WebSocket gateway; serves the TikTools OBS widgets |
| `plugins/textintel` | `textintel` | process | Pre-filter event processor (local text intelligence) |
| `plugins/hotkeys` | `hotkeys` | napi-vm | Global hotkeys through the `rdev-node` native addon |
| `plugins/sonora` | `sonora` | process | Sonora music player: search and play, play, pause, next, previous |
| `plugins/minecraft-server` | `minecraft.server` | declarative | Minecraft server actions |
| `plugins/peak-game` | `peak.game` | declarative | PEAK game integration |
| `plugins/repo-game` | `repo.game` | declarative | R.E.P.O. game integration |

`examples/` holds sample rule profiles and templates for these plugins, plus
`sonicboom-server-declarative`, the earlier manifest-only SonicBoom package kept
for reference (same id as `plugins/sonicboom`, so it is not staged).

Plugin ids, action ids, versions and settings are unchanged from the
TikTools tree they came from, so existing installations and saved settings keep
working. Manifest repository URLs now point to this repository.

## Manifest localization and automation templates

Visible action and template text follows TikTools'
`{ "default": "...", "i18key": "plugin.scoped.key" }` contract, with translated
values in the manifest `translations` map. The first-party manifests currently carry
English, Spanish, French and Portuguese; Japanese and Chinese entries should
not be added or claimed without a native/CJK review. Keep action ids, field
keys, option values and automation placeholders untranslated.

Manifest `templates` are the preferred distribution path for ready-made rules:
TikTools validates and namespaces them as `<pluginId>/<templateId>` and merges
them into the automation template gallery while the plugin is installed,
enabled and available. They do not become user-owned template copies, and
they disappear from the next snapshot when the plugin is disabled or
uninstalled.

## Build and test

```bash
bun install --frozen-lockfile
bun run typecheck            # plugin UI TypeScript + hotkeys guest
bun run test                 # TypeScript unit tests
cargo test --workspace --locked
bun run check               # manifest ids / versions / CSP metas
bun run e2e:sonicboom        # install-time compiled UI; install Playwright Chromium first
bun run test:local           # everything above in one run; no Docker, no external services
```

Rust plugins depend only on the public `tiktools-plugin-sdk` / `tiktools-plugin-api`
crates, pinned to a standalone SDK revision in the root `Cargo.toml`. The plugin UI
uses the host-provided `@tiktools/plugin-ui` broker client. The runtime is never
vendored or bundled here: the installer rewrites those imports to TikTools'
trusted host modules. Editors and `vue-tsc` use the versioned authoring package
pinned to an immutable commit from [the SDK repository](https://github.com/RemakeLive/tiktools-plugin-sdk). The Event Gateway vendors the
subset of the Universal Widget SDK it compiles
(`plugins/event-gateway/vendor/universal`, with the same SHA-256 pins TikTools
uses).

## Developing with TikTools

The sibling paths below are optional local-development examples, not CI
requirements. This repository's workflow checks out only this repository and
uses the Git-pinned Rust and TypeScript SDK artifacts. TikTools' normal CI checks
its host/runtime fixtures without cloning these integration sources. Custom
locations work through `TIKTOOLS_PLUGINS_REPO` (host to plugins) and
`TIKTOOLS_APP_DIR` (plugin tooling to host); absolute paths avoid any dependence
on a particular folder layout. Real cross-repository browser interop is an
optional extra check, not a standalone-build prerequisite.

For automatic local discovery, place the checkouts side by side:

```text
workspace/
├── TikTools-app/               # or Tiktok-Live-APPv3/
└── plugins-example-tiktools/
```

Install this repository's dependencies first with `bun install --frozen-lockfile`.
`bun run start` in TikTools then builds supported backend packages here and
stages them under TikTools' generated `.dev-plugins`. The three Vue plugin
UIs are no-build packages: TikTools compiles their `.vue` and TypeScript UI
modules while staging or installing them, so this repository has no Vite UI
build step.
(loaded through `TIKTOOLS_DEV_PLUGINS_DIR`). A failed package is reported and
skipped without blocking the app. Each preparation clears the generated root,
so deleted or failed packages cannot remain active from an earlier run. Point at
another checkout with `TIKTOOLS_PLUGINS_REPO=/path/to/plugins-example-tiktools`,
or disable with `TIKTOOLS_PLUGINS_REPO=off`. `TIKTOOLS_SKIP_DEV_PLUGINS=1`
skips preparation entirely. TikTools' `bun run dev` also skips it.
To prepare packages without starting the desktop, or create distributable archives:

```bash
# from the TikTools checkout
bun scripts/task.ts prepare-plugins
bun scripts/task.ts plugins --all            # or --plugin event-gateway
bun scripts/task.ts plugins --plugin sonicboom --debug
```

Archives go to TikTools' `dist/plugins/` by default; use `--out /path/to/output`
to choose another directory. `--plugin` accepts a directory name or manifest id.
The packager supports SonicBoom's `backend/Cargo.toml` layout. Webview UI
sources are packaged directly and compiled by the installer or development
staging pipeline. Native/process archives are target-specific;
declarative archives are target-independent. `examples/sonicboom-server-declarative`
is reference material with a duplicate id and is deliberately excluded.

The Event Gateway serves TikTools' OBS widgets (`src/widgets` in TikTools);
staging and packaging build them in TikTools and copy them into the package's
`dist/widgets/`.

### Developing against a local TikTools checkout

To build the Rust plugins against unmerged SDK changes, override the git
dependency without editing `Cargo.toml`:

```bash
cargo build --workspace \
  --config 'patch."https://github.com/nglmercer/TikTools-app".tiktools-plugin-sdk.path="../TikTools-app/crates/tiktools-plugin-sdk"' \
  --config 'patch."https://github.com/nglmercer/TikTools-app".tiktools-plugin-api.path="../TikTools-app/crates/tiktools-plugin-api"'
```

The SonicBoom host/plugin interop suite (`plugins/sonicboom/ui/tests/interop.spec.ts`)
bundles the real TikTools WebView host shim; it runs when `TIKTOOLS_APP_DIR`
(or a sibling `TikTools-app` / `Tiktok-Live-APPv3` checkout) is present and is
skipped otherwise. For a custom checkout location:

```bash
TIKTOOLS_APP_DIR=/path/to/TikTools bun run e2e:sonicboom
```

Run host commands such as `bun scripts/task.ts prepare-plugins` in TikTools;
this repository has its own `package.json` commands and no `scripts/task.ts`.
Plugin-specific instructions live in each package's README.

## Releases

The **Release plugins** workflow (`.github/workflows/release.yml`) is manual:
Actions → *Release plugins* → *Run workflow*. It packages every plugin as a
`.plugin` archive on native Linux and Windows x64 runners with
TikTools' packager, then publishes them, plus `SHA256SUMS.txt`, to a new GitHub
release. Inputs: `tag` (required, must not exist), optional `name`, `plugins`
(for example `sonicboom,sonora`; empty builds all), `tiktools_ref` (defaults to
the rev pinned in `Cargo.toml`), `prerelease` and `draft`.

The workflow publishes into **the repository it runs on** — no cross-repo
tokens. Releases are built on the fork
(`hernan-lc/plugins-example-tiktools`, whose Actions are enabled; the
canonical `nglmercer` account's Actions are billing-locked, and a `gh` CLI
OAuth token cannot publish cross-repo from Actions), then mirrored into
this canonical repository with anyone's `gh` login:

```bash
bun scripts/release/mirror.ts --tag v1.0.0           # fork -> canonical
bun scripts/release/mirror.ts --tag v1.0.0 --dry-run # preview the plan
bun scripts/release/mirror.ts --tag v1.0.0 --force   # recreate if diverged
```

The mirror downloads the source release's assets, verifies them against
its `SHA256SUMS.txt`, and recreates the release here with the same tag,
title, notes, and target commit (or uploads only missing assets when the
target already matches in part, and refuses to overwrite differing
assets without `--force`). So anyone with a fork can build a release;
only the mirror step needs write access to the canonical repository.

### Versioning model

The git tag (`v0.0.3`) is only a container: the real version of each plugin is
the one in its `plugin.json`, embedded in the artifact name
(`<plugin-id>-<version>-<target>.plugin`). When a plugin changes, bump its
`plugin.json` version and run the workflow again; unchanged plugins keep their
versioned artifacts alongside the new ones. TikTools merges every release of
the repository, orders them per plugin by semver and installs the newest by
default — earlier versions stay installable from the plugin's version list, and
deleting an old tag does not break anything. Marking the GitHub release as a
pre-release puts its plugins in the `beta` channel instead of `stable`.

### Bumping plugin versions

Never rewrite versions by hand across manifests and tests. One script owns
the constants: discovery (`plugins/*/plugin.json`), the version of record,
and the hardcoded `manifest.version` test assertions each bump rewrites.

```bash
bun run bump -- --list                          # current versions
bun run bump -- patch moderation textintel      # patch bumps
bun run bump -- minor event-gateway             # minor bump
bun run bump -- --set moderation=0.3.0           # explicit version
bun run bump -- patch vad --dry-run              # preview only
```

A bump rewrites only the plugin's `plugin.json` version and its Rust test
assertions (formatting-preserving). Afterwards: run `bun run check`,
sync TikTools' fixtures (`bun scripts/sync-plugin-fixtures.ts` in the
TikTools checkout), commit, then dispatch the workflow above with a new
tag. The git tag remains only a container — bump the tag for every
release that changes any plugin.

### Should artifacts be mirrored into TikTools-app?

No — mirror manifests, not binaries. TikTools already installs these
plugins directly from this repository's GitHub releases (Plugins →
Explore: type `owner/repo`; downloads are verified against
`SHA256SUMS.txt`, releases merge by semver per plugin). Copying `.plugin`
archives into the TikTools git tree would duplicate every release binary
into history, drift from the published checksums, and add a second
publication path to keep in sync for zero user benefit.

What TikTools does mirror today is exactly the right layer: byte-exact
copies of eight `plugin.json` manifests under `tests/fixtures/plugins/`,
pins what host tests exercise, and is kept honest by
`sync-plugin-fixtures.ts --check` in CI. If a future host test needs a
packaged binary, fetch the pinned release asset (tag + checksum) in CI
instead of committing it.

### Installing from GitHub

Users never need to visit the Releases page. In TikTools: **Plugins → Explore**,
type the repository (`owner/repo`, a `github.com` URL or `github:owner/repo`)
in the same search box used for the catalog, and the plugins published here
appear as normal installable rows. Only plugins with an artifact for the user's
platform are listed; declarative plugins install everywhere. Downloads are
verified against `SHA256SUMS.txt` automatically.

### Publishing your own plugins

This repository is also the reference layout for third-party distribution:

1. Fork it or copy `.github/workflows/release.yml` and the `plugins/` layout
   into your own repository; each plugin needs a valid `plugin.json`
   (schema version 3) with a unique id.
2. Bump the plugin version, then run the workflow with a new tag.
3. Share the repository name — users install straight from the Explore search
   with `you/your-repo`. No registry account, server or manual file sharing
   needed; keep the repository public so unauthenticated installs work.

## SonicBoom health strategy

`plugins/sonicboom/plugin.json` keeps `"strategy": "sonicboom"` so it still
works on already released TikTools versions. TikTools now implements this as
the generic `service-info` strategy (the old name is an alias) and reads the
protected probe from `authProbePath`, which the manifest declares explicitly.

## License

MIT
