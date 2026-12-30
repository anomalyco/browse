// Stealth benchmark for browse on a real browser (Chrome-family extension and/or Firefox WebDriver BiDi).
// Drives the Rust `browse` binary through its MCP server (tabs + execute with human input on):
//
// 1. Local probe (probe.html v2 + snapshot.js, served on 127.0.0.1): records CDP/BiDi/extension/input-kinematics
//    tells and computes a deterministic 0-100 scorecard (score.ts) with pass/warn/fail checks and exit codes.
// 2. Public detector sites (sites.ts, skipped under --probe-only): screenshot + best-effort verdict each.
//
//   node stress/stealth/run.ts --probe-only [--browser Chrome | --browsers chrome,firefox | --browsers all]
//                              [--min-score 85] [--strict] [--baseline path/scorecard.json] [--update-baseline path]
//                              [--with-decoy] [--keep-visible] [--keep-tab] [--json] [--out dir]
//   node stress/stealth/run.ts [--sites-only] [--sites sannysoft,rebrowser,brotector] [--sites-file sites.json]
//                              [--wait-ms 8000] [--list-sites]
//
// Binary resolution: $BROWSE_STRESS_BINARY -> ~/.local/bin/browse -> rust/target/release/browse -> rust/target/debug/browse.
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { parseArgs } from "node:util"
import { binaryPath as installedBinary, resultsRoot } from "../lib/env.ts"
import { McpClient, type ToolResult } from "../lib/mcp.ts"
import { mdEscape, oneLine } from "../lib/results.ts"
import {
  classifyDecoyError,
  detectBrowserKind,
  evaluateDecoyReport,
  formatScorecardMarkdown,
  scoreProbe,
  type DecoyIframeCheck,
  type Scorecard,
} from "./score.ts"
import { defaultSites, genericExtract, type DetectorSite } from "./sites.ts"

type ConnectedBrowser = {
  readonly id: string
  readonly name: string
  readonly driver: string
  readonly protocol: string
  readonly connected: boolean
  readonly default?: boolean
}

const { values: args } = parseArgs({
  options: {
    "probe-only": { type: "boolean", default: false },
    "with-decoy": { type: "boolean", default: false },
    "sites-only": { type: "boolean", default: false },
    sites: { type: "string" },
    "sites-file": { type: "string" },
    "list-sites": { type: "boolean", default: false },
    browser: { type: "string" },
    browsers: { type: "string" },
    out: { type: "string" },
    "wait-ms": { type: "string" },
    "timeout-ms": { type: "string" },
    "min-score": { type: "string" },
    strict: { type: "boolean", default: false },
    baseline: { type: "string" },
    "update-baseline": { type: "string" },
    json: { type: "boolean", default: false },
    "keep-visible": { type: "boolean", default: false },
    "keep-tab": { type: "boolean", default: false },
    "keep-session": { type: "boolean", default: false },
    group: { type: "string" },
  },
})

if (args["list-sites"]) {
  for (const site of defaultSites) console.log(`${site.id}\t${site.url}`)
  process.exit(0)
}

const here = import.meta.dirname
const repo = process.env.BROWSE_REPO ?? path.resolve(here, "../..")
const keepTab = args["keep-tab"] || args["keep-session"]
const minScore = args["min-score"] !== undefined ? Number(args["min-score"]) : 85
const extraWaitMs = args["wait-ms"] ? Number(args["wait-ms"]) : undefined
const baseTimeoutMs = args["timeout-ms"] ? Number(args["timeout-ms"]) : 90_000

function resolveBrowseBinary(): string {
  const candidates = [
    process.env.BROWSE_STRESS_BINARY,
    installedBinary,
    path.join(repo, "rust/target/release/browse"),
    path.join(repo, "rust/target/debug/browse"),
  ].filter((p): p is string => Boolean(p))
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate
  }
  throw new Error(`No Rust browse binary found (checked: ${candidates.join(", ")}). Build with \`cargo build -p browse\` or set BROWSE_STRESS_BINARY.`)
}

function chooseSites(): readonly DetectorSite[] {
  if (args["sites-file"]) {
    const custom = JSON.parse(fs.readFileSync(args["sites-file"], "utf8")) as Array<Partial<DetectorSite> & { id: string; url: string }>
    return custom.map((site) => ({
      ...site,
      extract: site.extract ?? defaultSites.find((known) => known.id === site.id)?.extract ?? genericExtract,
    }))
  }
  if (!args.sites) return defaultSites
  const wanted = args.sites.split(",").map((id) => id.trim()).filter(Boolean)
  const unknown = wanted.filter((id) => !defaultSites.some((site) => site.id === id))
  if (unknown.length) throw new Error(`Unknown sites: ${unknown.join(", ")} (known: ${defaultSites.map((site) => site.id).join(", ")})`)
  return defaultSites.filter((site) => wanted.includes(site.id))
}

function parseExecuteText(text: string): { readonly valueText: string; readonly warnings: string[]; readonly challenge: string | null } {
  const sections = text.split("\n\n")
  let start = 0
  if (sections[0]?.startsWith("tab: ")) start = 1
  const valueParts: string[] = []
  const warnings: string[] = []
  let challenge: string | null = null
  for (let i = start; i < sections.length; i++) {
    const section = sections[i] ?? ""
    if (section.startsWith("Warnings:\n")) {
      for (const line of section.split("\n").slice(1)) warnings.push(line.replace(/^- /, ""))
    } else if (section.startsWith("Console:\n")) {
      // ignore console tail in structured parsing
    } else if (section.startsWith("Page: ") || section.startsWith("Challenge: ")) {
      for (const line of section.split("\n")) {
        if (line.startsWith("Challenge: ")) challenge = line.slice("Challenge: ".length)
      }
    } else {
      valueParts.push(section)
    }
  }
  return { valueText: valueParts.join("\n\n").trim(), warnings, challenge }
}

function extractFilePath(valueText: string): string {
  const trimmed = valueText.trim()
  if ((trimmed.startsWith('"') && trimmed.endsWith('"')) || (trimmed.startsWith("'") && trimmed.endsWith("'"))) {
    try { return String(JSON.parse(trimmed)) } catch { return trimmed.slice(1, -1) }
  }
  return trimmed
}

function slug(value: string): string {
  return value.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "browser"
}

// ---- local probe server -------------------------------------------------------------------------------

const pixel = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=", "base64")
const serviceWorker = `importScripts("/snapshot.js")
self.addEventListener("install", () => self.skipWaiting())
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()))
self.addEventListener("message", (event) => {
  self.__probeSnapshot().then((value) => event.ports[0].postMessage(value), (error) => event.ports[0].postMessage({ error: String(error) }))
})`

type RecordedHeaders = {
  document: Record<string, string> | null
  navNext: Record<string, string> | null
  uaOverride: Record<string, string> | null
}

function normalizeHeaders(raw: http.IncomingHttpHeaders): Record<string, string> {
  const out: Record<string, string> = {}
  for (const [k, v] of Object.entries(raw)) {
    if (v === undefined) continue
    out[k.toLowerCase()] = Array.isArray(v) ? v.join(", ") : v
  }
  return out
}

async function startProbeServer(): Promise<{
  readonly url: string
  readonly navNextUrl: string
  readonly getHeaders: () => RecordedHeaders
  readonly resetHeaders: () => void
  readonly close: () => Promise<void>
}> {
  const recorded: RecordedHeaders = { document: null, navNext: null, uaOverride: null }
  const server = http.createServer((request, response) => {
    const parsed = new URL(request.url ?? "/", "http://127.0.0.1")
    const pathname = parsed.pathname
    const send = (type: string, body: string | Buffer) => {
      response.writeHead(200, { "content-type": type, "cache-control": "no-store" })
      response.end(body)
    }
    if (pathname === "/" || pathname === "/probe.html") {
      const hdrs = normalizeHeaders(request.headers)
      if (parsed.searchParams.get("ua_override") === "1") recorded.uaOverride = hdrs
      else if (parsed.searchParams.get("decoy") !== "1") recorded.document = hdrs
      return send("text/html; charset=utf-8", fs.readFileSync(path.join(here, "probe.html")))
    }
    if (pathname === "/nav-next") {
      recorded.navNext = normalizeHeaders(request.headers)
      return send("text/html; charset=utf-8", "<!doctype html><title>nav-next</title><p id=\"nav-ok\">ok</p>")
    }
    if (pathname === "/headers.json") return send("application/json", JSON.stringify(recorded))
    if (pathname === "/snapshot.js") return send("text/javascript", fs.readFileSync(path.join(here, "snapshot.js")))
    if (pathname === "/probe-sw.js") return send("text/javascript", serviceWorker)
    if (pathname === "/probe-pixel.png") return send("image/png", pixel)
    response.writeHead(404)
    response.end()
  })
  await new Promise<void>((resolve, reject) => { server.once("error", reject); server.listen(0, "127.0.0.1", resolve) })
  const { port } = server.address() as net.AddressInfo
  return {
    url: `http://127.0.0.1:${port}/probe.html`,
    navNextUrl: `http://127.0.0.1:${port}/nav-next`,
    getHeaders: () => ({ ...recorded }),
    resetHeaders: () => {
      recorded.document = null
      recorded.navNext = null
      recorded.uaOverride = null
    },
    close: () => new Promise((resolve) => server.close(() => resolve())),
  }
}

function selectBrowsers(connected: readonly ConnectedBrowser[]): readonly ConnectedBrowser[] {
  const active = connected.filter((b) => b.connected)
  if (active.length === 0) throw new Error("No connected browser found in `browse status`. Pair Chrome or run `browse firefox` first.")
  const matchOne = (query: string) => {
    const q = query.toLowerCase()
    const found = active.find((b) => b.id.toLowerCase() === q || b.name.toLowerCase() === q || b.id.toLowerCase().includes(q) || b.name.toLowerCase().includes(q))
    if (!found) throw new Error(`Browser ${JSON.stringify(query)} is not connected (connected: ${active.map((b) => `${b.name} (${b.id})`).join(", ")})`)
    return found
  }
  if (args.browsers) {
    if (args.browsers.trim().toLowerCase() === "all") return active
    const chosen: ConnectedBrowser[] = []
    for (const token of args.browsers.split(",").map((t) => t.trim()).filter(Boolean)) {
      const b = matchOne(token)
      if (!chosen.some((x) => x.id === b.id)) chosen.push(b)
    }
    return chosen
  }
  if (args.browser) return [matchOne(args.browser)]
  return [active.find((b) => b.default) ?? active[0]!]
}

function copyArtifact(from: unknown, targetDir: string, name: string): string | undefined {
  if (typeof from !== "string" || !fs.existsSync(from)) return undefined
  const target = path.join(targetDir, name)
  fs.copyFileSync(from, target)
  return target
}

async function main(): Promise<number> {
  const binary = resolveBrowseBinary()
  const stamp = new Date().toISOString().replace(/[:.]/g, "-")
  const out = path.resolve(args.out ?? path.join(resultsRoot, `${stamp}-stealth`))
  fs.mkdirSync(out, { recursive: true })
  const group = args.group ?? `stealth-${Date.now().toString(36)}`
  const baseline = args.baseline ? (JSON.parse(fs.readFileSync(args.baseline, "utf8")) as Scorecard) : undefined

  const client = new McpClient([binary, "mcp"], {
    OPENCODE_BROWSER_TOOLS: "execute",
    OPENCODE_BROWSER_HUMAN_INPUT: "on",
  })

  async function execInTab(tab: number, code: string, timeoutMs = baseTimeoutMs): Promise<{ readonly text: string; readonly parsed: ReturnType<typeof parseExecuteText>; readonly result: ToolResult }> {
    const result = await client.call("execute", { tab, code, timeoutMs }, timeoutMs + 30_000)
    if (result.isError) throw new Error(`execute failed: ${result.text}`)
    return { text: result.text, parsed: parseExecuteText(result.text), result }
  }

  async function execJson<T = any>(tab: number, fileName: string, codeReturningPayload: string, timeoutMs = baseTimeoutMs): Promise<{ readonly data: T; readonly parsed: ReturnType<typeof parseExecuteText> }> {
    const wrapped = `const __payload = await (async () => {\n${codeReturningPayload}\n})();\nreturn await files.write(${JSON.stringify(fileName)}, JSON.stringify(__payload));`
    const { parsed } = await execInTab(tab, wrapped, timeoutMs)
    const filePath = extractFilePath(parsed.valueText)
    if (!fs.existsSync(filePath)) throw new Error(`execute did not write ${fileName} (got: ${parsed.valueText.slice(0, 200)})`)
    return { data: JSON.parse(fs.readFileSync(filePath, "utf8")) as T, parsed }
  }

  const perBrowserResults: Record<string, any> = {}
  const results: Record<string, unknown> = {
    startedAt: new Date().toISOString(),
    binary,
    group,
    host: os.hostname(),
    platform: `${os.platform()} ${os.release()}`,
    browsers: perBrowserResults,
  }

  let anyInfraFailure = false
  let anyScoreFailure = false

  try {
    await client.initialize()
    const listed = await client.request("tools/list", {}, 30_000)
    const toolNames = new Set<string>((listed?.tools ?? []).map((t: any) => String(t.name)))
    for (const needed of ["execute", "tabs", "status"]) {
      if (!toolNames.has(needed)) {
        throw new Error(`Required MCP tool \`${needed}\` is missing (available: ${Array.from(toolNames).join(", ")}). Ensure relay isn't pinned to OPENCODE_BROWSER_TOOLS=plain.`)
      }
    }

    const status = await client.call("status", {}, 60_000)
    results.status = status.data ?? status.text.slice(0, 2000)
    const connected = (status.data?.extension?.browsers ?? []) as ConnectedBrowser[]
    const targets = selectBrowsers(connected)

    const probeServer = args["sites-only"] ? null : await startProbeServer()
    try {
      for (const browser of targets) {
        const key = slug(browser.id)
        const browserOut = path.join(out, key)
        fs.mkdirSync(browserOut, { recursive: true })
        console.error(`stealth: browser=${browser.name} (${browser.id}, ${browser.protocol})`)

        const opened = await client.call("tabs", {
          action: "new",
          url: "about:blank",
          browser: browser.id,
          group,
          keepOpen: true,
          ...(args["keep-visible"] ? { keepVisible: true } : {}),
        }, 60_000)
        if (opened.isError) throw new Error(`tabs new failed for ${browser.id}: ${opened.text}`)
        const tab = Number(opened.data?.tab)
        if (!Number.isFinite(tab)) throw new Error(`tabs new returned no numeric tab id: ${opened.text}`)

        const entry: Record<string, unknown> = { browser, tab }
        perBrowserResults[key] = entry

        try {
          if (probeServer) {
            probeServer.resetHeaders()
            await execInTab(tab, `await page.goto(${JSON.stringify(probeServer.url)}, { waitUntil: "load" }); await page.locator('#ready[data-ready="1"]').waitFor()`)
            const isFirefoxWebExt = browser.protocol === "firefox-webext"
            // Isolated-world evaluate BEFORE any user input to test userActivation leak.
            // Firefox WebExtension intentionally refuses arbitrary isolated-world eval for security.
            if (!isFirefoxWebExt) {
              await execInTab(tab, `return await page.evaluate(() => 1 + 1)`)
            }
            // Realistic interaction across mouse, typing, fill, select, drag, and wheel.
            // On firefox-webext, avoid locator.boundingBox() (delegates to isolated eval); page.hover()
            // resolves targets via packaged helpers and drives the same human-like mouse movement.
            const sweepPads = isFirefoxWebExt
              ? `for (const selector of ['#pad-a', '#pad-c', '#pad-b', '#target']) {
                await page.hover(selector)
                await page.waitForTimeout(150)
              }`
              : `const box = async (selector) => (await page.locator(selector).boundingBox())
              for (const selector of ['#pad-a', '#pad-c', '#pad-b', '#target']) {
                const b = await box(selector)
                await page.mouse.move(b.x + b.width / 2, b.y + b.height / 2)
                await page.waitForTimeout(150)
              }`
            await execInTab(tab, `
              ${sweepPads}
              await page.hover('#pad-a')
              await page.click('#target')
              await page.click('#text')
              await page.keyboard.type('The quick brown fox jumps over the lazy dog')
              await page.fill('#email', 'stealth-check@example.com')
              await page.selectOption('#sel', 'b')
              await page.dragAndDrop('#drag-src', '#drag-dst').catch(() => {})
              await page.mouse.wheel(0, 200)
              await page.waitForTimeout(300)
              await page.mouse.wheel(0, -200)
              return true`)
            // Explicit main-world evaluate (3-arg signature: fn, arg, isolated=false).
            const mainWorld = await execJson(tab, `stealth-mainworld-${key}.json`, `
              return await page.evaluate(() => window.__stealthProbeStack ? window.__stealthProbeStack() : null, undefined, false)
            `).then((r) => r.data, (error) => ({ error: oneLine(error) }))

            const readReport = isFirefoxWebExt
              ? `await page.evaluate(() => document.getElementById('report')?.textContent ?? '', undefined, false)`
              : `await page.locator('#report').textContent()`
            const finished = await execJson<{ report: any; screenshot: string }>(tab, `stealth-probe-${key}.json`, `
              await page.click('#finish')
              await page.locator('#report[data-done="1"]').waitFor({ timeout: 20000 })
              const shot = files.path(${JSON.stringify(`stealth-probe-${key}.png`)})
              await page.screenshot({ path: shot, fullPage: true })
              return { report: JSON.parse(${readReport}), screenshot: shot }
            `)

            const kind = detectBrowserKind(finished.data.report, `${browser.name} ${browser.id} ${browser.protocol}`)
            let uaOverride: Record<string, unknown> | null = null
            if (kind === "chromium") {
              const requestedUa = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.7103.48 Safari/537.36"
              const uaRes = await execJson<Record<string, unknown>>(tab, `stealth-ua-${key}.json`, `
                const requestedUa = ${JSON.stringify(requestedUa)}
                let payload = null
                try {
                  await browse.emulate({ userAgent: requestedUa })
                  await page.goto(${JSON.stringify(`${probeServer.url}?ua_override=1`)}, { waitUntil: "load" })
                  payload = await page.evaluate(async () => {
                    const readCh = (nav) => nav.userAgentData ? {
                      brands: nav.userAgentData.brands.map((b) => ({ brand: b.brand, version: b.version })),
                      platform: nav.userAgentData.platform,
                      mobile: nav.userAgentData.mobile,
                    } : null
                    const win = { userAgent: navigator.userAgent, platform: navigator.platform, userAgentData: readCh(navigator) }
                    const worker = await new Promise((resolve) => {
                      try {
                        const blob = new Blob([\`
                          const ch = navigator.userAgentData ? {
                            brands: navigator.userAgentData.brands.map((b) => ({ brand: b.brand, version: b.version })),
                            platform: navigator.userAgentData.platform,
                            mobile: navigator.userAgentData.mobile,
                          } : null;
                          postMessage({ userAgent: navigator.userAgent, platform: navigator.platform, userAgentData: ch });
                        \`], { type: "text/javascript" })
                        const w = new Worker(URL.createObjectURL(blob))
                        const timer = setTimeout(() => { w.terminate(); resolve({ error: "timeout" }) }, 3000)
                        w.onmessage = (e) => { clearTimeout(timer); w.terminate(); resolve(e.data) }
                        w.onerror = (e) => { clearTimeout(timer); w.terminate(); resolve({ error: String(e.message || e) }) }
                      } catch (e) { resolve({ error: String(e) }) }
                    })
                    return { window: win, worker }
                  })
                } finally {
                  await browse.emulate({ userAgent: "reset" }).catch(() => {})
                }
                return { requestedUa, ...(payload || {}) }
              `).then((r) => r.data, (error) => ({ error: oneLine(error) }))
              uaOverride = { ...uaRes, headers: probeServer.getHeaders().uaOverride }
            }

            let decoyIframeCheck: DecoyIframeCheck | null = null
            if (args["with-decoy"]) {
              let decoyTab: number | null = null
              try {
                const decoyOpened = await client.call("tabs", {
                  action: "new",
                  url: "about:blank",
                  browser: browser.id,
                  group,
                  ...(args["keep-visible"] ? { keepVisible: true } : {}),
                }, 60_000)
                if (decoyOpened.isError) throw new Error(`tabs new failed: ${decoyOpened.text}`)
                const openedId = Number(decoyOpened.data?.tab)
                if (!Number.isFinite(openedId)) throw new Error(`tabs new returned no numeric tab id: ${decoyOpened.text}`)
                decoyTab = openedId
              } catch (error) {
                decoyIframeCheck = { status: "error", error: oneLine(error) }
              }
              if (decoyTab !== null) {
                try {
                  const readDecoyPresent = isFirefoxWebExt
                    ? `await page.evaluate(() => Boolean(document.getElementById('decoy-ext-frame')), undefined, false)`
                    : `await page.evaluate(() => Boolean(document.getElementById('decoy-ext-frame')))`
                  const decoyRes = await execJson<{
                    error?: unknown
                    decoyIframeIncluded?: unknown
                    evictedDecoys?: unknown
                    present?: unknown
                  }>(
                    decoyTab,
                    `stealth-decoy-${key}.json`,
                    `
                      await page.goto(${JSON.stringify(`${probeServer.url}?decoy=1`)}, { waitUntil: "load" })
                      await page.locator('#ready[data-ready="1"]').waitFor({ timeout: 10000 })
                      await page.click('#finish')
                      await page.locator('#report[data-done="1"]').waitFor({ timeout: 20000 })
                      const parsed = JSON.parse(${readReport})
                      const present = ${readDecoyPresent}
                      return {
                        error: parsed?.error,
                        decoyIframeIncluded: parsed?.artifacts?.decoyIframeIncluded,
                        evictedDecoys: parsed?.artifacts?.evictedDecoys,
                        present,
                      }
                    `,
                    Math.min(baseTimeoutMs, 45_000),
                  )
                  decoyIframeCheck = evaluateDecoyReport(decoyRes.data)
                } catch (error) {
                  decoyIframeCheck = { status: classifyDecoyError(error), error: oneLine(error) }
                } finally {
                  let closeError: string | undefined
                  try {
                    const closed = await client.call("tabs", { action: "close", tab: decoyTab }, 30_000)
                    if (closed.isError) closeError = oneLine(closed.text || `tabs close failed for tab ${decoyTab}`)
                  } catch (error) {
                    closeError = oneLine(error)
                  }
                  if (closeError !== undefined) {
                    console.error(`probe[${key}]: failed to close decoy tab ${decoyTab}: ${closeError}`)
                    decoyIframeCheck = decoyIframeCheck
                      ? { ...decoyIframeCheck, closeError }
                      : { status: "error", error: `decoy tab ${decoyTab} close failed: ${closeError}`, closeError }
                  }
                }
              }
            }

            const report = {
              ...finished.data.report,
              headers: probeServer.getHeaders(),
              ...(uaOverride ? { uaOverride } : {}),
              ...(decoyIframeCheck ? { decoyIframeCheck } : {}),
              mainWorldEvaluateStack: mainWorld,
              executeWarnings: finished.parsed.warnings,
            }
            fs.writeFileSync(path.join(browserOut, "probe.json"), `${JSON.stringify(report, null, 2)}\n`)
            copyArtifact(finished.data.screenshot, browserOut, "probe.png")
            const scorecard = scoreProbe(report, { browser: kind, strict: args.strict, baseline })
            fs.writeFileSync(path.join(browserOut, "scorecard.json"), `${JSON.stringify(scorecard, null, 2)}\n`)
            if (args["update-baseline"]) {
              fs.writeFileSync(path.resolve(args["update-baseline"]), `${JSON.stringify(scorecard, null, 2)}\n`)
            }
            entry.probe = report
            entry.scorecard = scorecard

            const regressed = Boolean(scorecard.baselineDiff && scorecard.baselineDiff.regressions.length > 0)
            if (scorecard.summary.fail > 0 || scorecard.score < minScore || regressed) {
              anyScoreFailure = true
            }
          }

          if (!args["probe-only"]) {
            const siteResults: Record<string, unknown>[] = []
            for (const site of chooseSites()) {
              console.error(`stealth[${key}]: ${site.id}`)
              const waitMs = extraWaitMs ?? site.waitMs ?? 6_000
              const started = Date.now()
              try {
                const { data, parsed } = await execJson<any>(tab, `stealth-site-${key}-${site.id}.json`, `
                  let navigationError = null
                  const response = await page.goto(${JSON.stringify(site.url)}, { waitUntil: "domcontentloaded", timeout: 30000 }).catch((error) => { navigationError = error.message; return null })
                  await page.waitForTimeout(${waitMs})
                  const verdict = await page.evaluate(async () => { ${site.extract} }${browser.protocol === "firefox-webext" ? ", undefined, false" : ""}).catch((error) => ({ extractError: error.message }))
                  const shot = files.path(${JSON.stringify(`stealth-${key}-${site.id}.png`)})
                  await page.screenshot({ path: shot, fullPage: false }).catch(() => {})
                  return { status: response ? response.status() : null, finalUrl: page.url(), title: await ${browser.protocol === "firefox-webext" ? "page.evaluate(() => document.title, undefined, false)" : "page.title()"}.catch(() => ""), navigationError, verdict, screenshot: shot }
                `, waitMs + 60_000)
                const screenshot = copyArtifact(data.screenshot, browserOut, `${site.id}.png`)
                siteResults.push({ id: site.id, url: site.url, ms: Date.now() - started, ...data, screenshot, challenge: parsed.challenge })
              } catch (error) {
                siteResults.push({ id: site.id, url: site.url, ms: Date.now() - started, error: oneLine(error) })
              }
            }
            entry.sites = siteResults
          }

          const perMd = [
            `# browse stealth run — ${browser.name} (${browser.id})`,
            "",
            `Protocol: \`${browser.protocol}\` · Driver: \`${browser.driver}\` · Platform: ${results.platform}`,
            "",
            ...(entry.scorecard ? [formatScorecardMarkdown("Local probe scorecard", entry.scorecard as Scorecard)] : []),
            ...(Array.isArray(entry.sites) ? [
              "## Detector sites",
              "",
              "| Site | Status | Verdict | Challenge | Screenshot |",
              "| --- | --- | --- | --- | --- |",
              ...(entry.sites as any[]).map((s) => `| ${s.id} | ${s.error ? `error: ${mdEscape(s.error)}` : s.status ?? s.navigationError ?? ""} | ${mdEscape(JSON.stringify(s.verdict ?? null).slice(0, 260))} | ${mdEscape(String(s.challenge ?? ""))} | ${s.screenshot ? path.basename(s.screenshot) : ""} |`),
              "",
            ] : []),
          ].join("\n")
          fs.writeFileSync(path.join(browserOut, "summary.md"), `${perMd}\n`)
        } finally {
          if (!keepTab) await client.call("tabs", { action: "close", tab }, 30_000).catch(() => undefined)
        }
      }
    } finally {
      if (probeServer) await probeServer.close()
    }
  } catch (error) {
    anyInfraFailure = true
    results.error = oneLine(error)
    console.error(`stealth: fatal: ${results.error}`)
  } finally {
    await client.close()
    results.finishedAt = new Date().toISOString()
    fs.writeFileSync(path.join(out, "results.json"), `${JSON.stringify(results, null, 2)}\n`)

    const rows = Object.entries(perBrowserResults).map(([key, entry]) => {
      const card = entry.scorecard as Scorecard | undefined
      return `| ${entry.browser.name} (\`${key}\`) | \`${entry.browser.protocol}\` | ${card ? `**${card.score}/100** (${card.grade})` : "n/a"} | ${card ? `${card.summary.pass}/${card.summary.warn}/${card.summary.fail}/${card.summary.skip}` : "n/a"} | ${card?.hardFailed.length ? card.hardFailed.join(", ") : "—"} |`
    })
    const topMd = [
      `# browse stealth benchmark ${results.startedAt}`,
      "",
      `Binary: \`${binary}\` · Platform: ${results.platform}`,
      "",
      ...(rows.length ? [
        "| Browser | Protocol | Score | Pass/Warn/Fail/Skip | Hard-Fail Oracles |",
        "| --- | --- | --- | --- | --- |",
        ...rows,
        "",
      ] : []),
      ...Object.entries(perBrowserResults).flatMap(([key, entry]) =>
        entry.scorecard ? [formatScorecardMarkdown(`${entry.browser.name} (\`${key}\`)`, entry.scorecard as Scorecard)] : []
      ),
    ].join("\n")
    fs.writeFileSync(path.join(out, "summary.md"), `${topMd}\n`)

    if (args.json) {
      const cards = Object.fromEntries(Object.entries(perBrowserResults).map(([k, v]) => [k, v.scorecard ?? null]))
      console.log(JSON.stringify({ out, scorecards: cards, error: results.error ?? null }, null, 2))
    } else {
      console.log(out)
    }
  }

  if (anyInfraFailure) return 2
  if (anyScoreFailure) return 1
  return 0
}

process.exit(await main())
