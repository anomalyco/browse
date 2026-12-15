// Real headless Firefox WebExtension E2E verification suite.
// Boots an isolated browse relay (temp OPENCODE_BROWSER_HOME + free port) and launches a real headless Firefox
// Developer Edition / Nightly profile loading the actual built release/browse-firefox-<version>.zip (with only a
// throwaway relay-pairing.json injected into the temp .xpi copy) and ZERO --remote-debugging-port.
import { spawn, spawnSync, type ChildProcess } from "node:child_process"
import fs from "node:fs"
import http from "node:http"
import net, { type AddressInfo } from "node:net"
import os from "node:os"
import path from "node:path"
import { pairingProof, randomNonce, sameSecret } from "../src/shared/pairing"
import { firefoxExtensionRoute } from "../src/shared/wire"

const REPO_ROOT = path.resolve(import.meta.dirname, "..")
const DEFAULT_DEV_EDITION =
  "/private/var/folders/xp/cz2mnddj40v4b44hrzxyk97h0000gn/T/opencode/ff-devedition/Firefox Developer Edition.app/Contents/MacOS/firefox"
const FALLBACK_FIREFOX_PATHS = [
  DEFAULT_DEV_EDITION,
  "/Applications/Firefox Developer Edition.app/Contents/MacOS/firefox",
  "/Applications/Firefox Nightly.app/Contents/MacOS/firefox",
]

const FIREFOX_PREFS = [
  'user_pref("xpinstall.signatures.required", false);',
  'user_pref("extensions.autoDisableScopes", 0);',
  'user_pref("extensions.enabledScopes", 15);',
  'user_pref("browser.shell.checkDefaultBrowser", false);',
  'user_pref("browser.startup.homepage_override.mstone", "ignore");',
  'user_pref("datareporting.policy.firstRunURL", "");',
  'user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);',
  'user_pref("browser.aboutwelcome.enabled", false);',
  'user_pref("trailhead.firstrun.didSeeAboutWelcome", true);',
  'user_pref("remote.prefs.recommended", false);',
]

const PNG_MAGIC = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
const SECRET_BODY_CANARY = "SECRET_BODY_CANARY_999"
const POSITIVE_BODY_CANARY = "POSITIVE_BODY_CANARY_4242"
const WIRE_AUTH_CANARY = "WIRE_AUTH_SECRET_888"
const PERSONAL_TAB_CANARY = "PERSONAL_SECRET_CANARY_777"

type ToolResponse = {
  readonly ms: number
  readonly ok: boolean
  readonly data: Record<string, unknown> | null
  readonly text: string
}

type BrowserEntry = {
  readonly id?: string
  readonly name?: string
  readonly driver?: string
  readonly connected?: boolean
}

type StatusPayload = {
  readonly pairingState?: string
  readonly browserConnected?: boolean
  readonly browsers?: BrowserEntry[]
}

type WireEventFrame = {
  readonly raw: string
  readonly event: string
  readonly params: Record<string, unknown>
}

type WireRpcError = {
  readonly code: string
  readonly message: string
}

const now = () => performance.now()
const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`Assertion failed: ${msg}`)
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer()
    server.once("error", reject)
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address() as AddressInfo
      server.close(() => resolve(port))
    })
  })
}

function resolveFirefoxExe(): string {
  if (process.env.BROWSE_TEST_FIREFOX) {
    assert(fs.existsSync(process.env.BROWSE_TEST_FIREFOX), `BROWSE_TEST_FIREFOX not found: ${process.env.BROWSE_TEST_FIREFOX}`)
    return process.env.BROWSE_TEST_FIREFOX
  }
  for (const candidate of FALLBACK_FIREFOX_PATHS) {
    if (fs.existsSync(candidate)) return candidate
  }
  throw new Error(`No unsigned-XPI-capable Firefox binary found. Set BROWSE_TEST_FIREFOX (checked: ${FALLBACK_FIREFOX_PATHS.join(", ")})`)
}

function resolveReleaseZip(): string {
  const pkg = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, "package.json"), "utf8")) as { version?: string }
  assert(typeof pkg.version === "string" && pkg.version.length > 0, "package.json missing version")
  const zipPath = path.join(REPO_ROOT, "release", `browse-firefox-${pkg.version}.zip`)
  assert(fs.existsSync(zipPath), `Packaged Firefox add-on zip not found: ${zipPath} (run bun run build:firefox)`)
  return zipPath
}

function resolveBrowseBin(): string {
  const binPath = path.resolve(process.env.BROWSE_TEST_BIN ?? path.join(REPO_ROOT, "rust/target/release/browse"))
  assert(fs.existsSync(binPath), `browse binary not found: ${binPath} (run cargo build --release -p browse)`)
  return binPath
}

async function until<T>(
  what: string,
  timeoutMs: number,
  probe: () => Promise<T | undefined>,
  checkFatal?: () => void,
): Promise<T> {
  const deadline = now() + timeoutMs
  let lastErr: unknown
  while (now() < deadline) {
    checkFatal?.()
    try {
      const value = await probe()
      if (value !== undefined) return value
    } catch (err) {
      lastErr = err
    }
    await sleep(75)
  }
  checkFatal?.()
  const suffix = lastErr ? ` (last error: ${String(lastErr)})` : ""
  throw new Error(`Timed out after ${timeoutMs}ms waiting for ${what}${suffix}`)
}

const htmlPage = (title: string, body: string) =>
  `<!doctype html><html><head><meta charset="utf-8"><title>${title}</title><link rel="icon" href="data:,"></head><body>${body}</body></html>`

async function startFixtureServer() {
  let personalHits = 0
  const simpleHtml = htmlPage(
    "simple",
    `<h1>Simple</h1><p>Hello fixture.</p>
<label for="q">Query</label><input id="q" name="q" placeholder="type here">
<button id="go" onclick="document.getElementById('out').textContent='clicked '+document.getElementById('q').value">Go</button>
<p id="out"></p>`,
  )
  const personalHtml = htmlPage(
    "personal",
    `<h1>Personal Private Tab</h1><p>${PERSONAL_TAB_CANARY}</p>`,
  )
  const networkHtml = htmlPage(
    "network",
    `<nav><a href="/simple">Home</a></nav><main id="app"></main>
<script>addEventListener('load',()=>setTimeout(async()=>{const r=await fetch('/api?ms=150');await r.json();document.getElementById('app').innerHTML=Array.from({length:20},(_,i)=>'<button>Item '+i+'</button>').join('')},5))</script>`,
  )

  const server = http.createServer((req, res) => {
    const parsed = new URL(req.url ?? "/", "http://127.0.0.1")
    const send = (body: string, type = "text/html; charset=utf-8", status = 200) => {
      res.writeHead(status, { "content-type": type, "cache-control": "no-store" })
      res.end(body)
    }
    if (parsed.pathname === "/simple") return send(simpleHtml)
    if (parsed.pathname === "/personal") {
      personalHits++
      return send(personalHtml)
    }
    if (parsed.pathname === "/network") return send(networkHtml)
    if (parsed.pathname === "/api") {
      const ms = Math.min(Number(parsed.searchParams.get("ms") ?? 0), 5_000)
      setTimeout(() => send('{"ok":1}', "application/json"), ms)
      return
    }
    if (parsed.pathname === "/api/secret" && req.method === "POST") {
      const chunks: Buffer[] = []
      req.on("data", (chunk: Buffer) => chunks.push(chunk))
      req.on("end", () => send(JSON.stringify({ received: true, bytes: Buffer.concat(chunks).length }), "application/json"))
      return
    }
    send(htmlPage("404", "<h1>Not Found</h1>"), "text/html; charset=utf-8", 404)
  })

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject)
    server.listen(0, "127.0.0.1", resolve)
  })
  const port = (server.address() as AddressInfo).port
  return {
    port,
    personalHits: () => personalHits,
    url: (p: string) => `http://127.0.0.1:${port}${p}`,
    close: () => new Promise<void>((resolve) => {
      server.closeAllConnections()
      server.close(() => resolve())
    }),
  }
}

function buildTestXpi(releaseZip: string, stageDir: string, outXpi: string, code: string, port: number) {
  fs.mkdirSync(stageDir, { recursive: true })
  const unzip = spawnSync("unzip", ["-q", releaseZip, "-d", stageDir], { encoding: "utf8" })
  assert(unzip.status === 0, `unzip failed (${unzip.status}): ${unzip.stderr}`)
  assert(
    !fs.existsSync(path.join(stageDir, "relay-pairing.json")),
    "Release zip must NOT contain relay-pairing.json",
  )
  assert(fs.existsSync(path.join(stageDir, "manifest.json")), "Release zip missing manifest.json")

  fs.writeFileSync(
    path.join(stageDir, "relay-pairing.json"),
    JSON.stringify({ code, port }) + "\n",
    { mode: 0o600 },
  )
  fs.mkdirSync(path.dirname(outXpi), { recursive: true })
  const zip = spawnSync("zip", ["-q", "-r", outXpi, "."], { cwd: stageDir, encoding: "utf8" })
  assert(zip.status === 0, `zip failed (${zip.status}): ${zip.stderr}`)
}

function killGroup(child: ChildProcess, signal: NodeJS.Signals) {
  if (typeof child.pid !== "number") return
  try {
    process.kill(-child.pid, signal)
  } catch {}
}

/** Direct loopback WebSocket peer speaking the real HMAC token handshake with the running Firefox extension.
 *  Lets the E2E suite inspect raw Firefox->relay capture frames BEFORE browse-ffext's Rust filtering and
 *  send RPCs directly to Firefox native tab IDs to verify extension-side tab authorization enforcement. */
class WireAuditServer {
  private server: ReturnType<typeof Bun.serve> | null = null
  private ws: Bun.ServerWebSocket<undefined> | null = null
  private nextId = 1
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: WireRpcError) => void }>()
  readonly events: WireEventFrame[] = []
  private expectedExtProof: string | null = null
  private authenticated = false
  private readyResolve: (() => void) | null = null
  private readyReject: ((err: Error) => void) | null = null
  private readonly readyPromise: Promise<void>

  constructor(private readonly port: number, private readonly tokensByProfile: Record<string, { token?: string }>) {
    this.readyPromise = new Promise<void>((resolve, reject) => {
      this.readyResolve = resolve
      this.readyReject = reject
    })
  }

  start() {
    this.server = Bun.serve({
      hostname: "127.0.0.1",
      port: this.port,
      fetch: (req, server) => {
        if (new URL(req.url).pathname === firefoxExtensionRoute && server.upgrade(req)) {
          return undefined
        }
        return new Response("Not Found", { status: 404 })
      },
      websocket: {
        message: (ws, raw) => {
          void this.handleMessage(ws, typeof raw === "string" ? raw : Buffer.from(raw).toString("utf8"))
        },
        close: () => {
          for (const [, waiter] of this.pending) waiter.reject({ code: "disconnected", message: "wire socket closed" })
          this.pending.clear()
        },
      },
    })
  }

  private async handleMessage(ws: Bun.ServerWebSocket<undefined>, raw: string) {
    const msg = JSON.parse(raw) as Record<string, unknown>
    if (!this.authenticated) {
      if (msg.method === "hello") {
        const params = (msg.params ?? {}) as Record<string, unknown>
        const profileId = String(params.profileId ?? "")
        const pairing = (params.pairing ?? {}) as Record<string, unknown>
        const extNonce = String(pairing.nonce ?? "")
        const token = this.tokensByProfile[profileId]?.token
        if (!token || !extNonce || pairing.mode !== "token") {
          ws.close(4006, "unexpected wire audit handshake")
          this.readyReject?.(new Error(`WireAuditServer unexpected hello for profile=${profileId} mode=${String(pairing.mode)}`))
          return
        }
        const relayNonce = randomNonce()
        const relayProof = await pairingProof(token, "relay", this.port, relayNonce, extNonce, firefoxExtensionRoute)
        this.expectedExtProof = await pairingProof(token, "extension", this.port, extNonce, relayNonce, firefoxExtensionRoute)
        ws.send(JSON.stringify({ method: "auth.challenge", params: { nonce: relayNonce, proof: relayProof, protocol: {} } }))
        return
      }
      if (msg.method === "auth.response") {
        const params = (msg.params ?? {}) as Record<string, unknown>
        if (!this.expectedExtProof || !sameSecret(this.expectedExtProof, params.proof)) {
          ws.close(4006, "bad extension proof")
          this.readyReject?.(new Error("WireAuditServer extension auth.response proof mismatch"))
          return
        }
        this.authenticated = true
        this.ws = ws
        ws.send(JSON.stringify({ type: "event", event: "relay.ready", params: { browserId: "wire-audit", browserName: "Firefox" } }))
        this.readyResolve?.()
      }
      return
    }

    if (typeof msg.id === "number") {
      const waiter = this.pending.get(msg.id)
      if (!waiter) return
      this.pending.delete(msg.id)
      if (msg.error && typeof msg.error === "object") {
        const err = msg.error as Record<string, unknown>
        waiter.reject({ code: String(err.code ?? "protocol"), message: String(err.message ?? "rpc error") })
      } else {
        waiter.resolve(msg.result)
      }
      return
    }

    if (msg.type === "event" && typeof msg.event === "string") {
      const params = msg.params && typeof msg.params === "object" ? (msg.params as Record<string, unknown>) : {}
      this.events.push({ raw, event: msg.event, params })
    }
  }

  async waitReady(timeoutMs = 20_000): Promise<void> {
    await Promise.race([
      this.readyPromise,
      sleep(timeoutMs).then(() => {
        throw new Error(`Timed out after ${timeoutMs}ms waiting for Firefox to connect to WireAuditServer`)
      }),
    ])
  }

  clearEvents() {
    this.events.length = 0
  }

  rpc<T = unknown>(method: string, params: Record<string, unknown> = {}, timeoutMs = 15_000): Promise<T> {
    assert(this.ws, "WireAuditServer has no authenticated Firefox socket")
    const id = this.nextId++
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id)
        reject({ code: "timeout", message: `wire rpc ${method} timed out` })
      }, timeoutMs)
      this.pending.set(id, {
        resolve: (v) => {
          clearTimeout(timer)
          resolve(v as T)
        },
        reject: (e) => {
          clearTimeout(timer)
          reject(e)
        },
      })
      this.ws!.send(JSON.stringify({ id, method, params }))
    })
  }

  async rpcExpectRefused(method: string, params: Record<string, unknown>): Promise<WireRpcError> {
    try {
      const res = await this.rpc(method, params)
      throw new Error(`Expected ${method}(${JSON.stringify(params)}) to be refused, but succeeded: ${JSON.stringify(res)}`)
    } catch (err) {
      if (err instanceof Error) throw err
      const rpcErr = err as WireRpcError
      assert(rpcErr.code === "refused", `Expected code=refused for ${method}(${JSON.stringify(params)}), got ${JSON.stringify(rpcErr)}`)
      assert(/not authorized/i.test(rpcErr.message), `Expected 'not authorized' message, got ${JSON.stringify(rpcErr)}`)
      assert(!rpcErr.message.includes(PERSONAL_TAB_CANARY), `Personal canary leaked in error: ${rpcErr.message}`)
      return rpcErr
    }
  }

  async close(): Promise<void> {
    if (this.ws) {
      try {
        this.ws.close(1001, "wire audit complete")
      } catch {}
      this.ws = null
    }
    if (this.server) {
      this.server.stop(true)
      this.server = null
    }
    await sleep(100)
  }
}

class E2EHarness {
  readonly runDir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-ffext-e2e-"))
  readonly home = path.join(this.runDir, "home")
  readonly profile = path.join(this.runDir, "profile")
  readonly bin: string
  readonly firefoxExe: string
  readonly releaseZip: string
  readonly children: ChildProcess[] = []
  readonly spawnErrors: Error[] = []
  relayChild: ChildProcess | null = null
  port = 0
  token = ""
  env: NodeJS.ProcessEnv = {}

  constructor(bin: string, firefoxExe: string, releaseZip: string) {
    this.bin = bin
    this.firefoxExe = firefoxExe
    this.releaseZip = releaseZip
    fs.mkdirSync(this.home, { recursive: true })
    fs.mkdirSync(this.profile, { recursive: true })
  }

  throwIfSpawnFailed() {
    if (this.spawnErrors.length > 0) {
      throw this.spawnErrors[0]!
    }
  }

  spawnBg(cmd: string, args: string[], logName: string, env?: NodeJS.ProcessEnv): ChildProcess {
    const fd = fs.openSync(path.join(this.runDir, logName), "a")
    let child: ChildProcess
    try {
      child = spawn(cmd, args, { env, stdio: ["ignore", fd, fd], detached: true })
    } finally {
      fs.closeSync(fd)
    }
    child.on("error", (err) => {
      this.spawnErrors.push(new Error(`Failed to spawn ${cmd}: ${err.message}`))
    })
    this.children.push(child)
    return child
  }

  async startRelay(): Promise<void> {
    if (!this.port) this.port = await freePort()
    this.env = {
      ...process.env,
      OPENCODE_BROWSER_PORT: String(this.port),
      OPENCODE_BROWSER_HOME: this.home,
      OPENCODE_BROWSER_UPDATE_CHECK: "0",
      OPENCODE_BROWSER_AUTO_UPDATE: "off",
      OPENCODE_BROWSER_FIREFOX_DISCOVERY: "0",
      OPENCODE_BROWSER_AUTOSTART: "0",
      OPENCODE_BROWSER_NO_OPEN: "1",
    }
    delete this.env.OPENCODE_BROWSER_HUMAN_INPUT
    delete this.env.OPENCODE_BROWSER_AGENT_WINDOW
    this.relayChild = this.spawnBg(this.bin, ["serve"], "relay.log", this.env)
    await until(
      "relay /version",
      15_000,
      async () => {
        const res = await fetch(`http://127.0.0.1:${this.port}/version`)
        return res.ok ? true : undefined
      },
      () => this.throwIfSpawnFailed(),
    )
    this.token = fs.readFileSync(path.join(this.home, "relay-token"), "utf8").trim()
    assert(this.token.length > 0, "relay-token is empty")
  }

  async stopRelay(): Promise<void> {
    const child = this.relayChild
    this.relayChild = null
    try {
      await fetch(`http://127.0.0.1:${this.port}/shutdown`, {
        method: "POST",
        headers: { authorization: `Bearer ${this.token}` },
      })
    } catch {}
    if (child && typeof child.pid === "number") {
      const deadline = now() + 5_000
      while (now() < deadline && child.exitCode === null && child.signalCode === null) await sleep(50)
      if (child.exitCode === null && child.signalCode === null) killGroup(child, "SIGKILL")
    }
    await until("relay port closed", 5_000, async () => {
      try {
        await fetch(`http://127.0.0.1:${this.port}/version`)
        return undefined
      } catch {
        return true
      }
    })
  }

  readBrowserTokens(): Record<string, { token?: string }> {
    const p = path.join(this.home, "browser-tokens.json")
    assert(fs.existsSync(p), `browser-tokens.json missing at ${p}`)
    return JSON.parse(fs.readFileSync(p, "utf8")) as Record<string, { token?: string }>
  }

  mintPairingCode(): string {
    const pair = spawnSync(this.bin, ["pair", "--wait-seconds", "1"], { env: this.env, encoding: "utf8" })
    const combined = `${pair.stdout}${pair.stderr}`
    const code = combined.match(/([0-9A-Z]{4}-[0-9A-Z]{4})/)?.[1]
    assert(code, `browse pair printed no code: ${combined}`)
    return code
  }

  async status(): Promise<StatusPayload> {
    const res = await fetch(`http://127.0.0.1:${this.port}/extension/status`, {
      headers: { authorization: `Bearer ${this.token}` },
    })
    assert(res.ok, `/extension/status returned HTTP ${res.status}`)
    return (await res.json()) as StatusPayload
  }

  async waitForFirefoxWebExt(timeoutMs = 25_000): Promise<BrowserEntry> {
    return until(
      "firefox-webext connection",
      timeoutMs,
      async () => {
        const st = await this.status()
        const ff = st.browsers?.find((b) => b.driver === "firefox-webext" && b.connected)
        return ff ?? undefined
      },
      () => this.throwIfSpawnFailed(),
    )
  }

  async call(name: string, args: Record<string, unknown> = {}, timeoutMs = 30_000): Promise<ToolResponse> {
    this.throwIfSpawnFailed()
    const t0 = now()
    const res = await fetch(`http://127.0.0.1:${this.port}/tools/call`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${this.token}`,
        "content-type": "application/json",
        "x-browse-client": "ffext-e2e",
      },
      body: JSON.stringify({ name, arguments: args, session: "ffext-e2e" }),
      signal: AbortSignal.timeout(timeoutMs),
    })
    const raw = await res.text()
    let data: Record<string, unknown> | null = null
    try {
      data = JSON.parse(raw) as Record<string, unknown>
    } catch {}
    const content = Array.isArray(data?.content) ? (data.content as Array<{ type?: string; text?: string }>) : []
    const text = content.length
      ? content.filter((c) => c.type === "text" && typeof c.text === "string").map((c) => c.text!).join("\n")
      : raw.slice(0, 2000)
    return { ms: now() - t0, ok: res.status === 200 && !data?.isError, data, text }
  }

  async teardown(): Promise<void> {
    const alive = () => this.children.filter((c) => c.exitCode === null && c.signalCode === null)
    for (const c of alive()) killGroup(c, "SIGTERM")
    const deadline = now() + 5_000
    while (now() < deadline && alive().length > 0) await sleep(50)
    for (const c of this.children) killGroup(c, "SIGKILL")
    if (!process.env.BROWSE_E2E_KEEP_RUN) {
      fs.rmSync(this.runDir, { recursive: true, force: true })
    }
  }
}

function parseJson<T>(res: ToolResponse, label: string): T {
  assert(res.ok, `${label} failed: ${res.text}`)
  return JSON.parse(res.text) as T
}

function parseRef(snapshot: string, pattern: RegExp, label: string): string {
  const match = snapshot.match(pattern)
  assert(match?.[1], `Could not find ${label} ref in snapshot:\n${snapshot}`)
  return match[1]
}

async function runTest(name: string, fn: () => Promise<string | void>) {
  const t0 = now()
  const detail = await fn()
  const ms = Math.round(now() - t0)
  console.log(`PASS  ${name} (${ms} ms)${detail ? ` — ${detail}` : ""}`)
}

async function main() {
  const bin = resolveBrowseBin()
  const firefoxExe = resolveFirefoxExe()
  const releaseZip = resolveReleaseZip()
  const fixtures = await startFixtureServer()
  const harness = new E2EHarness(bin, firefoxExe, releaseZip)
  let wireAudit: WireAuditServer | null = null

  const onSignal = () => {
    void (wireAudit?.close() ?? Promise.resolve())
      .finally(() => harness.teardown())
      .finally(() => process.exit(130))
  }
  process.once("SIGINT", onSignal)
  process.once("SIGTERM", onSignal)

  try {
    await harness.startRelay()
    const code = harness.mintPairingCode()
    const xpiPath = path.join(harness.profile, "extensions", "browse@opencode.ai.xpi")
    buildTestXpi(releaseZip, path.join(harness.runDir, "xpi-stage"), xpiPath, code, harness.port)
    fs.writeFileSync(path.join(harness.profile, "user.js"), FIREFOX_PREFS.join("\n") + "\n")

    // Launch real headless Firefox with ZERO --remote-debugging-port and an unlent initial personal tab.
    harness.spawnBg(
      firefoxExe,
      ["--headless", "--no-remote", "--profile", harness.profile, fixtures.url("/personal")],
      "firefox.log",
    )

    // Test 1: Real ECDH+HMAC pairing & auth + /pair security headers + CLI status
    await runTest("1. Real pairing, HMAC auth, and /pair security headers", async () => {
      const pairRes = await fetch(`http://127.0.0.1:${harness.port}/pair`)
      assert(pairRes.status === 200, `GET /pair returned ${pairRes.status}`)
      const csp = pairRes.headers.get("content-security-policy") ?? ""
      assert(csp.includes("default-src 'none'"), `/pair missing strict CSP: ${csp}`)
      assert(pairRes.headers.get("cache-control") === "no-store", "/pair missing Cache-Control: no-store")
      assert(pairRes.headers.get("referrer-policy") === "no-referrer", "/pair missing Referrer-Policy: no-referrer")

      const ff = await harness.waitForFirefoxWebExt(30_000)
      const st = await harness.status()
      assert(st.pairingState === "connected", `Expected pairingState=connected, got ${st.pairingState}`)
      const cli = spawnSync(bin, ["status", "--json"], { env: harness.env, encoding: "utf8" })
      assert(cli.status === 0, `browse status --json failed: ${cli.stderr}`)
      assert(cli.stdout.includes("firefox-webext"), `browse status --json missing firefox-webext: ${cli.stdout}`)
      return `paired id=${ff.id} name=${ff.name}`
    })

    // Test 2: Stealth (navigator.webdriver === false) & fast navigate (< 5,000 ms, proving about:blank fix)
    let tab1 = 0
    await runTest("2. Stealth navigator.webdriver === false & fast navigate (<5s)", async () => {
      const nav = await harness.call("navigate", { url: fixtures.url("/simple") })
      const navData = parseJson<{ tab: number; url: string; title?: string }>(nav, "navigate /simple")
      assert(nav.ms < 5_000, `navigate took ${Math.round(nav.ms)}ms (expected < 5000ms)`)
      assert(navData.url.includes("/simple"), `unexpected url: ${navData.url}`)
      tab1 = navData.tab

      const wd = await harness.call("eval", { tab: tab1, world: "main", expression: "navigator.webdriver" })
      const wdValue = parseJson<unknown>(wd, "eval navigator.webdriver")
      assert(wdValue === false, `Expected navigator.webdriver === false, got ${JSON.stringify(wdValue)}`)
      return `tab=${tab1}, navigate=${Math.round(nav.ms)}ms, webdriver=false`
    })

    // Test 3: P0 Eval Privilege Isolation (world: "isolated" refused with Unsupported)
    await runTest("3. P0 eval privilege isolation refuses world=isolated", async () => {
      const res = await harness.call("eval", { tab: tab1, world: "isolated", expression: "typeof browser" })
      assert(!res.ok, `Expected isolated eval to fail, but succeeded: ${res.text}`)
      assert(
        /unsupported|isolated/i.test(res.text),
        `Expected Unsupported error for isolated eval, got: ${res.text}`,
      )
      assert(!res.text.includes('"object"'), `Isolated eval must never expose browser object: ${res.text}`)
      return `refused: ${res.text.slice(0, 90)}`
    })

    // Test 4: Functional Loop (snapshot -> ref fill -> ref click -> snapshot)
    await runTest("4. Functional loop (snapshot -> fill -> click -> snapshot)", async () => {
      const snap1 = await harness.call("snapshot", { tab: tab1 })
      assert(snap1.ok, `snapshot 1 failed: ${snap1.text}`)
      const inputRef = parseRef(snap1.text, /(?:textbox|input)[^\n]*\[ref=(e\d+)\]/i, "#q input")
      const btnRef = parseRef(snap1.text, /button\s+"Go"[^\n]*\[ref=(e\d+)\]/i, "#go button")

      const filled = await harness.call("fill", { tab: tab1, ref: inputRef, value: "hello" })
      assert(filled.ok, `fill failed: ${filled.text}`)
      const clicked = await harness.call("click", { tab: tab1, ref: btnRef })
      assert(clicked.ok, `click failed: ${clicked.text}`)

      const snap2 = await harness.call("snapshot", { tab: tab1 })
      assert(snap2.ok, `snapshot 2 failed: ${snap2.text}`)
      assert(snap2.text.includes("clicked hello"), `Expected 'clicked hello' in snapshot:\n${snap2.text}`)
      return `refs=${inputRef},${btnRef} -> "clicked hello"`
    })

    // Test 5: Background Screenshot via tabs.captureTab
    let tab2 = 0
    await runTest("5. Background tab screenshot via tabs.captureTab", async () => {
      const nav2 = await harness.call("navigate", { url: fixtures.url("/simple?tab=2") })
      tab2 = parseJson<{ tab: number }>(nav2, "navigate tab2").tab
      assert(tab2 !== tab1, "Expected distinct second tab")

      const shot = await harness.call("screenshot", { tab: tab1, format: "png" })
      assert(shot.ok, `background screenshot failed: ${shot.text}`)
      const content = Array.isArray(shot.data?.content)
        ? (shot.data.content as Array<{ type?: string; mimeType?: string; data?: string }>)
        : []
      const img = content.find((c) => c.type === "image" && typeof c.data === "string")
      assert(img?.data, `screenshot returned no image content: ${JSON.stringify(shot.data)}`)
      assert(img.mimeType === "image/png", `Expected image/png, got ${img.mimeType}`)
      const png = Buffer.from(img.data, "base64")
      assert(png.length > 500, `PNG unexpectedly tiny: ${png.length} bytes`)
      assert(png.subarray(0, 8).equals(PNG_MAGIC), "Invalid PNG magic header")
      return `tab=${tab1} (behind tab=${tab2}), ${png.length} bytes PNG`
    })

    // Test 6: P0 Network Capture bodies:false default + bodies:true positive control (relay E2E) + Late-Fetch Settle
    await runTest("6. P0 network capture bodies:false default, bodies:true control & late-fetch settle", async () => {
      const navNet = await harness.call("navigate", { tab: tab1, url: fixtures.url("/network") })
      assert(navNet.ok, `navigate /network failed: ${navNet.text}`)
      const snapNet = await harness.call("snapshot", { tab: tab1 })
      assert(snapNet.ok, `snapshot /network failed: ${snapNet.text}`)
      for (let i = 0; i < 20; i++) {
        assert(snapNet.text.includes(`Item ${i}`), `Late-fetch snapshot missing Item ${i}`)
      }

      // 6a. Default capture (bodies omitted -> false): metadata only, body canary absent.
      assert((await harness.call("network", { tab: tab1, action: "start" })).ok, "network start (default) failed")
      const post1 = await harness.call("eval", {
        tab: tab1,
        world: "main",
        expression: `fetch("/api/secret", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ payload: "${SECRET_BODY_CANARY}" }) }).then(r => r.status)`,
      })
      assert(parseJson<unknown>(post1, "eval POST /api/secret (default)") === 200, "POST failed")
      await sleep(150)

      const stopped1 = await harness.call("network", { tab: tab1, action: "stop" })
      const net1 = parseJson<{ exchanges?: Array<{ request?: { method?: string; url?: string; body?: unknown } }> }>(
        stopped1,
        "network stop (default)",
      )
      assert(!stopped1.text.includes(SECRET_BODY_CANARY), "SECRET_BODY_CANARY leaked into default metadata-only capture!")
      const metaEx = net1.exchanges?.find(
        (ex) => ex.request?.method === "POST" && ex.request?.url?.includes("/api/secret"),
      )
      assert(metaEx, `POST /api/secret metadata missing from default capture: ${stopped1.text.slice(0, 600)}`)
      assert(metaEx.request?.body === undefined, `Expected omitted request body, got: ${JSON.stringify(metaEx.request?.body)}`)

      // 6b. Explicit bodies:true positive control: request body MUST be captured.
      assert((await harness.call("network", { tab: tab1, action: "start", bodies: true })).ok, "network start (bodies:true) failed")
      const post2 = await harness.call("eval", {
        tab: tab1,
        world: "main",
        expression: `fetch("/api/secret", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ payload: "${POSITIVE_BODY_CANARY}" }) }).then(r => r.status)`,
      })
      assert(parseJson<unknown>(post2, "eval POST /api/secret (bodies:true)") === 200, "POST failed")
      await sleep(150)

      const stopped2 = await harness.call("network", { tab: tab1, action: "stop" })
      const net2 = parseJson<{ exchanges?: Array<{ request?: { method?: string; url?: string; body?: unknown } }> }>(
        stopped2,
        "network stop (bodies:true)",
      )
      const bodyEx = net2.exchanges?.find(
        (ex) => ex.request?.method === "POST" && ex.request?.url?.includes("/api/secret"),
      )
      assert(bodyEx, `POST /api/secret missing from bodies:true capture: ${stopped2.text.slice(0, 600)}`)
      assert(
        JSON.stringify(bodyEx.request?.body ?? "").includes(POSITIVE_BODY_CANARY),
        `bodies:true positive control did not capture request body: ${JSON.stringify(bodyEx.request)}`,
      )
      return "20/20 late items, default metadata-only + bodies:true positive control verified"
    })

    // Test 7: Relay + Direct Firefox Wire Audit (P0 pre-filter network body check + P1 extension unlent tab auth)
    await runTest("7. P0/P1 direct Firefox wire audit (pre-filter bodies & unlent /personal tab auth)", async () => {
      await until("Firefox initial /personal tab load", 5_000, async () => (fixtures.personalHits() > 0 ? true : undefined))

      // 7a. Relay-level unlent tab isolation
      const listed = await harness.call("tabs", { action: "list" })
      const listData = parseJson<{ tabs: Array<{ tab: number; url?: string }> }>(listed, "tabs list")
      const agentIds = new Set(listData.tabs.map((t) => t.tab))
      assert(agentIds.has(tab1) && agentIds.has(tab2), `Missing agent tabs in list: ${listed.text}`)
      assert(
        listData.tabs.every((t) => !t.url?.includes("/personal")),
        `Unlent /personal tab leaked into tabs list: ${listed.text}`,
      )

      // 7b. Stop relay and bind direct WireAuditServer on the SAME port so real Firefox reconnects with its
      // persisted HMAC token and we inspect raw browser->relay wire frames + send direct native-tabId RPCs.
      const tokens = harness.readBrowserTokens()
      await harness.stopRelay()
      wireAudit = new WireAuditServer(harness.port, tokens)
      wireAudit.start()
      await wireAudit.waitReady(25_000)

      // Create one authorized tab to learn Firefox's live native tabId counter; /personal was opened at launch so
      // its live native Firefox tabId is strictly in [1 .. wireTabId - 1].
      const created = await wireAudit.rpc<{ tabId: number; windowId: number }>("tabs.create", {
        url: fixtures.url("/simple?wire=1"),
        active: false,
      })
      const wireTabId = created.tabId
      assert(Number.isInteger(wireTabId) && wireTabId > 1, `Expected wireTabId > 1, got ${wireTabId}`)

      // P1: Probe EVERY native Firefox tabId below wireTabId (guaranteed to include live /personal tab).
      // Removing requireGrant in the extension would immediately allow attach/frames/screenshot/eval/windows here.
      const probeNativeIds = Array.from({ length: wireTabId - 1 }, (_, i) => i + 1)
      for (const nativeId of probeNativeIds) {
        await wireAudit.rpcExpectRefused("tabs.attach", { tabId: nativeId, leaseId: "probe" })
        await wireAudit.rpcExpectRefused("tabs.frames", { tabId: nativeId })
        await wireAudit.rpcExpectRefused("tabs.screenshot", { tabId: nativeId, format: "png" })
        await wireAudit.rpcExpectRefused("frame.evalMain", {
          tabId: nativeId,
          frameId: 0,
          code: "document.body.innerText",
          expectedDocToken: "probe",
        })
      }
      const unlentWindows = await wireAudit.rpc<Record<string, string>>("tabs.windows", { tabIds: probeNativeIds })
      assert(
        Object.keys(unlentWindows).length === 0,
        `Unlent native tabs leaked via tabs.windows: ${JSON.stringify(unlentWindows)}`,
      )
      const authWindows = await wireAudit.rpc<Record<string, string>>("tabs.windows", { tabIds: [wireTabId] })
      assert(typeof authWindows[String(wireTabId)] === "string", `Authorized wireTabId missing from tabs.windows: ${JSON.stringify(authWindows)}`)

      // P0: Direct browser-to-relay network capture wire check BEFORE browse-ffext/src/capture.rs filtering!
      await wireAudit.rpc("tabs.attach", { tabId: wireTabId, leaseId: "wire-audit" })
      const ping = await until(
        "wireTabId /simple?wire=1 ready",
        10_000,
        async () => {
          const frames = await wireAudit!.rpc<Array<{ frameId: number; url: string }>>("tabs.frames", { tabId: wireTabId })
          if (!frames.some((f) => f.frameId === 0 && f.url.includes("/simple?wire=1"))) return undefined
          const res = await wireAudit!.rpc<{ docToken?: string }>("frame.rpc", {
            tabId: wireTabId,
            frameId: 0,
            action: "ping",
            payload: {},
          })
          return res.docToken ? res.docToken : undefined
        },
      )

      // 7c. Wire negative check (bodies:false): Firefox MUST NOT emit postData, net.sendHeaders, body canary, or auth header.
      wireAudit.clearEvents()
      await wireAudit.rpc("tabs.captureNetwork", {
        tabId: wireTabId,
        enabled: true,
        leaseId: "wire-meta",
        bodies: false,
        maxBodyBytes: 65536,
      })
      const wirePost1 = await wireAudit.rpc<{ result?: { value?: unknown } }>("frame.evalMain", {
        tabId: wireTabId,
        frameId: 0,
        expectedDocToken: ping,
        awaitPromise: true,
        code: `fetch("/api/secret", { method: "POST", headers: { "content-type": "application/json", "authorization": "Bearer ${WIRE_AUTH_CANARY}" }, body: JSON.stringify({ payload: "${SECRET_BODY_CANARY}" }) }).then(r => r.status)`,
      })
      assert(wirePost1.result?.value === 200, `wire POST (bodies:false) failed: ${JSON.stringify(wirePost1)}`)
      await until("raw wire net.finished for bodies:false", 5_000, async () =>
        wireAudit!.events.some((e) => e.event === "net.finished" && e.params.tabId === wireTabId) ? true : undefined,
      )
      const metaReq = wireAudit.events.find(
        (e) =>
          e.event === "net.request" &&
          e.params.tabId === wireTabId &&
          e.params.method === "POST" &&
          String(e.params.url ?? "").includes("/api/secret"),
      )
      assert(metaReq, `Missing raw wire net.request for POST /api/secret (bodies:false)`)
      assert(!("postData" in metaReq.params), `Extension leaked postData on raw wire when bodies:false: ${metaReq.raw}`)
      assert(
        wireAudit.events.every((e) => e.event !== "net.sendHeaders"),
        `Extension emitted net.sendHeaders when bodies:false`,
      )
      assert(
        wireAudit.events.every((e) => !e.raw.includes(SECRET_BODY_CANARY) && !e.raw.includes(WIRE_AUTH_CANARY)),
        `Extension leaked body/auth canary on raw wire when bodies:false`,
      )
      await wireAudit.rpc("tabs.captureNetwork", { tabId: wireTabId, enabled: false, leaseId: "wire-meta" })

      // 7d. Wire positive control (bodies:true): Firefox MUST emit postData containing POSITIVE_BODY_CANARY.
      wireAudit.clearEvents()
      await wireAudit.rpc("tabs.captureNetwork", {
        tabId: wireTabId,
        enabled: true,
        leaseId: "wire-bodies",
        bodies: true,
        maxBodyBytes: 65536,
      })
      const wirePost2 = await wireAudit.rpc<{ result?: { value?: unknown } }>("frame.evalMain", {
        tabId: wireTabId,
        frameId: 0,
        expectedDocToken: ping,
        awaitPromise: true,
        code: `fetch("/api/secret", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ payload: "${POSITIVE_BODY_CANARY}" }) }).then(r => r.status)`,
      })
      assert(wirePost2.result?.value === 200, `wire POST (bodies:true) failed: ${JSON.stringify(wirePost2)}`)
      await until("raw wire net.finished for bodies:true", 5_000, async () =>
        wireAudit!.events.some((e) => e.event === "net.finished" && e.params.tabId === wireTabId) ? true : undefined,
      )
      const bodyReq = wireAudit.events.find(
        (e) =>
          e.event === "net.request" &&
          e.params.tabId === wireTabId &&
          e.params.method === "POST" &&
          String(e.params.url ?? "").includes("/api/secret"),
      )
      assert(bodyReq, `Missing raw wire net.request for POST /api/secret (bodies:true)`)
      assert(
        typeof bodyReq.params.postData === "string" && bodyReq.params.postData.includes(POSITIVE_BODY_CANARY),
        `bodies:true raw wire positive control missing postData canary: ${bodyReq.raw}`,
      )
      await wireAudit.rpc("tabs.captureNetwork", { tabId: wireTabId, enabled: false, leaseId: "wire-bodies" })
      await wireAudit.rpc("tabs.close", { tabId: wireTabId })
      await wireAudit.close()
      wireAudit = null

      return `native IDs [${probeNativeIds.join(",")}] refused by extension; raw wire bodies:false clean & bodies:true verified`
    })

    // Test 8: Relay Restart Reconnect (persisted HMAC token, zero re-pairing)
    await runTest("8. Relay restart auto-reconnect with persisted HMAC token", async () => {
      await harness.startRelay()
      const ff = await harness.waitForFirefoxWebExt(25_000)
      const nav3 = await harness.call("navigate", { url: fixtures.url("/simple?after=restart") })
      const nav3Data = parseJson<{ tab: number }>(nav3, "navigate after restart")
      const titleRes = await harness.call("eval", { tab: nav3Data.tab, world: "main", expression: "document.title" })
      const titleVal = parseJson<unknown>(titleRes, "eval after restart")
      assert(titleVal === "simple", `Expected title 'simple' after reconnect, got ${JSON.stringify(titleVal)}`)
      return `reconnected id=${ff.id}, drove tab=${nav3Data.tab}`
    })

    console.log("\nALL 8 FIREFOX WEBEXTENSION HEADLESS E2E CHECKS PASSED")
  } finally {
    if (wireAudit) await wireAudit.close().catch(() => undefined)
    await harness.teardown()
    await fixtures.close().catch(() => undefined)
  }
}

await main()
