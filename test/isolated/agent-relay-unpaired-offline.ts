import { expect, test } from "bun:test"
import { installChrome, settle } from "../chrome-stub"

// Connect without a code to an address where nothing answers reports that no relay answered, not that one answered and
// this browser isn't paired with it. The connection itself stays unpaired. Run by ../isolated.test.ts in its own process.

installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"

class FakeWebSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static readonly made: FakeWebSocket[] = []
  readyState = FakeWebSocket.CONNECTING
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null
  constructor(readonly url: string) {
    FakeWebSocket.made.push(this)
    // Nothing answers there: the socket closes without opening.
    setTimeout(() => {
      if (this.readyState === FakeWebSocket.CLOSED) return
      this.readyState = FakeWebSocket.CLOSED
      this.onclose?.({ code: 1006, reason: "", wasClean: false })
    }, 0)
  }
  send() {}
  close(code = 1000, reason = "") {
    if (this.readyState === FakeWebSocket.CLOSED) return
    this.readyState = FakeWebSocket.CLOSED
    queueMicrotask(() => this.onclose?.({ code, reason, wasClean: false }))
  }
}

globalThis.fetch = (async () => new Response("not found", { status: 404 })) as unknown as typeof fetch
;(globalThis as { WebSocket: unknown }).WebSocket = FakeWebSocket

const { createAgentRelay } = await import("../../src/background/agent-relay")
const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
async function until(check: () => boolean) {
  for (let i = 0; i < 400 && !check(); i++) await settle()
  expect(check()).toBe(true)
}

test("connect without a code where no relay runs reports offline, and stays unpaired", async () => {
  await until(() => FakeWebSocket.made.length > 0 && FakeWebSocket.made.every((socket) => socket.readyState === FakeWebSocket.CLOSED))
  for (const address of ["127.0.0.2:19988", "devbox.invalid"]) {
    const outcome = await relay.connectTo(address, "")
    expect(outcome.status).toBe("offline")
    expect(relay.state().status).toBe("unpaired")
  }
})
