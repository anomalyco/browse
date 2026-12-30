// Generated from features.json by scripts/gen-tables.ts. Do not edit.

export const labs = [
  { id: "pdf", key: "labsPdf", scope: "relay", label: "Save pages as PDF", description: "Experimental. Lets agents save a tab as a PDF file, laid out as the browser prints it. Restart your agent after turning it on." },
  { id: "profileNames", key: "labsProfileNames", scope: "handshake", label: "Name this browser after its profile", description: "Experimental. When “Name for agents” is empty and the relay runs on this computer, agents see this browser by its profile, like Chrome – Work, instead of Chrome on your computer. Its id changes once." },
  { id: "hold", key: "labsHold", scope: "relay", label: "Press and hold", description: "Experimental. Lets agents keep the mouse button pressed for up to 30 seconds before letting go, for buttons that only act on a long press." },
  { id: "staleSnapshot", key: "labsStaleSnapshot", scope: "relay", label: "Fresh snapshot on stale refs", description: "Experimental. When the page changed and an agent's ref no longer points at the same element, the failed action also returns a new snapshot, so the agent can retry without asking for one." },
  { id: "restrictTabs", key: "labsRestrictTabs", scope: "relay", label: "Narrow an open tab's sites", description: "Experimental. An agent can limit a tab that's already open, including one you lent, to fewer sites. It can only narrow the list, never widen it, and only when the page you're on is in it. After that, leaving the list is stopped or sends the tab to a blank page, even from your own click or a form that redirects, and what was on the page can be lost. A lent tab drops the list when you take it back." },
  { id: "inputFrame", key: "labsInputFrame", scope: "relay", label: "Iframe option for input tools", description: "Experimental. Agents can name the iframe an element is in when they click, fill, type, press, select or hover, the same way they already can when running JavaScript, instead of writing one long selector that steps into the iframe." },
  { id: "pageInResults", key: "labsPageInResults", scope: "relay", label: "Page with action results", description: "Experimental. After an agent opens a page, clicks, fills, types or hovers, it gets an outline of the page back (only what changed, when it saw the page before), and an action that can't find or reach its element says what's on the page instead. The agent needs fewer steps to look at the page. Tabs you lent, read-only tabs and tabs waiting on you are left out, and so are field values and what's inside iframes." },
  { id: "keyLayouts", key: "labsKeyLayouts", scope: "relay", label: "Type Cyrillic and Greek as keys", description: "Experimental. When agents type Russian, Ukrainian, Belarusian, Kazakh or Greek letters, each one is a key press on the key it has on that language's standard keyboard, like the English letters are, instead of text pasted in without key presses. Accented letters are still pasted in." },
  { id: "shiftEnter", key: "labsShiftEnter", scope: "relay", label: "Shift+Enter for new lines", description: "Experimental. Agents can ask to type each line break as Shift+Enter instead of Enter, so a message with several lines or paragraphs goes into a web chat as one draft instead of being sent at the first line." },
  { id: "copyPrompt", key: "labsCopyPrompt", scope: "extension", label: "Copy setup prompt from the toolbar menu", description: "Experimental. Adds “Copy agent setup prompt” to the menu you get by right-clicking the browse button, to set up another agent on this computer. Your browser asks to let browse change what you copy and paste; browse only uses that to copy the prompt." },
  { id: "groupsAtEnd", key: "labsGroupsAtEnd", scope: "extension", label: "Agent tab groups at the end", description: "Experimental. Keeps agent tab groups at the end of the tab strip, after your own tabs, instead of at the start. Groups that are already open move when you turn it on or off." },
] as const

export type Lab = (typeof labs)[number]
export const relayLabs: readonly Extract<Lab, { scope: "relay" }>[] = labs.filter(
  (lab): lab is Extract<Lab, { scope: "relay" }> => lab.scope === "relay",
)
export type RelayLab = (typeof relayLabs)[number]["id"]

export const agentSettings = [
  { id: "window", key: "agentTabsWindow", values: ["current", "separate"], default: "current" },
  { id: "grouping", key: "agentTabsGrouping", values: ["shared", "session", "none"], default: "shared" },
  { id: "groupCollapse", key: "agentTabsGroupCollapse", values: ["auto", "off"], default: "auto" },
  { id: "idleMinutes", key: "tabCleanupIdleMinutes", values: [10, 30, 60, 0], default: 10 },
  { id: "humanInput", key: "humanInput", values: ["on", "off"], default: "on" },
  { id: "muteTabs", key: "muteTabs", values: ["on", "off"], default: "off" },
  { id: "handoffNotifications", key: "handoffNotifications", values: ["recording", "always"], default: "recording" },
] as const

export type AgentSetting = (typeof agentSettings)[number]
export type AgentSettingId = AgentSetting["id"]
