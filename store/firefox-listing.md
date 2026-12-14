# OpenCode Browse — Firefox Add-on (AMO) Permission Justification

Add-on ID: `browse@opencode.ai` (Manifest V2, persistent background page).

## Permissions

- **`<all_urls>`**: Required so the user's local coding agent can navigate, inspect accessibility snapshots, interact with elements, and take screenshots on whichever tabs the user directs it to.
- **`tabs`**: Open, close, list, navigate, reload, and capture screenshots (`tabs.captureTab` / `tabs.captureVisibleTab`) of tabs driven by the local browse relay.
- **`scripting`**: Execute page-world scripts (`world: "MAIN"`) when the user's local agent explicitly invokes the `evaluate` tool on a tracked tab after pairing.
- **`storage`**: Persist the per-profile pairing identifier, paired relay address, and HMAC token derived during one-time code pairing in `browser.storage.local`.
- **`webNavigation`**: Observe navigation lifecycle events (`onBeforeNavigate`, `onCommitted`, `onDOMContentLoaded`, `onCompleted`, `onHistoryStateUpdated`) and enumerate subframes on tracked tabs.
- **`webRequest`**: Observe-only (non-blocking; no `webRequestBlocking`) request lifecycle metadata for `network_quiet` waiting and optional request/response header inspection on tracked tabs.

## Data collection

`strict_min_version = "140.0"` (Firefox built-in data collection consent UI) and `data_collection_permissions.required = ["browsingActivity", "websiteContent"]`.

Per Mozilla's add-on data policy (which covers data handled outside the local browser, including a local companion application):

- **`browsingActivity`**: URLs and navigation lifecycle events for tracked agent tabs are sent to the user's paired local `browse` relay so the user's coding agent can navigate and inspect those tabs. Unrelated user tabs are not forwarded.
- **`websiteContent`**: Accessibility snapshots, DOM query results, screenshots, and optional observe-only request/response metadata for tracked agent tabs are sent to the user's paired local `browse` relay on explicit tool calls.

All communication stays on the user's local loopback relay (`127.0.0.1` / `localhost` / `[::1]`) after mutual cryptographic pairing. The add-on sends no telemetry, analytics, or browsing data to external servers.