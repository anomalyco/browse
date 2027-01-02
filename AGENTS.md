# browse

Let agents use a person's real browser — their tabs, logins, and extensions — quietly, safely, and faithfully.

## Vision

Most browser automation spins up a fake, empty browser and fights the web to look human. `browse` takes the opposite bet: attach to the browser the person already uses, stay out of their way in background tabs, act through real browser input, and hand the tab back the moment it's their turn.

Three things never bend:

- **The person stays in control.** Never steal focus, never touch a tab `browse` didn't open or wasn't lent, never bypass a handoff or protected UI, and never turn a blocked or uncertain action into a blind retry.
- **Faithful, not spoofed.** Blend in by behaving like a real browser — isolated worlds, no `Runtime.enable` or `Console.enable` by default, no leaked globals or `sourceURL` markers, real input semantics — not by lying about `navigator.webdriver` or piling on brittle site-specific tricks.
- **Honest to the agent.** Say what actually happened. A tool that silently clamps an input, drops half a page, or returns `ok` for a no-op wastes more turns than a clear error.

## Principles

- **Parse, don't validate.** Turn raw JSON, wire frames, URLs, and env vars into typed, valid-by-construction values once at the boundary. Make illegal states unrepresentable: enums over boolean flags, explicit state machines with one transition function, pure core logic with I/O pushed to a thin shell.
- **Fail closed, never silently truncate.**
  - *Bad caller input:* reject out-of-range numbers, wrong types, unknown keys or enum values, and conflicting or unsupported option combinations. Don't `.clamp()` or default invalid input away.
  - *Exact values that don't fit:* reject or return an explicit `too_large` status — never broken JSON or a silent `null`.
  - *Unbounded page or stream reads:* bound them so huge sites stay usable, and always emit an explicit marker, omitted count, and how to fetch the rest.
  - *Security and capability checks:* on error or missing data, deny or redact. Never return `ok` for an unsupported or unapplied action.
- **Stable at the boundary, fearless inside.** Keep backwards compatibility on the *external* surfaces: the MCP/CLI tool API, `protocol.json` (wire protocol v3), and live store-extension skew. Inside the repo, we own the whole codebase — refactor freely, state each fact once, and delete the old path in the same PR. No internal compat shims, dead wrappers, or twin implementations.
- **General mechanisms over heuristics.** Prefer one clean, measurable rule over site-specific patches or fragile regexes that guess at syntax. Measure before optimizing, and keep the binary small (`opt-level = "z"`, `panic = "abort"` in release — never panic on untrusted input).
- **One canonical thing, no permanent Labs.** Features should work out of the box when ready. Labs (`features.json`) are temporary, off by default, and require maintainer approval plus a clear path to graduate or delete. Never add manifest `permissions` or `optional_permissions` without maintainer approval and matching allowlist entries and justifications (`store/permissions.json` and `store/listing.md` for Chrome; `store/firefox-permissions.json` and `store/firefox-listing.md` for Firefox).
- **Code Mode first.** OpenCode gets plain, typed tools and composes them in its own Code Mode; other MCP clients get `execute` (`browse-script`). Keep `prelude.js` lean — fix real bugs, don't grow new Playwright compatibility shims when `browse.<tool>()` covers it.
- **Agent-facing text is a prompt.** Read [rust/crates/AGENTS.md](rust/crates/AGENTS.md) before changing instructions, tool or parameter descriptions, output schemas, or result/error text.

## Compatibility & Version Skew

- **Relay and extensions update out of lockstep.** Chrome Web Store and AMO reviews lag the relay, so preserve both old-extension/new-relay and new-extension/old-relay.
- **Evolve `protocol.json` additively.** Negotiate new features through `capabilities` instead of bumping `version`. If a breaking protocol bump is ever needed, keep `minVersion` on the prior version during a rollout window.
- **Chrome vs. Firefox helpers.** Chromium loads `helpers.js` and `capture.js` from the relay over CDP. Firefox packages its own allowlisted helper bundle (`firefox-ext/src/content/main.ts`); do not bump `ffext-helpers-v1` (mismatches disconnect live users) — add an optional capability and fail closed on older bundles when safety requires it.
- **External tool API.** Prefer additive, optional fields and expand-migrate-contract over breaking renames. Keep `output_schema` in step with what tools actually return.

## Layout

| Path | Owns |
| --- | --- |
| `protocol.json`, `features.json` | Single source of truth for wire protocol, capabilities, settings, and Labs (`bun run gen:tables`) |
| `rust/crates/browse-core` | Shared contracts: `TabDriver`, `Browser`, `Tool`, `ToolContext`, `ToolOutput`, wire types |
| `rust/crates/browse-relay` | Relay server, pairing, tab registry & ownership, guardrails, handoff, HTTP API, surface selection, `in_app` |
| `rust/crates/browse-page` | Navigation, snapshots, refs, actionability, input, `eval`, `wait_for`, `dialog`, `upload`, `emulate`, `webmcp`, and `js/` |
| `rust/crates/browse-capture` | Screenshots, labels, diffs, network & console capture, redaction, recording, PDF |
| `rust/crates/browse-script` | Embedded PsychoScript `execute` tool for non-OpenCode clients |
| `rust/crates/browse-{cdp,ffext,bidi}` | Browser drivers (Chromium CDP, Firefox WebExtension, Firefox WebDriver BiDi) |
| `rust/crates/browse-conformance` | Cross-driver conformance sweep |
| `rust/crates/browse` | CLI, thin stdio `browse mcp` proxy, relay spawn, install/uninstall, self-update |
| `src/`, `public/` | Chromium extension (MV3, SolidJS UI) |
| `firefox-ext/` | Firefox WebExtension (bundled helpers, no remote code) |
| `stress/` | Isolated perf (`stress/perf/`), local stealth probe (`stress/stealth/`), soak, fuzz, canary |

Further reading: [README.md](README.md), [RELEASING.md](RELEASING.md), [rust/PLAN.md](rust/PLAN.md), [rust/crates/AGENTS.md](rust/crates/AGENTS.md), [firefox-ext/README.md](firefox-ext/README.md), [stress/README.md](stress/README.md).

## Commands

```sh
# Rust
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets --locked -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace --locked

# Extensions, scripts, and release artifacts
bun run typecheck
bun run build && bun run build:firefox
bun test ./test
bun run release:check

# Codegen (run and commit after editing the source)
bun run gen:tables                 # after protocol.json or features.json
bun scripts/gen-snapshot-js.ts     # after rust/crates/browse-page/js/src/*.ts (--check to verify)

# Repo shape & local benchmarks
bash scripts/file-size.sh          # warns > 800 non-test lines, fails > 1,500 (tests > 1,000)
bash scripts/folder-shape.sh
bun stress/perf/run.ts             # isolated loopback perf (see stress/perf/README.md)
# Stealth probe: start an isolated relay on an ephemeral port with a paired disposable profile first (--probe-only only skips public sites; never run public sites in CI)
OPENCODE_BROWSER_HOME=<tmp> OPENCODE_BROWSER_PORT=<port> node stress/stealth/run.ts --probe-only
```

## Working Rules

- **Branch & PRs:** `dev` is the default branch; land changes via PRs to `dev`. Keep `.github/` and release/signing scripts for maintainers.
- **Outside judges in tests:** assert the real DOM, file, or tab effect — not just `isError: false`. Cover background tabs, shadow DOM, iframes, and cross-driver parity where a change touches them.
- **Never touch a live user setup:** automated runs use an isolated `OPENCODE_BROWSER_HOME`, an ephemeral port (never `19988`), and a throwaway browser profile. Kill only PIDs you started, by exact PID.
- **Privacy & logs:** never log page content, typed secrets, or raw credentials in `relay.log`. Keep live-site/WAF benchmark results, private hostnames, local paths, and internal model names out of commits, PRs, and issues.
- **Generated & vendored files:** never hand-edit `*.gen.ts`, `*_gen.rs`, `capture.js`, `naming.js`, or `injected-script.js`. Keep `scripts/file-size-exceptions.txt` and `scripts/folder-shape-exceptions.txt` ratcheting down only.
- **Keep this file true and short.** Stay under ~120 lines; update or delete a line in the same PR when the repo changes.
