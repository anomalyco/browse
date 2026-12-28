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
const savedCreateHelpers = g.__browseFfextCreateHelpers
const savedSelectCtor = g.HTMLSelectElement
const savedBrowser = g.browser

afterEach(() => {
  g.__browseFfextPackaged = saved
  g.__browseFfextCreateHelpers = savedCreateHelpers
  g.HTMLSelectElement = savedSelectCtor
  g.browser = savedBrowser
})

/** Loads the built bundle's packaged scripts, which see `page` as their window. */
async function loadPackaged(page: Record<string, unknown> = {}) {
  const sandbox: Record<string, unknown> = { Object, ...page }
  sandbox.globalThis = sandbox
  vm.runInNewContext(await buildHelpersBundle(), sandbox)
  g.__browseFfextPackaged = sandbox.__browseFfextPackaged
  return sandbox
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

  test("every helper method called from Rust is in ALLOWED_HELPER_METHODS", async () => {
    const mainSrc = fs.readFileSync(path.join(root, "firefox-ext/src/content/main.ts"), "utf8")
    const block = mainSrc.match(/ALLOWED_HELPER_METHODS[\s\S]*?new Set\(\[([\s\S]*?)\]\)/)?.[1]
    expect(block).toBeDefined()
    const allowed = new Set([...block!.matchAll(/"([^"]+)"/g)].map((m) => m[1]!))

    const called = new Set<string>()
    for await (const rel of new Bun.Glob("rust/crates/**/*.rs").scan({ cwd: root })) {
      const src = fs.readFileSync(path.join(root, rel), "utf8")
      for (const m of src.matchAll(/\b(?:call_element|call_element_result|call_value)\s*\(\s*[^,]+,\s*"([^"]+)"/g)) {
        called.add(m[1]!)
      }
      for (const m of src.matchAll(/\bcall_value_for_generation\s*\(\s*[^,]+,\s*[^,]+,\s*"([^"]+)"/g)) {
        called.add(m[1]!)
      }
      for (const m of src.matchAll(/\bencode_call\s*\(\s*"([^"]+)"/g)) {
        called.add(m[1]!)
      }
    }

    expect(called.has("scrollIntoViewNearest")).toBe(true)
    expect(called.has("frameSelector")).toBe(true)
    expect([...called].filter((name) => !allowed.has(name)).sort()).toEqual([])

    const selectSrc = fs.readFileSync(path.join(root, "rust/crates/browse-page/src/select.rs"), "utf8")
    const evalSrc = fs.readFileSync(path.join(root, "rust/crates/browse-ffext/src/eval.rs"), "utf8")
    const decl = selectSrc.match(/async fn select_state[\s\S]*?const DECLARATION: &str = r#"([\s\S]*?)"#;/)?.[1]
    const expected = evalSrc.match(/fn is_select_state_declaration[\s\S]*?compact == "((?:\\.|[^"\\])*)"/)?.[1]
    expect(decl).toBeDefined()
    expect(expected).toBeDefined()
    expect(decl!.trim().split(/\s+/).join(" ")).toBe(JSON.parse(`"${expected!}"`))
  })

  test("bundled selectOptions and selectState enforce :disabled (including disabled fieldsets and labels)", async () => {
    class FakeSelect {
      multiple = false
      selectedIndex = 0
      options = [{ value: "free", label: "Free", disabled: false, hidden: false, parentElement: null }]
      constructor(
        public isConnected: boolean,
        public disabled: boolean,
        private readonly inDisabledFieldset = false,
      ) {}
      matches(selector: string) {
        return selector === ":disabled" && (this.disabled || this.inDisabledFieldset)
      }
    }

    const sandbox = await loadPackaged({ HTMLSelectElement: FakeSelect })
    const helpers = (sandbox.__browseFfextCreateHelpers as () => Record<string, unknown>)()
    const delegated: unknown[] = []
    const ownDisabled = new FakeSelect(true, true)
    const fieldsetDisabled = new FakeSelect(true, false, true)
    const detached = new FakeSelect(false, true)
    const enabled = new FakeSelect(true, false)
    const labelForFieldset = { control: fieldsetDisabled }
    helpers.inj = {
      retarget(node: unknown) {
        if (node === null) return null
        return node === labelForFieldset ? labelForFieldset.control : node
      },
      selectOptions(node: unknown, opts: unknown) {
        delegated.push([node, opts])
        return ["pro"]
      },
    }
    const selectOptions = helpers.selectOptions as (el: unknown, opts: unknown) => unknown
    expect(selectOptions.call(helpers, null, [{ value: "pro" }])).toBe("error:notconnected")
    expect(selectOptions.call(helpers, detached, [{ value: "pro" }])).toBe("error:notconnected")
    expect(() => selectOptions.call(helpers, ownDisabled, [{ value: "pro" }])).toThrow("The select is disabled")
    expect(() => selectOptions.call(helpers, ownDisabled, [])).toThrow("The select is disabled")
    expect(() => selectOptions.call(helpers, fieldsetDisabled, [{ value: "pro" }])).toThrow("The select is disabled")
    expect(() => selectOptions.call(helpers, labelForFieldset, [{ value: "pro" }])).toThrow("The select is disabled")
    expect(delegated).toHaveLength(0)
    expect(selectOptions.call(helpers, enabled, [{ value: "pro" }])).toEqual(["pro"])
    expect(delegated).toHaveLength(1)

    // Legacy v0.5.1/v0.5.2 callers treat unknown JSON status strings from selectOptions as success, so the content
    // script must surface a disabled select as a js_error RPC failure rather than { ok: true, result: ... }.
    g.browser = { runtime: { id: "browse-test" } }
    g.HTMLSelectElement = FakeSelect
    g.__browseFfextCreateHelpers = () => ({ ...helpers, first: () => fieldsetDisabled })
    const dispatcher = createContentDispatcher()
    const installed = (await dispatcher.dispatch("installHelpers", {})) as { token: string }
    const handle = (await dispatcher.dispatch("callHelper", {
      receiverToken: installed.token,
      method: "first",
      specJson: "[]",
      handleTokens: [],
      returnsRef: true,
    })) as { token: string }
    const reply = (await dispatcher.handleMessage(
      {
        __bfx: true,
        action: "callHelper",
        payload: {
          receiverToken: installed.token,
          method: "selectOptions",
          specJson: JSON.stringify([{ h: 0 }, { v: [{ valueOrLabel: "pro" }] }]),
          handleTokens: [handle.token],
          returnsRef: false,
          awaitPromise: true,
        },
      },
      { id: "browse-test" },
    )) as { ok: boolean; error?: { code: string; message: string } }
    expect(reply.ok).toBe(false)
    expect(reply.error?.code).toBe("js_error")
    expect(reply.error?.message).toBe("The select is disabled")
    expect(delegated).toHaveLength(1)

    const state = (await dispatcher.dispatch("selectState", { elementToken: handle.token })) as {
      kind: string
      value: { disabled: boolean }
    }
    expect(state.value.disabled).toBe(true)
  })
})
