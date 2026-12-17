// Strict Firefox MV2 WebExtension API surface used by `firefox-ext/src/*`.
// Accessed via `ffBrowser()` to stay cleanly typed alongside `@types/chrome` in the shared tsconfig.

export interface BrowserEventTarget<T extends (...args: never[]) => unknown> {
  addListener(callback: T, ...extra: unknown[]): void
  removeListener(callback: T): void
}

export interface BrowserTab {
  id?: number
  windowId?: number
  url?: string
  pendingUrl?: string
  title?: string
  active?: boolean
  openerTabId?: number
}

export interface BrowserWindow {
  id?: number
  tabs?: BrowserTab[]
}

export interface BrowserMessageSender {
  id?: string
  url?: string
  tab?: BrowserTab
  frameId?: number
}

export interface BrowserFrameInfo {
  frameId: number
  parentFrameId: number
  url?: string
  documentId?: string
}

export interface BrowserNavDetails {
  tabId: number
  frameId: number
  parentFrameId?: number
  url?: string
  error?: string
  transitionType?: string
  transitionQualifiers?: string[]
}

export interface BrowserHttpHeader {
  name?: string
  value?: string
}

export interface BrowserRequestBody {
  formData?: Record<string, string[]>
  raw?: Array<{ bytes?: ArrayBuffer }>
}

export interface BrowserWebRequestDetails {
  tabId: number
  frameId?: number
  requestId: string
  url?: string
  method?: string
  type?: string
  requestBody?: BrowserRequestBody
  requestHeaders?: BrowserHttpHeader[]
  responseHeaders?: BrowserHttpHeader[]
  statusCode?: number
  statusLine?: string
  error?: string
}

export interface BrowserStorageChange {
  oldValue?: unknown
  newValue?: unknown
}

export interface FirefoxBrowserApi {
  runtime: {
    id: string
    getURL(path: string): string
    getManifest(): { version: string }
    getBrowserInfo?(): Promise<{ name?: string; version?: string }>
    getFrameId?(target: unknown): number
    openOptionsPage?(): Promise<void>
    sendMessage(message: unknown): Promise<unknown>
    onMessage: BrowserEventTarget<(msg: unknown, sender?: BrowserMessageSender) => Promise<unknown> | void>
  }
  storage: {
    local: {
      get(keys?: string | string[]): Promise<Record<string, unknown>>
      set(items: Record<string, unknown>): Promise<void>
      remove(keys: string | string[]): Promise<void>
    }
    onChanged: BrowserEventTarget<(changes: Record<string, BrowserStorageChange>, area: string) => void>
  }
  browserAction?: {
    setIcon(details: { tabId?: number; path: Record<number, string> }): Promise<void>
    setTitle(details: { tabId?: number; title: string | null }): Promise<void>
    setBadgeText(details: { tabId?: number; text: string | null }): Promise<void>
    setBadgeBackgroundColor(details: { tabId?: number; color: string | null }): Promise<void>
    setBadgeTextColor?(details: { tabId?: number; color: string }): Promise<void>
  }
  tabs: {
    get(tabId: number): Promise<BrowserTab>
    query(queryInfo: { windowId?: number; active?: boolean; currentWindow?: boolean }): Promise<BrowserTab[]>
    create(createProperties: { url?: string; active?: boolean; windowId?: number }): Promise<BrowserTab>
    update(tabId: number, updateProperties: { url?: string; active?: boolean; loadReplace?: boolean }): Promise<BrowserTab>
    reload(tabId: number, reloadProperties?: { bypassCache?: boolean }): Promise<void>
    remove(tabId: number): Promise<void>
    goBack?(tabId: number): Promise<void>
    goForward?(tabId: number): Promise<void>
    captureTab?(tabId: number, options?: Record<string, unknown>): Promise<string>
    sendMessage(tabId: number, message: unknown, options?: { frameId?: number }): Promise<unknown>
    executeScript(
      tabId: number,
      details: { file: string; frameId?: number; runAt?: string; matchAboutBlank?: boolean },
    ): Promise<unknown[]>
    onCreated: BrowserEventTarget<(tab: BrowserTab) => void>
    onRemoved: BrowserEventTarget<(tabId: number) => void>
    onUpdated?: BrowserEventTarget<
      (tabId: number, changeInfo: { url?: string; status?: string; title?: string }, tab: BrowserTab) => void
    >
    onActivated?: BrowserEventTarget<(activeInfo: { tabId: number; windowId: number }) => void>
  }
  windows: {
    getAll?(getInfo?: { windowTypes?: string[] }): Promise<BrowserWindow[]>
    create(createData: { focused?: boolean; url?: string }): Promise<BrowserWindow>
    update(windowId: number, updateInfo: { focused?: boolean }): Promise<BrowserWindow>
    onFocusChanged?: BrowserEventTarget<(windowId: number) => void>
  }
  webNavigation: {
    getAllFrames(details: { tabId: number }): Promise<BrowserFrameInfo[] | null>
    getFrame?(details: { tabId: number; frameId: number }): Promise<BrowserFrameInfo | null>
    onBeforeNavigate: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onCommitted: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onDOMContentLoaded: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onCompleted: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onReferenceFragmentUpdated: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onHistoryStateUpdated: BrowserEventTarget<(details: BrowserNavDetails) => void>
    onErrorOccurred: BrowserEventTarget<(details: BrowserNavDetails) => void>
  }
  webRequest: {
    onBeforeRequest: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
    onSendHeaders: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
    onBeforeRedirect: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
    onResponseStarted: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
    onCompleted: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
    onErrorOccurred: BrowserEventTarget<(details: BrowserWebRequestDetails) => void>
  }
  scripting?: {
    executeScript<Args extends unknown[], Result>(injection: {
      target: { tabId: number; frameIds?: number[]; documentIds?: string[] }
      world?: "MAIN" | "ISOLATED"
      func: (...args: Args) => Result | Promise<Result>
      args?: Args
    }): Promise<Array<{ result?: Result }>>
  }
}

export function ffBrowser(): FirefoxBrowserApi {
  return (globalThis as unknown as { browser: FirefoxBrowserApi }).browser
}

export function hasFfBrowser(): boolean {
  const b = (globalThis as unknown as { browser?: FirefoxBrowserApi }).browser
  return Boolean(b && b.runtime)
}