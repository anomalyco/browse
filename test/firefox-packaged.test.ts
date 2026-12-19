import { afterEach, describe, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"
import vm from "node:vm"
import { FIREFOX_PACKAGED_SCRIPTS } from "../scripts/check-artifacts"
import { buildHelpersBundle } from "../scripts/package-firefox"
import { createContentDispatcher } from "../firefox-ext/src/content/main"

const root = path.resolve(import.meta.dir, "..")
const g = globalThis as Record<string, unknown>
const saved = g.__browseFfextPackaged

afterEach(() => {
  g.__browseFfextPackaged = saved
})

/** Loads the built bundle's packaged scripts, which see `page` as their window. */
async function loadPackaged(page: Record<string, unknown> = {}) {
  const sandbox: Record<string, unknown> = { Object, ...page }
  sandbox.globalThis = sandbox
  vm.runInNewContext(await buildHelpersBundle(), sandbox)
  g.__browseFfextPackaged = sandbox.__browseFfextPackaged
}

describe("Firefox content script packaged relay scripts", () => {
  test("every file in browse-page/js/packaged is bundled", async () => {
    const files = fs.readdirSync(path.join(root, "rust/crates/browse-page/js/packaged")).sort()
    expect(files).toEqual(FIREFOX_PACKAGED_SCRIPTS.map((name) => `${name}.js`))
    await loadPackaged()
    expect(Object.keys(g.__browseFfextPackaged as object).sort()).toEqual([...FIREFOX_PACKAGED_SCRIPTS])
  })

  test("runs scripts by name with JSON args and refuses anything else", async () => {
    await loadPackaged({ location: { href: "https://example.com/" }, document: { title: "Renamed Title" } })
    const dispatcher = createContentDispatcher()

    await expect(dispatcher.dispatch("packaged", { name: "tab-info", args: [] })).resolves.toEqual({
      kind: "json",
      value: ["https://example.com/", "Renamed Title"],
    })
    // No card in this document: the wait answers null straight away.
    await expect(dispatcher.dispatch("packaged", { name: "handoff-wait", args: ["h1", 10], awaitPromise: true })).resolves.toEqual({
      kind: "json",
      value: null,
    })
    for (const name of ["toString", "constructor", "__proto__", "evaluate", 42]) {
      await expect(dispatcher.dispatch("packaged", { name, args: [] })).rejects.toThrow(/not allowed/)
    }
  })
})
