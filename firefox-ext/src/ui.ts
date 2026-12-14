// Popup and options UI script for OpenCode Browse (Firefox MV2 WebExtension).

import { ffBrowser } from "./browser"

type UiTab = {
  readonly id: number
  readonly title?: string
  readonly url?: string
  readonly source?: string
}

type UiStatusResponse = {
  readonly version?: string
  readonly status?: string
  readonly browserName?: string | null
  readonly browserId?: string | null
  readonly address?: string
  readonly lastError?: string | null
  readonly pairing?: string
  readonly tabs?: UiTab[]
}

const dot = document.getElementById("dot")!
const statusLabel = document.getElementById("status-label")!
const statusSub = document.getElementById("status-sub")!
const statusError = document.getElementById("status-error")!
const versionEl = document.getElementById("version")!
const addressInput = document.getElementById("address") as HTMLInputElement
const codeInput = document.getElementById("code") as HTMLInputElement
const connectBtn = document.getElementById("connect-btn") as HTMLButtonElement
const reconnectBtn = document.getElementById("reconnect-btn") as HTMLButtonElement
const unpairBtn = document.getElementById("unpair-btn") as HTMLButtonElement
const lendBtn = document.getElementById("lend-btn") as HTMLButtonElement | null
const tabsList = document.getElementById("tabs")!
const tabsEmpty = document.getElementById("tabs-empty")!
const tabCount = document.getElementById("tab-count")!
const form = document.getElementById("pair-form") as HTMLFormElement

let initialized = false

const LABELS: Record<string, string> = {
  connected: "Connected",
  connecting: "Connecting…",
  unpaired: "Not paired",
  refused: "Pairing required",
  disconnected: "Disconnected",
  replaced: "Replaced by another connection",
  incompatible: "Update required",
  offline: "Relay offline",
}

function render(data: UiStatusResponse | undefined) {
  if (!data) return
  versionEl.textContent = data.version ? `v${data.version}` : ""
  dot.className = `dot ${data.status || "offline"}`
  statusLabel.textContent = (data.status && LABELS[data.status]) || data.status || "Offline"

  const parts: string[] = []
  if (data.browserName) parts.push(data.browserName)
  if (data.browserId) parts.push(`id: ${data.browserId}`)
  if (data.address) parts.push(data.address)
  statusSub.textContent = parts.join(" · ")

  if (data.lastError) {
    statusError.textContent = data.lastError
    statusError.hidden = false
  } else {
    statusError.hidden = true
  }

  if (!initialized && data.address) {
    addressInput.value = data.address
    initialized = true
  }
  unpairBtn.hidden = data.pairing !== "token" && data.status !== "connected"
  if (lendBtn) lendBtn.hidden = data.status !== "connected"

  const tabs = Array.isArray(data.tabs) ? data.tabs : []
  tabCount.textContent = String(tabs.length)
  tabsEmpty.hidden = tabs.length > 0
  tabsList.textContent = ""
  for (const tab of tabs) {
    const li = document.createElement("li")
    const info = document.createElement("div")
    info.className = "tab-info"
    const titleRow = document.createElement("div")
    titleRow.className = "title-row"
    const title = document.createElement("span")
    title.className = "title"
    title.textContent = tab.title || "(untitled)"
    const badge = document.createElement("span")
    badge.className = `tab-badge ${tab.source === "lent" ? "lent" : "agent"}`
    badge.textContent = tab.source === "lent" ? "lent" : "agent"
    titleRow.append(title, badge)
    const url = document.createElement("div")
    url.className = "url"
    url.textContent = tab.url || ""
    info.append(titleRow, url)
    info.addEventListener("click", () => {
      void ffBrowser().runtime.sendMessage({ bfxUi: "focusTab", tabId: tab.id }).catch(() => {})
    })
    const revokeBtn = document.createElement("button")
    revokeBtn.type = "button"
    revokeBtn.className = "revoke-btn"
    revokeBtn.textContent = tab.source === "lent" ? "Release" : "Revoke"
    revokeBtn.addEventListener("click", async (ev) => {
      ev.stopPropagation()
      revokeBtn.disabled = true
      await ffBrowser().runtime.sendMessage({ bfxUi: "revokeTab", tabId: tab.id }).catch(() => {})
      await refresh()
    })
    li.append(info, revokeBtn)
    tabsList.appendChild(li)
  }
}

async function refresh() {
  try {
    const data = (await ffBrowser().runtime.sendMessage({ bfxUi: "getStatus" })) as UiStatusResponse | undefined
    render(data)
  } catch {}
}

form.addEventListener("submit", async (e) => {
  e.preventDefault()
  connectBtn.disabled = true
  statusError.hidden = true
  try {
    const res = (await ffBrowser().runtime.sendMessage({
      bfxUi: "connect",
      address: addressInput.value,
      code: codeInput.value,
    })) as { ok?: boolean; error?: string } | undefined
    if (res?.ok) {
      codeInput.value = ""
    } else if (res?.error) {
      statusError.textContent = res.error
      statusError.hidden = false
    }
    await refresh()
  } finally {
    connectBtn.disabled = false
  }
})

reconnectBtn.addEventListener("click", async () => {
  await ffBrowser().runtime.sendMessage({ bfxUi: "reconnect" }).catch(() => {})
  setTimeout(refresh, 250)
})

unpairBtn.addEventListener("click", async () => {
  await ffBrowser().runtime.sendMessage({ bfxUi: "unpair" }).catch(() => {})
  setTimeout(refresh, 250)
})

if (lendBtn) {
  lendBtn.addEventListener("click", async () => {
    await ffBrowser().runtime.sendMessage({ bfxUi: "lendCurrentTab" }).catch(() => {})
    setTimeout(refresh, 150)
  })
}

void refresh()
setInterval(refresh, 1500)