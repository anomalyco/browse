// Console capture leases (Labs → Console capture, off by default).
// Security invariants:
// 1. Nothing is hooked or forwarded while the Labs toggle is off: `tabs.captureConsole` is refused and every frame
//    is told to unhook when the toggle is turned off.
// 2. A tab's frames only hook the page console while that tab is authorized for this connection and holds at least
//    one capture lease; the last lease's disable, a revoked tab and a connection reset all unhook it. Content
//    scripts never ask: the background tells a capturing tab's frames to hook, again for each new document.
// 3. Only validated plain-text fields (kind, text, url, line) are forwarded; page objects never reach the relay.

import { ffBrowser } from "./browser"
import type { EmitFn } from "./network"

export const LABS_CONSOLE_KEY = "labsConsole"

/** The Labs toggle's name as the options page shows it. */
export const LABS_CONSOLE_NAME = "Console capture"

const KINDS = new Set(["log", "info", "warning", "error", "debug", "pageerror"])
const MAX_TEXT = 16 * 1024
const MAX_URL = 2048
/** Delays between tries to reach a just-committed document's content script, which may not be listening yet. */
const COMMIT_RETRY_MS = [0, 25, 50, 100, 200, 400, 800]

/** Whether a `tabs.sendMessage` failed because no content script is listening in that frame. */
export function isMissingReceiver(err: unknown): boolean {
  const m = err && typeof err === "object" && "message" in err ? String((err as { message?: unknown }).message) : String(err)
  return (
    m.includes("Could not establish connection") ||
    m.includes("Receiving end does not exist") ||
    m.includes("No matching message handler")
  )
}

/**
 * Tells a tab's frames to hook (`enabled`) or unhook the page console. Hooking reaches every frame (or just
 * `frameId`) and injects the content scripts into frames that have none yet: a tab that was already open when the
 * add-on loaded never got them. Injection stops, and a hooked frame is unhooked again, once `isActive` turns false.
 * Unhooking never injects. With a `frameId`, a failure is thrown so the caller can retry.
 */
export async function setConsoleHooks(
  contentScripts: readonly string[],
  isActive: () => boolean,
  tabId: number,
  enabled: boolean,
  frameId?: number,
): Promise<void> {
  const tabs = ffBrowser().tabs
  const message = (on: boolean) => ({ __bfx: true, action: "consoleCapture", payload: { enabled: on } })
  if (!enabled) {
    await (frameId === undefined ? tabs.sendMessage(tabId, message(false)) : tabs.sendMessage(tabId, message(false), { frameId }))
    return
  }
  const hookFrame = async (fid: number) => {
    try {
      await tabs.sendMessage(tabId, message(true), { frameId: fid })
    } catch (err) {
      if (!isMissingReceiver(err)) throw err
      for (const file of contentScripts) {
        if (!isActive()) return
        await tabs.executeScript(tabId, { file, frameId: fid, runAt: "document_start", matchAboutBlank: true })
      }
      if (!isActive()) return
      await tabs.sendMessage(tabId, message(true), { frameId: fid })
    }
    if (!isActive()) await tabs.sendMessage(tabId, message(false), { frameId: fid }).catch(() => {})
  }
  let frames: number[] = frameId === undefined ? [] : [frameId]
  if (frameId === undefined) {
    try {
      const all = await ffBrowser().webNavigation.getAllFrames({ tabId })
      frames = Array.isArray(all) && all.length > 0 ? all.map((f) => f.frameId) : [0]
    } catch {
      frames = [0]
    }
  }
  const results = await Promise.allSettled(frames.map(hookFrame))
  if (frameId !== undefined && results[0]?.status === "rejected") throw results[0].reason
}

export type ConsoleCaptureDeps = {
  readonly isAuthorized: (tabId: number) => boolean
  /** Tells one frame, or every frame without `frameId`, to hook (`true`) or unhook (`false`) the page console. */
  readonly setHooks: (tabId: number, enabled: boolean, frameId?: number) => Promise<void>
  readonly sleep?: (ms: number) => Promise<void>
  readonly emit: () => EmitFn
}

export function createConsoleCapture(deps: ConsoleCaptureDeps) {
  const leases = new Map<number, Set<string>>()
  let labOn = false

  function isActive(tabId: number): boolean {
    return labOn && (leases.get(tabId)?.size ?? 0) > 0 && deps.isAuthorized(tabId)
  }

  async function enable(tabId: number, leaseId: string): Promise<void> {
    if (!labOn) {
      throw {
        code: "refused",
        message: `console capture is off in Firefox: turn on labs › ${LABS_CONSOLE_NAME.toLowerCase()} in the browse add-on's settings, then start it again`,
      }
    }
    const set = leases.get(tabId) ?? new Set<string>()
    set.add(leaseId)
    leases.set(tabId, set)
    await deps.setHooks(tabId, true).catch(() => {})
  }

  /** Idempotent: ends one lease (or every lease on the tab) and unhooks the tab when none is left. */
  function disable(tabId: number, leaseId?: string) {
    const set = leases.get(tabId)
    if (!set) return
    if (leaseId) set.delete(leaseId)
    else set.clear()
    if (set.size > 0) return
    leases.delete(tabId)
    void deps.setHooks(tabId, false).catch(() => {})
  }

  function hasLease(tabId: number, leaseId: string): boolean {
    return leases.get(tabId)?.has(leaseId) ?? false
  }

  function clearAll() {
    for (const tabId of [...leases.keys()]) disable(tabId)
  }

  /** Turning the toggle off ends every running capture, and tells the relay so it reports the capture as ended. */
  function setLab(on: boolean) {
    labOn = on
    if (on) return
    const tabs = [...leases.keys()]
    clearAll()
    for (const tabId of tabs) {
      deps.emit()("console.closed", { tabId, reason: `labs › ${LABS_CONSOLE_NAME.toLowerCase()} was turned off in the Firefox add-on` })
    }
  }

  /** Hooks a new document in a capturing tab, retrying briefly until its content script is listening. */
  async function frameCommitted(tabId: number, frameId: number): Promise<void> {
    const sleep = deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
    for (const delay of COMMIT_RETRY_MS) {
      if (delay > 0) await sleep(delay)
      if (!isActive(tabId)) return
      try {
        await deps.setHooks(tabId, true, frameId)
      } catch {
        continue
      }
      // The lease or the toggle went away while this frame was being hooked: unhook it again.
      if (!isActive(tabId)) await deps.setHooks(tabId, false, frameId).catch(() => {})
      return
    }
  }

  /** Forwards one entry a content script reported from `tabId`/`frameId`, if that tab is capturing. Returns whether
   *  it is, so a document that missed its unhook (suspended in the back-forward cache, say) unhooks itself. */
  function report(tabId: number, frameId: number, raw: unknown): boolean {
    if (!isActive(tabId)) return false
    if (!raw || typeof raw !== "object") return true
    const entry = raw as Record<string, unknown>
    if (typeof entry.kind !== "string" || !KINDS.has(entry.kind)) return true
    const params: Record<string, unknown> = {
      tabId,
      frameId,
      kind: entry.kind,
      text: typeof entry.text === "string" ? entry.text.slice(0, MAX_TEXT) : "",
    }
    if (typeof entry.url === "string" && entry.url) params.url = entry.url.slice(0, MAX_URL)
    if (typeof entry.line === "number" && Number.isInteger(entry.line) && entry.line > 0) params.line = entry.line
    deps.emit()("console.entry", params)
    return true
  }

  return { enable, disable, hasLease, isActive, clearAll, setLab, frameCommitted, report, labOn: () => labOn }
}

export type ConsoleCapture = ReturnType<typeof createConsoleCapture>
