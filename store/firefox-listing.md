# OpenCode Browse — Firefox Add-on (AMO) Permission Justification

Add-on ID: `browse@anoma.ly` (Manifest V2, persistent background page).

## Permissions

- **`<all_urls>`**: Required so the user's local coding agent can navigate, inspect accessibility snapshots, interact with elements, and take targeted screenshots on tabs the user explicitly authorizes.
- **`tabs`**: Open, close, navigate, reload, and capture targeted screenshots (`tabs.captureTab` only; no untargeted `captureVisibleTab` fallback and no global tab-list enumeration) of tabs explicitly authorized for the current local relay connection (agent-created tabs, popups opened by them, or tabs explicitly lent by the user from the popup).
- **`scripting`**: Execute page-world scripts (`world: "MAIN"`) when the user's local agent explicitly invokes the `evaluate` tool with `world: "main"` on an authorized tab after pairing. Arbitrary agent JavaScript is never executed in the privileged MV2 content-script realm; built-in page helpers are packaged inside the add-on and invoked only by validated named operations.
- **`storage`**: Persist the per-profile pairing identifier, paired loopback relay address, and HMAC token derived during one-time code pairing in `browser.storage.local`.
- **`webNavigation`**: Observe navigation lifecycle events (`onBeforeNavigate`, `onCommitted`, `onDOMContentLoaded`, `onCompleted`, `onHistoryStateUpdated`) and enumerate subframes strictly on authorized tracked tabs.
- **`webRequest`**: Observe-only (non-blocking; no `webRequestBlocking`) listeners registered dynamically and scoped strictly to authorized tabs only during an active network capture lease or brief post-navigation `network_quiet` waiting (zero listeners at idle). Default capture is metadata-only (no `requestBody`, no `requestHeaders`, sensitive headers stripped at source); request bodies are read only when a caller explicitly passes `bodies: true` and are byte-capped before decoding/serialization. Response bodies are not captured.
- **Console capture (Labs, off by default)**: Uses no extra permission. Only when the user turns on **Labs → Console capture** in the add-on's settings and the local agent starts a console capture on an authorized tab, the content script wraps that tab's page `console.log/info/warn/error/debug` and listens for uncaught errors, forwarding plain-text entries (kind, text, source URL, line; objects are summarized by type, never serialized) to the paired local relay. Stopping the capture, releasing or closing the tab, disconnecting, or turning the toggle off restores the page console.

## Data collection

`strict_min_version = "140.0"` (Firefox built-in data collection consent UI) and `data_collection_permissions.required = ["browsingActivity", "websiteContent"]`.

Per Mozilla's add-on data policy (which covers data handled outside the local browser, including a local companion application):

- **`browsingActivity`**: URLs and navigation lifecycle events strictly for explicitly authorized agent tabs are sent to the user's paired local `browse` relay so the user's coding agent can navigate and inspect those tabs. Unlent personal tabs cannot be enumerated, read, attached, screenshotted, or closed.
- **`websiteContent`**: Accessibility snapshots, DOM query results, targeted tab screenshots, and optional observe-only request/response metadata (plus explicitly opted-in, byte-capped request bodies when `bodies: true`), and, with the opt-in Labs console capture toggle on, plain-text console messages and uncaught errors during an explicit console capture, strictly for authorized agent tabs are sent to the user's paired local `browse` relay on explicit tool calls.

All communication stays on the user's local loopback relay (`127.0.0.1` / `localhost` / `[::1]`) after mutual cryptographic pairing. The add-on sends no telemetry, analytics, or browsing data to external servers.