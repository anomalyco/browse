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

`data_collection_permissions.required = ["none"]`. The add-on communicates exclusively with the user's local loopback `browse` relay (`127.0.0.1` / `localhost` / `[::1]`) after mutual cryptographic pairing and transmits no telemetry or analytics to external servers.