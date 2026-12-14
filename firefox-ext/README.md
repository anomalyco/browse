# OpenCode Browse — Firefox WebExtension

Drives your real Firefox browser over `browse`'s authenticated local relay **without** `--remote-debugging-port` (`navigator.webdriver === false`).

## Dogfooding via `about:debugging`

1. Build the staged Firefox extension, install zip, and reproducible source archive:
   ```bash
   bun run build:firefox
   ```
   This builds readable, unminified TypeScript bundles into `dist-firefox/` (for temporary loading) and writes deterministic `release/browse-firefox-<version>.zip` and `release/browse-firefox-source-<version>.zip`.

2. Start pairing from the CLI (either command works):
   ```bash
   browse pair
   # or
   browse firefox --webext
   ```
   Copy the 8-character pairing code (`XXXX-XXXX`).

3. Load the add-on in Firefox:
   - Open `about:debugging#/runtime/this-firefox`
   - Click **Load Temporary Add-on…**
   - Select `dist-firefox/manifest.json`

4. Click the **OpenCode Browse** toolbar icon, confirm the relay address (`127.0.0.1:19988`), paste the pairing code, and click **Pair / Connect**.

5. Verify the connection:
   ```bash
   browse status
   ```
   Firefox appears as a connected `firefox-webext` driver. Temporary add-ons unload when Firefox restarts; reload `dist-firefox/manifest.json` after restarting (or rebuild with `bun run build:firefox` after editing `firefox-ext/src/*`, `src/shared/*`, or `rust/crates/browse-page/js/*`).

## WebExtension vs WebDriver BiDi (`browse firefox`)

| Capability | Firefox WebExtension (`--webext`) | WebDriver BiDi (`browse firefox`) |
|---|---|---|
| `--remote-debugging-port` | Not required | Required |
| `navigator.webdriver` | `false` | `true` |
| Tab ownership | Strictly scoped per connection (agent-created tabs, their popups, or explicitly lent tabs) | Session-scoped |
| Tabs, windows, navigation, snapshots | Supported | Supported |
| Arbitrary `eval` | Page `world: "main"` only (`world: "isolated"` returns `Unsupported` to protect extension storage) | Both `isolated` and `main` |
| Background-tab screenshots | Targeted `browser.tabs.captureTab` only (honest `Unsupported` if unavailable; no `captureVisibleTab` fallback) | Supported |
| Input (`click`, `fill`, `type`, `scroll`) | JS-dispatched (`isTrusted === false`; honest errors for Tab traversal, scaled iframes, cross-frame drags, cancelled edits) | Browser-trusted input |
| Network capture & `network_quiet` | Dynamic per-tab observe-only `browser.webRequest`; metadata-only by default (`bodies: false` never reads bodies), byte-capped request bodies when `bodies: true` | Full BiDi network |
| Console logs, response bodies, native JS dialogs, file upload | Honest `Unsupported` | Supported |

Use `browse firefox --webext` for everyday signed-in Firefox tabs without remote debugging; use `browse firefox` (BiDi) when a task requires isolated-world eval, trusted input, console capture, response bodies, or native dialogs/uploads.