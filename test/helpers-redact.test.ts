import { expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"
import vm from "node:vm"

const source = fs
  .readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/helpers.js"), "utf8")
  .replace("__NAMING__", "() => ({})")
  .replace("__CAPTURE__", "() => ({})")

function makePage() {
  let attributeReads = 0
  let editableReads = 0

  class FakeNode {
    static ELEMENT_NODE = 1
    static TEXT_NODE = 3
    nodeType = 1
    parentNode: FakeNode | null = null
    childNodes: FakeNode[] = []
    data = ""
    append<T extends FakeNode>(child: T): T {
      child.parentNode = this
      this.childNodes.push(child)
      return child
    }
    add(name: string, attrs: Record<string, string> = {}) {
      return this.append(new FakeEl(name, attrs))
    }
    text(data: string) {
      const node = this.append(new FakeNode())
      node.nodeType = 3
      node.data = data
      return node
    }
    get parentElement(): FakeEl | null {
      return this.parentNode?.nodeType === 1 ? (this.parentNode as FakeEl) : null
    }
    getRootNode(): FakeNode {
      return this.parentNode ? this.parentNode.getRootNode() : this
    }
    get textContent(): string {
      return this.nodeType === 3 ? this.data : this.childNodes.map((c) => c.textContent).join("")
    }
    get nodeValue(): string | null {
      return this.nodeType === 3 ? this.data : null
    }
  }

  class FakeShadowRoot extends FakeNode {
    nodeType = 11
    constructor(public host: FakeEl) {
      super()
    }
  }

  class FakeEl extends FakeNode {
    shadowRoot: FakeShadowRoot | null = null
    editable = false
    constructor(public localName: string, public attrs: Record<string, string> = {}) {
      super()
    }
    get isContentEditable() {
      editableReads++
      return this.editable
    }
    shadow() {
      this.shadowRoot = new FakeShadowRoot(this)
      return this.shadowRoot
    }
    getAttribute(name: string): string | null {
      attributeReads++
      return this.attrs[name] ?? null
    }
    get innerText() {
      return this.textContent
    }
  }

  class FakeInput extends FakeEl {
    type = "text"
    readOnly = false
    get value() {
      return this.attrs.value ?? ""
    }
  }

  class FakeTextArea extends FakeEl {
    readOnly = false
    get value() {
      return this.attrs.value ?? ""
    }
  }

  const body = new FakeEl("body")
  const ctx: Record<string, unknown> = {
    Node: FakeNode,
    Element: FakeEl,
    HTMLElement: FakeEl,
    HTMLInputElement: FakeInput,
    HTMLTextAreaElement: FakeTextArea,
    ShadowRoot: FakeShadowRoot,
    document: { body, documentElement: body },
    __browseInjected: {},
  }
  ctx.window = ctx
  ctx.globalThis = ctx
  const installed = vm.runInNewContext(source, ctx) as { redact?: () => () => void } | undefined
  const helpers = (installed?.redact ? installed : ctx.__browseHelpers) as { redact: () => () => void }
  return {
    FakeNode,
    body,
    helpers,
    resetCounts: () => {
      attributeReads = 0
      editableReads = 0
    },
    counts: () => ({ attributeReads, editableReads }),
  }
}

test("redact caches editable state per call and resets on the next call", () => {
  const { FakeNode, body, helpers, resetCounts, counts } = makePage()
  const editor = body.add("div", { contenteditable: "true", title: "Editor" })
  const child = editor.add("p", { title: "private" })
  const typed = child.text("typed")
  const frozenBox = editor.add("p", { contenteditable: "false", title: "Frozen" })
  const frozen = frozenBox.text("frozen")
  const nestedEditable = frozenBox.add("span", { contenteditable: "plaintext-only" }).text("secret")
  const emptyAttr = body.add("div", { contenteditable: "" }).text("draft")
  const inShadow = child.add("x-chip").shadow().add("b").text("chip")
  const designHost = body.add("section")
  designHost.editable = true
  const designText = designHost.add("span").text("designed")
  const detached = new FakeNode()
  detached.nodeType = 3
  detached.data = "orphan"

  let deep = body.add("div")
  for (let i = 0; i < 50; i++) deep = deep.add("div")
  const plain = deep.text("plain")

  const restore = helpers.redact()
  try {
    expect([typed.nodeValue, inShadow.nodeValue, child.innerText, child.textContent]).toEqual(["", "", "", ""])
    expect([nestedEditable.nodeValue, emptyAttr.nodeValue, designText.nodeValue]).toEqual(["", "", ""])
    expect(editor.getAttribute("title")).toBe("Editor")
    expect(child.getAttribute("title")).toBeNull()
    expect(frozenBox.getAttribute("title")).toBe("Frozen")
    expect(frozen.nodeValue).toBe("frozen")
    expect(detached.nodeValue).toBe("orphan")
    expect(plain.nodeValue).toBe("plain")

    resetCounts()
    for (let i = 0; i < 20; i++) expect(deep.text("more").nodeValue).toBe("more")
    expect(counts()).toEqual({ attributeReads: 0, editableReads: 0 })

    // A fresh sibling branch stops walking at the first already-cached ancestor.
    const branch = deep.add("span")
    resetCounts()
    expect(branch.text("leaf").nodeValue).toBe("leaf")
    expect(counts()).toEqual({ attributeReads: 1, editableReads: 1 })
  } finally {
    restore()
  }

  expect(typed.nodeValue).toBe("typed")
  editor.attrs.contenteditable = "false"
  const again = helpers.redact()
  try {
    expect(typed.nodeValue).toBe("typed")
  } finally {
    again()
  }
})
