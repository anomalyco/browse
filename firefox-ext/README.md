# OpenCode Browse — Firefox WebExtension

Drives your real Firefox browser over `browse`'s authenticated local relay **without** `--remote-debugging-port` (`navigator.webdriver === false`).

## Pair with Firefox 140+

1. Install the signed **OpenCode Browse** add-on from [Mozilla Add-ons](https://addons.mozilla.org/en-US/firefox/addon/opencode-browse/). Pair without relaunching Firefox.

   For a temporary install, unzip the [dev build](https://anoma.ly/release/browse/extension/dev/firefox) and select its `manifest.json` under `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…**. Repeat after restarting Firefox.

   To build locally, run `bun install --frozen-lockfile` and `bun run build:firefox` from the repository root. Load `dist-firefox/manifest.json` the same way. The build also writes `release/browse-firefox-<version>.zip` and a matching reviewer archive, `release/browse-firefox-source-<version>.zip`, with `BUILD.md` inside.

2. Run:
   ```bash
   browse firefox --webext
   ```
   The CLI mints a one-time pairing code, prints it in your terminal (never passing it in process arguments or URLs), and opens the non-secret `http://127.0.0.1:<port>/pair` page in Firefox.
   When unpaired, the extension replaces that tab with its Settings pairing page so you can paste the `XXXX-XXXX` code and explicitly confirm pairing over ephemeral ECDH.

   **Options:** pass `--no-open` (or set `OPENCODE_BROWSER_NO_OPEN=1`) to print the code without launching Firefox, or pass `--ext-dir dist-firefox` for unpacked dev builds to write a private `relay-pairing.json` directly into the extension directory.

3. Verify the connection:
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
| Background-tab screenshots | Targeted `browser.tabs.captureTab` only (`Unsupported` if unavailable; no `captureVisibleTab` fallback) | Supported |
| Input (`click`, `fill`, `type`, `scroll`) | JS-dispatched (`isTrusted === false`; errors for Tab traversal, scaled iframes, cross-frame drags, cancelled edits) | Browser-trusted input |
| Network capture & `network_quiet` | Dynamic per-tab observe-only `browser.webRequest`; metadata-only by default (`bodies: false` never reads bodies), byte-capped request bodies when `bodies: true` | Full BiDi network |
| File upload (`upload`) | `<input type=file>` targets only: browse copies the file bytes into the input. Buttons that open a native file chooser are unsupported | `<input type=file>` targets, including local paths without copying. Buttons that open a native file chooser are unsupported (use Chromium) |
| Emulation (`emulate`: viewport, color scheme, etc.) | Unsupported | Supported, except touch, the `media` type and some media features Firefox refuses (such as `reducedMotion`) |
| Console logs, response bodies, native JS dialogs | Unsupported | Supported |

Use `browse firefox --webext` for everyday signed-in Firefox tabs without remote debugging; use `browse firefox` (BiDi) when a task requires isolated-world eval, trusted input, emulation, console capture, response bodies, or native dialogs. Neither Firefox driver can upload through a button that opens a native file chooser; use Chromium for that.

The `settings` tool reads and changes the browse Chrome extension's settings, so it doesn't apply to Firefox. For Firefox, set the relay's environment variables (such as `OPENCODE_BROWSER_HUMAN_INPUT` or `OPENCODE_BROWSER_IDLE_TAB_TTL_MS`) instead.

Firefox for Android has no browser windows for add-ons to open, so a tab requested in a new window opens as a normal tab there.

For CDP features such as PDF export or recording, use Chromium.
