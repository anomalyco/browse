# Stress testing browse

Scripts that stress browse end to end on a real, headed Chrome: a scenario suite, a soak with chaos, a fuzzer and a
smoke test. They run on a disposable Linux box (we use the exe.dev VM `browse-stress.exe.xyz`), never on a machine
whose browser or relay someone uses.

## The box

`exe/provision.sh` sets up an Ubuntu 24.04 box and is safe to re-run:

- Node 24 (in `/usr/local`), Bun (the `packageManager` version), Xvfb + fluxbox, Noto fonts (CJK, emoji), ffmpeg,
  x11vnc + noVNC, and Chrome for Testing stable (`~/chrome-for-testing/current`).
- `~/browse`: a clone of this repo, built and paired with `bun run setup`.
- systemd units (`exe/units/`): `browse-xvfb` (display `:99`), `browse-wm`, `browse-chrome` (headed Chrome with the
  extension, restarted on crash), `browse-vnc` (localhost only) and `browse-novnc` (port 8000).
- The relay is not a service: like on a laptop, any CLI or MCP call starts it on `127.0.0.1:19988`.

Chrome's flags are in `exe/chrome.sh`. The profile is `~/stress-profile` with developer mode on (browse's
`install`/`update` reload the extension, and Chrome disables reloaded unpacked extensions while developer mode is
off). Chrome also listens on `127.0.0.1:9222` (`--remote-debugging-port`): **that port is for the harness only**, to
click handoff cards like a person, stop the extension's service worker and count tabs, groups and debugger
attachments. browse never uses it.

Watch the browser at <https://browse-stress.exe.xyz/vnc.html> (exe.dev's proxy, private to people with access to the
VM; keep it private). Click **Connect**; no VNC password, the proxy is the gate.

```sh
wssh browse-stress.exe.xyz                                 # shell (wssh: ssh with the work key)
wssh browse-stress.exe.xyz 'node ~/browse/cli/dist/cli.mjs status'
wssh browse-stress.exe.xyz 'sudo systemctl restart browse-chrome'
stress/exe/deploy.sh                                       # copy this working tree to the box, rebuild, restart the relay
```

`deploy.sh` rsyncs uncommitted work too (nothing is pushed), keeping the box's `.git`, `node_modules`, builds and
pairing code.

## Canary

`bash stress/exe/provision.sh --canary-only` adds the release lane to a provisioned box without rebuilding its checkout
or restarting `browse-chrome`. User `canary` installs the published dev binary via the real Bash installer. Its headed
Chrome for Testing uses the installer's checksum-verified dev zip, a private Xvfb and relay `:19770`; the kernel blocks
that user's access to `:19988`. Every ~5 min the daemon checks npm. It observes the live relay **and loaded extension**
switching, allows an idle update window, and flags and forces `browse update` after an hour. Each build gets core
scenarios and 30 min of chaos. At ~03:00 local time (or next idle slot) it runs 60 min of all chaos, 15 min of fuzz,
an npx MCP smoke, then 30 min of two-browser affinity checks if Brave installed. Network faults affect only `canary`;
the toolbar fault uses a real keyboard shortcut. Runs are serial. Between them it submits a fixture form, occasionally
visits example.com, samples RSS/fds/tabs and leaves quiet time before reconnecting. At 6 min down it tries a user relay
restart; at 30 min it restarts its own browser and forces the relay restart. Both actions are recorded.

```sh
sudo -Hu canary /usr/local/bin/node /opt/browse-canary/stress/canary/report.ts   # last 24 h + 7 d
sudo systemctl stop browse-canary     # pause (disable --now to keep paused after reboot); start to resume
```

History and private run folders (`result.json`, `summary.md`, `run.log` and the harness artifacts) live under
`/home/canary/canary`. Optional: set `CANARY_SLACK_WEBHOOK` in root-only `/etc/browse-canary-alerts.env` and restart
`browse-canary`; unset means journal only. Alerts link to the host with the run path (or `CANARY_RESULTS_URL/<run>/`
if an existing private artifact viewer is configured). No success alerts. The canary doesn't publish results.

## Runners

All of them run on the box from `~/browse`, write JSONL plus a `summary.md` under `~/stress-results/<time>-<kind>/`
and exit non-zero when something failed.

| Command | What it does |
| --- | --- |
| `node stress/smoke.ts` | One MCP stdio session: initialize, tools/list, status, navigate, snapshot, fill, click, screenshot, network capture, recording, session_delete |
| `node stress/run-scenarios.ts [--only a,b] [--tag core] [--repeat N]` | The scenario suite (`scenarios.ts`) once, serially, a fresh session per scenario |
| `node stress/soak.ts [--workers 8] [--minutes 60] [--chaos-every 120] [--chaos a,b]` | N agents loop scenarios and real sites while chaos hits; metrics every 30 s |
| `node stress/fuzz.ts [--minutes 15] [--seed N]` | Malformed and hostile input at the HTTP API, CDP WebSocket, /extension and MCP tools |
| `bash stress/run-all.sh [soakMinutes] [fuzzMinutes]` | All of the above in order (run it in tmux) |

```sh
wssh browse-stress.exe.xyz "tmux new -d -s stress 'bash ~/browse/stress/run-all.sh 60 15 2>&1 | tee ~/stress-results/run-all.log'"
rsync -az -e wssh browse-stress.exe.xyz:stress-results/ /tmp/browse-stress-results/   # fetch results
```

Type-check the runners with `cli/node_modules/.bin/tsgo --noEmit -p stress/tsconfig.json` (they run with Node's type
stripping, no build step).

The scenarios serve a fixture site on `127.0.0.1:4510` (and `localhost:4510` as a second origin). Add a scenario by
appending to `scenarios` in `scenarios.ts`; tag it `soak` if it's safe to run beside other agents.

**Soak chaos events:** `relay-kill9` (kill -9; the next call restarts it), `sw-stop` (terminates the extension's
service worker), `close-agent-tabs`, `close-windows`, `chrome-restart`, `network-drop` (iptables drops ports 80, 443
and 53 for 10 to 25 s), `session-delete` (mid-task), `mcp-kill` (an agent's MCP server dies), `tabs-cleanup`,
`toolbar-stop` (the user clicks the toolbar button on an agent's tab, the kill switch). After each one a probe session
must run an execute within `--recovery-bound` seconds. Tasks overlapping a chaos window are left out of the success
rate. Pass criteria: calm success rate, every event recovered, no stuck workers, no relay restarts that chaos didn't
cause, bounded growth (relay RSS on the longest single-PID span after 2 minutes of uptime, insufficient below 10 minutes
of measurements; fds and tabs after a 5-minute run warm-up), every tab a session holds
tracked for idle cleanup throughout, and no leaked tabs after the run (neither held by a session nor a window's active
tab).

`toolbar-stop` clicks through a test hook the extension has only when built with `OPENCODE_BROWSER_TEST_HOOKS=1`
(`exe/deploy.sh` builds it that way; release builds compile the hook out). It lives in the service worker's globals,
which the harness reaches over the debugging port; pages can't.

**Fuzz checks:** the relay never restarts or stops answering `/version`, nothing but `/` and `/version` answers without
the token, foreign `Host` headers and non-extension origins are refused, an unpaired `/extension` client never
displaces the real extension, and the MCP server never exits on bad input.

## Installed artifacts (what users run)

`installed.ts` drives browse the way a user has it, not the checkout: the binary the curl installer put in a throwaway
`$HOME` (or the npm shim), a headed Chrome for Testing with the **release zip** as the store extension, paired through
install's link or by typing the code into the settings page. Each scenario injects one fault a user meets and records how
long browse took to work again and whether the user had to do anything:

```sh
stress/exe/installed-setup.sh curl            # curl installer into ~/u/home-curl
stress/exe/installed-setup.sh curl 0.0.6 old  # a pinned version into ~/u/home-curl-old
stress/exe/installed-setup.sh npm             # npm installer into ~/u/home-npm
node stress/installed.ts [--user curl] [--port 19988] [--debug-port 9222] [--extension ~/u/ext-0.0.8-store] [--only a,b]
```

The extension folders under `~/u/ext-*` are the release zips with the store's public key added to `manifest.json`, so
loaded unpacked they get the store id (`mfnicocicmmlkpjnaffgihfjhdgjkdjg`), which is the only store origin the relay
accepts. Get the key from the store's CRX header (`clients2.google.com/service/update2/crx?…x=id%3D<id>%26uc`,
CRX3 `sha256_with_rsa.public_key`). Several users can run side by side on different relay ports and debugging ports.

Scenarios: `first-pairing`, `repair-after-revoke`, `relay-kill9`, `relay-restart`, `chrome-restart`, `chrome-crash`,
`sw-stop`, `extension-reload`, `extension-update` (old build in, reload, new build in, reload), `sleep` (relay and
browser SIGSTOPped), `sleep-chrome-only`, `sleep-relay-only`, `network-drop` (the relay port), `two-browsers`,
`remote-pairing` (`install --remote`, a second profile pairs at the box's network address), `npm-to-binary` (the curl
installer over an npm install), `many-agents`, `agents-die`, `idle`. The long ones (`sleep-*`, `idle`, `remote-pairing`,
`npm-to-binary`, `repair-after-revoke`) run only with `--only`.

**Soak chaos events added for connection stress:** `relay-freeze` and `chrome-freeze` (SIGSTOP for 25 to 45 s, the
machine sleeping), `relay-port-drop` (iptables drops the relay's port, a VPN flap) and `extension-reload`. Run these
on a disposable Linux stress VM; the canary retains its original chaos set and restricted network helper.

## Driving the box from a Mac

The MCP server can run on the box over SSH, so an agent on a Mac drives the box's browser:

```sh
node stress/smoke.ts --remote browse-stress.exe.xyz   # initialize, tools/list, status through wssh
```

An opencode MCP server entry for it (add it yourself; nothing here edits your config):

```json
{
  "mcp": {
    "servers": {
      "browse-stress": {
        "type": "local",
        "command": ["wssh", "browse-stress.exe.xyz", "/usr/local/bin/node", "/home/exedev/browse/cli/dist/cli.mjs", "mcp"]
      }
    }
  }
}
```

Use the full `/usr/local/bin/node` path: exe.dev's SSH `PATH` lists `/usr/local/bin` last.

## Stealth benchmark (local probe + detector sites)

The box above measures robustness, not stealth: Linux, Xvfb and Chrome for Testing look nothing like a user's
browser. `stress/stealth/run.ts` measures what sites can tell about browse on a real browser (Chrome-family via the
extension, Firefox via WebDriver BiDi, or both side by side). Public detector sites never run in CI (`--probe-only`
is completely local on `127.0.0.1` and safe to run anytime).

```sh
node stress/stealth/run.ts --probe-only                           # local probe + 0-100 scorecard (no public sites)
node stress/stealth/run.ts --probe-only --browsers chrome,firefox # compare Chrome and Firefox side by side
node stress/stealth/run.ts --probe-only --strict --min-score 85 --baseline baseline.json
node stress/stealth/run.ts --sites sannysoft,rebrowser,brotector  # specific public detector sites
node stress/stealth/run.ts --list-sites                           # list all built-in public detector ids
node stress/stealth/run.ts --sites-file my-sites.json --out /tmp/stealth-run
```

The runner spawns the Rust `browse` binary (`$BROWSE_STRESS_BINARY`, `~/.local/bin/browse`, or
`rust/target/{release,debug}/browse`) with `OPENCODE_BROWSER_TOOLS=execute` and `OPENCODE_BROWSER_HUMAN_INPUT=on`,
discovers connected browsers from `status`, opens a tab via `tabs { action: "new", browser, group, keepOpen: true }`,
and drives `execute` with `{ tab, code, timeoutMs }` (closing the tab on exit unless `--keep-tab`). Prefer a separate
browser profile paired to its own relay (`OPENCODE_BROWSER_HOME` / `OPENCODE_BROWSER_PORT`), and report clean-profile
and warm-profile runs separately.

- **Local probe** (`stress/stealth/probe.html` v2 + `snapshot.js`, scored by `score.ts`): exercises mouse trajectories,
  hover, click, `keyboard.type`, `fill`, `selectOption`, `dragAndDrop`, wheel, and pre-gesture/main-world `evaluate`,
  then scores 5 weighted groups (0–100, with P0 bot oracles capping the score at ≤49):
  1. **Automation & browser flags (25):** `navigator.webdriver`, Firefox `window.dump` (`remote.prefs.recommended`),
     BiDi `window.__browseDocument` prototype trap, `evictForeignFrames` DOM-decoy deletion canary, `<browse-handoff>` /
     `[popover="manual"]` nodes, automation globals, and Chromium main-world `chrome.runtime` / extension resources.
  2. **Input & form provenance (30):** `isTrusted` across pointer/key/input/change/drop, key-backed `InputEvent` checks,
     visibility/focus coherence (`inputWhileHidden`, `hidden && hasFocus()`, silent state flips), `UIEvent.detail`,
     pressed pointer `pressure`, 0.1-px coordinate lattice detection, `screenX/Y` vs `clientX/Y`, `pointerrawupdate` and
     `getCoalescedEvents()`.
  3. **Kinematics & timing realism (15):** key dwell median, inter-key CV, mouse path efficiency, click scatter &
     down/up coordinate drift, and programmatic pre-click center-scroll detection.
  4. **Runtime & execution integrity (15):** `Function.prototype.toString`, 2026 `Runtime.enable` canaries (`Error.stack`
     getter, `Error.prepareStackTrace`, `error.name` reads, prototype `Proxy` `ownKeys` on `console.debug/dir/table`),
     pre-gesture `navigator.userActivation`, trapped main-world calls, and `sourceURL` leaks.
  5. **Environment & network parity (15):** Window vs Dedicated/Shared/Service Workers (`navigator`, UA-CH, full `Intl`,
     `OffscreenCanvas` 2D, WebGL, WebGPU), `document.nextHopProtocol` vs subresources, same-origin & sandboxed `srcdoc`
     iframe parity, and outer vs inner window geometry.
- **Detector & WAF demo sites** (`stress/stealth/sites.ts`, 24 built-in):
  - **Fingerprint / CDP / behavioral:** `sannysoft`, `browserscan`, `creepjs`, `rebrowser`, `brotector`, `botd`,
    `deviceandbrowserinfo`, `incolumitas`, `pixelscan`, `pixelscan-bot`, `fingerprint-demo`, `fingerprint-scan`,
    `browserleaks-tls`, `browserleaks-js`.
  - **Bot-protection / WAF demos:** `datadome-home`, `datadome-vercel`, `akamai-datashield`, `cloudflare-challenge`,
    `antibot-challenge`, `nowsecure`, `cloudcruise-turnstile`, `recaptcha-v3`, `recaptcha-v2`, `hcaptcha-demo`.
  Each gets a screenshot (ground truth), vendor-signal + `served`/`challenged`/`blocked` extraction (also used as the
  default extract for custom `--sites-file` JSON lists), and any `Challenge:` line from `execute`.

Results go to `~/stress-results/<time>-stealth/` (or `--out`): top-level `results.json` + `summary.md` plus per-browser
`<browser>/{probe.json,scorecard.json,summary.md,probe.png,<site>.png}`. Exit codes: `0` pass, `1` fail / below
`--min-score` / baseline regression, `2` infrastructure error. Keep live-site results private.
