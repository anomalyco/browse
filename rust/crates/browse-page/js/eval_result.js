// The eval tool's result, in the world the code ran in: a function result is called with the element and arg
// (callable) or, when its source is the whole eval source (a function literal like `() => document.title`), with no
// arguments; any other function is never called. Returns { value }, { undefined: true }, { function: true } or
// { notFunction: true }. The value is made JSON-safe: Map → object, Set → array, Date → ISO string, Error →
// {name, message, stack}, DOM nodes → "<tag#id.class>", circular references → "[Circular]", BigInt → "10n", symbols
// and functions → descriptive strings, bounded by a node budget.
async (value, element, arg, callable, source) => {
  if (typeof value === "function") {
    if (callable) value = await value(element, arg)
    else if (Function.prototype.toString.call(value).trim() === source) value = await value()
    else return { function: true }
  } else if (callable) return { notFunction: true }
  if (value === undefined) return { undefined: true }
  let budget = 20000
  const stack = new Set()
  const tag = (v) => Object.prototype.toString.call(v)
  const describeNode = (node) => {
    if (node.nodeType === 1) {
      let s = String(node.localName || node.nodeName).toLowerCase()
      if (node.id) s += "#" + node.id
      const cls = typeof node.className === "string" ? node.className.trim().split(/\s+/).filter(Boolean).slice(0, 3) : []
      for (const c of cls) s += "." + c
      const text = String(node.textContent || "").replace(/\s+/g, " ").trim()
      if (text) s += " " + JSON.stringify(text.length > 40 ? text.slice(0, 40) + "…" : text)
      return "<" + s + ">"
    }
    if (node.nodeType === 3) return "#text " + JSON.stringify(String(node.textContent || "").slice(0, 80))
    if (node.nodeType === 9) return "<#document>"
    return "<" + node.nodeName + ">"
  }
  const walk = (v, depth) => {
    if (--budget < 0) return "[…]"
    if (v === null) return null
    switch (typeof v) {
      case "undefined": return undefined
      case "string": case "boolean": return v
      case "number": return Number.isFinite(v) ? v : String(v)
      case "bigint": return v + "n"
      case "symbol": return v.toString()
      case "function": return "[Function " + (v.name || "anonymous") + "]"
    }
    if (stack.has(v)) return "[Circular]"
    if (depth > 30) return "[…]"
    const kind = tag(v)
    if (kind === "[object Window]" || v === globalThis) return "[Window]"
    if (typeof v.nodeType === "number" && typeof v.nodeName === "string") return describeNode(v)
    if (v instanceof Date || kind === "[object Date]") return isNaN(v.getTime()) ? "Invalid Date" : v.toISOString()
    if (v instanceof RegExp || kind === "[object RegExp]") return String(v)
    stack.add(v)
    try {
      if (v instanceof Error || kind === "[object Error]") {
        const out = { name: v.name, message: v.message }
        if (v.stack) out.stack = String(v.stack).split("\n").slice(0, 6).join("\n")
        return out
      }
      if (kind === "[object NodeList]" || kind === "[object HTMLCollection]" || Array.isArray(v)) {
        return Array.from(v, (item) => { const w = walk(item, depth + 1); return w === undefined ? null : w })
      }
      if (v instanceof Map || kind === "[object Map]") {
        // Keys that aren't strings or numbers would collapse when used as object keys: keep [key, value] pairs.
        if (Array.from(v.keys()).some((key) => typeof key !== "string" && typeof key !== "number")) {
          return Array.from(v, ([key, item]) => [walk(key, depth + 1) ?? null, walk(item, depth + 1) ?? null])
        }
        const out = {}
        for (const [key, item] of v) { const w = walk(item, depth + 1); if (w !== undefined) out[String(key)] = w }
        return out
      }
      if (v instanceof Set || kind === "[object Set]") return Array.from(v, (item) => { const w = walk(item, depth + 1); return w === undefined ? null : w })
      if (ArrayBuffer.isView(v)) return Array.from(v.slice ? v.slice(0, 1000) : [], (n) => typeof n === "bigint" ? n + "n" : n)
      if (v instanceof ArrayBuffer) return "[ArrayBuffer " + v.byteLength + " bytes]"
      if (typeof v.toJSON === "function") {
        try { return walk(v.toJSON(), depth + 1) } catch {}
      }
      const out = {}
      for (const key of Object.keys(v)) {
        let item
        try { item = v[key] } catch (error) { item = "[Thrown: " + (error && error.message || error) + "]" }
        const w = walk(item, depth + 1)
        if (w !== undefined) out[key] = w
      }
      return out
    } finally {
      stack.delete(v)
    }
  }
  return { value: walk(value, 0) }
}
