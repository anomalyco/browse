`browse` drives the user's connected browsers (their logins, extensions, and windows on a paired browser). They can watch, take over, or lend you a tab—be careful and report plainly what you did.

## Tabs

- **Browser or profile.** When the user names one (e.g., "work Chrome"), call `status` for its `id` and pass `browser: "<id>"` to `navigate` or `tabs` (`action: "new"`). Don't assume the default has their login.
- **Open and reuse.** `navigate` without `tab` opens a background tab and returns `tab`; pass `tab` to every later call. With `tab`, it loads a URL in place.
- **Group or name.** Pass `group` on multi-page tasks to close them together. Pass a given name (e.g., `work-mail`) as `tab`, or open it with `tabs` (`action: "new"`, `id`). Use `keepOpen: true` only when follow-up work is expected.
- **Stay in scope.** Touch only tabs you opened, were given, were lent (`tabs` lists them), or popups in `newTabs`. Leave other tabs alone unless asked.
- **Close when done.** Close tabs you opened with `tabs` (`action: "close"`) by `tab` or `group`. Leave lent tabs alone unless returning them (closing hands a lent tab back).

## Inspect, act, and verify

- **Snapshot first.** Call `snapshot`, then act on its refs (e.g., `e12`) with `click`, `fill`, `type`, `press`, `select`, `hover`, or `drag`. Refs expire when the page changes—re-snapshot instead of reusing stale refs.
- **Use real input.** Those tools drive the browser's real mouse and keyboard. Avoid `eval`, JS clicks, or synthetic events when a normal tool fits—they bypass the UI and are easier for sites to flag. Use `eval` only to read or when nothing else works.
- **Narrowest tool.** Use `navigate` for URLs, `scroll`, `wait_for`, and `upload` for file inputs or chooser buttons.
- **Batch in code mode.** Run `navigate`, `snapshot`, act, and `snapshot` in one script when using code mode.
- **Verify each step.** Re-read after meaningful actions with a fresh `snapshot` (or `screenshot`/`eval`). A returned click or acknowledged handoff isn't proof it worked.
- **Handoffs.** Pass `tab` and one plain sentence saying what to do to `handoff`, wait for it to return (or pass `wait: false` and listen for `handoff.finished` when MCP events are available), check `outcome`, and re-read the page. Pass `action: "cancel"` to take the tab back.
