# Safari on macOS (experimental)

Share a signed-in Safari tab with browse without relaunching Safari or starting `safaridriver`.
Safari uses the existing authenticated `/firefox-extension` socket and appears as Safari with
protocol `firefox-webext`. Use a **browse binary built from this branch** for the CLI and relay.
An older relay will reject Safari's extension origin. If one is running, use `browse restart`
with the new binary first.

## Try it

From the repository root with Bun, Node and Xcode 27.3:

```sh
bun install --frozen-lockfile
bun run build:safari
swift scripts/safari-smoke.swift
```

1. In Safari → Settings → Advanced, enable **Show features for web developers**.
   Under Developer, choose **Add Temporary Extension…** and select `dist-safari/extension`.
   Safari removes temporary extensions after 24 hours or when it quits.
   To test the ad-hoc app instead, allow unsigned extensions under Developer and run
   `dist-safari/DerivedData/Build/Products/Debug/BrowseSafari.app` once.
2. Enable OpenCode Browse under Extensions for the desired Safari profile. Give it website
   access for the sites you want to use. Reload an already-open tab if needed.
3. Run `browse pair`. In the toolbar popup enter the one-time code and click **Connect**.
   Use the relay's loopback address (default `127.0.0.1:19988`). `browse pair --list` shows the browser ID.
4. On an existing page, click **Share this tab**. Granting website access alone doesn't share
   your personal tabs. Use the popup to stop sharing or unpair.

`bun run build:safari --extension-only` stages just the extension on any host.
The wrapper is a local Debug build. It isn't signed for distribution or part of a release.

## Limits and verification

- Screenshots, including labeled screenshots, require targeted `tabs.captureTab`, unavailable in
  Safari 27.2. The extension never captures the foreground tab as a fallback.
- Input is synthetic. Trusted input, native dialogs and file pickers, emulation, console capture,
  response bodies and arbitrary isolated-world JavaScript are unsupported. Page-world evaluation
  requires `scripting.executeScript` and may be blocked by the page.
- Network capture and quiet detection depend on the available `webRequest` events. Snapshots fall
  back to bounded navigation and DOM waits without a quiet signal. Same-document navigation events
  and access to restricted pages and frames vary in Safari.

Verified on macOS 27.2.1: the wrapper builds, WebKit parses its extension manifest, and an
offscreen WKWebView runs the packaged snapshot, title, label, handoff, recording setup, text and
click operations with a simulated message port. Interactive pairing and live tab control in
Safari.app remain unverified.

[Apple's testing instructions](https://developer.apple.com/documentation/safariservices/running-your-safari-web-extension)
· [Safari API compatibility](https://developer.apple.com/documentation/safariservices/assessing-your-safari-web-extension-s-browser-compatibility)
