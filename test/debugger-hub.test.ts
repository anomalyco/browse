import { beforeEach, describe, expect, test } from "bun:test"
import { installChrome, settle } from "./chrome-stub"

// The relay's debugger attachments across a service worker restart (debugger-hub.ts): the stored list survives the
// worker, and the new worker adopts each attachment it inherited that still answers, replacing only a stale one.

const stub = installChrome()
const calls: string[] = []
/** Tabs this extension holds a debugger attachment on, as Chrome keeps them across a worker restart. */
const attached = new Set<number>()
/** Tabs DevTools or another extension holds: chrome refuses ours and our commands fail on them. */
const foreign = new Set<number>()
/** Tabs whose browser target answers Target.getTargetInfo, but whose renderer is wedged (Page.getLayoutMetrics hangs). */
const wedged = new Set<number>()
/** Tabs whose renderer stays wedged even after detach + re-attach. */
const permaWedged = new Set<number>()
let slowGet = false
/** Tabs whose attach Chrome never answers (another extension's UI took the tab over). */
const hung = new Set<number>()
/** Tabs whose detach Chrome never answers (a frozen tab). */
const hungDetach = new Set<number>()
/** Tabs whose chrome.tabs.get never answers. */
const hungGet = new Set<number>()
Object.assign((stub.chrome as unknown as { debugger: object }).debugger, {
  async attach({ tabId }: { tabId: number }) {
    calls.push(`attach ${tabId}`)
    if (hung.has(tabId)) return await new Promise(() => {})
    if (attached.has(tabId) || foreign.has(tabId)) throw new Error("Another debugger is already attached to the tab")
    attached.add(tabId)
    wedged.delete(tabId)
  },
  async detach({ tabId }: { tabId: number }) {
    calls.push(`detach ${tabId}`)
    if (hungDetach.has(tabId)) return await new Promise(() => {})
    attached.delete(tabId)
    wedged.delete(tabId)
  },
  async sendCommand({ tabId }: { tabId: number }, method?: string) {
    if (!attached.has(tabId)) throw new Error("Debugger is not attached to the tab")
    if ((wedged.has(tabId) || permaWedged.has(tabId)) && method === "Page.getLayoutMetrics") return await new Promise(() => {})
    return {}
  },
})
const realGet = stub.chrome.tabs.get
stub.chrome.tabs.get = async (id: number) => {
  if (hungGet.has(id)) return await new Promise(() => {})
  // An early write whose tab lookups answer late must not land after a later write.
  if (slowGet) await new Promise((resolve) => setTimeout(resolve, 30))
  return realGet(id)
}
const { DebuggerHub } = await import("../src/background/debugger-hub")

const stored = async () => ((await stub.chrome.storage.local.get("agentRelayAttached")).agentRelayAttached ?? []) as { tabId: number; url?: string }[]
async function settled() {
  for (let i = 0; i < 20; i++) await settle()
}

let window = 0
beforeEach(async () => {
  stub.state.tabs.clear()
  stub.state.windows.clear()
  calls.length = 0
  attached.clear()
  foreign.clear()
  wedged.clear()
  permaWedged.clear()
  hung.clear()
  hungDetach.clear()
  hungGet.clear()
  slowGet = false
  await stub.chrome.storage.local.remove("agentRelayAttached")
  window = (await stub.chrome.windows.create({ url: "https://user.example/", focused: true })).id
})

describe("relay attachments across a worker restart", () => {
  test("every attached tab reaches storage, even when attaches overlap", async () => {
    const tabs = await Promise.all([1, 2, 3].map((n) => stub.chrome.tabs.create({ windowId: window, url: `https://example.com/${n}`, active: false })))
    slowGet = true
    await DebuggerHub.attach(tabs[0]!.id)
    slowGet = false
    await Promise.all(tabs.slice(1).map((tab) => DebuggerHub.attach(tab.id)))
    await new Promise((resolve) => setTimeout(resolve, 100))
    expect((await stored()).map((item) => item.tabId).sort()).toEqual(tabs.map((tab) => tab.id).sort())
    for (const tab of tabs) await DebuggerHub.detach(tab.id)
    await settled()
    expect(await stored()).toEqual([])
    expect(DebuggerHub.attachedTabs()).toEqual([])
  })

  test("an attachment this worker doesn't own is reported as another debugger's", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/foreign", active: false })
    // Chrome says "already attached", but a command fails on it: DevTools or another extension holds it.
    foreign.add(tab.id)
    await expect(DebuggerHub.attach(tab.id)).rejects.toThrow("Another debugger (DevTools or another extension)")
    expect(DebuggerHub.attachedTabs()).not.toContain(tab.id)
  })

  test("an attach Chrome never answers fails in time, and the next attach tries again", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/hung", active: false })
    hung.add(tab.id)
    await expect(DebuggerHub.attach(tab.id, 20)).rejects.toThrow("Could not attach to this tab: attaching timed out")
    expect(DebuggerHub.attachedTabs()).not.toContain(tab.id)
    hung.delete(tab.id)
    await DebuggerHub.attach(tab.id, 20)
    expect(DebuggerHub.attachedTabs()).toContain(tab.id)
    await DebuggerHub.detach(tab.id)
  })

  test("a new worker adopts an inherited attachment that answers, whatever page the tab shows now", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/a", active: false })
    // What the old worker stored; Chrome kept its attachment, and the page navigated while no worker ran.
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId: tab.id, url: "https://example.com/before" }] })
    attached.add(tab.id)
    await DebuggerHub.restore()
    // No detach and re-attach: that would flash the debugging infobar and resize the page again for nothing.
    expect(calls).toEqual([])
    expect(DebuggerHub.attachedTabs()).toContain(tab.id)
    await settled()
    expect((await stored()).find((item) => item.tabId === tab.id)?.url).toBe("https://example.com/a")
    await DebuggerHub.detach(tab.id)
  })

  test("an inherited attachment whose renderer is wedged is detached and attached again", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/wedged", active: false })
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId: tab.id, url: "https://example.com/wedged" }] })
    attached.add(tab.id)
    wedged.add(tab.id)
    await DebuggerHub.restore(20)
    // Target.getTargetInfo succeeds, but Page.getLayoutMetrics times out: detach and re-attach clears the wedged state.
    expect(calls).toEqual([`detach ${tab.id}`, `attach ${tab.id}`])
    expect(DebuggerHub.attachedTabs()).toContain(tab.id)
    await DebuggerHub.detach(tab.id)
  })

  test("after a reload (attachments gone) only the same page is attached again, never a tab that reused the id", async () => {
    const same = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/same", active: false })
    const other = await stub.chrome.tabs.create({ windowId: window, url: "https://stranger.example/", active: false })
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId: same.id, url: "https://example.com/same" }, { tabId: other.id, url: "https://example.com/gone" }] })
    await DebuggerHub.restore()
    expect(calls).toEqual([`attach ${same.id}`])
    await DebuggerHub.detach(same.id)
  })

  test("a hung detach or tab lookup does not stall detach() or restore() forever", async () => {
    const frozen = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/frozen", active: false })
    const stuckGet = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/stuck-get", active: false })
    const healthy = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/healthy", active: false })
    await stub.chrome.storage.local.set({
      agentRelayAttached: [
        { tabId: frozen.id, url: "https://example.com/frozen" },
        { tabId: stuckGet.id, url: "https://example.com/stuck-get" },
        { tabId: healthy.id, url: "https://example.com/healthy" },
      ],
    })
    // Do NOT add frozen.id to `hung`: Chrome immediately answers "already attached" and Target.getTargetInfo
    // succeeds on the browser process, so restore() must not call attach() and re-adopt the frozen renderer.
    attached.add(frozen.id)
    attached.add(healthy.id)
    wedged.add(frozen.id)
    hungDetach.add(frozen.id)
    hungGet.add(stuckGet.id)

    await DebuggerHub.restore(20, 30)
    expect(DebuggerHub.attachedTabs()).toContain(healthy.id)
    expect(DebuggerHub.attachedTabs()).not.toContain(frozen.id)
    expect(DebuggerHub.attachedTabs()).not.toContain(stuckGet.id)
    expect(calls).not.toContain(`attach ${frozen.id}`)

    await DebuggerHub.detach(frozen.id, 30)
    expect(DebuggerHub.attachedTabs()).not.toContain(frozen.id)
    await DebuggerHub.detach(healthy.id, 30)
  })

  test("restore does not adopt a tab whose renderer stays wedged after detach and re-attach", async () => {
    const stuck = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/perma", active: false })
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId: stuck.id, url: "https://example.com/perma" }] })
    attached.add(stuck.id)
    permaWedged.add(stuck.id)

    await DebuggerHub.restore(20, 30)
    expect(DebuggerHub.attachedTabs()).not.toContain(stuck.id)
  })

  test("restore does not adopt a matching-URL fallback tab whose renderer is wedged", async () => {
    const stuck = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/reload-perma", active: false })
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId: stuck.id, url: "https://example.com/reload-perma" }] })
    permaWedged.add(stuck.id)

    await DebuggerHub.restore(20, 30)
    await settled()
    expect(calls).toEqual([`attach ${stuck.id}`, `detach ${stuck.id}`])
    expect(DebuggerHub.attachedTabs()).not.toContain(stuck.id)
    expect(await stored()).toEqual([])
  })

  test("a failed or timed-out restore read rejects without overwriting stored attachments", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/keep", active: false })
    const saved = [{ tabId: tab.id, url: "https://example.com/keep" }]
    await stub.chrome.storage.local.set({ agentRelayAttached: saved })
    const realStorageGet = stub.chrome.storage.local.get.bind(stub.chrome.storage.local)
    let mode: "reject" | "hang" = "reject"
    stub.chrome.storage.local.get = (async (keys?: unknown) => {
      if (keys === "agentRelayAttached") {
        if (mode === "reject") throw new Error("storage unavailable")
        return await new Promise(() => {})
      }
      return realStorageGet(keys as string | string[])
    }) as typeof stub.chrome.storage.local.get
    try {
      await expect(DebuggerHub.restore(20, 30)).rejects.toThrow("storage unavailable")
      mode = "hang"
      await expect(DebuggerHub.restore(20, 30)).rejects.toThrow("restore read timed out")
      await settled()
    } finally {
      stub.chrome.storage.local.get = realStorageGet
    }
    expect(await stored()).toEqual(saved)
    expect(DebuggerHub.attachedTabs()).not.toContain(tab.id)
  })

  test("a delayed storage.local.set stays serialized and cannot overwrite a newer persist", async () => {
    const first = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/p1", active: false })
    const second = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/p2", active: false })
    const realSet = stub.chrome.storage.local.set.bind(stub.chrome.storage.local)
    let releaseFirst: (() => void) | undefined
    let firstStarted = false
    let setCalls = 0
    stub.chrome.storage.local.set = (async (items: Record<string, unknown>) => {
      if ("agentRelayAttached" in items) {
        setCalls++
        if (!firstStarted) {
          firstStarted = true
          await new Promise<void>((resolve) => {
            releaseFirst = resolve
          })
        }
      }
      return realSet(items)
    }) as typeof stub.chrome.storage.local.set
    try {
      await DebuggerHub.attach(first.id)
      await settled()
      expect(firstStarted).toBe(true)
      await DebuggerHub.attach(second.id)
      await settled()
      // Second write must wait behind the in-flight first write rather than overtaking it.
      expect(setCalls).toBe(1)
      releaseFirst?.()
      await settled()
      expect((await stored()).map((item) => item.tabId).sort()).toEqual([first.id, second.id].sort())
    } finally {
      releaseFirst?.()
      stub.chrome.storage.local.set = realSet
      await DebuggerHub.detach(first.id)
      await DebuggerHub.detach(second.id)
    }
  })
})

describe("an attachment the extension's memory still lists", () => {
  test("is attached again once Chrome no longer holds it, instead of reporting success", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/stale", active: false })
    await DebuggerHub.attach(tab.id)
    // Chrome dropped the attachment without onDetach reaching the extension.
    attached.delete(tab.id)
    calls.length = 0
    await DebuggerHub.attach(tab.id)
    expect(calls).toEqual([`attach ${tab.id}`])
    expect(attached.has(tab.id)).toBe(true)
    await DebuggerHub.detach(tab.id)
  })

  test("a detach during an attach in flight leaves the tab detached, in memory and in Chrome", async () => {
    const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/racing", active: false })
    const attaching = DebuggerHub.attach(tab.id)
    await DebuggerHub.detach(tab.id)
    await attaching
    expect(DebuggerHub.attachedTabs()).not.toContain(tab.id)
    expect(attached.has(tab.id)).toBe(false)
    // The next attach really attaches.
    await DebuggerHub.attach(tab.id)
    expect(attached.has(tab.id)).toBe(true)
    await DebuggerHub.detach(tab.id)
  })
})
