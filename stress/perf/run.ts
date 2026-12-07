// Browser performance benchmark for browse on an isolated stack (stack.ts) and a loopback fixture site (fixtures.ts).
// Sections: core (navigate → snapshot → fill → click → snapshot, simple and complex, humanInput off), first (first
// snapshot after navigate, plus a late-fetch content check), tabs (new-tab navigate), eval, and scale (N agents looping
// at once for N = 1, 4, 16, 32: loops/s, loop p50/p95/p99, relay CPU, errors and timeouts).
//
//   bun stress/perf/run.ts [--sections core,first,tabs,eval,scale] [--n 5] [--scale 1,4,16,32] [--scale-ms 6000]
//                          [--bin rust/target/release/browse] [--ext dist] [--chrome path] [--out dir]
//                          [--compare <base-bin> [--compare-ext <base-dist>] [--rounds 3]] [--strict]
//
// --compare alternates base and head stacks (ABBA) and judges the median per-round ratio (thresholds in README.md).
// Exit codes: 0 done (verdicts are report-only unless --strict), 1 regression with --strict, 2 the harness failed.
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { parseArgs } from "node:util"
import { findChrome, now, sleep, Stack } from "./stack.ts"

const SECTIONS = ["core", "first", "tabs", "eval", "scale"] as const
const { values: args } = parseArgs({
  options: {
    sections: { type: "string", default: SECTIONS.join(",") },
    n: { type: "string", default: "5" },
    scale: { type: "string", default: "1,4,16,32" },
    "scale-ms": { type: "string", default: "6000" },
    bin: { type: "string" },
    ext: { type: "string" },
    chrome: { type: "string" },
    out: { type: "string" },
    compare: { type: "string" },
    "compare-ext": { type: "string" },
    rounds: { type: "string", default: "3" },
    strict: { type: "boolean", default: false },
  },
})

const repoRoot = path.resolve(import.meta.dirname, "../..")
const wanted = args.sections.split(",").map((s) => s.trim()).filter(Boolean) as (typeof SECTIONS)[number][]
const unknown = wanted.filter((s) => !SECTIONS.includes(s))
if (unknown.length) { console.error(`unknown sections: ${unknown.join(", ")} (known: ${SECTIONS.join(", ")})`); process.exit(2) }
const n = Number(args.n)
const scaleNs = args.scale.split(",").map(Number).filter((x) => x > 0)
const scaleMs = Number(args["scale-ms"])
const head = { bin: path.resolve(args.bin ?? path.join(repoRoot, "rust/target/release/browse")), ext: path.resolve(args.ext ?? path.join(repoRoot, "dist")) }
const base = args.compare ? { bin: path.resolve(args.compare), ext: path.resolve(args["compare-ext"] ?? path.join(path.dirname(args.compare), "dist")) } : undefined
const outDir = path.resolve(args.out ?? path.join(os.tmpdir(), "browse-perf-results", new Date().toISOString().replace(/[:.]/g, "-")))
fs.mkdirSync(outDir, { recursive: true })
const log = (line: string) => console.error(`[perf] ${line}`)

type Metrics = Record<string, number>
const round2 = (x: number) => Number(x.toFixed(2))
function quantile(xs: readonly number[], p: number): number {
  const s = [...xs].sort((a, b) => a - b)
  return s.length ? round2(s[Math.min(s.length - 1, Math.max(0, Math.ceil((p / 100) * s.length) - 1))]!) : Number.NaN
}
function median(xs: readonly number[]): number {
  const s = [...xs].sort((a, b) => a - b), mid = s.length >> 1
  return s.length ? round2(s.length % 2 ? s[mid]! : (s[mid - 1]! + s[mid]!) / 2) : Number.NaN
}
const refOf = (text: string, re: RegExp) => text.match(re)?.[1]

type Loop = { ms: number; steps: Record<string, number>; errors: number; timeouts: number; error?: string }

/** One agent step sequence: navigate → snapshot → fill → click → snapshot. Stops at the first failed step. */
async function loopOnce(stack: Stack, tab: number, pg: string, i: number, session = "perf"): Promise<Loop> {
  const loop: Loop = { ms: 0, steps: {}, errors: 0, timeouts: 0 }
  const t0 = now()
  const step = async (name: string, tool: string, toolArgs: Record<string, unknown>) => {
    const res = await stack.call(tool, toolArgs, session)
    loop.steps[name] = res.ms
    if (!res.ok) throw Object.assign(new Error(`${name}: ${res.text.slice(0, 200)}`), { timeout: res.timeout })
    return res
  }
  try {
    await step("navigate", "navigate", { url: stack.url(`/perf/${pg}?loop=${i}`), tab })
    const snap = await step("snapshot1", "snapshot", { tab })
    const box = refOf(snap.text, /textbox "(?:Query|Search)" \[ref=(e\d+)\]/)
    const go = refOf(snap.text, /button "Go" \[ref=(e\d+)\]/)
    // The complex page's compact snapshot can be capped before the search box, so it falls back to CSS selectors.
    await step("fill", "fill", box ? { tab, ref: box, value: `hello ${i}` } : { tab, selector: "#q", value: `hello ${i}` })
    await step("click", "click", go ? { tab, ref: go } : { tab, selector: "#go" })
    await step("snapshot2", "snapshot", { tab })
  } catch (error) {
    if ((error as { timeout?: boolean }).timeout) loop.timeouts++
    else loop.errors++
    loop.error = (error as Error).message
  }
  loop.ms = now() - t0
  return loop
}

async function newTab(stack: Stack, url: string, session = "perf"): Promise<number> {
  const res = await stack.call("navigate", { url, group: "perf" }, session)
  const tab = res.data?.structuredContent?.tab
  if (!res.ok || typeof tab !== "number") throw new Error(`navigate returned no tab: ${res.text.slice(0, 300)}`)
  return tab
}
const closeTab = (stack: Stack, tab: number, session = "perf") => stack.call("tabs", { action: "close", tab }, session)

const sections: Record<(typeof SECTIONS)[number], (stack: Stack, m: Metrics) => Promise<void>> = {
  async core(stack, m) {
    for (const pg of ["simple", "complex"]) {
      const tab = await newTab(stack, stack.url(`/perf/${pg}`))
      await loopOnce(stack, tab, pg, -1) // warm-up
      const loops: Loop[] = []
      for (let i = 0; i < n; i++) loops.push(await loopOnce(stack, tab, pg, i))
      await closeTab(stack, tab)
      const failed = loops.find((l) => l.error)
      if (failed) throw new Error(`core ${pg}: ${failed.error}`)
      m[`core.${pg}.p50`] = median(loops.map((l) => l.ms))
      m[`core.${pg}.p95`] = quantile(loops.map((l) => l.ms), 95)
      for (const s of Object.keys(loops[0]!.steps)) m[`core.${pg}.${s}.p50`] = median(loops.map((l) => l.steps[s]!))
    }
  },
  async first(stack, m) {
    for (const pg of ["simple", "complex", "network"]) {
      const times: number[] = [], items: number[] = []
      for (let i = 0; i < n; i++) {
        const tab = await newTab(stack, stack.url(`/perf/${pg}?first=${i}`))
        const snap = await stack.call("snapshot", { tab })
        if (!snap.ok) throw new Error(`first ${pg}: ${snap.text.slice(0, 200)}`)
        times.push(snap.ms)
        items.push((snap.text.match(/button "Item \d+"/g) ?? []).length)
        await closeTab(stack, tab)
      }
      m[`first.${pg}.p50`] = median(times)
      // Late content: the network page's 20 items arrive ≈155 ms after load; a snapshot that misses them is a bug.
      if (pg === "network") m["first.network.minItems"] = Math.min(...items)
    }
  },
  async tabs(stack, m) {
    const times: number[] = []
    for (let i = 0; i < n; i++) {
      const t0 = now()
      const tab = await newTab(stack, stack.url(`/perf/simple?tab=${i}`))
      times.push(now() - t0)
      await closeTab(stack, tab)
    }
    m["newtab.p50"] = median(times)
  },
  async eval(stack, m) {
    const tab = await newTab(stack, stack.url("/perf/complex"))
    await stack.call("snapshot", { tab })
    const times: number[] = []
    for (let i = 0; i < n * 4; i++) {
      const res = await stack.call("eval", { tab, expression: "1+1" })
      if (!res.ok) throw new Error(`eval: ${res.text.slice(0, 200)}`)
      times.push(res.ms)
    }
    await closeTab(stack, tab)
    m["eval.p50"] = median(times)
  },
  /** N agents (one tab each) loop for --scale-ms at once; N = 1, 4, 16, 32 by default. */
  async scale(stack, m) {
    for (const N of scaleNs) {
      const opened = await Promise.all(Array.from({ length: N }, (_, i) => newTab(stack, stack.url(`/perf/${i % 2 ? "complex" : "simple"}?open=${i}`)).catch(() => undefined)))
      const cpu0 = stack.relayCpuMs()
      const t0 = now()
      const end = t0 + scaleMs
      const per = await Promise.all(opened.map(async (tab, i) => {
        const loops: Loop[] = []
        if (tab === undefined) return loops
        for (let k = 0; now() < end; k++) loops.push(await loopOnce(stack, tab, i % 2 ? "complex" : "simple", k))
        return loops
      }))
      const wall = now() - t0
      const cpu = stack.relayCpuMs() - cpu0
      const loops = per.flat()
      const ok = loops.filter((l) => !l.error).map((l) => l.ms)
      const key = `scale.${N}`
      m[`${key}.loopsPerSec`] = round2(ok.length / (wall / 1000))
      m[`${key}.p50`] = median(ok)
      m[`${key}.p95`] = quantile(ok, 95)
      m[`${key}.p99`] = quantile(ok, 99)
      m[`${key}.relayCpuPct`] = round2((cpu / wall) * 100)
      m[`${key}.errors`] = opened.filter((t) => t === undefined).length + loops.reduce((a, l) => a + l.errors, 0)
      m[`${key}.timeouts`] = loops.reduce((a, l) => a + l.timeouts, 0)
      await Promise.all(opened.map((tab) => (tab === undefined ? undefined : closeTab(stack, tab))))
      log(`scale N=${N}: ${m[`${key}.loopsPerSec`]} loops/s, p95 ${m[`${key}.p95`]} ms, errors ${m[`${key}.errors`]}, timeouts ${m[`${key}.timeouts`]}`)
      await sleep(300)
    }
  },
}

for (const signal of ["SIGINT", "SIGTERM"] as const) process.on(signal, () => { void Stack.stopAll().finally(() => process.exit(130)) })

const chrome = args.chrome ?? findChrome()
let chromeVersion = ""
async function measure(variant: { bin: string; ext: string }, label: string): Promise<{ metrics: Metrics; failures: string[] }> {
  log(`${label}: starting ${variant.bin} + ${variant.ext}`)
  // One retry: a fresh profile's extension occasionally never connects, which is a harness flake, not a result.
  const start = () => Stack.start(variant.bin, variant.ext, chrome)
  const stack = await start().catch((error) => (log(`${label}: ${(error as Error).message}, retrying`), start()))
  chromeVersion = stack.chromeVersion
  const metrics: Metrics = {}
  const failures: string[] = []
  try {
    await stack.setHumanInput(false)
    for (const name of wanted) {
      const t0 = now()
      try { await sections[name](stack, metrics) } catch (error) { failures.push(`${name}: ${(error as Error).message}`) }
      log(`${label}: ${name} done in ${Math.round(now() - t0)} ms`)
    }
  } finally {
    await stack.stop()
  }
  return { metrics, failures }
}

type Row = { metric: string; base?: number; head: number; ratio?: number; verdict: string }
const rows: Row[] = []
const failures: string[] = []
let infraError: string | undefined
try {
  const headRuns: Metrics[] = [], baseRuns: Metrics[] = []
  const rounds = base ? Math.max(1, Number(args.rounds)) : 1
  for (let r = 0; r < rounds; r++) {
    // ABBA: alternate which variant goes first so warm-up and thermal drift hit both equally.
    const order = base && r % 2 ? [["base", base], ["head", head]] as const : [["head", head], ["base", base]] as const
    for (const [label, variant] of order) {
      if (!variant) continue
      const res = await measure(variant, `${label} round ${r + 1}/${rounds}`)
      ;(label === "head" ? headRuns : baseRuns).push(res.metrics)
      failures.push(...res.failures.map((f) => `${label}: ${f}`))
    }
  }
  const agg = (runs: Metrics[], m: string) => { const v = runs.map((x) => x[m]!).filter(Number.isFinite); return !v.length ? Number.NaN : /\.(errors|timeouts)$/.test(m) ? Math.max(...v) : m === "first.network.minItems" ? Math.min(...v) : median(v) }
  for (const metric of new Set([...headRuns, ...baseRuns].flatMap(Object.keys))) {
    const h = agg(headRuns, metric)
    const row: Row = { metric, head: h, verdict: "" }
    if (base) {
      row.base = agg(baseRuns, metric)
      row.ratio = median(headRuns.map((x, i) => x[metric]! / baseRuns[i]?.[metric]!).filter(Number.isFinite))
      if (/^(core\.\w+|first\.\w+)\.p50$/.test(metric) && row.ratio > 1.15 && h - row.base > 15) row.verdict = "regression"
      if (metric === "scale.16.loopsPerSec" && row.ratio < 0.85) row.verdict = "regression"
    }
    if (/\.(errors|timeouts)$/.test(metric) && h > 0) row.verdict = "errors"
    if (metric === "first.network.minItems" && h < 20) row.verdict = "missed late content"
    rows.push(row)
  }
} catch (error) {
  infraError = error instanceof Error ? (error.stack ?? error.message) : String(error)
  log(`harness error: ${infraError}`)
}

const flagged = rows.filter((r) => r.verdict)
const fmt = (x?: number) => (x === undefined || !Number.isFinite(x) ? "-" : String(round2(x)))
const summary = [
  `## browse perf (${process.platform}-${process.arch}, ${chromeVersion || "no browser"}, ${os.cpus().length} CPUs${base ? `, ${args.rounds} paired rounds vs base` : ""})`,
  "",
  ...(infraError ? ["**Harness error** (exit 2):", "", "```", infraError.slice(0, 2000), "```", ""] : []),
  ...(failures.length ? ["**Section failures:**", "", ...failures.map((f) => `- ${f}`), ""] : []),
  flagged.length || failures.length ? `**${flagged.length + failures.length} problem(s)**${args.strict ? "" : " (report-only)"}` : "**No regressions**",
  "",
  base ? "| metric | base | head | head/base | verdict |" : "| metric | value | verdict |",
  base ? "|---|---:|---:|---:|---|" : "|---|---:|---|",
  ...rows.map((r) => (base ? `| \`${r.metric}\` | ${fmt(r.base)} | ${fmt(r.head)} | ${fmt(r.ratio)} | ${r.verdict} |` : `| \`${r.metric}\` | ${fmt(r.head)} | ${r.verdict} |`)),
  "",
].join("\n")
const results = { date: new Date().toISOString(), platform: `${process.platform}-${process.arch}`, chrome: chromeVersion, head, base, n, scaleNs, scaleMs, rounds: base ? Number(args.rounds) : 1, rows, failures, infraError: infraError ?? null }
fs.writeFileSync(path.join(outDir, "results.json"), `${JSON.stringify(results, null, 2)}\n`)
fs.writeFileSync(path.join(outDir, "summary.md"), summary)
if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${summary}\n`)
console.log(summary)
console.log(`results: ${path.join(outDir, "results.json")}`)
process.exit(infraError ? 2 : args.strict && (flagged.length || failures.length) ? 1 : 0)
