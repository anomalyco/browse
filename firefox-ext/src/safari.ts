// Safari bindings for the shared MV2 background. scripts/safari.vite.ts redirects
// imports without a suffix. Explicit .ts imports below use the original modules.
import { ffBrowser as browser, type FirefoxBrowserApi as Api } from "./browser.ts"
import { createNetworkManager as network, type CaptureLease } from "./network.ts"
import { createRelayConnection as connect, type RelayConnectionDeps, type RpcHandler } from "../../src/shared/connection.ts"
import { extensionCapabilityNetQuiet } from "../../src/shared/wire.ts"

export { hasFfBrowser } from "./browser.ts"

function unsupported(message: string): never {
  throw { code: "unsupported", message }
}

function available(event?: { addListener: unknown; removeListener: unknown }) {
  return typeof event?.addListener === "function" && typeof event.removeListener === "function"
}

function capabilities(api: Api) {
  const requests = api.webRequest
  const quiet = !!requests && [
    requests.onBeforeRequest, requests.onBeforeRedirect, requests.onCompleted, requests.onErrorOccurred,
  ].every(available)
  return { quiet, capture: quiet && available(requests.onResponseStarted), headers: available(requests?.onSendHeaders) }
}

// The controller validates the connection and grant before invoking either operation.
// Reject before allocating a lease, even if the browser exposes only some events.
export function createNetworkManager(onBadgeChange: () => void) {
  const net = network(onBadgeChange)
  const { quiet, capture, headers } = capabilities(browser())
  return {
    ...net,
    enableCaptureLease(tabId: number, lease: CaptureLease) {
      if (!capture || (lease.bodies && !headers)) unsupported("network capture (webRequest unavailable)")
      net.enableCaptureLease(tabId, lease)
    },
    armNetQuiet(tabId: number, durationMs?: number) {
      if (!quiet) unsupported("network quiet (webRequest unavailable)")
      net.armNetQuiet(tabId, durationMs)
    },
  }
}

export function createRelayConnection(deps: RelayConnectionDeps) {
  const { quiet } = capabilities(browser())
  const connection = connect({
    ...deps,
    capabilities: deps.capabilities.filter((cap) => quiet || cap !== extensionCapabilityNetQuiet),
    browserInfo: async () => ({ name: "Safari", version: /\bVersion\/([\d.]+)/.exec(navigator.userAgent)?.[1] ?? "" }),
  })
  return {
    ...connection,
    start(handle: RpcHandler) {
      connection.start(async (method, params, current) => {
        const result = await handle(method, params, current)
        return method === "tabs.attach" ? { ...result as object, networkQuiet: quiet } : result
      })
    },
  }
}

// Missing navigation events never fire. If request observation is incomplete,
// register nothing for automatic post-commit watches, even on the events that exist.
const absent = { addListener() {}, removeListener() {} }
const optional = <T extends { addListener: unknown; removeListener: unknown }>(event?: T) =>
  available(event) ? event! : absent

const missing = (name: string) => () => unsupported(name + " unavailable")

function adapt(api: Api): Api {
  const { tabs, webNavigation: nav, scripting } = api
  const { quiet } = capabilities(api)
  return {
    runtime: api.runtime,
    storage: api.storage,
    browserAction: api.browserAction,
    windows: {
      getAll: api.windows?.getAll?.bind(api.windows),
      create: api.windows?.create?.bind(api.windows) ?? missing("windows.create"),
      update: api.windows?.update?.bind(api.windows) ?? missing("windows.update"),
      onFocusChanged: api.windows?.onFocusChanged,
    },
    webRequest: quiet ? api.webRequest : {
      onBeforeRequest: absent, onBeforeRedirect: absent, onCompleted: absent,
      onErrorOccurred: absent, onResponseStarted: absent, onSendHeaders: absent,
    },
    webNavigation: {
      getAllFrames: async (details) => nav?.getAllFrames?.(details) ?? null,
      getFrame: nav?.getFrame?.bind(nav),
      onBeforeNavigate: optional(nav?.onBeforeNavigate),
      onCommitted: optional(nav?.onCommitted),
      onDOMContentLoaded: optional(nav?.onDOMContentLoaded),
      onCompleted: optional(nav?.onCompleted),
      onReferenceFragmentUpdated: optional(nav?.onReferenceFragmentUpdated),
      onHistoryStateUpdated: optional(nav?.onHistoryStateUpdated),
      onErrorOccurred: optional(nav?.onErrorOccurred),
    },
    tabs: {
      get: tabs.get?.bind(tabs) ?? missing("tabs.get"),
      query: tabs.query?.bind(tabs) ?? missing("tabs.query"),
      create: tabs.create?.bind(tabs) ?? missing("tabs.create"),
      remove: tabs.remove?.bind(tabs) ?? missing("tabs.remove"),
      reload: tabs.reload?.bind(tabs) ?? missing("tabs.reload"),
      sendMessage: tabs.sendMessage?.bind(tabs) ?? missing("tabs.sendMessage"),
      goBack: tabs.goBack?.bind(tabs),
      goForward: tabs.goForward?.bind(tabs),
      captureTab: typeof tabs.captureTab !== "function" ? undefined : async (tabId, options) => {
        const data = await tabs.captureTab!(tabId, options)
        if (typeof data !== "string" || !data) throw new Error("captureTab returned no image")
        return data
      },
      onCreated: optional(tabs.onCreated),
      onRemoved: tabs.onRemoved,
      onActivated: tabs.onActivated,
      onUpdated: tabs.onUpdated,
      async update(tabId, options) {
        // Safari can't replace history. Let the interceptor fail closed on a
        // secret-bearing pairing URL instead of leaving the code in history.
        if (options.loadReplace) unsupported("replacing a tab history entry")
        if (!tabs.update) unsupported("tabs.update unavailable")
        return tabs.update(tabId, options)
      },
      async executeScript(tabId, { frameId, file }) {
        if (!tabs.executeScript) unsupported("injecting content scripts into existing tabs")
        return tabs.executeScript(tabId, { frameId, file })
      },
    },
    scripting: typeof scripting?.executeScript !== "function" ? undefined : {
      async executeScript(injection) {
        try {
          const results = await scripting.executeScript(injection)
          if (!results?.[0]?.result) throw new Error("no script result")
          return results
        } catch (err) {
          unsupported("MAIN world execution failed: " + String(err))
        }
      },
    },
  }
}

let adapted: Api | undefined
export function ffBrowser() {
  return adapted ??= adapt(browser())
}
