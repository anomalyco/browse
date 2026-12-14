# OpenCode Browse — Firefox WebExtension

Drives your real Firefox browser over `browse`'s authenticated local relay **without** `--remote-debugging-port` (`navigator.webdriver === false`).

## Dogfooding via `about:debugging`

1. Build the staged Firefox extension and release zip:
   ```bash
   bun run build:firefox
   ```
   This creates `dist-firefox/` (for temporary loading) and `release/browse-firefox-<version>.zip` (AMO-ready package).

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
   Firefox appears as a connected `firefox-webext` driver. Temporary add-ons unload when Firefox restarts; reload `dist-firefox/manifest.json` after restarting (or rebuild with `bun run build:firefox` after editing `rust/crates/browse-page/js/*`).

## WebExtension vs WebDriver BiDi (`browse firefox`)

| Capability | Firefox WebExtension (`--webext`) | WebDriver BiDi (`browse firefox`) |
|---|---|---|
| `--remote-debugging-port` | Not required | Required |
| `navigator.webdriver` | `false` | `true` |
| Tabs, windows, navigation, snapshots, eval | Supported | Supported |
| Background-tab screenshots | Supported (`browser.tabs.captureTab`, falls back to `captureVisibleTab` on active tab) | Supported |
| Input (`click`, `fill`, `type`, `scroll`) | JS-dispatched (`isTrusted === false`) | Browser-trusted input |
| Network metadata & `network_quiet` | Observe-only `browser.webRequest` | Full BiDi network |
| Console logs, response bodies, native JS dialogs, file upload | Honest `Unsupported` | Supported |

Use `browse firefox --webext` for everyday signed-in Firefox tabs without remote debugging; use `browse firefox` (BiDi) when a task requires trusted input, console capture, response bodies, or native dialogs/uploads.