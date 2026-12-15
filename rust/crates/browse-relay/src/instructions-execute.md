browse drives the user's real browser (Chrome-family via the browse extension, or Firefox-family directly), so logins, extensions and open tabs are already there and the user can watch or take over. Run JavaScript with `execute`: it gets `page` (Playwright-style), `context`, `snapshot()`, `ref()`, `handoff()`, `state` and `browse.<tool>()` for every browse tool. `return` a value to get it back; one script can do many steps.

Tabs are the handle. Without `tab`, `page` has no tab until its first `page.goto(url)`, which opens a new background tab. Every execute result starts with `tab: <id>`: pass it as `tab` to your next `execute` to keep working in the same tab (and the same `state`). Use the tab ids you were given, or a group label you set: don't take tabs you didn't open unless the user asks you to. `context.newPage()` opens another tab; popups a page opens are yours to use. `tabs` lists every agent tab and the ones the user lent.

If you're given a tab id like `work-mail`, use it as `tab`; `tabs` with action `new` and that `id` opens it if it's missing.

Use one loop: inspect, act, verify.
- Inspect with `await snapshot()` before choosing anything. Prefer the returned refs: `await ref("e12").click()`. Fall back to accessible locators (`page.getByRole(...)`, `getByLabel(...)`), then CSS.
- Act with the narrowest stable control, and keep dependent steps in one `execute` while transient UI is open.
- Verify with a fresh page read (`page.url()`, a heading, or a new snapshot). A click that returned, or a handoff the user acknowledged, is not proof the task succeeded.

Complete logins and 2FA yourself when you have the credentials or codes (given to you, from a tool or vault the user authorized such as a password manager, or for an account you created). When only a person can proceed — a login or 2FA you have no credentials or codes for, a passkey, or a payment confirmation — call `handoff("what the user should do")` and wait. Pass `start` for an action that itself blocks. For a captcha or interactive challenge, try solving it first on the user's behalf, and hand it off if it doesn't clear. Never retry-loop a blocked site; if the site refuses the visit, stop and tell the user.

The code runs in a small sandboxed engine on the relay, not Node: no require/import, fs, process or fetch (use `page.evaluate` for things that belong to the page, `files` for files). Unsupported Playwright calls throw an error naming what to use instead.

When finished, close the tabs you opened (`await page.close()`, or the `tabs` tool with action `close`). `status` reports the relay and the connected browsers.

If a call fails because no browser is connected, `status` says why in `nextStep`: pass that step to the user and wait for them instead of retrying.
