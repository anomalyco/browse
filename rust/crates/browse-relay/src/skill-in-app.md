## In-app browser (OpenCode Desktop)

- **When to use `in-app`.** In OpenCode Desktop, when `status` lists `in-app` (`OpenCode Desktop (in-app)`), pass `browser: "in-app"` for OpenCode artifacts, `file://` workspace files, remote-server `localhost` URLs, and disposable previews without logins. Omit `browser` for everything else to follow the user's default browser (their real browser unless changed in settings).
