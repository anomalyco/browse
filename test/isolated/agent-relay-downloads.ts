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

  test("defers ambiguous concurrent downloads with identical URL/filename/referrer and reversed order until terminal bytes disambiguate", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    // Both tabs are on the exact same URL (identical referrer), downloading the exact same URL and filename.
    const tabA = await agentTab("https://app.example/shared")
    const tabB = await agentTab("https://app.example/shared")

    // Reversed ordering: CDP A begins, then DownloadItem B arrives BEFORE CDP B begins!
    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-rev-a",
      url: "https://app.example/export",
      suggestedFilename: "report.csv",
    })
    const itemB = {
      id: 801,
      url: "https://app.example/export",
      finalUrl: "https://app.example/export",
      referrer: "https://app.example/shared",
      filename: "/Users/me/Downloads/report (1).csv",
      state: "in_progress",
      bytesReceived: 0,
      fileSize: -1,
    }
    const itemA = {
      id: 802,
      url: "https://app.example/export",
      finalUrl: "https://app.example/export",
      referrer: "https://app.example/shared",
      filename: "/Users/me/Downloads/report.csv",
      state: "in_progress",
      bytesReceived: 0,
      fileSize: -1,
    }
    stub.state.downloads.set(801, itemB)
    stub.state.downloads.set(802, itemA)
    event("downloads.onCreated").emit(itemB)
    // CDP B arrives after itemB was created — provisional pairing must reopen so neither is misattributed!
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadWillBegin", {
      frameId: "f2",
      guid: "guid-rev-b",
      url: "https://app.example/export",
      suggestedFilename: "report.csv",
    })
    event("downloads.onCreated").emit(itemA)

    // Terminal evidence arrives: distinct byte sizes resolve the exact bijection (itemB=777 -> tabB, itemA=333 -> tabA).
    stub.state.downloads.set(801, { ...itemB, state: "complete", fileSize: 777, bytesReceived: 777, mime: "text/csv" })
    stub.state.downloads.set(802, { ...itemA, state: "complete", fileSize: 333, bytesReceived: 333, mime: "text/csv" })
    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadProgress", { guid: "guid-rev-a", receivedBytes: 333, totalBytes: 333, state: "completed" })
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadProgress", { guid: "guid-rev-b", receivedBytes: 777, totalBytes: 777, state: "completed" })
    event("downloads.onChanged").emit({ id: 801, state: { previous: "in_progress", current: "complete" } })
    event("downloads.onChanged").emit({ id: 802, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 2)
    const done = downloadEvents("downloads.completed")
    expect(done.find((e) => e.tabId === tabA)).toMatchObject({ id: "guid-rev-a", status: "completed", bytes: 333, sourcePath: "/Users/me/Downloads/report.csv" })
    expect(done.find((e) => e.tabId === tabB)).toMatchObject({ id: "guid-rev-b", status: "completed", bytes: 777, sourcePath: "/Users/me/Downloads/report (1).csv" })
  })

  test("fails indeterminate concurrent downloads explicitly instead of guessing ownership", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const tabA = await agentTab("https://app.example/same")
    const tabB = await agentTab("https://app.example/same")

    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-indet-a",
      url: "https://app.example/identical",
      suggestedFilename: "data.csv",
    })
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadWillBegin", {
      frameId: "f2",
      guid: "guid-indet-b",
      url: "https://app.example/identical",
      suggestedFilename: "data.csv",
    })
    // Identical URL, identical filename, identical referrer, AND identical byte size -> genuinely indeterminate!
    const item1 = { id: 811, url: "https://app.example/identical", finalUrl: "https://app.example/identical", referrer: "https://app.example/same", filename: "/Users/me/Downloads/data.csv", state: "complete", fileSize: 500, bytesReceived: 500 }
    const item2 = { id: 812, url: "https://app.example/identical", finalUrl: "https://app.example/identical", referrer: "https://app.example/same", filename: "/Users/me/Downloads/data (1).csv", state: "complete", fileSize: 500, bytesReceived: 500 }
    stub.state.downloads.set(811, item1)
    stub.state.downloads.set(812, item2)
    event("downloads.onCreated").emit(item1)
    event("downloads.onCreated").emit(item2)
    event("debugger.onEvent").emit({ tabId: tabA }, "Page.downloadProgress", { guid: "guid-indet-a", receivedBytes: 500, totalBytes: 500, state: "completed" })
    event("debugger.onEvent").emit({ tabId: tabB }, "Page.downloadProgress", { guid: "guid-indet-b", receivedBytes: 500, totalBytes: 500, state: "completed" })
    event("downloads.onChanged").emit({ id: 811, state: { previous: "in_progress", current: "complete" } })
    event("downloads.onChanged").emit({ id: 812, state: { previous: "in_progress", current: "complete" } })

    await until(() => downloadEvents("downloads.completed").length === 2)
    const done = downloadEvents("downloads.completed")
    for (const ev of done) {
      expect(ev.status).toBe("failed")
      expect(ev.error).toBe("AMBIGUOUS_DOWNLOAD_ATTRIBUTION")
      expect(ev.sourcePath).toBeUndefined()
    }
  })

  test("finalizes terminal downloads whose completion arrived before Page.downloadWillBegin", async () => {
    await enableDownloadsLab()
    socket().received.length = 0
    const tabId = await agentTab("https://app.example/early-complete")

    const item = {
      id: 821,
      url: "https://cdn.example/instant.csv",
      finalUrl: "https://cdn.example/instant.csv",
      referrer: "https://app.example/early-complete",
      filename: "/Users/me/Downloads/instant.csv",
      state: "complete",
      fileSize: 64,
      bytesReceived: 64,
      mime: "text/csv",
    }
    stub.state.downloads.set(821, item)
    // Both onCreated AND terminal onChanged fire BEFORE Page.downloadWillBegin arrives!
    event("downloads.onCreated").emit(item)
    event("downloads.onChanged").emit({ id: 821, state: { previous: "in_progress", current: "complete" } })
    for (let i = 0; i < 10; i++) await settle()
    expect(downloadEvents("downloads.completed")).toEqual([])

    event("debugger.onEvent").emit({ tabId }, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-after-terminal",
      url: "https://cdn.example/instant.csv",
      suggestedFilename: "instant.csv",
    })

    await until(() => downloadEvents("downloads.completed").length === 1)
    expect(downloadEvents("downloads.completed")[0]).toMatchObject({
      tabId,
      id: "guid-after-terminal",
      status: "completed",
      suggestedFilename: "instant.csv",
      bytes: 64,
      sourcePath: "/Users/me/Downloads/instant.csv",
    })
  })

  test("hydrates already-terminal downloads on worker restart without another onChanged and waits for authenticated settings sync", async () => {
    await enableDownloadsLab()
    const sent: Record<string, unknown>[] = []
    let socketOpen = false
    const freshCtx = {
      relayTabs: new Set<number>([777]),
      open: () => (socketOpen ? ({} as WebSocket) : undefined),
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
    stub.state.downloads.set(701, {
      id: 701,
      url: "https://cdn.example/archive.tar.gz",
      finalUrl: "https://cdn.example/archive.tar.gz",
      filename: "/Users/me/Downloads/archive.tar.gz",
      state: "complete",
      fileSize: 4096,
      bytesReceived: 4096,
      mime: "application/gzip",
    })

    const freshDownloads = createRelayDownloads(freshCtx)
    // Worker starts and hydrates while socket is still disconnected & settings unsynced: MUST NOT drop or emit yet!
    freshDownloads.setEnabled(true)
    for (let i = 0; i < 15; i++) await settle()
    expect(sent).toEqual([])

    // Even when socket opens, delivery waits until settings are synchronized (setRelayReady(true)).
    socketOpen = true
    for (let i = 0; i < 5; i++) await settle()
    expect(sent).toEqual([])

    // Once settings are synced over the authenticated connection, recovered completion flushes WITHOUT any onChanged event!
    freshDownloads.setRelayReady(true)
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

  test("emits terminal failure when an unclaimed CDP download record expires and clears state on revocation", async () => {
    await enableDownloadsLab()
    let now = 1_000_000
    let nextTimer = 1
    const timers = new Map<number, { at: number; run: () => void }>()
    const fakeClock = {
      now: () => now,
      setTimeout: (run: () => void, ms: number) => {
        const id = nextTimer++
        timers.set(id, { at: now + ms, run })
        return id
      },
      clearTimeout: (handle: unknown) => {
        if (typeof handle === "number") timers.delete(handle)
      },
    }
    const advance = (ms: number) => {
      now += ms
      for (const [id, t] of [...timers.entries()]) {
        if (t.at <= now) {
          timers.delete(id)
          t.run()
        }
      }
    }

    const sent: Record<string, unknown>[] = []
    const ctx = {
      relayTabs: new Set<number>([901]),
      open: () => ({} as WebSocket),
      send: (msg: Record<string, unknown>) => sent.push(msg),
    } as any

    const dl = createRelayDownloads(ctx, { clock: fakeClock })
    dl.setEnabled(true)
    dl.setRelayReady(true)

    dl.onDebuggerEvent(901, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-expires",
      url: "https://cdn.example/ghost.bin",
      suggestedFilename: "ghost.bin",
    })
    expect(sent.some((m) => m.method === "downloads.started")).toBe(true)

    // Advance past CDP_TTL_MS without any chrome.downloads item -> must emit terminal failure, never stall relay!
    advance(16_000)
    const completed = sent.find((m) => m.method === "downloads.completed")?.params as Record<string, unknown> | undefined
    expect(completed).toMatchObject({
      tabId: 901,
      id: "guid-expires",
      status: "failed",
      error: "DOWNLOAD_TRACKING_EXPIRED",
    })

    // Start another download and revoke/disable mid-flight -> pending timers and session storage clear cleanly.
    sent.length = 0
    dl.onDebuggerEvent(901, "Page.downloadWillBegin", {
      frameId: "f1",
      guid: "guid-revoked",
      url: "https://cdn.example/active.bin",
      suggestedFilename: "active.bin",
    })
    dl.setEnabled(false)
    advance(20_000)
    expect(sent.filter((m) => m.method === "downloads.completed")).toEqual([])
    const persisted = await stub.chrome.storage.session.get(ACTIVE_DOWNLOADS_STORAGE_KEY)
    expect(persisted[ACTIVE_DOWNLOADS_STORAGE_KEY]).toBeUndefined()
  })
})