import { afterEach, describe, expect, test } from "bun:test"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { Stack } from "../../stress/perf/stack.ts"

const cleanupDirs: string[] = []
afterEach(() => { while (cleanupDirs.length) fs.rmSync(cleanupDirs.pop()!, { recursive: true, force: true }) })

function makeFixtureDir() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-stack-test-"))
  cleanupDirs.push(dir)
  const extDir = path.join(dir, "dist")
  fs.mkdirSync(extDir, { recursive: true })
  fs.writeFileSync(path.join(extDir, "manifest.json"), "{}")
  return { dir, extDir }
}

const perfRunDirs = () => new Set(fs.readdirSync(os.tmpdir()).filter((n) => n.startsWith("browse-perf-")))
const isPidAlive = (pid: number) => { try { process.kill(pid, 0); return true } catch (e) { return (e as NodeJS.ErrnoException).code !== "ESRCH" } }

describe("perf Stack startup error cleanup", () => {
  test("invalid Chrome path rejects boot cleanly and cleans up detached relay and temp dir", async () => {
    const { dir, extDir } = makeFixtureDir()
    const pidFile = path.join(dir, "relay.pid")
    const fakeBin = path.join(dir, "fake-browse")
    fs.writeFileSync(fakeBin, [
      `#!${process.execPath}`,
      `import fs from "node:fs"; import http from "node:http"; import path from "node:path"`,
      `if (process.argv[2] === "pair") { console.log("ABCD-EFGH"); process.exit(0) }`,
      `if (process.argv[2] === "serve") {`,
      `  fs.writeFileSync(path.join(process.env.OPENCODE_BROWSER_HOME!, "relay-token"), "test-token")`,
      `  fs.writeFileSync(${JSON.stringify(pidFile)}, String(process.pid))`,
      `  http.createServer((_req, res) => { res.writeHead(200); res.end("ok") }).listen(Number(process.env.OPENCODE_BROWSER_PORT), "127.0.0.1")`,
      `  setInterval(() => {}, 10_000)`,
      `}`,
    ].join("\n"), { mode: 0o755 })

    const beforeDirs = perfRunDirs()
    const started = performance.now()
    await expect(Stack.start(fakeBin, extDir, path.join(dir, "nonexistent-chrome-binary"))).rejects.toThrow(/failed to spawn.*nonexistent-chrome-binary/)
    expect(performance.now() - started).toBeLessThan(10_000)
    const relayPid = Number(fs.readFileSync(pidFile, "utf8").trim())
    expect(relayPid).toBeGreaterThan(0)
    expect(isPidAlive(relayPid)).toBe(false)
    expect([...perfRunDirs()].filter((n) => !beforeDirs.has(n))).toEqual([])
  }, 15_000)

  test("non-executable browse binary rejects boot cleanly and removes temp dir", async () => {
    const { dir, extDir } = makeFixtureDir()
    const nonExecBin = path.join(dir, "not-executable-browse")
    fs.writeFileSync(nonExecBin, "not executable", { mode: 0o644 })
    const beforeDirs = perfRunDirs()
    const started = performance.now()
    await expect(Stack.start(nonExecBin, extDir, "/nonexistent-chrome")).rejects.toThrow(/failed to spawn/)
    expect(performance.now() - started).toBeLessThan(5_000)
    expect([...perfRunDirs()].filter((n) => !beforeDirs.has(n))).toEqual([])
  })
})
