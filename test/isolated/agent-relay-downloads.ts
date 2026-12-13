import { beforeEach, describe, expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
// Start with chrome.downloads hidden (MV3 before optional permission grant) to verify startup never throws.
stub.state.downloadsApiHidden = true

const TOKEN = "test-token-downloads-0123456789abcdef"
const PORT = 19909
const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })

await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
const { createAgentRelay } = await import("../../src/background/agent-relay")
const { ACTIVE_DOWNLOADS_STORAGE_KEY, createRelayDownloads } = await import("../../src/background/agent-relay/downloads")
const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 300 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}
const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent
let nextCommand = 1
async function command(method: string, params: Record<string, unknown>) {
  const id = nextCommand++
  socket().deliver({ id, method, params })
  await until(() => socket().received.some((message) => message.id === id))
  const reply = socket().received.find((message) => message.id === id)!
  expect(reply.error).toBeUndefined()
  return reply.result as Record<string, unknown>
}

const downloadEvents = (method: "downloads.started" | "downloads.completed") =>
  socket()
    .received.filter((m) => m.method === method)
    .map((m) => m.params as Record<string, unknown>)

const settingsEvents = () =>
  socket()
    .received.filter((m) => m.method === "settings")
    .map((m) => m.params as Record<string, unknown>)

async function agentTab(url: string) {
  const { tabId } = (await command("tabs.create", { url, active: false })) as { tabId: number }
  await command("debugger.attach", { tabId })
  event("tabs.onUpdated").emit(tabId, { url }, { id: tabId, url })
  return tabId
}

async function enableDownloadsLab() {
  stub.state.downloadsApiHidden = false
  await stub.chrome.storage.local.set({ labsDownloads: "on" })
  await stub.chrome.permissions.request({ permissions: ["downloads"] })
  await until(() => {
    const last = settingsEvents().at(-1) as { labs?: { downloads?: string } } | undefined
    return last?.labs?.downloads === "on"
  })
}

beforeEach(async () => {
  await until(() => relay.state().status === "connected")
  await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
  stub.state.downloads.clear()
  await stub.chrome.storage.session.remove(ACTIVE_DOWNLOADS_STORAGE_KEY)
  socket().received.length = 0
})

describe("Labs downloads permission gating & lifecycle", () => {
  test("stays completely off with zero downloads listeners when disabled or missing permission", async () => {
    // Hidden chrome.downloads did not throw during relay init.
    stub.state.downloadsApiHidden = false
    expect(event("downloads.onCreated").listeners.length).toBe(0)
    expect(event("downloads.onChanged").listeners.length).toBe(0)

    // Turning storage on WITHOUT chrome.permissions grant keeps lab off and attaches zero listeners.
    await stub.chrome.storage.local.set({ labsDownloads: "on" })
    await until(() => settingsEvents().length >= 1)
    expect((settingsEvents().at(-1) as { labs: { downloads: string } }).labs.downloads).toBe("off")
    expect(event("downloads.onCreated").listeners.length).toBe(0)
    expect(event("downloads.onChanged").listeners.length).toBe(0)

    // Granting permission attaches listeners dynamically and pushes labs.downloads: "on".
    await stub.chrome.permissions.request({ permissions: ["downloads"] })
    await until(() => (settingsEvents().at(-1) as { labs?: { downloads?: string } } | undefined)?.labs?.downloads === "on")
    expect(event("downloads.onCreated").listeners.length).toBe(1)
    expect(event("downloads.onChanged").listeners.length).toBe(1)

    // Revoking permission externally detaches listeners and immediately pushes labs.downloads: "off".
    await stub.chrome.permissions.remove({ permissions: ["downloads"] })
    await until(() => (settingsEvents().at(-1) as { labs?: { downloads?: string } } | undefined)?.labs?.downloads === "off")
    expect(event("downloads.onCreated").listeners.length).toBe(0)
    expect(event("downloads.onChanged").listeners.length).toBe(0)
  })
})

describe("download per-tab attribution & reconciliation", () => {
  test("concurrent downloads with identical suggested filename across two tabs (distinct URLs and identical URLs with distinct referrers)", async () => {
    await enableDownloadsLab()
    socket().received.length = 0

    const tabA = await agentTab("https://app.example/team-a")
    const tabB = await agentTab("https://app.example/team-b")

    // Case 1: identical suggestedFilename ("report.csv"), distinct URLs.
    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-a1",
      url: "https://cdn.example/export?id=a",
      suggestedFilename: "report.csv",
    })
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadWillBegin", {
      frameId: "f2",
      guid: "guid-b1",
      url: "https://cdn.example/export?id=b",
      suggestedFilename: "report.csv",
    })
    // Deliver DownloadItems in reverse order to prove attribution does not rely on order alone.
    const itemB1 = {
      id: 101,
      url: "https://cdn.example/export?id=b",
      finalUrl: "https://cdn.example/export?id=b",
      referrer: "https://app.example/team-b",
      filename: "/Users/me/Downloads/report (1).csv",
      state: "complete",
      fileSize: 222,
      bytesReceived: 222,
      mime: "text/csv",
    }
    const itemA1 = {
      id: 102,
      url: "https://cdn.example/export?id=a",
      finalUrl: "https://cdn.example/export?id=a",
      referrer: "https://app.example/team-a",
      filename: "/Users/me/Downloads/report.csv",
      state: "complete",
      fileSize: 111,
      bytesReceived: 111,
      mime: "text/csv",
    }
    stub.state.downloads.set(101, itemB1)
    stub.state.downloads.set(102, itemA1)
    event("downloads.onCreated").emit(itemB1)
    event("downloads.onCreated").emit(itemA1)
    event("downloads.onChanged").emit({ id: 101, state: { previous: "in_progress", current: "complete" } })
    event("downloads.onChanged").emit({ id: 102, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 2)
    const completed1 = downloadEvents("downloads.completed")
    const forA = completed1.find((e) => e.tabId === tabA)!
    const forB = completed1.find((e) => e.tabId === tabB)!
    expect(forA).toMatchObject({ id: "guid-a1", status: "completed", suggestedFilename: "report.csv", bytes: 111, sourcePath: "/Users/me/Downloads/report.csv" })
    expect(forB).toMatchObject({ id: "guid-b1", status: "completed", suggestedFilename: "report.csv", bytes: 222, sourcePath: "/Users/me/Downloads/report (1).csv" })

    // Case 2: identical URL AND identical suggestedFilename, disambiguated by referrer!
    socket().received.length = 0
    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-same-a",
      url: "https://app.example/download",
      suggestedFilename: "report.csv",
    })
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadWillBegin", {
      frameId: "f2",
      guid: "guid-same-b",
      url: "https://app.example/download",
      suggestedFilename: "report.csv",
    })
    const sameItemB = {
      id: 201,
      url: "https://app.example/download",
      finalUrl: "https://app.example/download",
      referrer: "https://app.example/team-b",
      filename: "/Users/me/Downloads/report (2).csv",
      state: "complete",
      fileSize: 900,
      bytesReceived: 900,
      mime: "text/csv",
    }
    const sameItemA = {
      id: 202,
      url: "https://app.example/download",
      finalUrl: "https://app.example/download",
      referrer: "https://app.example/team-a",
      filename: "/Users/me/Downloads/report (3).csv",
      state: "complete",
      fileSize: 300,
      bytesReceived: 300,
      mime: "text/csv",
    }
    stub.state.downloads.set(201, sameItemB)
    stub.state.downloads.set(202, sameItemA)
    event("downloads.onCreated").emit(sameItemB)
    event("downloads.onCreated").emit(sameItemA)
    event("downloads.onChanged").emit({ id: 201, state: { previous: "in_progress", current: "complete" } })
    event("downloads.onChanged").emit({ id: 202, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 2)
    const completed2 = downloadEvents("downloads.completed")
    expect(completed2.find((e) => e.tabId === tabA)).toMatchObject({ id: "guid-same-a", bytes: 300, sourcePath: "/Users/me/Downloads/report (3).csv" })
    expect(completed2.find((e) => e.tabId === tabB)).toMatchObject({ id: "guid-same-b", bytes: 900, sourcePath: "/Users/me/Downloads/report (2).csv" })
  })

  test("handles downloads.onCreated firing before Page.downloadWillBegin", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const tabId = await agentTab("https://app.example/early")

    const item = {
      id: 301,
      url: "https://cdn.example/early.bin",
      finalUrl: "https://cdn.example/early.bin",
      referrer: "https://app.example/early",
      filename: "/Users/me/Downloads/early.bin",
      state: "complete",
      fileSize: 42,
      bytesReceived: 42,
    }
    stub.state.downloads.set(301, item)
    // Chrome emits onCreated BEFORE CDP Page.downloadWillBegin arrives.
    event("downloads.onCreated").emit(item)
    event("debugger.onEvent").emit({ tabId }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-early",
      url: "https://cdn.example/early.bin",
      suggestedFilename: "early.bin",
    })
    event("downloads.onChanged").emit({ id: 301, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 1)
    expect(downloadEvents("downloads.completed")[0]).toMatchObject({
      tabId,
      id: "guid-early",
      status: "completed",
      suggestedFilename: "early.bin",
      bytes: 42,
    })
  })

  test("attributes target=_blank transient download tab via onCreatedNavigationTarget + redirect tracking", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const openerTabId = await agentTab("https://app.example/reports")
    const childTabId = 9876

    event("webNavigation.onCreatedNavigationTarget").emit({
      sourceTabId: openerTabId,
      tabId: childTabId,
      url: "https://app.example/go-download",
    })
    // Simulate a redirect recorded by the tab-scoped webRequest listener before the child tab closes.
    const redirectListeners = event("webRequest.onBeforeRedirect").listeners
    expect(redirectListeners.length).toBeGreaterThan(0)
    event("webRequest.onBeforeRedirect").emit({
      tabId: childTabId,
      url: "https://app.example/go-download",
      redirectUrl: "https://files.example/final/invoice.pdf",
    })
    // Child tab closes before debugger ever attaches.
    event("tabs.onRemoved").emit(childTabId, { windowId: 100, isWindowClosing: false })

    const item = {
      id: 401,
      url: "https://app.example/go-download",
      finalUrl: "https://files.example/final/invoice.pdf",
      referrer: "https://app.example/reports",
      filename: "/Users/me/Downloads/invoice.pdf",
      state: "complete",
      fileSize: 512,
      bytesReceived: 512,
      mime: "application/pdf",
    }
    stub.state.downloads.set(401, item)
    event("downloads.onCreated").emit(item)
    event("downloads.onChanged").emit({ id: 401, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 1)
    expect(downloadEvents("downloads.started")[0]).toMatchObject({ tabId: openerTabId, id: "401" })
    expect(downloadEvents("downloads.completed")[0]).toMatchObject({
      tabId: openerTabId,
      id: "401",
      status: "completed",
      suggestedFilename: "invoice.pdf",
      bytes: 512,
      sourcePath: "/Users/me/Downloads/invoice.pdf",
    })
  })

  test("ignores non-relay user downloads and other extensions' downloads", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const tabId = await agentTab("https://app.example/agent")

    // Unrelated user download on non-relay tab.
    const userItem = {
      id: 501,
      url: "https://personal.example/photo.jpg",
      finalUrl: "https://personal.example/photo.jpg",
      referrer: "https://personal.example/",
      filename: "/Users/me/Downloads/photo.jpg",
      state: "complete",
      fileSize: 9999,
      bytesReceived: 9999,
    }
    // Download started by another extension (even matching an agent URL!).
    event("debugger.onEvent").emit({ tabId }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-other-ext",
      url: "https://app.example/file.zip",
      suggestedFilename: "file.zip",
    })
    const extItem = {
      id: 502,
      url: "https://app.example/file.zip",
      finalUrl: "https://app.example/file.zip",
      referrer: "https://app.example/agent",
      filename: "/Users/me/Downloads/file.zip",
      byExtensionId: "other-extension-id",
      state: "complete",
      fileSize: 123,
      bytesReceived: 123,
    }
    stub.state.downloads.set(501, userItem)
    stub.state.downloads.set(502, extItem)
    event("downloads.onCreated").emit(userItem)
    event("downloads.onCreated").emit(extItem)
    event("downloads.onChanged").emit({ id: 501, state: { previous: "in_progress", current: "complete" } })
    event("downloads.onChanged").emit({ id: 502, state: { previous: "in_progress", current: "complete" } })

    for (let i = 0; i < 15; i++) await settle()
    expect(downloadEvents("downloads.completed")).toEqual([])
  })

  test("reports cancelled (USER_CANCELED) and failed (NETWORK_FAILED) downloads without sourcePath", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const tabId = await agentTab("https://app.example/errors")

    event("debugger.onEvent").emit({ tabId }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-cancel",
      url: "https://cdn.example/big.iso",
      suggestedFilename: "big.iso",
    })
    event("debugger.onEvent").emit({ tabId }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-fail",
      url: "https://cdn.example/broken.bin",
      suggestedFilename: "broken.bin",
    })

    const canceledItem = {
      id: 601,
      url: "https://cdn.example/big.iso",
      finalUrl: "https://cdn.example/big.iso",
      referrer: "https://app.example/errors",
      filename: "/Users/me/Downloads/big.iso",
      state: "interrupted",
      error: "USER_CANCELED",
      fileSize: -1,
      bytesReceived: 1024,
    }
    const failedItem = {
      id: 602,
      url: "https://cdn.example/broken.bin",
      finalUrl: "https://cdn.example/broken.bin",
      referrer: "https://app.example/errors",
      filename: "/Users/me/Downloads/broken.bin",
      state: "interrupted",
      error: "NETWORK_FAILED",
      fileSize: -1,
      bytesReceived: 512,
    }
    stub.state.downloads.set(601, canceledItem)
    stub.state.downloads.set(602, failedItem)
    event("downloads.onCreated").emit(canceledItem)
    event("downloads.onCreated").emit(failedItem)
    event("downloads.onChanged").emit({ id: 601, state: { previous: "in_progress", current: "interrupted" } })
    event("downloads.onChanged").emit({ id: 602, state: { previous: "in_progress", current: "interrupted" } })

    await until(() => downloadEvents("downloads.completed").length === 2)
    const events = downloadEvents("downloads.completed")
    const canceled = events.find((e) => e.id === "guid-cancel")!
    const failed = events.find((e) => e.id === "guid-fail")!
    expect(canceled).toMatchObject({ tabId, status: "cancelled", error: "USER_CANCELED", bytes: 1024, suggestedFilename: "big.iso" })
    expect(canceled.sourcePath).toBeUndefined()
    expect(failed).toMatchObject({ tabId, status: "failed", error: "NETWORK_FAILED", bytes: 512, suggestedFilename: "broken.bin" })
    expect(failed.sourcePath).toBeUndefined()
  })

  test("hydrates claimed downloads from chrome.storage.session across MV3 worker restart", async () => {
    await enableDownloadsLab()
    // Simulate a fresh worker instance waking up with a persisted claimed download in storage.session.
    const sent: Record<string, unknown>[] = []
    const freshCtx = {
      relayTabs: new Set<number>([777]),
      send: (msg: Record<string, unknown>) => sent.push(msg),
    } as any

    const persisted = [
      {
        downloadId: 701,
        tabId: 777,
        id: "guid-persisted",
        guid: "guid-persisted",
        suggestedFilename: "archive.tar.gz",
        url: "https://cdn.example/archive.tar.gz",
        startedAt: Date.now() - 5_000,
      },
    ]
    await stub.chrome.storage.session.set({ [ACTIVE_DOWNLOADS_STORAGE_KEY]: persisted })
    const item = {
      id: 701,
      url: "https://cdn.example/archive.tar.gz",
      finalUrl: "https://cdn.example/archive.tar.gz",
      filename: "/Users/me/Downloads/archive.tar.gz",
      state: "complete",
      fileSize: 4096,
      bytesReceived: 4096,
      mime: "application/gzip",
    }
    stub.state.downloads.set(701, item)

    const freshDownloads = createRelayDownloads(freshCtx)
    freshDownloads.setEnabled(true)
    event("downloads.onChanged").emit({ id: 701, state: { previous: "in_progress", current: "complete" } })

    await until(() => sent.some((m) => m.method === "downloads.completed"))
    expect(sent.find((m) => m.method === "downloads.completed")?.params).toMatchObject({
      tabId: 777,
      id: "guid-persisted",
      status: "completed",
      suggestedFilename: "archive.tar.gz",
      bytes: 4096,
      sourcePath: "/Users/me/Downloads/archive.tar.gz",
    })
    freshDownloads.setEnabled(false)
  })
})