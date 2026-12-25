export * as UserSettings from "./user-settings"
import type { JsonObject } from "../agent-relay/protocol"
import { agentSettings, type AgentSetting } from "../shared/features.gen"
import { idleMinutesSetting } from "../shared/protocol"

// The status page's settings for the relay's settings tool (`settings.get`, `settings.set`; cli/src/user-settings.ts).
// They live in chrome.storage.local like the page's own changes, so the page follows them live and the background
// applies them (and sends input to the relay) exactly as if the user had chosen them there.

const byId = new Map<string, AgentSetting>(agentSettings.map((setting) => [setting.id, setting]))
const storageKeys = agentSettings.map((setting) => setting.key)

/** Every setting as the background reads it (unknown stored values read as the default). */
export async function read(): Promise<JsonObject> {
  const stored = await chrome.storage.local.get(storageKeys)
  const settings: Record<string, string | number> = {}
  for (const setting of agentSettings) {
    const raw = stored[setting.key]
    const allowed: readonly unknown[] = setting.values
    settings[setting.id] =
      setting.id === "idleMinutes"
        ? idleMinutesSetting(raw)
        : allowed.includes(raw)
          ? (raw as string | number)
          : setting.default
  }
  return { settings }
}

/** Stores the given settings after checking every one (none is written if any is invalid); answers with all of them. */
export async function write(changes: JsonObject | undefined): Promise<JsonObject> {
  const items: Record<string, string | number> = {}
  for (const [key, value] of Object.entries(changes ?? {})) {
    const setting = byId.get(key)
    if (!setting) throw new Error(`Unknown setting: ${key}`)
    const allowed: readonly (string | number)[] = setting.values
    if ((typeof value !== "string" && typeof value !== "number") || !allowed.includes(value))
      throw new Error(`Invalid value for ${key}: ${JSON.stringify(value)}`)
    items[setting.key] = value
  }
  if (Object.keys(items).length) await chrome.storage.local.set(items)
  return read()
}
