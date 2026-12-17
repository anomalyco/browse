// Popup and options UI script for OpenCode Browse (Firefox MV2 WebExtension).

import { isShareableTabUrl } from "./autopair"
import { ffBrowser, hasFfBrowser } from "./browser"
import "../ui.css"

export type UiTab = {
  readonly id: number
  readonly title?: string
  readonly url?: string
  readonly source?: string
}

export type UiActiveTab = {
  readonly id: number
  readonly title?: string
  readonly url?: string
  readonly authorized?: boolean
  readonly source?: string | null
  readonly shareable?: boolean
}

export type UiPendingPair = {
  readonly address: string
  readonly scrubbedSecret?: boolean
}

export type PairBannerMode = "none" | "prompt" | "scrubbed" | "blocked"

export type UiStatusResponse = {
  readonly version?: string
  readonly status?: string
  readonly browserName?: string | null
  readonly browserId?: string | null
  readonly address?: string
  readonly lastError?: string | null
  readonly pairing?: string
  readonly tabs?: UiTab[]
  readonly activeTab?: UiActiveTab | null
  readonly pendingPair?: UiPendingPair | null
}

const LABELS: Record<string, string> = {
  connected: "Connected",
  connecting: "Connecting…",
  unpaired: "Not paired",
  refused: "Pairing required",
  disconnected: "Disconnected",
  replaced: "Replaced",
  incompatible: "Update required",
  offline: "Offline",
}

/** Auto-formats typed or pasted pairing codes into `XXXX-XXXX` (capped at 8 alphanumeric chars). */
export function formatCodeInput(raw: string): string {
  const clean = raw.toUpperCase().replace(/[^0-9A-Z]/g, "").slice(0, 8)
  return clean.length > 4 ? `${clean.slice(0, 4)}-${clean.slice(4)}` : clean
}

/** Returns a concise host or scheme label for display under a tab title. */
export function hostnameLabel(rawUrl: string | undefined): string {
  if (!rawUrl) return ""
  try {
    const parsed = new URL(rawUrl)
    if (parsed.protocol === "http:" || parsed.protocol === "https:") {
      return parsed.host.replace(/^www\./, "")
    }
    if (parsed.protocol === "file:") {
      const seg = parsed.pathname.split("/").filter(Boolean).pop()
      return seg ? `file · ${decodeURIComponent(seg)}` : "Local file"
    }
    return rawUrl.length > 44 ? `${rawUrl.slice(0, 44)}…` : rawUrl
  } catch {
    return rawUrl
  }
}

export function parsePairBannerMode(search: string): PairBannerMode {
  const params = new URLSearchParams(search || "")
  const mode = params.get("pair")
  if (mode === "prompt" || mode === "scrubbed" || mode === "blocked") return mode
  if (params.get("paired") === "1") return "prompt"
  return "none"
}

/** Builds an explicit idempotent authorization message from the currently displayed tab state. */
export function buildTabAuthorizationMessage(
  activeTab: { readonly id: number; readonly authorized?: boolean } | null | undefined,
): { readonly bfxUi: "setTabAuthorization"; readonly tabId: number; readonly authorized: boolean } | null {
  if (!activeTab || typeof activeTab.id !== "number" || !Number.isInteger(activeTab.id) || activeTab.id < 0) {
    return null
  }
  return {
    bfxUi: "setTabAuthorization",
    tabId: activeTab.id,
    authorized: !Boolean(activeTab.authorized),
  }
}

export type UiViewModel = {
  readonly status: string
  readonly connected: boolean
  readonly statusLabel: string
  readonly summarySub: string
  readonly showPairCard: boolean
  readonly showConnectedView: boolean
  readonly showTabsSection: boolean
  readonly showTabsHeading: boolean
  readonly showUnpair: boolean
  readonly showPairReconnect: boolean
  readonly currentTab: {
    readonly title: string
    readonly host: string
    readonly authorized: boolean
    readonly shareable: boolean
    readonly buttonLabel: string
    readonly buttonDisabled: boolean
    readonly showHint: boolean
  }
  readonly pairedBanner: {
    readonly visible: boolean
    readonly tone: "success" | "warn"
    readonly text: string
  }
}

export function computeUiViewModel(
  data: UiStatusResponse,
  options: { readonly isPopup: boolean; readonly pairMode: PairBannerMode },
): UiViewModel {
  const status = data.status || "offline"
  const connected = status === "connected"
  const statusLabel = LABELS[status] || status
  const tabs = Array.isArray(data.tabs) ? data.tabs : []
  const parts: string[] = []
  if (data.browserName) parts.push(data.browserName)
  if (data.browserId) parts.push(`id: ${data.browserId}`)
  if (data.address) parts.push(data.address)

  const active = data.activeTab
  const authorized = Boolean(active?.authorized)
  const shareable =
    typeof active?.shareable === "boolean" ? active.shareable : isShareableTabUrl(active?.url)
  const canToggle = Boolean(active) && (authorized || shareable)
  const buttonLabel = authorized ? "Stop sharing" : "Share this tab"

  const pendingAddr = data.pendingPair?.address || data.address
  let bannerTone: "success" | "warn" = "warn"
  let bannerText = pendingAddr
    ? `Enter the pairing code from browse firefox --webext to confirm pairing with ${pendingAddr}.`
    : "Enter the pairing code from browse firefox --webext below to confirm pairing."

  if (options.pairMode === "blocked") {
    bannerTone = "warn"
    bannerText =
      "Pairing request ignored because Firefox is already paired. To switch relays, enter a new code below or Unpair first."
  } else if (connected) {
    bannerTone = "success"
    bannerText = data.address
      ? `Firefox is paired with OpenCode Browse (${data.address}). You can close this tab.`
      : "Firefox is paired with OpenCode Browse. You can close this tab."
  } else if (options.pairMode === "scrubbed") {
    bannerTone = "warn"
    bannerText =
      "Pairing codes in URLs are scrubbed for security. Enter the code from browse firefox --webext below to confirm pairing."
  } else if (status === "refused" || status === "incompatible") {
    bannerTone = "warn"
    bannerText = "Pairing could not complete. Enter a fresh code below."
  }

  return {
    status,
    connected,
    statusLabel,
    summarySub: parts.join(" · "),
    showPairCard: options.isPopup ? !connected : true,
    showConnectedView: options.isPopup ? connected : false,
    showTabsSection: options.isPopup ? connected : true,
    showTabsHeading: options.isPopup ? tabs.length > 0 : true,
    showUnpair: data.pairing === "token" || connected,
    showPairReconnect: !connected && data.pairing === "token",
    currentTab: {
      title: active?.title || "No active tab",
      host: hostnameLabel(active?.url),
      authorized,
      shareable,
      buttonLabel,
      buttonDisabled: !canToggle,
      showHint: Boolean(active) && !authorized && !shareable,
    },
    pairedBanner: {
      visible: !options.isPopup && options.pairMode !== "none",
      tone: bannerTone,
      text: bannerText,
    },
  }
}

function wireCodeFormatting(input: HTMLInputElement | null) {
  if (!input) return
  input.addEventListener("input", () => {
    const formatted = formatCodeInput(input.value)
    if (input.value !== formatted) {
      input.value = formatted
    }
  })
}

function renderTabsList(
  tabsList: HTMLElement,
  tabs: readonly UiTab[],
  onRefresh: () => Promise<void>,
) {
  tabsList.textContent = ""
  for (const tab of tabs) {
    const li = document.createElement("li")
    const info = document.createElement("div")
    info.className = "tab-info"
    const title = document.createElement("span")
    title.className = "title"
    title.textContent = tab.title || "(untitled)"

    const host = document.createElement("span")
    host.className = "host"
    const hostText = hostnameLabel(tab.url) || tab.url || ""
    if (hostText) host.append(document.createTextNode(`${hostText} · `))
    const role = document.createElement("span")
    if (tab.source === "lent") role.className = "role-shared"
    role.textContent = tab.source === "lent" ? "Shared" : "Agent"
    host.append(role)
    info.append(title, host)
    info.addEventListener("click", () => {
      void ffBrowser().runtime.sendMessage({ bfxUi: "focusTab", tabId: tab.id }).catch(() => {})
    })

    const revokeBtn = document.createElement("button")
    revokeBtn.type = "button"
    revokeBtn.dataset.component = "button-v2"
    revokeBtn.dataset.variant = "ghost-muted"
    revokeBtn.dataset.size = "small"
    revokeBtn.textContent = tab.source === "lent" ? "Release" : "Stop"
    revokeBtn.addEventListener("click", async (ev) => {
      ev.stopPropagation()
      revokeBtn.disabled = true
      await ffBrowser().runtime.sendMessage({ bfxUi: "revokeTab", tabId: tab.id }).catch(() => {})
      await onRefresh()
    })
    li.append(info, revokeBtn)
    tabsList.appendChild(li)
  }
}

function applyColorScheme() {
  if (typeof globalThis.matchMedia !== "function" || typeof document === "undefined") return
  const light = globalThis.matchMedia("(prefers-color-scheme: light)")
  const apply = () => {
    document.documentElement.dataset.colorScheme = light.matches ? "light" : "dark"
  }
  apply()
  light.addEventListener?.("change", apply)
}

function bootstrapUi() {
  applyColorScheme()
  const isPopup = document.body.classList.contains("popup")
  const pairMode = parsePairBannerMode(globalThis.location?.search || "")

  const dot = document.getElementById("dot")!
  const statusPill = document.getElementById("status-pill")
  const statusLabel = document.getElementById("status-label")!
  const statusSub = document.getElementById("status-sub")
  const statusError = document.getElementById("status-error")!
  const versionEl = document.getElementById("version")
  const settingsBtn = document.getElementById("settings-btn") as HTMLButtonElement | null

  const pairedBanner = document.getElementById("paired-banner")
  const pairedBannerDot = document.getElementById("paired-banner-dot")
  const pairedBannerText = document.getElementById("paired-banner-text")

  const pairCard = document.getElementById("pair-card")
  const pairTitle = document.getElementById("pair-title")
  const form = document.getElementById("pair-form") as HTMLFormElement
  const addressInput = document.getElementById("address") as HTMLInputElement
  const codeInput = document.getElementById("code") as HTMLInputElement
  const connectBtn = document.getElementById("connect-btn") as HTMLButtonElement
  const pairReconnectBtn = document.getElementById("pair-reconnect-btn") as HTMLButtonElement | null
  const pairUnpairBtn = document.getElementById("pair-unpair-btn") as HTMLButtonElement | null

  const connectedView = document.getElementById("connected-view")
  const currentTabTitle = document.getElementById("current-tab-title")
  const currentTabHost = document.getElementById("current-tab-host")
  const currentTabPill = document.getElementById("current-tab-pill")
  const currentTabHint = document.getElementById("current-tab-hint")
  const lendBtn = document.getElementById("lend-btn") as HTMLButtonElement | null

  const tabsHeading = document.getElementById("tabs-heading")
  const tabsList = document.getElementById("tabs")!
  const tabsEmpty = document.getElementById("tabs-empty")!
  const tabCount = document.getElementById("tab-count")!
  const stopAllBtn = document.getElementById("stop-all-btn") as HTMLButtonElement
  let stopError: string | undefined

  const connSummary = document.getElementById("conn-summary")
  const connMeta = document.getElementById("conn-meta")
  const reconnectBtn = document.getElementById("reconnect-btn") as HTMLButtonElement | null
  const unpairBtn = document.getElementById("unpair-btn") as HTMLButtonElement | null

  const repairForm = document.getElementById("repair-form") as HTMLFormElement | null
  const repairAddressInput = document.getElementById("repair-address") as HTMLInputElement | null
  const repairCodeInput = document.getElementById("repair-code") as HTMLInputElement | null
  const repairBtn = document.getElementById("repair-btn") as HTMLButtonElement | null

  let addressInitialized = false
  let autoFocusedCode = false
  let displayedActiveTab: { id: number; authorized: boolean } | null = null

  wireCodeFormatting(codeInput)
  wireCodeFormatting(repairCodeInput)

  function render(data: UiStatusResponse | undefined) {
    if (!data) return
    const vm = computeUiViewModel(data, { isPopup, pairMode })
    displayedActiveTab =
      data.activeTab && typeof data.activeTab.id === "number"
        ? { id: data.activeTab.id, authorized: Boolean(data.activeTab.authorized) }
        : null

    if (versionEl) versionEl.textContent = data.version ? `v${data.version}` : ""
    dot.className = `dot ${vm.status}`
    if (statusPill) statusPill.dataset.status = vm.status
    statusLabel.textContent = vm.statusLabel
    if (statusSub) statusSub.textContent = vm.summarySub

    if (pairedBanner && pairedBannerText) {
      pairedBanner.hidden = !vm.pairedBanner.visible
      pairedBanner.className = `banner ${vm.pairedBanner.tone}`
      if (pairedBannerDot) pairedBannerDot.className = vm.pairedBanner.tone === "success" ? "dot connected" : "dot"
      pairedBannerText.textContent = vm.pairedBanner.text
    }

    const error = stopError || data.lastError
    if (error) {
      statusError.textContent = error
      statusError.hidden = false
    } else {
      statusError.hidden = true
    }

    if (!addressInitialized) {
      const initialAddress = !isPopup && !vm.showUnpair && data.pendingPair?.address ? data.pendingPair.address : data.address
      if (initialAddress) {
        addressInput.value = initialAddress
        if (repairAddressInput) repairAddressInput.value = data.address || initialAddress
        addressInitialized = true
      }
    }

    if (pairCard) pairCard.hidden = !vm.showPairCard
    if (connectedView) connectedView.hidden = !vm.showConnectedView
    if (pairTitle) {
      pairTitle.textContent = vm.status === "offline" && data.pairing === "token" ? "Relay offline" : "Pair with local relay"
    }
    if (pairReconnectBtn) pairReconnectBtn.hidden = !vm.showPairReconnect
    if (pairUnpairBtn) pairUnpairBtn.hidden = !vm.showUnpair
    if (!isPopup && unpairBtn) unpairBtn.hidden = !vm.showUnpair

    const shouldFocusCode =
      (isPopup && vm.showPairCard) || (!isPopup && pairMode !== "none" && pairMode !== "blocked" && !vm.connected)
    if (shouldFocusCode && !autoFocusedCode) {
      autoFocusedCode = true
      codeInput.focus()
    }

    if (connSummary) connSummary.textContent = data.address || "127.0.0.1:19988"
    if (connMeta) connMeta.textContent = vm.summarySub

    if (currentTabTitle) currentTabTitle.textContent = vm.currentTab.title
    if (currentTabHost) currentTabHost.textContent = vm.currentTab.host
    if (currentTabPill) currentTabPill.hidden = !vm.currentTab.authorized
    if (currentTabHint) currentTabHint.hidden = !vm.currentTab.showHint
    if (lendBtn) {
      lendBtn.textContent = vm.currentTab.buttonLabel
      lendBtn.disabled = vm.currentTab.buttonDisabled
      lendBtn.className = vm.currentTab.authorized ? "btn active-share full" : "btn primary full"
    }

    const tabs = Array.isArray(data.tabs) ? data.tabs : []
    tabCount.textContent = String(tabs.length)
    tabCount.hidden = tabs.length === 0
    stopAllBtn.hidden = tabs.length === 0
    if (!tabs.length) stopError = undefined
    if (tabsHeading) tabsHeading.hidden = !vm.showTabsHeading
    tabsEmpty.hidden = tabs.length > 0
    renderTabsList(tabsList, tabs, refresh)
  }

  async function refresh() {
    try {
      const data = (await ffBrowser().runtime.sendMessage({ bfxUi: "getStatus" })) as UiStatusResponse | undefined
      render(data)
    } catch {}
  }

  async function submitConnect(
    addrEl: HTMLInputElement,
    codeEl: HTMLInputElement,
    btn: HTMLButtonElement,
  ) {
    btn.disabled = true
    statusError.hidden = true
    try {
      const res = (await ffBrowser().runtime.sendMessage({
        bfxUi: "connect",
        address: addrEl.value,
        code: codeEl.value,
      })) as { ok?: boolean; error?: string } | undefined
      if (res?.ok) {
        codeEl.value = ""
      } else if (res?.error) {
        statusError.textContent = res.error
        statusError.hidden = false
      }
      await refresh()
    } finally {
      btn.disabled = false
    }
  }

  form.addEventListener("submit", (e) => {
    e.preventDefault()
    void submitConnect(addressInput, codeInput, connectBtn)
  })

  if (repairForm && repairAddressInput && repairCodeInput && repairBtn) {
    repairForm.addEventListener("submit", (e) => {
      e.preventDefault()
      void submitConnect(repairAddressInput, repairCodeInput, repairBtn)
    })
  }

  const doReconnect = async () => {
    await ffBrowser().runtime.sendMessage({ bfxUi: "reconnect" }).catch(() => {})
    setTimeout(() => void refresh(), 250)
  }
  const doUnpair = async () => {
    await ffBrowser().runtime.sendMessage({ bfxUi: "unpair" }).catch(() => {})
    setTimeout(() => void refresh(), 200)
  }

  reconnectBtn?.addEventListener("click", () => void doReconnect())
  pairReconnectBtn?.addEventListener("click", () => void doReconnect())
  unpairBtn?.addEventListener("click", () => void doUnpair())
  pairUnpairBtn?.addEventListener("click", () => void doUnpair())

  stopAllBtn.addEventListener("click", async () => {
    stopAllBtn.disabled = true
    stopError = undefined
    try {
      const result = (await ffBrowser().runtime.sendMessage({ bfxUi: "revokeAll" })) as
        | { ok: boolean; error?: string }
        | undefined
      if (!result?.ok) stopError = result?.error || "Couldn't stop sharing tabs"
    } catch {
      stopError = "Couldn't stop sharing tabs"
    } finally {
      if (stopError) {
        statusError.textContent = stopError
        statusError.hidden = false
      }
      await refresh()
      stopAllBtn.disabled = false
    }
  })

  lendBtn?.addEventListener("click", async () => {
    const req = buildTabAuthorizationMessage(displayedActiveTab)
    if (!req) return
    lendBtn.disabled = true
    statusError.hidden = true
    try {
      const res = (await ffBrowser().runtime.sendMessage(req)) as
        | { ok?: boolean; error?: string }
        | undefined
      if (res && !res.ok && res.error) {
        statusError.textContent = res.error
        statusError.hidden = false
      }
      await refresh()
    } finally {
      lendBtn.disabled = false
    }
  })

  settingsBtn?.addEventListener("click", () => {
    const rt = ffBrowser().runtime
    if (typeof rt.openOptionsPage === "function") {
      void rt.openOptionsPage().catch(() => {})
    } else {
      void ffBrowser().tabs.create({ url: rt.getURL("options.html"), active: true }).catch(() => {})
    }
    if (isPopup && typeof window !== "undefined") window.close()
  })

  void refresh()
  setInterval(() => void refresh(), 1500)
}

if (typeof document !== "undefined" && hasFfBrowser()) {
  bootstrapUi()
}