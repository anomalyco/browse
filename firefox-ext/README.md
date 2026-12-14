# OpenCode Browse — Firefox WebExtension

Drives your real Firefox browser over `browse`'s authenticated local relay **without** `--remote-debugging-port` (`navigator.webdriver === false`).

## Quick Start (1-Step Auto-Pairing)

1. Build the staged Firefox extension, install zip, and reproducible source archive:
   ```bash
   bun run build:firefox
   ```
   This builds readable, unminified TypeScript bundles into `dist-firefox/` (for temporary loading) and writes deterministic `release/browse-firefox-<version>.zip` and `release/browse-firefox-source-<version>.zip`.

2. Load the add-on in Firefox (while dogfooding before AMO signing):
   - Open `about:debugging#/runtime/this-firefox`
   - Click **Load Temporary Add-on…**
   - Select `dist-firefox/manifest.json`

3. Run:
   ```bash
   browse firefox --webext
   ```
   The CLI mints a one-time pairing code and opens `http://127.0.0.1:<port>/pair#code=XXXX-XXXX` in Firefox.
   The extension intercepts the loopback pairing URL (the code lives strictly in `#code=` and is never sent over HTTP), exchanges it over ephemeral ECDH for a local token, and redirects immediately to the extension's Settings confirmation page.

   **Manual fallback:** pass `--no-open` (or set `OPENCODE_BROWSER_NO_OPEN=1`) to print the code and URL without launching Firefox, then click the **OpenCode Browse** toolbar icon and paste the `XXXX-XXXX` code.

4. Verify the connection:
   ```bash
   browse status
   ```
   Firefox appears as a connected `firefox-webext` driver. Use the toolbar popup to share or stop sharing your active tab with agents at any time. Temporary add-ons unload when Firefox restarts; reload `dist-firefox/manifest.json` after restarting (or rebuild with `bun run build:firefox` after editing `firefox-ext/src/*`, `src/shared/*`, or `rust/crates/browse-page/js/*`).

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