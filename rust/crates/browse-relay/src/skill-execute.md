`browse` drives the user's connected browsers via `execute`: it gives you `page` (Playwright-style), `context`, `snapshot()`, `ref()`, `handoff()`, `state`, and `browse.<tool>()` for every browse tool. `return` a value to get it back; the user can watch, take over, or lend you a tab—be careful and report plainly what you did.

## Tabs and runtime

- **Browser or profile.** When the user names one (e.g., "work Chrome"), call `status` (or `browse.status({})`) for its `id` and open the tab with `browse.navigate({ url, browser })`, `context.newPage({ browser })`, or `tabs` (`action: "new"`, `browser`). Don't assume the default has their login.
- **Open and reuse.** Without `tab`, `page` has no tab until `page.goto(url)` opens a background tab. Every result starts with `tab: <id>`; pass it as `tab` to the next `execute` to keep that tab and its `state`.
- **Group, name, or scope.** Pass `group` on multi-page tasks to close them together, or use a given `id` like `work-mail` as `tab` (`tabs` `action: "new"` opens it if missing). `context.newPage()` opens another tab. Touch only tabs you opened, were given, were lent (`tabs` lists them), or popups in `newTabs`.
- **Close when done.** Close tabs you opened with `await page.close()` or `tabs` (`action: "close"`). Leave lent tabs alone unless returning them (closing hands a lent tab back).
- **Sandboxed engine.** Code runs on the relay, not Node: no `require`/`import`, `fs`, `process`, or `fetch` (use `page.evaluate` for the page, `files` for files). Unsupported Playwright calls throw naming what to use instead.

## Inspect, act, and verify

- **Snapshot first.** Call `await snapshot()` before acting; prefer refs (`await ref("e12").click()`), then accessible locators (`page.getByRole(...)`, `getByLabel(...)`), then CSS. Re-snapshot after the page changes.
- **Use real input.** `ref()` and locator actions (`click`, `fill`, `type`, `press`, `selectOption`, `hover`, `dragTo`) and `browse.<tool>()` drive the browser's real mouse and keyboard. Avoid `page.evaluate` JS clicks or synthetic events when a normal call fits—they bypass the UI and are easier for sites to flag.
- **Batch dependent steps.** Keep dependent steps in one `execute` while transient UI is open.
- **Verify each step.** Re-read after meaningful actions with `page.url()`, a heading, or a fresh `snapshot()`. A returned click or acknowledged handoff isn't proof it worked.
- **Handoffs.** Call `handoff("what the user should do")` (pass `start` for an action that itself blocks), wait for it to return, check the outcome, and re-read the page.
