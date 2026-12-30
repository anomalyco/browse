export * as SetupPromptMenu from "./setup-prompt-menu"
import { COPY_SETUP_PROMPT, LABS_COPY_PROMPT_KEY, SETUP_PROMPT_PERMISSIONS, labToggle } from "../shared/protocol"
import { serialQueue } from "./serial"

// browse Labs: "Copy agent setup prompt" in the toolbar button's right-click menu. The permissions it needs are
// optional: the settings page asks for them when the user turns the feature on, and they're given back when it's off.
// Until then chrome.contextMenus and chrome.offscreen don't exist here. A worker can't reach the clipboard, so a
// short-lived offscreen page (copy-prompt.html) copies the prompt; the user's tab is never touched.

const ID = "copy-setup-prompt"
const TITLE = "Copy agent setup prompt"
const serially = serialQueue()

/** Adds or removes the menu item to match the setting. The browser keeps the item while the worker sleeps. */
function sync(): Promise<void> {
  return serially(async () => {
    const stored = await chrome.storage.local.get(LABS_COPY_PROMPT_KEY)
    const on = labToggle(stored[LABS_COPY_PROMPT_KEY]) === "on"
    const menus = chrome.contextMenus as typeof chrome.contextMenus | undefined
    if (!menus) return
    if (!on) {
      await menus.removeAll()
      await chrome.permissions.remove(SETUP_PROMPT_PERMISSIONS)
      return
    }
    listen()
    // An item that's already there is an error to read and ignore.
    menus.create({ id: ID, title: TITLE, contexts: ["action"] }, () => void chrome.runtime.lastError)
  })
}

/** Copies the prompt; when the browser won't, opens the setup guide with the prompt to copy by hand. */
function copy(): Promise<void> {
  return serially(async () => {
    if (await copyOffscreen().catch(() => false)) return
    await chrome.tabs.create({ url: chrome.runtime.getURL("onboarding.html?prompt") })
  })
}

async function copyOffscreen(): Promise<boolean> {
  await chrome.offscreen.createDocument({
    url: "copy-prompt.html",
    reasons: ["CLIPBOARD"],
    justification: "Copy the agent setup prompt the user picked in the toolbar button's menu.",
  })
  try {
    const answer: { copied?: boolean } | undefined = await chrome.runtime.sendMessage({ action: COPY_SETUP_PROMPT })
    return answer?.copied === true
  } finally {
    await chrome.offscreen.closeDocument().catch(() => undefined)
  }
}

function clicked(info: chrome.contextMenus.OnClickData) {
  if (info.menuItemId === ID) void copy().catch(() => undefined)
}

function listen() {
  const menus = chrome.contextMenus as typeof chrome.contextMenus | undefined
  if (menus && !menus.onClicked.hasListener(clicked)) menus.onClicked.addListener(clicked)
}

/** Call while the worker starts: a click that wakes it only reaches a listener added right away. */
export function start() {
  listen()
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && LABS_COPY_PROMPT_KEY in changes) void sync().catch(() => undefined)
  })
  void sync().catch(() => undefined)
}
