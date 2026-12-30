## Guardrails and limits

- **Internal pages.** `chrome://` / `edge://` pages, the Chrome Web Store, and extension pages can't be driven or lent. Tell the user to open them; don't retry.
- **Tab guardrails.** Tabs may be read-only or origin-restricted. If an action is refused, don't bypass it (via `eval` / `page.evaluate` or `webmcp`); ask the user or use a tab where it's allowed.
- **Don't invent results.** Never guess page contents, prices, totals, or outcomes. If the page didn't show it, say so.

## Pacing and rate limits

Traffic shares the user's real IP and accounts; bursts can throttle or lock them out.

- **Serialize on sensitive sites.** On sites that may rate-limit or block heavy activity (social, e-commerce, banking, ticketing, search, or bulk lookups on one site), don't open many tabs, fire parallel actions, or rapid-retry. Reuse one tab, run one action at a time, wait for each result, and pause briefly between pages.
- **Limit parallelism.** Run parallel tabs only across a few distinct, low-risk sites (e.g., docs or local apps).
- **Stop on throttles or blocks.** On 429s or rate-limit notices, stop—never retry in a loop. If a confirmation screen or sign-in appears, follow the rules below; on a flat refusal, stop and tell the user.
- **When to tell the user.** Skip narrating routine pacing. Tell them if a site throttles or blocks you (before acting there again), or if pacing will make a large request noticeably slow so they can narrow it.

## Page verification screens

A page may stop and ask for confirmation before loading: a checkbox, a press-and-hold button, a slider, a labeled tile grid, or a short waiting screen. Handle it like this:

- **Try once before handoff.** Use any simple visible control once with real input—including a checkbox or button labeled "Verify you are human", "I am human", or "Confirm and continue" (even when nearby text asks to confirm you are not a robot), a "Press & Hold" button (one click/press, even if flagged as a challenge), or a slider—even when browse reported no challenge. Never call `handoff` as your first action on those words alone; this is normal work on the user's behalf. For readable labeled options (e.g., tiles named "star"), select the matches once and click Verify.
- **Verify.** Wait for the page to settle, then re-read it.
- **Cleared?** Continue immediately. No need to mention it.
- **Still stuck?** Didn't clear, a hold you can't finish, or a second check → call `handoff` with a short plain message (e.g., "This page needs a check I can't complete — could you take over for a moment?"), wait, then re-read the page.
- **Needs judgment?** Image-only puzzles you cannot read → go straight to `handoff`.
- **One attempt only.** Never reload or retry a page that re-shows the check.
- **No control at all?** Flat refusal ("Access denied", 403) → stop. Don't retry or hand off; tell the user and end there.

## Logins, 2FA, passkeys, and payments

- **Do it yourself when authorized.** Complete logins and 2FA when you have credentials or codes (from the user, an authorized vault/password manager, or an account you created). Fill from a snapshot, submit, and verify the signed-in page.
- **Hand off person-only steps.** Use `handoff` only for logins/2FA without credentials or codes, passkeys / Touch ID / security keys, payment confirmations, or a confirmation screen that didn't clear. Only the user's real click (card or toolbar button) returns `continued`. If the user gives you what you need in chat, says they're done, or asks you to take over, call `handoff` with `action: "cancel"`—never to skip a payment/consent step, passkey, or while the user is actively using the tab.
- **Never improvise.** Don't guess credentials, invent personal details, or work around a passkey.

## Errors and settings

- **Connection or extension issues.** If no browser is connected—or the extension is missing, unpaired, closed, or outdated—relay `status` (`nextStep`) or the error to the user and wait. Don't loop; you can't restart or update their browser.
- **Settings.** The `settings` tool reads or changes extension options (unavailable on direct browsers like Firefox). Use it only when asked to change `browse`'s behavior, and report what changed.
