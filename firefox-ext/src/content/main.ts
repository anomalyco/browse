// Isolated-world content script RPC receiver for OpenCode Browse (Firefox MV2 WebExtension).
// Security invariants:
// 1. NEVER executes arbitrary agent-supplied JavaScript (no `eval`, no `new Function`, no `evaluate`/`call` actions).
// 2. Only accepts messages from this extension's own background page (`sender.id === ffBrowser().runtime.id`).
// 3. Built-in page helpers, Playwright's InjectedScript and browse's fixed relay scripts (`js/packaged/*.js`) are
//    strictly packaged in `helpers-bundle.js` and invoked ONLY by validated named operation IDs + structured data args.
// 4. Every response includes this document's `docToken`, and operations with `expectedDocToken` fail closed if stale.

import { ffBrowser, hasFfBrowser, type BrowserMessageSender } from "../browser"
import {
  clearSelectAllTarget,
  deepActiveElement,
  handleDrag,
  handleKey,
  handlePointer,
  insertIntoEditable,
  markValueInputSelected,
  viewportScreenOrigin,
  type DragPayload,
  type KeyPayload,
  type PointerPayload,
} from "./input"

const GUARD = Symbol.for("__browse_ffext_content_v2")

/** Allowlisted methods on the packaged helpers object (`rust/crates/browse-page/js/helpers.js`). */
const ALLOWED_HELPER_METHODS: ReadonlySet<string> = new Set([
  "activeElementIsEditable",
  "ariaRef",
  "ariaSnapshot",
  "capture",
  "captureRef",
  "captureSelector",
  "captureWithin",
  "caretToEnd",
  "checkStates",
  "clickPoint",
  "count",
  "describe",
  "domQuiet",
  "elementScrollPoint",
  "fileInput",
  "fill",
  "first",
  "focus",
  "focusForTyping",
  "frameInfo",
  "frameOffset",
  "frameSelector",
  "hasText",
  "hitTest",
  "iframeInfo",
  "isChecked",
  "isFocused",
  "isFrameOwner",
  "isSecret",
  "isTextEntry",
  "kind",
  "methodSource",
  "nearMisses",
  "nextFrame",
  "optionLabels",
  "pageScrollPoint",
  "parses",
  "pickRoot",
  "probe",
  "query",
  "queryAll",
  "quiet",
  "rect",
  "redact",
  "refMatches",
  "refResolve",
  "refStale",
  "rememberRefs",
  "renderAria",
  "scrollChain",
  "scrollIntoView",
  "scrollIntoViewNearest",
  "scrollState",
  "scrollTo",
  "selectOptions",
  "selectText",
  "uploadAbort",
  "uploadCheck",
  "uploadChunk",
  "uploadFiles",
  "uploadFinish",
  "uploadProbeInput",
  "uploadText",
  "viewport",
  "webmcpCall",
  "webmcpList",
])

type CodedError = Error & { __bfxCode?: string }

function codedError(code: string, message: string): CodedError {
  const err = new Error(message) as CodedError
  err.__bfxCode = code
  return err
}

function makeDocToken(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID()
  }
  return "d" + Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 10)
}

export function createContentDispatcher() {
  const docToken = makeDocToken()
  const tokenPrefix = docToken + ":"
  const handles = new Map<string, unknown>()
  const helpersTokens = new Set<string>()
  let nextHandleId = 1

  function safeGetFrameId(el: unknown): number | null {
    const getFrameId = ffBrowser().runtime?.getFrameId
    if (!el || typeof getFrameId !== "function") return null
    try {
      const id = getFrameId(el)
      return typeof id === "number" && id >= 0 ? id : null
    } catch {
      return null
    }
  }

  function toJsonSafe(value: unknown): unknown {
    if (value === undefined || value === null) return null
    const t = typeof value
    if (t === "boolean" || t === "string") return value
    if (t === "number") return Number.isFinite(value) ? value : null
    if (t === "bigint") return value.toString()
    if (t === "function" || t === "symbol") return null
    try {
      const s = JSON.stringify(value)
      return s === undefined ? null : JSON.parse(s)
    } catch {
      return null
    }
  }

  function isDomNode(value: unknown): boolean {
    if (!value || typeof value !== "object") return false
    try {
      if (typeof Node !== "undefined" && value instanceof Node) return true
    } catch {}
    const rec = value as { nodeType?: unknown; nodeName?: unknown }
    return typeof rec.nodeType === "number" && typeof rec.nodeName === "string"
  }

  function encodeResult(value: unknown, returnsRef: boolean) {
    if (!returnsRef) return { kind: "json", value: toJsonSafe(value) }
    if (value === null || value === undefined) return { kind: "json", value: null }
    const t = typeof value
    if (t !== "object" && t !== "function") return { kind: "json", value: toJsonSafe(value) }
    const token = tokenPrefix + "h" + nextHandleId++
    handles.set(token, value)
    return { kind: isDomNode(value) ? "node" : "object", token }
  }

  function requireHandle(token: unknown): unknown {
    if (typeof token !== "string" || !handles.has(token)) {
      throw codedError("stale", "stale handle: " + String(token))
    }
    return handles.get(token)
  }

  function requireHelpers(token: unknown): Record<string, unknown> {
    if (typeof token !== "string" || !helpersTokens.has(token) || !handles.has(token)) {
      throw codedError("stale", "stale helpers handle: " + String(token))
    }
    return handles.get(token) as Record<string, unknown>
  }

  function formatError(err: unknown) {
    const coded = err as CodedError | null
    if (coded && typeof coded.__bfxCode === "string") {
      return { code: coded.__bfxCode, message: coded.message }
    }
    const isObj = err !== null && typeof err === "object"
    const rec = isObj ? (err as Record<string, unknown>) : undefined
    return {
      code: "js_error",
      name: rec && typeof rec.name === "string" ? rec.name : null,
      message: rec && typeof rec.message === "string" ? rec.message : String(err),
      stack: rec && typeof rec.stack === "string" ? rec.stack : null,
      isSyntax: err instanceof SyntaxError,
    }
  }

  function handleViewport() {
    const vv = window.visualViewport
    const de = document.documentElement
    const body = document.body
    const se = document.scrollingElement || de
    return [
      vv ? vv.pageLeft : scrollX,
      vv ? vv.pageTop : scrollY,
      vv ? vv.width : innerWidth,
      vv ? vv.height : innerHeight,
      de ? de.clientWidth : innerWidth,
      de ? de.clientHeight : innerHeight,
      Math.max(se ? se.scrollWidth : 0, de ? de.scrollWidth : 0, body ? body.scrollWidth : 0),
      Math.max(se ? se.scrollHeight : 0, de ? de.scrollHeight : 0, body ? body.scrollHeight : 0),
      devicePixelRatio,
    ]
  }

  function handleIframeHit(x: number, y: number) {
    const el = document.elementFromPoint(x, y) as (HTMLIFrameElement & { clientWidth?: number; clientHeight?: number }) | null
    if (el && (el.tagName === "IFRAME" || el.tagName === "FRAME")) {
      const r = el.getBoundingClientRect()
      const cs = typeof getComputedStyle === "function" ? getComputedStyle(el) : null
      const borderLeft = cs ? parseFloat(cs.borderLeftWidth) || 0 : el.clientLeft || 0
      const borderTop = cs ? parseFloat(cs.borderTopWidth) || 0 : el.clientTop || 0
      const borderRight = cs ? parseFloat(cs.borderRightWidth) || 0 : 0
      const borderBottom = cs ? parseFloat(cs.borderBottomWidth) || 0 : 0
      const padLeft = cs ? parseFloat(cs.paddingLeft) || 0 : 0
      const padTop = cs ? parseFloat(cs.paddingTop) || 0 : 0
      const transform = cs && typeof cs.transform === "string" ? cs.transform : "none"
      const hasTransform = transform !== "" && transform !== "none" && transform !== "matrix(1, 0, 0, 1, 0, 0)"
      let scaled = false
      if (typeof el.clientWidth === "number" && el.clientWidth > 0 && typeof r.width === "number" && r.width > 0) {
        const innerW = r.width - borderLeft - borderRight
        if (Math.abs(innerW / el.clientWidth - 1) > 0.02) scaled = true
      }
      if (typeof el.clientHeight === "number" && el.clientHeight > 0 && typeof r.height === "number" && r.height > 0) {
        const innerH = r.height - borderTop - borderBottom
        if (Math.abs(innerH / el.clientHeight - 1) > 0.02) scaled = true
      }
      const isTop = typeof window !== "undefined" && (!window.parent || window.parent === window)
      const origin = isTop ? viewportScreenOrigin() : null
      return {
        isIframe: true,
        frameId: safeGetFrameId(el),
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
        left: r.left + borderLeft + padLeft,
        top: r.top + borderTop + padTop,
        transformed: hasTransform || scaled,
        ...(origin ? { screenOriginX: origin.x, screenOriginY: origin.y } : {}),
      }
    }
    return { isIframe: false }
  }

  function handleActiveIframe() {
    const el = document.activeElement as HTMLIFrameElement | null
    if (el && (el.tagName === "IFRAME" || el.tagName === "FRAME")) {
      return {
        isIframe: true,
        frameId: safeGetFrameId(el),
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
      }
    }
    return { isIframe: false }
  }

  function handleFindFrameElement(targetFrameId: unknown, frameUrl: unknown, frameName: unknown) {
    const frames = Array.from(document.querySelectorAll("iframe, frame")) as HTMLIFrameElement[]
    let matched: HTMLIFrameElement | null = null
    if (typeof targetFrameId === "number" && targetFrameId >= 0) {
      for (const f of frames) {
        if (safeGetFrameId(f) === targetFrameId) {
          matched = f
          break
        }
      }
      if (!matched && typeof ffBrowser().runtime.getFrameId === "function") {
        throw codedError("stale", "iframe element not found for frameId " + targetFrameId)
      }
    }
    if (!matched && typeof frameName === "string" && frameName) {
      const byName = frames.filter((f) => (f.name || f.getAttribute("name") || "") === frameName)
      if (byName.length === 1) matched = byName[0]!
    }
    if (!matched && typeof frameUrl === "string" && frameUrl) {
      const byUrl = frames.filter((f) => f.src === frameUrl || f.getAttribute("src") === frameUrl)
      if (byUrl.length === 1) matched = byUrl[0]!
    }
    // Never guess a sole child when identifying attributes did not match.
    if (!matched) {
      throw codedError("stale", "iframe element not found")
    }
    return encodeResult(matched, true)
  }

  function handleIframeInfo(token: unknown) {
    const el = requireHandle(token) as HTMLIFrameElement | null
    if (!el || (el.tagName !== "IFRAME" && el.tagName !== "FRAME")) return { isIframe: false }
    return {
      isIframe: true,
      frameId: safeGetFrameId(el),
      src: el.src || el.getAttribute("src") || "",
      name: el.name || el.getAttribute("name") || "",
    }
  }

  function handleSelectState(elementToken: unknown) {
    const el = requireHandle(elementToken)
    if (typeof HTMLSelectElement === "undefined" || !(el instanceof HTMLSelectElement)) {
      return { kind: "json", value: null }
    }
    const value = {
      multiple: el.multiple,
      disabled: el.matches(":disabled"),
      selectedIndex: el.selectedIndex,
      options: Array.from(el.options).map((option, index) => ({
        index,
        value: option.value,
        label: option.label,
        disabled:
          option.disabled ||
          Boolean(option.parentElement && option.parentElement.nodeName === "OPTGROUP" && (option.parentElement as HTMLOptGroupElement).disabled),
        hidden: Boolean(option.hidden),
      })),
    }
    return { kind: "json", value }
  }

  async function handlePackaged(name: unknown, args: unknown, awaitPromise: boolean) {
    const scripts = globalThis.__browseFfextPackaged
    if (!scripts) throw codedError("unsupported", "bundled packaged scripts are not loaded in this frame")
    if (typeof name !== "string" || !Object.prototype.hasOwnProperty.call(scripts, name) || typeof scripts[name] !== "function") {
      throw codedError("unsupported", "packaged script not allowed: " + String(name))
    }
    let val = scripts[name]!(...(Array.isArray(args) ? args : []))
    if (awaitPromise && val && typeof (val as PromiseLike<unknown>).then === "function") {
      val = await (val as PromiseLike<unknown>)
    }
    return { kind: "json", value: toJsonSafe(val) }
  }

  async function dispatch(action: string, payload: Record<string, unknown>) {
    if (typeof payload.expectedDocToken === "string" && payload.expectedDocToken && payload.expectedDocToken !== docToken) {
      throw codedError("stale", "document changed before action " + action)
    }

    switch (action) {
      case "ping":
        return {
          ok: true,
          href: location.href,
          name: window.name || "",
          docToken,
          helpersVersion: typeof globalThis.__browseFfextHelpersVersion === "string" ? globalThis.__browseFfextHelpersVersion : null,
        }

      case "probe":
        return { kind: "json", value: 0 }

      case "platform":
        return { kind: "json", value: typeof navigator !== "undefined" ? navigator.platform || "" : "" }

      case "installHelpers": {
        if (typeof globalThis.__browseFfextCreateHelpers !== "function") {
          throw codedError("unsupported", "bundled helpers-bundle.js is not loaded in this frame")
        }
        const helpersObj = globalThis.__browseFfextCreateHelpers()
        const encoded = encodeResult(helpersObj, true)
        if ("token" in encoded && typeof encoded.token === "string") {
          helpersTokens.add(encoded.token)
        }
        return encoded
      }

      case "installInjected": {
        const helpersObj = requireHelpers(payload.receiverToken)
        if (typeof globalThis.__browseFfextInstallInjected !== "function") {
          throw codedError("unsupported", "bundled InjectedScript installer is not loaded in this frame")
        }
        const frameSeq = typeof payload.frameSeq === "number" && Number.isInteger(payload.frameSeq) ? payload.frameSeq : 0
        const ok = globalThis.__browseFfextInstallInjected(helpersObj, frameSeq)
        return { kind: "json", value: Boolean(ok) }
      }

      case "callHelper": {
        const helpersObj = requireHelpers(payload.receiverToken)
        const method = typeof payload.method === "string" ? payload.method : ""
        if (!ALLOWED_HELPER_METHODS.has(method)) {
          throw codedError("unsupported", "helper method not allowed: " + method)
        }
        // Never invoke AsyncFunction compilation inside the privileged content-script realm.
        if (method === "parses") {
          return { kind: "json", value: null }
        }
        if (!Object.prototype.hasOwnProperty.call(helpersObj, method) || typeof helpersObj[method] !== "function") {
          throw codedError("unsupported", "helper method missing: " + method)
        }
        const specJson = typeof payload.specJson === "string" ? payload.specJson : "[]"
        const handleTokens = Array.isArray(payload.handleTokens) ? payload.handleTokens : []
        const rawSpec = JSON.parse(specJson) as Array<{ h?: number; u?: number; v?: unknown }>
        const resolvedArgs = rawSpec.map((entry) => {
          if (entry && typeof entry === "object" && "h" in entry && typeof entry.h === "number") {
            return requireHandle(handleTokens[entry.h])
          }
          if (entry && typeof entry === "object" && "u" in entry) {
            return undefined
          }
          return entry && typeof entry === "object" ? entry.v : undefined
        })
        const fn = helpersObj[method] as (...args: unknown[]) => unknown
        let val = fn.apply(helpersObj, resolvedArgs)
        if (payload.awaitPromise && val && typeof (val as PromiseLike<unknown>).then === "function") {
          val = await (val as PromiseLike<unknown>)
        }
        if (method === "fill") {
          markValueInputSelected(val === "needsinput" ? deepActiveElement() : null)
        } else if (method === "selectText") {
          markValueInputSelected(val === "done" ? deepActiveElement() : null)
        } else if (method === "caretToEnd") {
          clearSelectAllTarget()
        }
        return encodeResult(val, Boolean(payload.returnsRef))
      }

      case "selectState":
        return handleSelectState(payload.elementToken)

      case "packaged":
        return handlePackaged(payload.name, payload.args, Boolean(payload.awaitPromise))

      // Explicitly refuse arbitrary code execution in the privileged content-script realm.
      case "evaluate":
      case "call":
        throw codedError("unsupported", "isolated eval is not available in the Firefox WebExtension content script")

      case "release": {
        const tokens = Array.isArray(payload.tokens) ? payload.tokens : []
        for (const t of tokens) {
          if (typeof t === "string" && t.startsWith(tokenPrefix)) {
            handles.delete(t)
            helpersTokens.delete(t)
          }
        }
        return { ok: true }
      }

      case "viewport":
        return handleViewport()

      case "pointer":
        return handlePointer(payload as unknown as PointerPayload)

      case "key": {
        const outcome = handleKey(payload as unknown as KeyPayload)
        if (!outcome.ok) throw codedError(outcome.code || "unsupported", outcome.reason || "key input failed")
        return outcome
      }

      case "insertText": {
        const target = deepActiveElement()
        const outcome = insertIntoEditable(target, typeof payload.text === "string" ? payload.text : "")
        if (!outcome.ok) throw codedError(outcome.code || "unsupported", outcome.reason || "insertText failed")
        return outcome
      }

      case "drag":
        return handleDrag(payload as unknown as DragPayload)

      case "iframeHit":
        return handleIframeHit(Number(payload.x || 0), Number(payload.y || 0))

      case "activeIframe":
        return handleActiveIframe()

      case "findFrameElement":
        return handleFindFrameElement(payload.frameId, payload.url, payload.name)

      case "iframeInfo":
        return handleIframeInfo(payload.token)

      case "historyGo": {
        const before = history.length
        history.go(Number(payload.delta || 0))
        return { ok: before > 1 }
      }

      default:
        throw codedError("unsupported", "unknown content action: " + action)
    }
  }

  return {
    docToken,
    dispatch,
    handleMessage(msg: unknown, sender?: BrowserMessageSender) {
      if (!sender || sender.id !== ffBrowser().runtime.id) return undefined
      if (!msg || typeof msg !== "object" || (msg as { __bfx?: unknown }).__bfx !== true) return undefined
      const rec = msg as { action?: unknown; payload?: unknown }
      const action = typeof rec.action === "string" ? rec.action : ""
      const payload =
        rec.payload && typeof rec.payload === "object" && !Array.isArray(rec.payload)
          ? (rec.payload as Record<string, unknown>)
          : {}
      return dispatch(action, payload)
        .then((result) => ({ ok: true, docToken, result }))
        .catch((err) => ({ ok: false, docToken, error: formatError(err) }))
    },
  }
}

const g = globalThis as Record<symbol, unknown>
if (hasFfBrowser() && ffBrowser().runtime?.onMessage && !g[GUARD]) {
  g[GUARD] = true
  const dispatcher = createContentDispatcher()
  ffBrowser().runtime.onMessage.addListener((msg, sender) => dispatcher.handleMessage(msg, sender))
}