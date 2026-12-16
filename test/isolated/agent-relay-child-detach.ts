import { expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// In Chromium's chrome.debugger API, onDetach never fires for flattened child OOPIF sessions. When
// Target.detachedFromTarget arrives on chrome.debugger.onEvent, the extension must reject only that child session's
// in-flight sendCommand promises without detaching the root tab or rejecting root-tab commands (#592). Run by
// ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19912
const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })

await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
const { createAgentRelay } = await import("../../src/background/agent-relay")
const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })

async function until(check: () => boolean) {
  for (let i = 0; i < 200 && !check(); i++) await settle()
  expect(check()).toBe(true)
}
const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent

await until(() => relay.state().status === "connected")

test("Target.detachedFromTarget rejects in-flight child session commands without affecting the root tab (#592)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: {
      sendCommand: (debuggee: { tabId?: number; sessionId?: string }, method: string, params?: unknown) => Promise<unknown>
    }
  }).debugger
  const realSend = debuggerApi.sendCommand
  const calls: Array<{ tabId?: number; sessionId?: string; method: string }> = []
  let resolveRoot!: (value: unknown) => void
  debuggerApi.sendCommand = (debuggee, method) => {
    calls.push({ tabId: debuggee.tabId, sessionId: debuggee.sessionId, method })
    if (debuggee.sessionId === "oopif-1") return new Promise<never>(() => {})
    return new Promise((resolve) => {
      resolveRoot = resolve
    })
  }

  const window = await stub.chrome.windows.create({ url: "https://shop.example/checkout", focused: false })
  const tabId = window.tabs[0]!.id
  try {
    socket().deliver({ id: 1, method: "debugger.attach", params: { tabId } })
    await until(() => relay.state().tabs.some((tab) => tab.tabId === tabId))

    socket().deliver({ id: 2, method: "debugger.sendCommand", params: { tabId, sessionId: "oopif-1", method: "Runtime.callFunctionOn", params: {} } })
    socket().deliver({ id: 3, method: "debugger.sendCommand", params: { tabId, method: "Runtime.evaluate", params: {} } })
    await until(() => calls.length === 2)

    const started = performance.now()
    event("debugger.onEvent").emit({ tabId }, "Target.detachedFromTarget", { sessionId: "oopif-1", targetId: "frame-1" })

    await until(() => socket().received.some((message) => message.id === 2))
    expect(performance.now() - started).toBeLessThan(1_000)

    const childReply = socket().received.find((message) => message.id === 2)
    expect(String(childReply?.error)).toContain("Detached while handling command.")
    expect(socket().received.some((message) => message.method === "debugger.event" && message.params?.method === "Target.detachedFromTarget")).toBe(true)
    expect(socket().received.some((message) => message.id === 3)).toBe(false)
    expect(socket().received.some((message) => message.method === "debugger.detached")).toBe(false)
    expect(relay.state().tabs.some((tab) => tab.tabId === tabId)).toBe(true)

    resolveRoot({ result: { type: "number", value: 42 } })
    await until(() => socket().received.some((message) => message.id === 3))
    const rootReply = socket().received.find((message) => message.id === 3)
    expect(rootReply?.error).toBeUndefined()
    expect(rootReply?.result).toEqual({ result: { type: "number", value: 42 } })
  } finally {
    debuggerApi.sendCommand = realSend
  }
})