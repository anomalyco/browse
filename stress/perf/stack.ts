// An isolated browse stack for the perf harness: the relay on a random port with its own OPENCODE_BROWSER_HOME (update
// checks, autostart and Firefox discovery off), and Chrome for Testing (--headless=new) on a throwaway profile with the
// unpacked extension. Nothing touches the user's relay, browser or profile; stop() kills the process groups it started.
import { spawn, spawnSync, type ChildProcess } from "node:child_process"
import fs from "node:fs"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { BrowserCdp } from "../lib/cdp.ts"
import { startFixtures, type Fixtures } from "./fixtures.ts"

export const now = () => performance.now()
export const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))
export type ToolResponse = { ms: number; ok: boolean; timeout?: boolean; data: any; text: string }

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer()
    server.once("error", reject)
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address() as net.AddressInfo
      server.close(() => resolve(port))
    })
  })
}

/** Chrome for Testing: $BROWSE_PERF_CHROME, else the newest Playwright-cached Chromium (which is CfT). */
export function findChrome(): string {
  if (process.env.BROWSE_PERF_CHROME) return process.env.BROWSE_PERF_CHROME
  const tails = ["chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing", "chrome-linux64/chrome"]
  for (const cache of [path.join(os.homedir(), "Library/Caches/ms-playwright"), path.join(os.homedir(), ".cache/ms-playwright")]) {
    if (!fs.existsSync(cache)) continue
    const dirs = fs.readdirSync(cache).filter((d) => /^chromium-\d+$/.test(d)).sort((a, b) => Number(b.slice(9)) - Number(a.slice(9)))
    for (const dir of dirs) for (const tail of tails) if (fs.existsSync(path.join(cache, dir, tail))) return path.join(cache, dir, tail)
  }
  throw new Error("no Chrome for Testing found: set BROWSE_PERF_CHROME")
}

export class Stack {
  readonly runDir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-perf-"))
  readonly home = path.join(this.runDir, "home")
  fixtures!: Fixtures
  port = 0
  relayPid = 0
  chromeVersion = ""
  private static active = new Set<Stack>()
  static stopAll = () => Promise.all([...Stack.active].map((s) => s.stop()))
  private stopping?: Promise<void>
  private token = ""
  private children: ChildProcess[] = []
  private failedChildren = new WeakSet<ChildProcess>()
  private booting = true
  private bootError?: Error
  private rejectBoot!: (error: Error) => void
  private bootFailure = new Promise<never>((_, reject) => { this.rejectBoot = reject })
  bin = ""
  ext = ""
  chrome = ""

  constructor() { this.bootFailure.catch(() => {}) }

  static async start(bin: string, ext: string, chrome: string): Promise<Stack> {
    const stack = Object.assign(new Stack(), { bin, ext, chrome })
    Stack.active.add(stack)
    try { await stack.boot() } catch (error) { await stack.stop(); throw error }
    return stack
  }

  url(p: string) { return this.fixtures.url(p) }

  private failBoot(error: Error) {
    if (!this.bootError) { this.bootError = error; this.rejectBoot(error) }
  }

  private async until<T>(what: string, ms: number, probe: () => Promise<T | undefined>): Promise<T> {
    const deadline = now() + ms
    while (now() < deadline) {
      if (this.bootError) throw this.bootError
      const value = await Promise.race([probe().catch(() => undefined), this.bootFailure])
      if (value !== undefined) return value
      await Promise.race([sleep(50), this.bootFailure])
    }
    if (this.bootError) throw this.bootError
    throw new Error(`timed out waiting for ${what}`)
  }

  private spawnLogged(cmd: string, args: string[], log: string, env?: NodeJS.ProcessEnv) {
    if (this.stopping) throw new Error("stack stopped")
    const fd = fs.openSync(path.join(this.runDir, log), "a")
    let child: ChildProcess
    try { child = spawn(cmd, args, { env, stdio: ["ignore", fd, fd], detached: true }) } finally { fs.closeSync(fd) }
    child.once("error", (error) => {
      this.failedChildren.add(child)
      this.failBoot(new Error(`failed to spawn ${cmd}: ${error.message}`, { cause: error }))
    })
    child.once("exit", (code, signal) => {
      if (this.booting && !this.stopping) this.failBoot(new Error(`${path.basename(cmd)} exited during boot (code=${code}, signal=${signal})`))
    })
    this.children.push(child)
    return child
  }

  private async boot() {
    if (!fs.existsSync(this.bin)) throw new Error(`browse binary not found: ${this.bin}`)
    if (!fs.existsSync(path.join(this.ext, "manifest.json"))) throw new Error(`extension build not found: ${this.ext} (run bun run build)`)
    const profile = path.join(this.runDir, "profile")
    fs.mkdirSync(this.home, { recursive: true })
    fs.mkdirSync(path.join(profile, "Default"), { recursive: true })
    fs.writeFileSync(path.join(profile, "Default", "Preferences"), JSON.stringify({ extensions: { ui: { developer_mode: true } } }))
    this.fixtures = await startFixtures()
    this.port = await freePort()
    const env: NodeJS.ProcessEnv = { ...process.env, OPENCODE_BROWSER_PORT: String(this.port), OPENCODE_BROWSER_HOME: this.home, OPENCODE_BROWSER_UPDATE_CHECK: "0", OPENCODE_BROWSER_AUTO_UPDATE: "off", OPENCODE_BROWSER_FIREFOX_DISCOVERY: "0", OPENCODE_BROWSER_AUTOSTART: "0" }
    // A caller's override would make the loops measure something else.
    delete env.OPENCODE_BROWSER_HUMAN_INPUT
    delete env.OPENCODE_BROWSER_AGENT_WINDOW
    this.relayPid = this.spawnLogged(this.bin, ["serve"], "relay.log", env).pid ?? 0
    await this.until("relay", 15_000, async () => ((await fetch(`http://127.0.0.1:${this.port}/version`)).ok ? true : undefined))
    this.token = fs.readFileSync(path.join(this.home, "relay-token"), "utf8").trim()
    const pair = spawnSync(this.bin, ["pair", "--wait-seconds", "1"], { env, encoding: "utf8" })
    const code = `${pair.stdout}${pair.stderr}`.match(/([0-9A-Z]{4}-[0-9A-Z]{4})/)?.[1]
    if (!code) throw new Error(`browse pair printed no code: ${pair.stdout}${pair.stderr}`)
    // An explicit debugging port: with port 0 Chrome reports navigator.webdriver = true, which no user has.
    const debugPort = await freePort()
    this.spawnLogged(this.chrome, [
      "--headless=new", `--user-data-dir=${profile}`, `--load-extension=${this.ext}`, `--disable-extensions-except=${this.ext}`,
      `--remote-debugging-port=${debugPort}`, "--remote-debugging-address=127.0.0.1", "--no-first-run", "--no-default-browser-check",
      "--password-store=basic", "--use-mock-keychain", "--disable-background-networking", "--disable-component-update", "--window-size=1280,900",
      "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost, EXCLUDE 127.0.0.1",
      ...(process.env.BROWSE_PERF_NO_SANDBOX === "1" ? ["--no-sandbox"] : []), "about:blank",
    ], "chrome.log")
    const cdp = await this.until("Chrome debugging port", 30_000, () => BrowserCdp.connect(2_000, debugPort))
    try {
      this.chromeVersion = (await cdp.send("Browser.getVersion")).product
      const settings = JSON.stringify({ agentRelayAddress: `127.0.0.1:${this.port}`, agentRelayPairingCode: code, browserName: "perf" })
      await this.until("extension service worker", 30_000, () => cdp.evalInExtension(`chrome.storage.local.set(${settings}).then(() => 1)`))
    } finally { cdp.close() }
    const status = () => fetch(`http://127.0.0.1:${this.port}/extension/status`, { headers: { authorization: `Bearer ${this.token}` } })
    await this.until("extension connection", 30_000, async () => ((await (await status()).json()) as { connected?: boolean }).connected || undefined)
    this.booting = false
  }

  /** One tool call; never throws, so the concurrency scenario can count errors and timeouts. */
  async call(name: string, args: Record<string, unknown> = {}, session = "perf", timeoutMs = 60_000): Promise<ToolResponse> {
    const t0 = now()
    try {
      const response = await fetch(`http://127.0.0.1:${this.port}/tools/call`, {
        method: "POST",
        headers: { authorization: `Bearer ${this.token}`, "content-type": "application/json", "x-browse-client": "perf" },
        body: JSON.stringify({ name, arguments: args, session }),
        signal: AbortSignal.timeout(timeoutMs),
      })
      const raw = await response.text()
      let data: any = raw
      try { data = JSON.parse(raw) } catch {}
      const content = data?.content
      const text = Array.isArray(content) ? content.filter((x: any) => x.type === "text").map((x: any) => x.text).join("\n") : String(raw).slice(0, 2000)
      return { ms: now() - t0, ok: response.status === 200 && !data?.isError, data, text }
    } catch (error) {
      const timeout = (error as Error).name === "TimeoutError"
      return { ms: now() - t0, ok: false, timeout, data: null, text: String(error) }
    }
  }

  async setHumanInput(on: boolean) {
    const res = await this.call("settings", { set: { humanInput: on ? "on" : "off" } })
    if (!res.ok) throw new Error(`settings humanInput: ${res.text.slice(0, 300)}`)
  }

  /** Accumulated relay CPU time in ms (ps cputime). */
  relayCpuMs(): number {
    const time = spawnSync("ps", ["-o", "time=", "-p", String(this.relayPid)], { encoding: "utf8" }).stdout.trim()
    return Math.round(time.split(":").map(Number).reduce((acc, part) => acc * 60 + (part || 0), 0) * 1000)
  }

  stop() { return (this.stopping ??= (async () => {
    this.booting = false
    const killable = () => this.children.filter((c) => !this.failedChildren.has(c) && typeof c.pid === "number")
    const alive = () => killable().filter((c) => c.exitCode === null && c.signalCode === null)
    for (const child of alive()) try { process.kill(-child.pid!, "SIGTERM") } catch {}
    const deadline = now() + 5_000
    while (now() < deadline && alive().length) await sleep(50)
    for (const child of killable()) try { process.kill(-child.pid!, "SIGKILL") } catch {}
    await this.fixtures?.close().catch(() => undefined)
    if (!process.env.BROWSE_PERF_KEEP_RUN) fs.rmSync(this.runDir, { recursive: true, force: true })
    Stack.active.delete(this)
  })()) }
}