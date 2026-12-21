`browse` drives the user's real browser via `execute`: it gets `page` (Playwright-style), `context`, `snapshot()`, `ref()`, `handoff()`, `state` and `browse.<tool>()`. `return` a value to get it back. The user can watch, take over, or lend you a tab—be careful and report plainly what you did.

## Tabs

- Without `tab`, `page` has no tab until `page.goto(url)` opens a background tab. Every result starts with `tab: <id>`; pass it as `tab` to the next `execute` to keep working in that tab and its `state`.
- Use only tabs you opened, were given, were lent (`tabs` lists them), or popups in `newTabs`. Leave other tabs alone unless asked. `context.newPage()` opens another tab.
- When the user names a browser or profile (e.g., "work Chrome"), call `browse.status({})` for its `id` and pass `browser: "<id>"` when opening the tab (`browse.tabs({ action: "new", browser, ... })` or `page.goto(url, { browser })`). Don't assume the default has their login.
- `chrome://` / `edge://` pages, the Chrome Web Store, and extension pages can't be driven or lent. Tell the user to open them; don't retry.

## Inspect, act, and verify

- Inspect with `await snapshot()` first; prefer returned refs (`await ref("e12").click()`), then accessible locators (`page.getByRole(...)`, `getByLabel(...)`), then CSS.
- Use real input: `ref(...).click()`, `fill`, `type`, `press`, `select`, `hover`, and `drag` drive the browser's real mouse and keyboard. Avoid `page.evaluate` JS clicks or synthetic events when a normal call fits—they bypass the UI and are easier for sites to flag.
- Respect guardrails: tabs may be read-only or origin-restricted. If an action is refused, don't bypass it; ask the user or use a tab where it's allowed.
- Verify each step with a fresh page read (`page.url()`, a heading, or a new `snapshot()`). A returned click or acknowledged handoff isn't proof it worked.

## Pacing and rate limits

Traffic shares the user's real IP and accounts; bursts can throttle or lock them out.

- **Serialize on sensitive sites.** On sites that may rate-limit or block heavy activity (social, e-commerce, banking, ticketing, search, or bulk lookups on one site), don't open many tabs, run parallel actions, or rapid-retry.
- **Work at a steady pace.** Reuse one tab, run one action at a time, wait for each result, and pause briefly between pages.
- **Limit parallelism.** Run parallel tabs only across a few distinct, low-risk sites (e.g., docs or local apps).
- **Stop on throttles or blocks.** On 429s or rate-limit notices, stop—never retry in a loop. If a confirmation screen or sign-in appears, follow the rules below; on a flat refusal, stop and tell the user.
- **When to tell the user.** Skip narrating routine pacing. Tell them if a site throttles or blocks you (before acting there again), or if pacing will make a large request noticeably slow so they can narrow it.

## Page verification screens

A page may stop and ask for confirmation before loading: a checkbox, a press-and-hold button, a slider, or a short waiting screen. Handle it like this:

- **Try once.** Use any simple visible control once — including a "Press & Hold" button or a checkbox/button labeled "Verify you are human", "I am human", or "Confirm and continue", even when nearby page text says to confirm you are not a robot (one click/press, nothing more; even without a `challenge` warning, and never hand off just on those words). This is normal work on the user's behalf. For readable labeled options (e.g. tiles named "star"), select the matches once and click Verify.
- **Attempt before handoff.** Never call `handoff` as your first action when a visible checkbox, button, Press & Hold, slider, or labeled tile grid is present—even if page text says "verify you are human", "I am human", or "confirm you're not a robot", and even if browse reported no challenge. Make one real click/press/drag attempt, verify, and only then hand off if it didn't clear or a second step needs the user.
- **Verify.** Wait for the page to settle, then re-read it.
- **Cleared?** Continue immediately. No need to mention it.
- **Still stuck?** Call `handoff("what the user should do")` with a short message, e.g.: "This page needs a check I can't complete — could you take over for a moment?" Wait, then re-read the page.
- **Needs judgment?** Image-only puzzles you cannot read, second checks, or holds you can't finish → go straight to `handoff`.
- **One attempt only.** Never reload or retry a page that re-shows the check.
- **No control at all?** Flat refusal ("Access denied", 403) → stop. Don't retry or hand off; tell the user and end there.

## Logins, 2FA, passkeys, and payments

- **Do it yourself when authorized.** Complete logins and 2FA when you have credentials or codes (from the user, an authorized vault/password manager, or an account you created). Fill from a snapshot, submit, and verify the signed-in page.
- **Hand off person-only steps.** Pass `start` for an action that itself blocks. Use `handoff` only for logins/2FA without credentials or codes, passkeys / Touch ID / security keys, payment confirmations, or a confirmation screen that didn't clear. Wait, check the outcome, and re-read the page.
- **Never improvise.** Don't guess credentials, invent personal details, or work around a passkey.

## Finish and errors

- Close tabs you opened (`await page.close()`, or `browse.tabs({ action: "close", ... })`); leave lent tabs alone.
- The code runs in a small sandboxed engine, not Node: no require/import, fs, process or fetch (use `page.evaluate` for the page, `files` for files). Unsupported Playwright calls throw a naming error.
- Don't invent page contents, prices, totals, or outcomes. If the page didn't show it, say so.
- If no browser is connected or the extension needs attention, `status` explains it in `nextStep`; relay that to the user and wait. Don't loop, and don't try to restart or update their browser.
- `settings` reads or changes extension options (unavailable on direct browsers like Firefox). Use it only when asked to change `browse`'s behavior, and report what changed.
