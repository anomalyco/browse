// Page console capture for Labs → Console capture (off by default).
// The page's console methods are replaced with Firefox `exportFunction` wrappers whose bodies run in this content
// script, so entries go straight to the background with no page-visible message channel. Uncaught errors and
// unhandled rejections come from ordinary window listeners. Only primitives are turned into text: page objects are
// summarized by type (`Object`, `Array(3)`, `Error: message`), never serialized or walked.

const METHODS = ["log", "info", "warn", "error", "debug"] as const
const KIND: Record<(typeof METHODS)[number], string> = {
  log: "log",
  info: "info",
  warn: "warning",
  error: "error",
  debug: "debug",
}
const MAX_TEXT = 8_000
const MAX_PER_SECOND = 200

export type ConsoleReport = { kind: string; text: string; url?: string; line?: number }

type Exporter = (fn: (...args: unknown[]) => unknown, targetScope: object) => unknown

/** Whether `value` is a real error (Firefox 138+ `Error.isError`) or a `DOMException`: the only objects read. */
function isError(value: object): boolean {
  const check = (Error as { isError?: (v: unknown) => boolean }).isError
  if (typeof check === "function" && check(value)) return true
  return typeof DOMException === "function" && value instanceof DOMException
}

/** One argument as text. Plain objects are never read (their own fields may hold secrets): only a real error's
 *  name and message are. */
export function describeArg(arg: unknown): string {
  try {
    if (typeof arg === "string") return arg
    if (typeof arg === "function") return "function"
    if (arg === null || typeof arg !== "object") return String(arg)
    if (Array.isArray(arg)) return `Array(${arg.length})`
    if (isError(arg)) {
      const rec = arg as { name?: unknown; message?: unknown }
      const name = typeof rec.name === "string" ? rec.name : "Error"
      return typeof rec.message === "string" && rec.message ? `${name}: ${rec.message}` : name
    }
  } catch {}
  return "Object"
}

/** Arguments as text, formatting no more than `max` characters' worth however many arguments there are. */
export function formatArgs(args: readonly unknown[], max = MAX_TEXT): string {
  let out = ""
  for (let i = 0; i < args.length && out.length < max; i++) {
    out += (i > 0 ? " " : "") + describeArg(args[i])
  }
  return out.slice(0, max)
}

const isDigits = (text: string) => text.length > 0 && text.length <= 10 && /^[0-9]+$/.test(text)

/** The page frame that called the console method, from a stack captured inside the wrapper. Frames look like
 *  `fn@url:line:column`; parsed with plain string searches so a long or odd frame costs linear time. */
export function callerLocation(stack: string | undefined): { url?: string; line?: number } {
  for (const raw of (stack || "").split("\n")) {
    const frame = raw.trim()
    if (!frame || frame.includes("moz-extension://")) continue
    const at = frame.indexOf("@")
    const colColon = frame.lastIndexOf(":")
    if (at < 0 || colColon <= at) continue
    const lineColon = frame.lastIndexOf(":", colColon - 1)
    if (lineColon <= at + 1) continue
    const line = frame.slice(lineColon + 1, colColon)
    if (!isDigits(frame.slice(colColon + 1)) || !isDigits(line)) continue
    return { url: frame.slice(at + 1, lineColon), line: Number(line) }
  }
  return {}
}

export function createConsoleHook(send: (entry: ConsoleReport) => void, win: Window = window) {
  let originals: Map<string, unknown> | null = null
  let windowStart = 0
  let windowCount = 0

  /** Counts one entry against the per-second cap; checked before any formatting or stack capture. */
  function allow(): boolean {
    if (!originals) return false
    const now = Date.now()
    if (now - windowStart >= 1000) {
      windowStart = now
      windowCount = 0
    }
    return ++windowCount <= MAX_PER_SECOND
  }

  function report(entry: ConsoleReport) {
    try {
      send({ ...entry, text: entry.text.slice(0, MAX_TEXT) })
    } catch {}
  }

  // A page going into the back-forward cache stops being captured: nothing can unhook it while it's suspended.
  // If capture is still on when it comes back, the background hooks it again on that navigation.
  const onPageHide = () => uninstall()

  // Reading `error`/`reason` from an Xray-wrapped event can throw (a Proxy or opaque object was thrown).
  const read = (get: () => unknown): unknown => {
    try {
      return get()
    } catch {
      return undefined
    }
  }

  const onError = (event: Event) => {
    if (!allow()) return
    const ev = event as ErrorEvent
    const message = read(() => ev.message)
    if (typeof message !== "string") return
    const error = read(() => ev.error)
    const text = error && typeof error === "object" ? describeArg(error) : message
    const filename = read(() => ev.filename)
    const lineno = read(() => ev.lineno)
    report({
      kind: "pageerror",
      text,
      url: typeof filename === "string" && filename ? filename : undefined,
      line: typeof lineno === "number" && lineno > 0 ? lineno : undefined,
    })
  }

  const onRejection = (event: Event) => {
    if (!allow()) return
    report({ kind: "pageerror", text: describeArg(read(() => (event as PromiseRejectionEvent).reason)) })
  }

  /** The page's own console object, or null when it's missing or reading it throws. */
  function pageConsoleOf(): Record<string, unknown> | null {
    try {
      const pageWin = (win as unknown as { wrappedJSObject?: { console?: unknown } }).wrappedJSObject
      const pageConsole = pageWin?.console
      return pageConsole && typeof pageConsole === "object" ? (pageConsole as Record<string, unknown>) : null
    } catch {
      return null
    }
  }

  /** Hooks the page console and error events; false when this Firefox doesn't expose `exportFunction`. Each
   *  method is hooked on its own, so a page that froze `console` or one method still gets the rest and errors. */
  function install(): boolean {
    if (originals) return true
    const exporter = (globalThis as { exportFunction?: Exporter }).exportFunction
    const pageConsole = pageConsoleOf()
    if (typeof exporter !== "function" || !pageConsole) return false
    const saved = new Map<string, unknown>()
    originals = saved
    for (const method of METHODS) {
      try {
        const original = pageConsole[method]
        if (typeof original !== "function") continue
        const wrapper = (...args: unknown[]) => {
          // Inert once unhooked, in case the page wrapped this wrapper in turn.
          if (originals === saved && allow()) {
            report({ kind: KIND[method], text: formatArgs(args), ...callerLocation(new Error().stack) })
          }
          return Reflect.apply(original as (...a: unknown[]) => unknown, pageConsole, args)
        }
        const exported = exporter(wrapper, pageConsole)
        pageConsole[method] = exported
        saved.set(method, exported)
        saved.set(`original:${method}`, original)
      } catch {}
    }
    win.addEventListener("error", onError)
    win.addEventListener("unhandledrejection", onRejection)
    win.addEventListener("pagehide", onPageHide)
    return true
  }

  function uninstall() {
    const saved = originals
    if (!saved) return
    originals = null
    win.removeEventListener("error", onError)
    win.removeEventListener("unhandledrejection", onRejection)
    win.removeEventListener("pagehide", onPageHide)
    const pageConsole = pageConsoleOf()
    if (!pageConsole) return
    for (const method of METHODS) {
      try {
        // Leave a method the page replaced since; the wrapper inside it is inert now.
        if (saved.has(method) && pageConsole[method] === saved.get(method)) {
          pageConsole[method] = saved.get(`original:${method}`)
        }
      } catch {}
    }
  }

  return { install, uninstall, active: () => originals !== null }
}
