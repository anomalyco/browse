import { expect, test } from "bun:test"
import { revokeAll } from "../firefox-ext/src/background"
import { createNetworkManager } from "../firefox-ext/src/network"
import { installBrowserAction } from "../firefox-ext/src/toolbar"
import type { RelayConnectionStatus } from "../src/shared/connection"
import { StubEvent } from "./chrome-stub"

test("Stop all attempts every grant even if one release fails", async () => {
  const net = createNetworkManager()
  net.grantTab(1, "lent")
  net.grantTab(2, "created")
  const revoke = net.revokeTab
  net.revokeTab = (tabId, notify) => {
    if (tabId === 1) throw new Error("Release failed")
    revoke(tabId, notify)
  }
  expect(await revokeAll(net)).toEqual({ ok: false, error: "Release failed" })
  expect([...net.authorizedTabs.keys()]).toEqual([1])
})

test("Firefox grants override the global action until Stop all, individual release or connection reset", async () => {
  const g = globalThis as Record<string, unknown>
  const previous = g.browser
  const onUpdated = new StubEvent()
  const onCreated = new StubEvent()
  const icons = new Map<number | undefined, Record<number, string>>()
  const titles = new Map<number | undefined, string | null>()
  const badges = new Map<number | undefined, string | null>()
  const colors = new Map<number | undefined, string | null>()
  const textColors = new Map<number | undefined, string>()
  g.browser = {
    tabs: { onCreated, onUpdated },
    browserAction: {
      async setIcon({ tabId, path }: { tabId?: number; path: Record<number, string> }) { icons.set(tabId, path) },
      async setTitle({ tabId, title }: { tabId?: number; title: string | null }) { titles.set(tabId, title) },
      async setBadgeText({ tabId, text }: { tabId?: number; text: string | null }) { badges.set(tabId, text) },
      async setBadgeBackgroundColor({ tabId, color }: { tabId?: number; color: string | null }) { colors.set(tabId, color) },
      async setBadgeTextColor({ tabId, color }: { tabId?: number; color: string }) { textColors.set(tabId, color) },
    },
  }
  try {
    let status: RelayConnectionStatus = "connected"
    const net = createNetworkManager(() => refresh())
    const refresh = installBrowserAction(net, () => status)
    await Promise.resolve()
    expect(icons.get(undefined)).toEqual({ 16: "icons/icon-16.png", 32: "icons/icon-32.png" })
    expect(titles.get(undefined)).toBe("OpenCode Browse")
    expect(badges.get(undefined)).toBe("")

    net.grantTab(1, "lent")
    onCreated.emit({ id: 2 })
    await Promise.resolve()
    expect(icons.get(undefined)).toEqual({ 16: "icons/icon-active-16.png", 32: "icons/icon-active-32.png" })
    expect(titles.get(undefined)).toBe("OpenCode Browse · Agents are using 1 tab")
    expect(badges.get(undefined)).toBe("")
    expect(icons.has(2)).toBe(false) // Inherits the global action.
    expect(icons.get(1)?.[16]).toBe("icons/icon-16.png")
    expect(badges.get(1)).toBe("ON")
    expect(colors.get(1)).toBe("#15803d")
    expect(textColors.get(undefined)).toBe("#ffffff")
    expect(textColors.get(1)).toBe("#ffffff")
    expect(titles.get(1)).toBe("OpenCode Browse · Agents can use this tab")

    for (const next of ["unpaired", "refused", "incompatible", "replaced", "disconnected"] as const) {
      status = next
      refresh()
      await Promise.resolve()
      expect(badges.get(undefined)).toBe("!")
      expect(colors.get(undefined)).toBe("#d97706")
      expect(badges.get(1)).toBe("ON")
      expect(colors.get(1)).toBe("#15803d")
    }

    badges.delete(1)
    onUpdated.emit(1, { status: "loading" })
    net.grantTab(3, "created")
    await Promise.resolve()
    expect(titles.get(undefined)).toBe("OpenCode Browse · Agents are using 2 tabs")
    expect(badges.get(1)).toBe("ON")
    expect(badges.get(3)).toBe("ON")

    net.revokeTab(1, true)
    await Promise.resolve()
    expect(icons.get(1)).toEqual({})
    expect(titles.get(1)).toBeNull()
    expect(badges.get(1)).toBeNull()
    expect(colors.get(1)).toBeNull()
    expect(badges.get(undefined)).toBe("!")
    expect(titles.get(undefined)).toBe("OpenCode Browse · Agents are using 1 tab")

    for (const next of ["offline", "connecting", "connected"] as const) {
      status = next
      refresh()
      await Promise.resolve()
      expect(badges.get(undefined)).toBe("")
    }

    expect(await revokeAll(net)).toEqual({ ok: true, count: 1 })
    expect(icons.get(undefined)?.[16]).toBe("icons/icon-16.png")
    expect(badges.get(3)).toBeNull()
    net.grantTab(4, "popup")
    await Promise.resolve()
    net.clearAll()
    await Promise.resolve()
    expect(titles.get(undefined)).toBe("OpenCode Browse")
    expect(badges.get(4)).toBeNull()
  } finally {
    g.browser = previous
  }
})
