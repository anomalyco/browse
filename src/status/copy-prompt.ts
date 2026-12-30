// copy-prompt.html, the offscreen page the worker opens for a moment to copy the setup prompt (setup-prompt-menu.ts).
// An offscreen page never has focus, which navigator.clipboard needs, so it copies from a text field instead.
import { COPY_SETUP_PROMPT } from "../shared/protocol"
import { agentPrompt } from "./install"

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (message?.action !== COPY_SETUP_PROMPT) return
  const field = document.querySelector("textarea")!
  field.value = agentPrompt
  field.select()
  sendResponse({ copied: document.execCommand("copy") })
})
