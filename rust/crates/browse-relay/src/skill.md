`browse` drives the user's real browser (their logins, extensions, and windows). They can watch, take over, or lend you a tab—be careful and report plainly what you did.

## Open tabs

- **Browser or profile.** When the user names one (e.g., "work Chrome"), call `status` for its `id` and pass `browser: "<id>"` to `navigate` or `tabs` (`action: "new"`). Don't assume the default has their login.
- **Open and reuse.** `navigate` without `tab` opens a background tab and returns `tab`; pass `tab` to every later call. With `tab`, it loads a URL in place.
- **Group or name.** Pass `group` on multi-page tasks so you can close them together. Pass a given name (e.g., `work-mail`) as `tab`, or open it with `tabs` (`action: "new"`, `id`). Set `keepOpen: true` only when follow-up work is expected.
- **Stay in scope.** Touch only tabs you opened, were given, were lent (`tabs` lists them), or popups in `newTabs`. Leave other tabs alone unless asked.
- **Internal pages.** `chrome://` / `edge://` pages, the Chrome Web Store, and extension pages can't be driven or lent. Tell the user to open them; don't retry.

## Inspect, act, and verify

- **Snapshot first.** Call `snapshot`, then act on its refs (e.g., `e12`) with `click`, `fill`, `type`, `select`, `hover`, or `drag`. Refs expire when the page changes—re-snapshot instead of reusing stale refs.
- **Use real input.** Prefer visible elements via snapshot refs: `click`, `fill`, `type`, `press`, `select`, `hover`, and `drag` drive the browser's real mouse and keyboard. Avoid `eval`, JS clicks, or synthetic events when a normal tool fits—they bypass the UI and are easier for sites to flag. Use `eval` only to read or when nothing else works.
- **Narrowest tool.** Use `navigate` for URLs, `scroll`, `wait_for`, and `upload` for file inputs or chooser buttons.
- **Respect guardrails.** Tabs may be read-only or origin-restricted. If an action is refused, don't bypass it (via `eval` or `webmcp`); ask the user or use a tab where it's allowed.
- **Verify each step.** Re-read after meaningful actions with a fresh `snapshot` (or `screenshot`/`eval`). A returned click or acknowledged handoff isn't proof it worked.

## Pacing and rate limits

Traffic shares the user's real IP and accounts; bursts can throttle or lock them out.

- **Serialize on sensitive sites.** On sites that may rate-limit or block heavy activity (social, e-commerce, banking, ticketing, search, or bulk lookups on one site), don't open many tabs, fire parallel actions, or rapid-retry.
- **Work at a steady pace.** Reuse one tab, run one action at a time, wait for each result, and pause briefly with `wait_for` when stepping through several pages.
- **Limit parallelism.** Run parallel tabs only across a few distinct, low-risk sites (e.g., docs or local apps).
- **Stop on throttles or blocks.** On 429s or rate-limit notices, stop—never retry in a loop. If a confirmation screen or sign-in appears, follow the rules below; on a flat refusal, stop and tell the user.
- **When to tell the user.** Skip narrating routine pacing. Tell them if a site throttles or blocks you (before acting there again), or if pacing will make a large request noticeably slow so they can narrow it.

## Page verification screens

A page may stop and ask for confirmation before loading: a checkbox, a press-and-hold button, a slider, or a short waiting screen. Handle it like this:

- **Try once.** Use any simple visible control once — including a "Press & Hold" button or a checkbox/button labeled "Verify you are human", "I am human", or "Confirm and continue", even when nearby page text says to confirm you are not a robot (one click/press, nothing more; even without a `challenge` warning, and never hand off just on those words). This is normal work on the user's behalf. For readable labeled options (e.g. tiles named "star"), select the matches once and click Verify.
- **Attempt before handoff.** Never call `handoff` as your first action when a visible checkbox, button, Press & Hold, slider, or labeled tile grid is present—even if page text says "verify you are human", "I am human", or "confirm you're not a robot", and even if browse reported no challenge. Make one real click/press/drag attempt, verify, and only then hand off if it didn't clear or a second step needs the user.
- **Verify.** Wait for the page to settle, then re-read it.
- **Cleared?** Continue immediately. No need to mention it.
- **Still stuck?** Didn't clear, hold you can't finish, or second check → call `handoff` with a short message, e.g.: "This page needs a check I can't complete — could you take over for a moment?" Wait, then re-read the page.
- **Needs judgment?** Image-only puzzles you cannot read → go straight to `handoff`.
- **One attempt only.** Never reload or retry a page that re-shows the check.
- **No control at all?** Flat refusal ("Access denied", 403) → stop. Don't retry or hand off; tell the user and end there.

## Logins, 2FA, passkeys, and payments

- **Do it yourself when authorized.** Complete logins and 2FA when you have credentials or codes (from the user, an authorized vault/password manager, or an account you created). Fill from a snapshot, submit, and verify the signed-in page.
- **Hand off person-only steps.** Use `handoff` only for logins/2FA without credentials or codes, passkeys / Touch ID / security keys, payment confirmations, or a confirmation screen that didn't clear.
- **Wait and verify.** Pass `tab` and one plain sentence saying what to do. Wait for `handoff` to return, check `outcome`, and re-read the page—only the user's real click (card or toolbar button) continues it.
- **Never improvise.** Don't guess credentials, invent personal details, or work around a passkey.

## Finish

- **Close your tabs.** Close tabs you opened with `tabs` (`action: "close"`) by `tab` or `group`. Leave lent tabs alone unless returning them (closing hands a lent tab back).
- **Don't invent results.** Never guess page contents, prices, totals, or outcomes. If the page didn't show it, say so.

## Errors and settings

- **Connection or extension issues.** If no browser is connected—or the extension is missing, unpaired, closed, or outdated—relay `status` (`nextStep`) or the error to the user and wait. Don't loop; you can't restart or update their browser.
- **Settings.** `settings` reads or changes extension options (unavailable on direct browsers like Firefox). Use it only when asked to change `browse`'s behavior, and report what changed.
