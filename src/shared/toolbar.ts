export const DEFAULT_ICON = { 16: "icons/icon-16.png", 32: "icons/icon-32.png" }
export const ACTIVE_ICON = { 16: "icons/icon-active-16.png", 32: "icons/icon-active-32.png" }
export const ON_COLOR = "#15803d"
export const tabCount = (count: number) => `${count} tab${count === 1 ? "" : "s"}`
export const toolbarTitle = (count: number) =>
  count ? `OpenCode Browse · Agents are using ${tabCount(count)}` : "OpenCode Browse"
export const attachedTitle = "OpenCode Browse · Agents can use this tab"
