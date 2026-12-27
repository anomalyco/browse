import { describe, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"

// A tiny DOM: enough for rememberRefs, refResolve and refStale on a list of rows with one "Delete" button each.
class FakeShadowRoot {
  constructor(public host: Node) {}
}

type Node = {
  id?: string
  role?: string
  name?: string
  ariaHidden?: string
  rootNode?: FakeShadowRoot
  text: string
  parentElement: Node | null
  children: Node[]
  readonly isConnected: boolean
  readonly textContent: string
  getRootNode: () => unknown
  contains: (other: Node) => boolean
  closest: (selector: string) => Node | null
  checkVisibility: () => boolean
}

function node(parent: Node | null, fields: Partial<Node> = {}): Node {
  const n: Node = {
    text: "",
    ...fields,
    parentElement: parent,
    children: [],
    get isConnected() {
      let cur: Node | null = n
      while (cur.parentElement || cur.rootNode) cur = cur.parentElement ?? cur.rootNode!.host
      return cur === root
    },
    getRootNode: () => {
      let cur: Node = n
      while (cur.parentElement) cur = cur.parentElement
      return cur.rootNode ?? cur
    },
    get textContent() {
      return n.text + n.children.map((child) => " " + child.textContent).join("")
    },
    contains: (other) => {
      for (let cur: Node | null = other; cur; cur = cur.parentElement) if (cur === n) return true
      return false
    },
    closest: (selector) => {
      const match = /^\[aria-hidden='([^']*)'(\s+i)?\]$/.exec(selector)
      if (!match) return null
      const [, want, insensitive] = match
      for (let cur: Node | null = n; cur; cur = cur.parentElement) {
        if (cur.ariaHidden == null) continue
        if (insensitive ? cur.ariaHidden.toLowerCase() === want!.toLowerCase() : cur.ariaHidden === want) return cur
      }
      return null
    },
    checkVisibility: () => true,
  }
  parent?.children.push(n)
  return n
}

let root: Node

function page(items: string[]) {
  root = node(null)
  const body = node(root)
  const main = node(body)
  const rows = items.map((item, index) => {
    const row = node(main)
    const label = node(row, { text: item })
    const button = node(row, { id: `b${index}`, role: "button", name: "Delete" })
    return { row, label, button }
  })
  const save = node(body, { id: "save", role: "button", name: "Save" })
  const all = () => {
    const out: Node[] = []
    const walk = (n: Node) => {
      out.push(n)
      n.children.forEach(walk)
    }
    walk(root)
    return out
  }
  const document = {
    body,
    documentElement: root,
    querySelectorAll: (selector: string) => all().filter((n) => n.isConnected && `#${n.id}` === selector),
  }
  const src = fs
    .readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/helpers.js"), "utf8")
    .replace("__NAMING__", "() => ({ roleFor: (el) => el.role, identityNameFor: (el) => el.name })")
    .replace("__CAPTURE__", "() => ({})")
  const helpers = new Function("document", "getComputedStyle", "ShadowRoot", `return (${src})`)(document, () => ({}), FakeShadowRoot) as {
    queryAll: (selector: string) => Node[]
    inj?: {
      retarget: (el: unknown, mode: string) => unknown
      fill: (el: unknown, value: string) => string
    }
    fill: (el: unknown, value: string, selectOnly?: boolean) => string
    rememberRefs: (refs: unknown[], merge: boolean) => number
    refResolve: (id: string, role: string, name: string | null, selector: string) => unknown
    refStale: (id: string, role: string, name: string, selector: string) => string
  }
  const refs = items.map((_, index) => ({ id: `e${index + 1}`, role: "button", name: "Delete", selector: `#b${index}` }))
  helpers.rememberRefs([...refs, { id: "e9", role: "button", name: "Save", selector: "#save" }], false)
  return { helpers, body, main, rows, save }
}

test("an empty name is checked on both remembered elements and selector matches", () => {
  const { helpers, save } = page([])
  save.name = ""
  expect(helpers.rememberRefs([{ id: "e1", role: "button", name: "", selector: "#save" }], false)).toBe(1)
  for (const id of ["e1", "unremembered"]) {
    expect(helpers.refResolve(id, "button", "", "#save")).toBe(save)
  }
  save.name = "Delete"
  for (const id of ["e1", "unremembered"]) {
    expect(helpers.refResolve(id, "button", "", "#save")).toBe("none")
    expect(helpers.refResolve(id, "button", null, "#save")).toBe(save)
  }
  expect(helpers.refStale("e1", "button", "", "#save")).toContain('unnamed button now reads "Delete"')
})

test("changing an unnamed textbox to a named button makes its ref stale", () => {
  const { helpers, save } = page([])
  save.role = "textbox"
  save.name = ""
  expect(helpers.rememberRefs([{ id: "e1", role: "textbox", name: "", selector: "#save" }], false)).toBe(1)
  expect(helpers.refResolve("e1", "textbox", "", "#save")).toBe(save)
  save.role = "button"
  save.name = "Delete"
  expect(helpers.refResolve("e1", "textbox", "", "#save")).toBe("none")
  expect(helpers.refStale("e1", "textbox", "", "#save")).toContain('unnamed textbox is now button "Delete"')
})

test("refResolve treats aria-hidden as case-insensitive on elements and ancestors", () => {
  const { helpers, rows, save } = page(["A"])
  for (const value of ["true", "TRUE", "True"]) {
    save.ariaHidden = value
    expect(helpers.refResolve("e9", "button", "Save", "#save")).toBe("hidden")
    expect(helpers.refResolve("unremembered", "button", "Save", "#save")).toBe("hidden")
  }
  save.ariaHidden = "FALSE"
  expect(helpers.refResolve("e9", "button", "Save", "#save")).toBe(save)
  rows[0].row.ariaHidden = "TRUE"
  expect(helpers.refResolve("e1", "button", "Delete", "#b0")).toBe("hidden")
})

test("refResolve treats a shadow button under an aria-hidden host as hidden", () => {
  const { helpers, body } = page([])
  const wrapper = node(body)
  const host = node(wrapper, { id: "host" })
  const shadow = new FakeShadowRoot(host)
  const secret = node(null, { id: "secret", role: "button", name: "Secret", rootNode: shadow })
  helpers.queryAll = (selector) => (selector === "#host >> #secret" ? [secret] : [])
  expect(helpers.rememberRefs([{ id: "e10", role: "button", name: "Secret", selector: "#host >> #secret" }], false)).toBe(1)
  expect(helpers.refResolve("e10", "button", "Secret", "#host >> #secret")).toBe(secret)

  host.ariaHidden = "TRUE"
  expect(helpers.refResolve("e10", "button", "Secret", "#host >> #secret")).toBe("hidden")
  expect(helpers.refResolve("unremembered", "button", "Secret", "#host >> #secret")).toBe("hidden")

  host.ariaHidden = "FALSE"
  expect(helpers.refResolve("e10", "button", "Secret", "#host >> #secret")).toBe(secret)

  wrapper.ariaHidden = "TRUE"
  expect(helpers.refResolve("e10", "button", "Secret", "#host >> #secret")).toBe("hidden")
})

test("naming prefers non-empty aria-labelledby over aria-label", () => {
  const namingSrc = fs.readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/naming.js"), "utf8")
  const labels = new Map<string, { textContent: string }>([
    ["del", { textContent: "  Delete " }],
    ["blank", { textContent: "   " }],
  ])
  const shadowRoot = { getElementById: (id: string) => labels.get(id) ?? null }
  const doc = { getElementById: () => null }
  const createNaming = new Function("document", `return (\n${namingSrc}\n)`)(doc) as () => {
    identityNameFor: (element: unknown, role: string) => string
  }
  const attrs = new Map<string, string>([["aria-label", "Save"]])
  const button = {
    getAttribute: (name: string) => attrs.get(name) ?? null,
    getRootNode: () => shadowRoot,
  }
  expect(createNaming().identityNameFor(button, "button")).toBe("Save")
  attrs.set("aria-labelledby", "missing")
  expect(createNaming().identityNameFor(button, "button")).toBe("Save")
  attrs.set("aria-labelledby", "blank")
  expect(createNaming().identityNameFor(button, "button")).toBe("Save")
  attrs.set("aria-labelledby", "del")
  expect(createNaming().identityNameFor(button, "button")).toBe("Delete")
})

describe("helpers.js lookalike refs", () => {
  test("a row the page reuses for the next item makes its ref stale", () => {
    const { helpers, main, rows } = page(["A", "B", "C"])
    expect(helpers.refResolve("e2", "button", "Delete", "#b1")).toBe(rows[1].button)
    // Deleting A in a list drawn by index: rows keep their elements, the last one goes.
    rows[0].label.text = "B"
    rows[1].label.text = "C"
    main.children.pop()
    rows[2].row.parentElement = null
    expect(helpers.refResolve("e2", "button", "Delete", "#b1")).toBe("none")
    expect(helpers.refStale("e2", "button", "Delete", "#b1")).toContain("reused its row for another item")
  })

  test("text that changes inside a row (a timer, a progress label) leaves its ref on the same button", () => {
    const { helpers, rows } = page(["A", "B", "C"])
    rows[1].label.text = "B running 1m 23s"
    expect(helpers.refResolve("e2", "button", "Delete", "#b1")).toBe(rows[1].button)
    rows[1].label.text = "B running 1m 24s"
    expect(helpers.refResolve("e2", "button", "Delete", "#b1")).toBe(rows[1].button)
  })

  test("rows that don't change, and refs without lookalikes, still resolve", () => {
    const { helpers, rows, save } = page(["A", "B", "C"])
    rows[2].row.parentElement!.children.pop()
    rows[2].row.parentElement = null
    expect(helpers.refResolve("e1", "button", "Delete", "#b0")).toBe(rows[0].button)
    expect(helpers.refResolve("e2", "button", "Delete", "#b1")).toBe(rows[1].button)
    expect(helpers.refResolve("e9", "button", "Save", "#save")).toBe(save)
  })

  test("fill with selectOnly refuses value-setting inputs without mutating them", () => {
    const { helpers } = page([])
    const calls: Array<[unknown, string]> = []
    helpers.inj = {
      retarget: (el) => el,
      fill: (el, value) => {
        calls.push([el, value])
        return "done"
      },
    }
    const date = { nodeName: "INPUT", type: "date", value: "" }
    expect(helpers.fill(date, "2026-12-24", true)).toBe("needsvalue")
    expect(date.value).toBe("")
    expect(calls).toHaveLength(0)

    expect(helpers.fill(null, "2026-12-24", true)).toBe("error:notconnected")
    expect(calls).toHaveLength(0)

    const text = { nodeName: "INPUT", type: "text", value: "" }
    expect(helpers.fill(text, "hi", true)).toBe("done")
    expect(helpers.fill(date, "2026-12-24")).toBe("done")
    expect(calls).toEqual([
      [text, "hi"],
      [date, "2026-12-24"],
    ])
  })
})
