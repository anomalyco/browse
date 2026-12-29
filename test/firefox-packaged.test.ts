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

  function makeHandoffDom(options: { constructable: "ok" | "throw" | "missing" }) {
    const createdTags: string[] = []
    const shadows: FakeShadow[] = []
    const observers: FakeObserver[] = []
    const timers = new Set<number>()
    let nextTimer = 1
    let queries = 0
    let perfNow = 100

    class FakeStyle {
      readonly entries = new Map<string, { value: string; priority: string }>()
      setProperty(name: string, value: string, priority = "") {
        this.entries.set(name, { value, priority })
      }
    }

    class FakeNode {
      parentNode: FakeNode | null = null
      ownerDocument: object
      readonly children: FakeNode[] = []
      constructor(ownerDocument: object = doc) {
        this.ownerDocument = ownerDocument
      }
      get isConnected(): boolean {
        return (
          (this as FakeNode) === doc.documentElement ||
          (this as FakeNode) === iframeDocument.documentElement ||
          (this.parentNode?.isConnected ?? false)
        )
      }
      get nextSibling(): FakeNode | null {
        if (!this.parentNode) return null
        const idx = this.parentNode.children.indexOf(this)
        return idx >= 0 ? (this.parentNode.children[idx + 1] ?? null) : null
      }
      adoptInto(nextDoc: object) {
        if (this.ownerDocument === nextDoc) return
        this.ownerDocument = nextDoc
        for (const child of this.children) child.adoptInto(nextDoc)
      }
      appendChild(child: FakeNode) {
        child.remove()
        child.adoptInto(this.ownerDocument)
        child.parentNode = this
        this.children.push(child)
        return child
      }
      append(...nodes: FakeNode[]) {
        for (const node of nodes) this.appendChild(node)
      }
      remove() {
        if (!this.parentNode) return
        const idx = this.parentNode.children.indexOf(this)
        if (idx >= 0) this.parentNode.children.splice(idx, 1)
        this.parentNode = null
      }
    }

    class FakeSheet {
      readonly ownerDocument: object = doc
      cssText = ""
      replaceSync(text: string) {
        if (options.constructable === "throw") throw new Error("NotAllowedError")
        this.cssText = text
      }
    }

    class FakeShadow extends FakeNode {
      private sheets: FakeSheet[] = []
      constructor(
        readonly mode: string,
        ownerDocument: object,
      ) {
        super(ownerDocument)
      }
      get adoptedStyleSheets(): FakeSheet[] {
        return this.sheets
      }
      set adoptedStyleSheets(next: FakeSheet[]) {
        for (const sheet of next) {
          if (sheet.ownerDocument !== this.ownerDocument) throw new Error("NotAllowedError")
        }
        this.sheets = [...next]
      }
      override adoptInto(nextDoc: object) {
        if (this.ownerDocument === nextDoc) return
        super.adoptInto(nextDoc)
        // Adopting a shadow host into another document clears its constructed adoptedStyleSheets.
        this.sheets = []
      }
    }

    class FakeElement extends FakeNode {
      private readonly attrs = new Map<string, string>()
      private attachedShadow: FakeShadow | null = null
      readonly style = new FakeStyle()
      textContent = ""
      type = ""
      shadowRoot: FakeShadow | null = null
      constructor(
        readonly tagName: string,
        ownerDocument: object = doc,
      ) {
        super(ownerDocument)
      }
      override adoptInto(nextDoc: object) {
        if (this.ownerDocument === nextDoc) return
        super.adoptInto(nextDoc)
        this.attachedShadow?.adoptInto(nextDoc)
      }
      setAttribute(name: string, value: string) {
        this.attrs.set(name, value)
      }
      removeAttribute(name: string) {
        this.attrs.delete(name)
      }
      getAttributeNames() {
        return [...this.attrs.keys()]
      }
      attachShadow({ mode }: { mode: string }) {
        const shadow = new FakeShadow(mode, this.ownerDocument)
        this.attachedShadow = shadow
        if (mode === "open") this.shadowRoot = shadow
        shadows.push(shadow)
        return shadow
      }
      addEventListener() {}
    }

    class FakeObserver {
      connected = false
      constructor(private readonly callback: () => void) {
        observers.push(this)
      }
      observe() {
        this.connected = true
      }
      disconnect() {
        this.connected = false
      }
      takeRecords() {
        return []
      }
      trigger() {
        if (this.connected) this.callback()
      }
    }

    const doc: {
      documentElement: FakeElement | null
      createElement: (tag: string) => FakeElement
      querySelector: () => null
      querySelectorAll: () => never[]
    } = {
      documentElement: null,
      createElement(tag: string) {
        createdTags.push(tag)
        return new FakeElement(tag.toUpperCase(), doc)
      },
      querySelector() {
        queries++
        return null
      },
      querySelectorAll() {
        queries++
        return []
      },
    }
    const documentElement = new FakeElement("HTML", doc)
    doc.documentElement = documentElement
    const pageDiv = new FakeElement("DIV", doc)
    documentElement.appendChild(pageDiv)

    const iframeDocument: { documentElement: FakeElement | null } = { documentElement: null }
    const iframeDocumentElement = new FakeElement("HTML", iframeDocument)
    iframeDocument.documentElement = iframeDocumentElement
    const iframeBody = new FakeElement("BODY", iframeDocument)
    iframeDocumentElement.appendChild(iframeBody)

    const page: Record<string, unknown> = {
      Date: { now: () => 1_000 },
      performance: { now: () => perfNow },
      MutationObserver: FakeObserver,
      addEventListener() {},
      removeEventListener() {},
      setTimeout: () => {
        const id = nextTimer++
        timers.add(id)
        return id
      },
      clearTimeout: (id: number) => timers.delete(id),
      document: doc,
    }
    if (options.constructable !== "missing") page.CSSStyleSheet = FakeSheet
    return {
      page,
      doc,
      documentElement,
      pageDiv,
      iframeDocument,
      iframeBody,
      createdTags,
      shadows,
      observers,
      timers,
      setPerfNow: (value: number) => {
        perfNow = value
      },
      getQueries: () => queries,
    }
  }

  test("handoff-install uses a plain div host with :host styles in its closed shadow root and tracks it by reference", async () => {
    const dom = makeHandoffDom({ constructable: "ok" })
    await loadPackaged(dom.page)
    const dispatcher = createContentDispatcher()

    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    expect(dom.createdTags).not.toContain("browse-handoff")
    expect(dom.createdTags.some((tag) => tag.includes("-"))).toBe(false)
    expect(dom.documentElement.children).toHaveLength(2)

    const host = dom.documentElement.children[1] as typeof dom.pageDiv
    expect(host.tagName).toBe("DIV")
    expect(host.shadowRoot).toBeNull()
    expect(host.getAttributeNames()).toEqual([])
    expect(host.style.entries.size).toBe(0)

    const shadow = dom.shadows[0]!
    expect(shadow.mode).toBe("closed")
    expect(shadow.adoptedStyleSheets).toHaveLength(1)
    const css = shadow.adoptedStyleSheets[0]!.cssText
    expect(css.startsWith(":host {")).toBe(true)
    expect(css.match(/!important;/g)).toHaveLength(23)
    expect(css).toContain("all: initial !important;")
    expect(css).toContain("z-index: 2147483647 !important;")
    expect(css).toContain("zoom: 1 !important;")
    expect(shadow.children.every((child) => (child as typeof dom.pageDiv).tagName !== "STYLE")).toBe(true)

    // Page-added attributes on the host are stripped without writing inline host styles.
    host.setAttribute("style", "display:none")
    host.setAttribute("hidden", "")
    host.setAttribute("inert", "")
    dom.observers[0]!.trigger()
    expect(host.getAttributeNames()).toEqual([])
    expect(host.style.entries.size).toBe(0)

    // Re-installing while connected reuses the stored host reference and moves it back to the end.
    dom.documentElement.appendChild(dom.pageDiv)
    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    expect(dom.documentElement.children).toEqual([dom.pageDiv, host])
    expect(dom.shadows).toHaveLength(1)

    // Re-installing after detachment replaces the disconnected host and cleans up its observer/timer.
    host.remove()
    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    expect(dom.observers[0]!.connected).toBe(false)
    const replacement = dom.documentElement.children[1] as typeof dom.pageDiv
    expect(replacement).not.toBe(host)
    expect(replacement.tagName).toBe("DIV")
    expect(dom.timers.size).toBe(1)

    // Removing deletes only the stored host, leaving unrelated page divs alone.
    await expect(dispatcher.dispatch("packaged", { name: "handoff-remove", args: ["h1"] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    expect(dom.documentElement.children).toEqual([dom.pageDiv])
    expect(dom.observers[1]!.connected).toBe(false)
    expect(dom.timers.size).toBe(0)
    await expect(dispatcher.dispatch("packaged", { name: "handoff-wait", args: ["h1", 10], awaitPromise: true })).resolves.toEqual({
      kind: "json",
      value: null,
    })
    expect(dom.getQueries()).toBe(0)

    // Fallback: when constructable stylesheets are missing or throw, append a <style> inside the closed shadow root.
    for (const constructable of ["missing", "throw"] as const) {
      const fallback = makeHandoffDom({ constructable })
      await loadPackaged(fallback.page)
      const fbDispatcher = createContentDispatcher()
      await expect(fbDispatcher.dispatch("packaged", { name: "handoff-install", args: ["h2", "Approve", 60_000] })).resolves.toEqual({
        kind: "json",
        value: true,
      })
      const fbHost = fallback.documentElement.children[1] as typeof fallback.pageDiv
      expect(fbHost.tagName).toBe("DIV")
      expect(fbHost.getAttributeNames()).toEqual([])
      expect(fbHost.style.entries.size).toBe(0)
      const fbShadow = fallback.shadows[0]!
      expect(fbShadow.adoptedStyleSheets).toHaveLength(0)
      const styleEl = fbShadow.children[0] as typeof fallback.pageDiv
      expect(styleEl.tagName).toBe("STYLE")
      expect(styleEl.textContent.startsWith(":host {")).toBe(true)
      expect(styleEl.textContent.match(/!important;/g)).toHaveLength(23)
    }
  })

  test("handoff-install restores adoptedStyleSheets after a connected cross-document move", async () => {
    const dom = makeHandoffDom({ constructable: "ok" })
    const sandbox = await loadPackaged(dom.page)
    const dispatcher = createContentDispatcher()

    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    const host = dom.documentElement.children[1] as typeof dom.pageDiv
    const shadow = dom.shadows[0]!
    const originalSheet = shadow.adoptedStyleSheets[0]!
    const record = (sandbox.__browseHandoffs as Record<string, { armedAt: number; ensure: (rearm?: boolean) => void }>).h1!

    // Moving the host into a same-origin iframe keeps isConnected true while clearing adoptedStyleSheets.
    dom.iframeBody.appendChild(host)
    expect(host.isConnected).toBe(true)
    expect(host.ownerDocument).toBe(dom.iframeDocument)
    expect(shadow.adoptedStyleSheets).toEqual([])

    // Re-installing reuses the host, moves it back into the original document first, and restores the sheet.
    dom.setPerfNow(250)
    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: true,
    })
    expect(dom.shadows).toHaveLength(1)
    expect(host.ownerDocument).toBe(dom.doc)
    expect(dom.documentElement.children).toEqual([dom.pageDiv, host])
    expect(shadow.adoptedStyleSheets).toEqual([originalSheet])
    expect(shadow.adoptedStyleSheets[0]!.cssText).toContain("position: fixed !important;")
    expect(record.armedAt).toBe(250)

    // Calling ensure() via the observer after another cross-document move also restores the sheet and fixed positioning.
    dom.iframeBody.appendChild(host)
    expect(shadow.adoptedStyleSheets).toEqual([])
    dom.setPerfNow(400)
    dom.observers[0]!.trigger()
    expect(host.ownerDocument).toBe(dom.doc)
    expect(dom.documentElement.children).toEqual([dom.pageDiv, host])
    expect(shadow.adoptedStyleSheets).toEqual([originalSheet])
    expect(shadow.adoptedStyleSheets[0]!.cssText).toContain("position: fixed !important;")
    expect(record.armedAt).toBe(400)

    // A round-trip into the iframe and back leaves the host in place with an empty adoptedStyleSheets; ensure() restores and rearms.
    dom.iframeBody.appendChild(host)
    dom.documentElement.appendChild(host)
    expect(host.parentNode).toBe(dom.documentElement)
    expect(host.nextSibling).toBeNull()
    expect(shadow.adoptedStyleSheets).toEqual([])
    dom.setPerfNow(600)
    record.ensure(false)
    expect(shadow.adoptedStyleSheets).toEqual([originalSheet])
    expect(shadow.adoptedStyleSheets[0]!.cssText).toContain("position: fixed !important;")
    expect(record.armedAt).toBe(600)

    // If documentElement is gone while the host sits in the iframe, ensure() does not throw and reinstall drops it.
    dom.iframeBody.appendChild(host)
    dom.doc.documentElement = null
    expect(() => record.ensure(false)).not.toThrow()
    expect(shadow.adoptedStyleSheets).toEqual([])
    await expect(dispatcher.dispatch("packaged", { name: "handoff-install", args: ["h1", "Sign in", 60_000] })).resolves.toEqual({
      kind: "json",
      value: false,
    })
    expect(host.isConnected).toBe(false)
    expect(dom.observers[0]!.connected).toBe(false)
    expect(dom.timers.size).toBe(0)
  })
})
