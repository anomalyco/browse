import { describe, expect, test } from "bun:test"
import { cliUpdateNotice, selfUpdatingInstall, type RelayAutoUpdate } from "../src/shared/protocol"
import { relayAutoUpdate } from "../src/background/agent-relay/wire"
import { cliUpdateText } from "../src/status/describe"

// When the extension tells the user its browse CLI is out of date, and when a normal pending auto-update stays quiet.

const NOW = Date.parse("2026-11-14T12:00:00.000Z")
const iso = (at: number) => new Date(at).toISOString()
const minutes = (count: number) => count * 60_000
const base: RelayAutoUpdate = {
  install: "binary",
  cli: "browse",
  mode: "on",
  effective: "on",
  version: "0.0.16",
  latest: "0.0.17",
  latestAt: iso(NOW - minutes(5)),
}

describe("cliUpdateNotice", () => {
  test("says nothing when the running version is the latest", () => {
    expect(cliUpdateNotice({ ...base, latest: "0.0.16" }, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, latest: undefined }, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, version: undefined }, NOW)).toBeUndefined()
    expect(cliUpdateNotice(undefined, NOW)).toBeUndefined()
  })

  test("waits quietly while a self-updating install is pending", () => {
    expect(cliUpdateNotice(base, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, install: "npm" }, NOW)).toBeUndefined()
  })

  test("mentions a self-update that stayed pending for over a day", () => {
    const notice = cliUpdateNotice({ ...base, latestAt: iso(NOW - minutes(25 * 60)) }, NOW)
    expect(notice).toMatchObject({ current: "0.0.16", latest: "0.0.17", reason: "pending", command: "browse update" })
    // Exactly a day is still the normal window.
    expect(cliUpdateNotice({ ...base, latestAt: iso(NOW - 24 * 60 * 60_000) }, NOW)).toBeUndefined()
    // Without a timestamp (an older relay), there is no pending clock to judge.
    expect(cliUpdateNotice({ ...base, latestAt: undefined }, NOW)).toBeUndefined()
  })

  test("mentions updates that are notify-only or off", () => {
    expect(cliUpdateNotice({ ...base, install: "npm", mode: "notify", effective: "notify" }, NOW)).toMatchObject({
      reason: "mode",
      command: "npm install -g @opencode/browse@latest",
    })
    expect(cliUpdateNotice({ ...base, install: "npm", mode: "off", effective: "off" }, NOW)).toMatchObject({ reason: "mode" })
    // An environment override can turn off what the stored mode says.
    expect(cliUpdateNotice({ ...base, install: "npm", mode: "on", effective: "off" }, NOW)).toMatchObject({ reason: "mode" })
  })

  test("mentions installs that can't update themselves", () => {
    expect(cliUpdateNotice({ ...base, install: "npx", effective: "off" }, NOW)).toMatchObject({
      reason: "install",
      command: "npx @opencode/browse@latest install",
    })
    expect(cliUpdateNotice({ ...base, install: "other", effective: "off" }, NOW)).toMatchObject({ reason: "install", command: "browse update" })
    expect(cliUpdateNotice({ ...base, install: "other", cli: "node /src/cli.mjs", effective: "off" }, NOW)).toMatchObject({
      command: "node /src/cli.mjs update",
    })
  })

  test("mentions a failed attempt for the release it tried", () => {
    expect(cliUpdateNotice({ ...base, lastError: { message: "npm failed", at: iso(NOW - minutes(30)), version: "0.0.17" } }, NOW)).toMatchObject({
      reason: "failed",
    })
    expect(cliUpdateNotice({ ...base, lastError: { message: "npm failed", at: iso(NOW - minutes(30)) } }, NOW)).toMatchObject({ reason: "failed" })
    // A failure for another release doesn't change what a normal pending update is doing.
    expect(cliUpdateNotice({ ...base, lastError: { message: "npm failed", at: iso(NOW - minutes(30)), version: "0.0.15" } }, NOW)).toBeUndefined()
  })

  test("doesn't call a rollback or a different prerelease an update", () => {
    expect(cliUpdateNotice({ ...base, latest: "0.0.15" }, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, install: "npm", version: "0.0.17-dev.3", latest: "0.0.17-dev.2" }, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, install: "npm", version: "0.0.17", latest: "0.0.17-beta.2" }, NOW)).toBeUndefined()
  })

  test("orders dev runs and treats an unknown shape as a different build", () => {
    expect(cliUpdateNotice({ ...base, install: "npm", mode: "notify", effective: "notify", version: "0.0.17-dev.2", latest: "0.0.17-dev.3" }, NOW)).toMatchObject({
      reason: "mode",
    })
    expect(cliUpdateNotice({ ...base, mode: "notify", effective: "notify", latest: "build-20261114" }, NOW)).toMatchObject({ reason: "mode" })
  })

  test("uses the relay's command for a binary install and names the version plainly", () => {
    const notice = cliUpdateNotice({ ...base, cli: "/opt/browse/bin/browse", mode: "notify", effective: "notify" }, NOW)!
    expect(notice.command).toBe("/opt/browse/bin/browse update")
    expect(cliUpdateText(notice)).toBe("browse 0.0.16 is out of date (0.0.17 is out). Run `/opt/browse/bin/browse update`.")
  })
})

describe("package manager installs", () => {
  test("use the relay's exact update command for each method", () => {
    const table: Array<[RelayAutoUpdate["install"], RelayAutoUpdate["method"], string]> = [
      ["binary", "bun", "bun add -g @opencode/browse@dev"],
      ["binary", "pnpm", "pnpm add -g @opencode/browse@dev"],
      ["binary", "yarn", "yarn global add @opencode/browse@dev"],
      ["binary", "volta", "volta install @opencode/browse@dev"],
      ["npm", "npm", "npm install -g @opencode/browse@dev"],
      ["npx", "bunx", "bunx @opencode/browse@dev install"],
      ["npx", "pnpm-dlx", "pnpm dlx @opencode/browse@dev install"],
    ]
    for (const [install, method, updateCommand] of table) {
      const update = { ...base, install, method, updateCommand, mode: "notify" as const, effective: "notify" as const }
      // A runner can't update itself, whatever the mode.
      expect(cliUpdateNotice(update, NOW)).toMatchObject({ reason: install === "npx" ? "install" : "mode", command: updateCommand })
    }
  })

  test("a self-updating bun install stays quiet while its update is pending, as a binary does", () => {
    expect(cliUpdateNotice({ ...base, install: "binary", method: "bun", updateCommand: "bun add -g @opencode/browse@dev" }, NOW)).toBeUndefined()
    expect(cliUpdateNotice({ ...base, install: "npx", method: "bunx", effective: "off", updateCommand: "bunx @opencode/browse install" }, NOW)).toMatchObject({
      reason: "install",
      command: "bunx @opencode/browse install",
    })
  })

  test("offer the update mode for installs that update themselves", () => {
    expect(selfUpdatingInstall({ install: "npm" })).toBe(true)
    expect(selfUpdatingInstall({ install: "binary", method: "pnpm" })).toBe(true)
    expect(selfUpdatingInstall({ install: "binary", method: "binary" })).toBe(true)
    expect(selfUpdatingInstall({ install: "other", method: "pacman" })).toBe(false)
    expect(selfUpdatingInstall({ install: "checkout", method: "checkout" })).toBe(false)
    expect(selfUpdatingInstall({ install: "npx", method: "bunx" })).toBe(false)
    expect(selfUpdatingInstall(undefined)).toBe(false)
  })

  test("notifies pacman installs with their AUR helper command without self-updating", () => {
    expect(
      cliUpdateNotice(
        { ...base, install: "other", method: "pacman", mode: "on", effective: "off", updateCommand: "yay -Syu opencode-browse-bin" },
        NOW,
      ),
    ).toMatchObject({
      reason: "install",
      command: "yay -Syu opencode-browse-bin",
    })
  })
})

describe("relayAutoUpdate", () => {
  test("keeps the exact method and update command a newer relay sends", () => {
    const update = relayAutoUpdate({ install: "binary", method: "yarn", updateCommand: "yarn global add @opencode/browse", mode: "on", effective: "on" })
    expect(update).toMatchObject({ install: "binary", method: "yarn", updateCommand: "yarn global add @opencode/browse" })
    const pacman = relayAutoUpdate({ install: "other", method: "pacman", updateCommand: "yay -Syu opencode-browse-bin", mode: "on", effective: "off" })
    expect(pacman).toMatchObject({ install: "other", method: "pacman", updateCommand: "yay -Syu opencode-browse-bin" })
    expect(relayAutoUpdate({ install: "binary", method: "brew", mode: "on", effective: "on" })?.method).toBeUndefined()
    expect(relayAutoUpdate({ install: "binary", updateCommand: "x".repeat(501), mode: "on", effective: "on" })?.updateCommand).toBeUndefined()
  })

  test("keeps the install kind, timestamps and the last failure the relay sent", () => {
    expect(
      relayAutoUpdate({
        install: "npx",
        cli: "npx @opencode/browse",
        mode: "on",
        effective: "off",
        version: "0.0.16",
        latest: "0.0.17",
        latestAt: iso(NOW - minutes(5)),
        checkedAt: iso(NOW),
        lastError: { message: "npm failed", at: iso(NOW), version: "0.0.17", attempts: 2 },
        checkFailed: "couldn't get https://anoma.ly/release/browse/cli/stable.json: invalid peer certificate: UnknownIssuer",
      }),
    ).toEqual({
      install: "npx",
      cli: "npx @opencode/browse",
      mode: "on",
      effective: "off",
      version: "0.0.16",
      latest: "0.0.17",
      latestAt: iso(NOW - minutes(5)),
      checkedAt: iso(NOW),
      lastError: { message: "npm failed", at: iso(NOW), version: "0.0.17", attempts: 2 },
      checkFailed: "couldn't get https://anoma.ly/release/browse/cli/stable.json: invalid peer certificate: UnknownIssuer",
    })
    expect(relayAutoUpdate({ install: "binary", mode: "on", effective: "on", checkFailed: "x".repeat(301) })?.checkFailed).toBe("x".repeat(300))
  })

  test("drops malformed failures and unknown installs from an older or newer relay", () => {
    expect(relayAutoUpdate({ install: "binary", mode: "on", effective: "on", lastError: { message: 1 } })).toMatchObject({ install: "binary" })
    expect(relayAutoUpdate({ install: "binary", mode: "on", effective: "on", lastError: { message: 1 } })?.lastError).toBeUndefined()
    expect(relayAutoUpdate({ install: "unknown", mode: "on", effective: "on" })?.install).toBe("other")
    expect(relayAutoUpdate({ install: "npm", mode: "on", effective: "on", lastError: { message: "x", at: iso(NOW), attempts: 0 } })?.lastError).toEqual({
      message: "x",
      at: iso(NOW),
    })
  })
})
