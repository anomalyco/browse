// Browse's helpers for one frame. Evaluated with Runtime.evaluate in a Page.createIsolatedWorld context, so nothing
// here (globals, prototype patches, listeners) is visible to the page's own scripts. The Rust side substitutes the
// two placeholders below with js/naming.js and js/capture.js (generated from cli/src/snapshot).
(() => {
  const createNaming = __NAMING__
  const capture = __CAPTURE__
  // The DOM epoch for the snapshot settle: domQuiet counts mutations while it waits, then keeps counting (the tail)
  // until the next capture reads the epoch, so a change between the two shows as a different epoch.
  const dom = { epoch: 0, tail: null, timer: 0 }
  const domEpoch = () => {
    if (dom.tail) {
      if (dom.tail.takeRecords().length) dom.epoch++
      dom.tail.disconnect()
      dom.tail = null
      clearTimeout(dom.timer)
    }
    return dom.epoch
  }
  const armDomTail = () => {
    if (dom.tail) {
      if (dom.tail.takeRecords().length) dom.epoch++
      clearTimeout(dom.timer)
      dom.timer = setTimeout(domEpoch, 5000)
      return
    }
    if (typeof MutationObserver !== "function") return
    const observer = new MutationObserver(() => { dom.epoch++ })
    observer.observe(document, { childList: true, subtree: true, attributes: true, characterData: true })
    dom.tail = observer
    dom.timer = setTimeout(domEpoch, 5000)
  }
  const withEpoch = (epoch, result) => {
    if (result && typeof result === "object") {
      result.epoch = epoch
      // Keep observing mutations between a needsSettle capture and the follow-up domQuiet call so content rendered
      // in that gap is never missed by the epoch check.
      if (result.needsSettle) armDomTail()
    }
    return result
  }
  const quoted = (value) => {
    const short = value.length > 80 ? `${value.slice(0, 80)}...` : value
    return `"${short.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`
  }
  const hiddenFromAria = (element) => {
    for (let current = element; current; ) {
      if (current.closest("[aria-hidden='true' i]")) return true
      const treeRoot = current.getRootNode?.()
      current = typeof ShadowRoot !== "undefined" && treeRoot instanceof ShadowRoot ? treeRoot.host : null
    }
    const visible = element.checkVisibility?.({ visibilityProperty: true })
    if (visible !== undefined) return !visible
    const style = getComputedStyle(element)
    return style.display === "none" || style.visibility === "hidden"
  }
  // Input types a click activates (submits, toggles or opens a picker): never clicked just to focus them.
  const clickActivatedInputTypes = new Set(["button", "submit", "reset", "image", "checkbox", "radio", "file", "color", "range"])
  // Input types filled via keyboard input (matches injected-script.js kInputTypesToTypeInto, excluding "number"
  // which reports its own kind so synthetic-value drivers keep atomic insertText).
  const textInputTypes = new Set(["", "email", "password", "search", "tel", "text", "url"])
  const nextFrame = (timeout = 120) => new Promise((resolve) => {
    // A hidden tab may never run animation frames; a timer keeps the check from hanging.
    let frame
    const timer = setTimeout(() => {
      globalThis.cancelAnimationFrame?.(frame)
      resolve(false)
    }, timeout)
    frame = requestAnimationFrame(() => { clearTimeout(timer); resolve(true) })
  })
  // Unthrottled macrotask turn for hidden tabs (where Chrome pauses rAF and clamps setTimeout to ~1 Hz).
  const nextTask = () => typeof MessageChannel === "function"
    ? new Promise((resolve) => { const ch = new MessageChannel(); ch.port1.onmessage = () => resolve(); ch.port2.postMessage(null) })
    : Promise.resolve()
  // The rendered text of every open shadow root under `root`, nested ones included. innerText doesn't cross into
  // shadow roots, and gives an unrendered element's textContent, so hidden parts and display:contents wrappers are
  // checked here.
  const shadowText = (root, parts = []) => {
    const addNodes = (nodes) => {
      for (const node of nodes) {
        if (node.nodeType === Node.TEXT_NODE) {
          const range = document.createRange()
          range.selectNodeContents(node)
          if (range.getClientRects().length) parts.push(node.data)
        } else if (node.nodeType === Node.ELEMENT_NODE) {
          // A slot shows its light-DOM nodes (already in the body's text) or else its fallback content.
          if (node.localName === "slot" && node.assignedNodes().length) continue
          if (getComputedStyle(node).display === "contents") addNodes(node.childNodes)
          else if (node.checkVisibility?.() !== false) parts.push(node.innerText ?? "")
        }
      }
    }
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT)
    for (let element = walker.nextNode(); element; element = walker.nextNode()) {
      const shadow = element.shadowRoot
      if (!shadow) continue
      addNodes(shadow.childNodes)
      shadowText(shadow, parts)
    }
    return parts
  }
  // The text a selector value asks for: a quoted string, /regex/flags (its literal characters), or bare text.
  const selectorText = (value) => {
    const raw = value.trim()
    const quote = raw[0]
    if (quote === '"' || quote === "'" || quote === "`") {
      const end = raw.lastIndexOf(quote)
      const inner = end > 0 ? raw.slice(1, end) : raw.slice(1)
      return inner.replace(/\\(.)/g, "$1")
    }
    if (raw[0] === "/" && raw.lastIndexOf("/") > 0) {
      return raw.slice(1, raw.lastIndexOf("/")).replace(/\\([sSdDwWbB])/g, " ").replace(/\\(.)/g, "$1").replace(/[\^$.*+?()[\]{}|]/g, " ")
    }
    return raw
  }
  // The role and name (or text) a selector part asks for, or null when it asks for neither.
  const nearMissTarget = (engine, body) => {
    if (engine === "internal:role" || engine === "role") {
      const role = /^\s*([a-zA-Z-]+)/.exec(body)?.[1]
      if (!role) return null
      const name = /\[\s*name\s*=\s*((?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|\/(?:[^/\\]|\\.)*\/)[a-z]*|[^\]]*)\s*\]/.exec(body)?.[1]
      return { role: role.toLowerCase(), name: name == null ? null : selectorText(name.replace(/^(["'])(.*)\1[a-z]*$/s, "$1$2$1")) }
    }
    if (engine === "internal:text" || engine === "text" || engine === "internal:label" || engine === "label") {
      return { role: null, name: selectorText(body.replace(/^(["'])(.*)\1[a-z]*$/s, "$1$2$1")) }
    }
    if (engine === "internal:attr") {
      const match = /^\s*\[\s*(placeholder|alt|title|aria-label)\s*=\s*(.*?)\s*\]\s*$/s.exec(body)
      return match ? { role: null, name: selectorText(match[2].replace(/^(["'])(.*)\1[a-z]*$/s, "$1$2$1")) } : null
    }
    return null
  }
  // The roles whose names selectors usually target; naming.roleFor falls back to the tag name for everything else.
  const nearMissRoles = new Set(["button", "checkbox", "combobox", "dialog", "heading", "img", "link", "listbox", "menuitem", "menuitemcheckbox", "menuitemradio", "option", "radio", "searchbox", "slider", "spinbutton", "summary", "switch", "tab", "textbox", "treeitem"])
  const textKey = (text) => text.toLowerCase().replace(/\s+/g, " ").trim()
  // Edit distance from want to the closest stretch of have, plus a little for the rest of have, so "Mensajes" is
  // closest to "Mensaje" and still close to "Mensaje para Ana".
  const nameDistance = (want, full) => {
    const have = full.slice(0, 300)
    if (!want) return have.length / 100
    let previous = new Array(have.length + 1).fill(0)
    for (let i = 1; i <= want.length; i++) {
      const current = [i]
      for (let j = 1; j <= have.length; j++) {
        current[j] = Math.min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (want[i - 1] === have[j - 1] ? 0 : 1))
      }
      previous = current
    }
    return Math.min(...previous) + Math.abs(have.length - want.length) / 100
  }
  // How much of the element shows in the top-level viewport, or null when the observer doesn't answer in time.
  const viewportRatio = (element) => new Promise((resolve) => {
    const observer = new IntersectionObserver((entries) => {
      observer.disconnect()
      resolve(entries[0].intersectionRatio)
    })
    observer.observe(element)
    setTimeout(() => {
      observer.disconnect()
      resolve(null)
    }, 120)
  })
  const CLIP_OVERFLOW = /^(auto|scroll|hidden|clip)$/
  const flatParent = (e) => {
    if (e.assignedSlot) return e.assignedSlot
    if (e.parentElement) return e.parentElement
    if (e.parentNode && e.parentNode.nodeType === 11) return e.parentNode.host
    const root = e.getRootNode?.()
    return root && root.nodeType === 11 ? root.host : null
  }
  const deepElementFromPoint = (x, y) => {
    if (typeof document.elementFromPoint !== "function") return null
    let hit = document.elementFromPoint(x, y)
    while (hit?.shadowRoot && typeof hit.shadowRoot.elementFromPoint === "function") {
      const inner = hit.shadowRoot.elementFromPoint(x, y)
      if (!inner || inner === hit) break
      hit = inner
    }
    return hit
  }
  const hasCssTransform = (style) => {
    if (style.transform && style.transform !== "none") return true
    if (style.scale && style.scale !== "none") return true
    if (style.rotate && style.rotate !== "none") return true
    if (style.zoom && style.zoom !== "1" && style.zoom !== "normal" && style.zoom !== "100%") return true
    return false
  }
  const hasTransformedAncestor = (element) => {
    if (hasCssTransform(getComputedStyle(document.documentElement))) return true
    for (let p = flatParent(element); p && p !== document.documentElement; p = flatParent(p)) {
      if (hasCssTransform(getComputedStyle(p))) return true
    }
    return false
  }
  const isVerticalWritingMode = (style) => Boolean(style.writingMode && style.writingMode !== "horizontal-tb")
  // Synchronous full-visibility check used when the tab is hidden or IntersectionObserver times out.
  // Returns false when any ancestor is transformed/zoomed so unscaled clientWidth/clientHeight are never mixed with
  // transformed getBoundingClientRect() coordinates.
  const isFullyVisibleInViewport = (element) => {
    if (window !== window.top) return false
    const vw = document.documentElement.clientWidth || innerWidth
    const vh = document.documentElement.clientHeight || innerHeight
    const rect = element.getBoundingClientRect()
    if (rect.width <= 0 && rect.height <= 0) return false
    if (rect.top < -0.5 || rect.left < -0.5 || rect.bottom > vh + 0.5 || rect.right > vw + 0.5) return false
    // Check before breaking on `position: fixed`: a transformed ancestor establishes its containing block.
    if (hasTransformedAncestor(element)) return false
    const rootStyle = getComputedStyle(document.documentElement)
    const rootClipsBody = rootStyle.overflowY !== "visible" || rootStyle.overflowX !== "visible"
    let cur = element
    while (cur) {
      if (getComputedStyle(cur).position === "fixed") break
      const parent = flatParent(cur)
      if (!parent || parent === document.documentElement) break
      const style = getComputedStyle(parent)
      if (parent !== document.body || rootClipsBody) {
        const clipX = CLIP_OVERFLOW.test(style.overflowX) || CLIP_OVERFLOW.test(style.overflow)
        const clipY = CLIP_OVERFLOW.test(style.overflowY) || CLIP_OVERFLOW.test(style.overflow)
        if (clipX || clipY) {
          const cr = parent.getBoundingClientRect()
          if (clipX) {
            const left = cr.left + parent.clientLeft
            const right = Math.min(cr.right, left + parent.clientWidth)
            if (rect.left < left - 0.5 || rect.right > right + 0.5) return false
          }
          if (clipY) {
            const top = cr.top + parent.clientTop
            const bottom = Math.min(cr.bottom, top + parent.clientHeight)
            if (rect.top < top - 0.5 || rect.bottom > bottom + 0.5) return false
          }
        }
      }
      cur = parent
    }
    return true
  }
  // The part of box (viewport coordinates) left after clipping to the element's scrolling and overflow-clipping
  // ancestors' padding boxes, or null when they clip all of it. A tall editor inside a short scroll box shows only
  // the part inside the box, so the click point has to come from there.
  const clipToScrollers = (element, box) => {
    let { left, top, right, bottom } = box
    const rootStyle = getComputedStyle(document.documentElement)
    const rootClipsBody = rootStyle.overflowY !== "visible" || rootStyle.overflowX !== "visible"
    let cur = element
    while (cur) {
      if (getComputedStyle(cur).position === "fixed") break
      const root = cur.getRootNode?.()
      const parent = cur.assignedSlot || cur.parentElement || (root && root.nodeType === 11 ? root.host : null)
      if (!parent || parent === document.documentElement) break
      if (parent !== document.body || rootClipsBody) {
        const style = getComputedStyle(parent)
        const clipX = CLIP_OVERFLOW.test(style.overflowX) || CLIP_OVERFLOW.test(style.overflow)
        const clipY = CLIP_OVERFLOW.test(style.overflowY) || CLIP_OVERFLOW.test(style.overflow)
        if (clipX || clipY) {
          const cr = parent.getBoundingClientRect()
          if (clipX) {
            left = Math.max(left, cr.left + parent.clientLeft)
            right = Math.min(right, cr.left + parent.clientLeft + parent.clientWidth)
          }
          if (clipY) {
            top = Math.max(top, cr.top + parent.clientTop)
            bottom = Math.min(bottom, cr.top + parent.clientTop + parent.clientHeight)
          }
          if (right - left < 1 || bottom - top < 1) return null
        }
      }
      cur = parent
    }
    return { left, top, right, bottom }
  }
  const SCROLL_OVERFLOW = /(auto|scroll|overlay)/
  // Distance to scroll a container on one axis so [start, end] fits inside [boxStart, boxEnd], clamped to [minPos, maxPos].
  const scrollDeltaFor = (start, end, boxStart, boxEnd, pos, minPos, maxPos) => {
    if (start >= boxStart - 0.5 && end <= boxEnd + 0.5) return 0
    const size = end - start
    const boxSize = boxEnd - boxStart
    let delta = 0
    if (size <= boxSize) delta = (start + end) / 2 - (boxStart + boxEnd) / 2
    else if (start > boxStart + 0.5) delta = start - boxStart
    else if (end < boxEnd - 0.5) delta = end - boxEnd
    const lo = Math.min(0, minPos - pos)
    const hi = Math.max(0, maxPos - pos)
    return Math.max(lo, Math.min(hi, delta))
  }
  // A viewport point that delivers wheel events on `axis` ("x" or "y") directly to `element`, or null when `element`
  // is not wheel-eligible on that axis (e.g. overflow hidden/clip), is clipped/offscreen, or is covered/intercepted
  // by an iframe or an intervening nested scroller on that axis (descending open shadow roots). Optional `preferred`
  // ({ x, y }) is tried first, and still must pass the hit-test.
  const elementScrollPoint = (element, axis, anchor, preferred) => {
    if (!element || (axis !== "x" && axis !== "y")) return null
    const style = getComputedStyle(element)
    if (isVerticalWritingMode(style)) return null
    const scrollsOnAxis = (e, s, slop) =>
      axis === "x"
        ? SCROLL_OVERFLOW.test(s.overflowX) && e.scrollWidth > e.clientWidth + slop
        : SCROLL_OVERFLOW.test(s.overflowY) && e.scrollHeight > e.clientHeight + slop
    if (!scrollsOnAxis(element, style, 1)) return null
    const vw = document.documentElement.clientWidth || innerWidth
    const vh = document.documentElement.clientHeight || innerHeight
    if (vw <= 0 || vh <= 0) return null
    const hitsTarget = (x, y) => {
      if (!Number.isFinite(x) || !Number.isFinite(y) || x < 0 || x >= vw || y < 0 || y >= vh) return false
      const hit = deepElementFromPoint(x, y)
      if (!hit || hit.localName === "iframe") return false
      for (let e = hit; e; e = flatParent(e)) {
        if (e === element) return true
        // Reject any positive scroll range on an intervening scroller so even 1 px cannot steal the wheel.
        if (scrollsOnAxis(e, getComputedStyle(e), 0)) return false
      }
      return false
    }
    const first = Array.isArray(anchor) && Number.isFinite(anchor[0]) && Number.isFinite(anchor[1]) ? anchor : [0.5, 0.5]
    const rects = Array.from(element.getClientRects()).filter((r) => r.width > 0 && r.height > 0)
    for (const rect of rects) {
      const inView = { left: Math.max(rect.left, 0), top: Math.max(rect.top, 0), right: Math.min(rect.right, vw), bottom: Math.min(rect.bottom, vh) }
      if (inView.right - inView.left < 1 || inView.bottom - inView.top < 1) continue
      const shown = clipToScrollers(element, inView)
      if (!shown) continue
      if (preferred && Number.isFinite(preferred.x) && Number.isFinite(preferred.y)) {
        const px = Math.round(preferred.x), py = Math.round(preferred.y)
        if (px >= shown.left && px <= shown.right && py >= shown.top && py <= shown.bottom && hitsTarget(px, py)) {
          return { x: px, y: py }
        }
      }
      const w = shown.right - shown.left, h = shown.bottom - shown.top
      const points = [first]
      if (first[0] !== 0.5 || first[1] !== 0.5) points.push([0.5, 0.5])
      if (w >= 8 && h >= 8) {
        for (const fy of [0.3, 0.7, 0.15, 0.85]) for (const fx of [0.5, 0.25, 0.75]) points.push([fx, fy])
      }
      for (const [fx, fy] of points) {
        const x = Math.round(shown.left + w * fx)
        const y = Math.round(shown.top + h * fy)
        if (x < shown.left || x > shown.right || y < shown.top || y > shown.bottom) continue
        if (hitsTarget(x, y)) return { x, y }
      }
    }
    return null
  }
  // Nearest scrollable ancestor (below the document root) currently clipping `element` with room to scroll it closer.
  // Prefers one whose padding box is visible in the viewport (and outer scrollers), reporting a hit-tested `point`
  // (or null when covered/intercepted); when every clipping scroller is offscreen, returns the outermost one with
  // `box: null` so the page scrolls toward it.
  const clippingScroller = (element, preferred, anchor) => {
    const vw = document.documentElement.clientWidth || innerWidth
    const vh = document.documentElement.clientHeight || innerHeight
    const rect = element.getBoundingClientRect()
    if (rect.width <= 0 && rect.height <= 0) return null
    if (hasTransformedAncestor(element)) return null
    const docRoot = document.scrollingElement || document.documentElement
    const rootStyle = getComputedStyle(document.documentElement)
    const rootClipsBody = rootStyle.overflowY !== "visible" || rootStyle.overflowX !== "visible"
    let offscreen = null
    let cur = element
    while (cur) {
      if (getComputedStyle(cur).position === "fixed") break
      const parent = flatParent(cur)
      if (!parent || parent === document.documentElement || parent === docRoot) break
      if (parent !== document.body || rootClipsBody) {
        const style = getComputedStyle(parent)
        const scrollsX = SCROLL_OVERFLOW.test(style.overflowX) && parent.scrollWidth > parent.clientWidth + 1
        const scrollsY = SCROLL_OVERFLOW.test(style.overflowY) && parent.scrollHeight > parent.clientHeight + 1
        if (scrollsX || scrollsY) {
          if (isVerticalWritingMode(style)) return null
          const cr = parent.getBoundingClientRect()
          const left = cr.left + parent.clientLeft
          const top = cr.top + parent.clientTop
          const right = left + parent.clientWidth
          const bottom = top + parent.clientHeight
          const maxX = Math.max(0, parent.scrollWidth - parent.clientWidth)
          const rtl = style.direction === "rtl"
          const minLeft = rtl && maxX > 0 ? -maxX : 0
          const maxLeft = rtl ? 0 : maxX
          const maxY = Math.max(0, parent.scrollHeight - parent.clientHeight)
          const dx = scrollsX ? scrollDeltaFor(rect.left, rect.right, left, right, parent.scrollLeft, minLeft, maxLeft) : 0
          const dy = scrollsY ? scrollDeltaFor(rect.top, rect.bottom, top, bottom, parent.scrollTop, 0, maxY) : 0
          if (Math.abs(dx) >= 1 || Math.abs(dy) >= 1) {
            const inView = { left: Math.max(left, 0), top: Math.max(top, 0), right: Math.min(right, vw), bottom: Math.min(bottom, vh) }
            const shown = inView.right - inView.left >= 4 && inView.bottom - inView.top >= 4 ? clipToScrollers(parent, inView) : null
            const box = shown && shown.right - shown.left >= 4 && shown.bottom - shown.top >= 4
              ? { x: shown.left, y: shown.top, width: shown.right - shown.left, height: shown.bottom - shown.top }
              : null
            let point = null
            if (box) {
              const axis = Math.abs(dy) >= 1 ? "y" : "x"
              point = elementScrollPoint(parent, axis, anchor, preferred)
              if (point && Math.abs(dx) >= 1 && Math.abs(dy) >= 1) {
                const other = elementScrollPoint(parent, "x", anchor, point)
                if (!other || other.x !== point.x || other.y !== point.y) point = null
              }
            }
            const entry = {
              dx,
              dy,
              rect: { x: left, y: top, width: right - left, height: bottom - top },
              box,
              point,
              hidden: document.visibilityState === "hidden",
            }
            if (entry.box) return entry
            offscreen = entry
          }
        }
      }
      cur = parent
    }
    return offscreen
  }
  const rectOf = (element) => {
    const r = element.getBoundingClientRect()
    return { x: r.left, y: r.top, width: r.width, height: r.height }
  }
  // Rows of lookalike refs (one "Delete" button per row): for each element, the highest ancestor below body that holds
  // it and no other lookalike, with its text. A list drawn by index keeps its row elements and writes the next item into
  // them, so the button reads the same while its row now reads as another row did. Rows with very long text are skipped
  // (the lookalikes sit far apart).
  const ROW_TEXT_MAX = 2000
  const rowText = (row) => (row.textContent || "").replace(/\s+/g, " ").trim()
  const lookalikeRows = (elements) => {
    const counts = new Map()
    for (const element of elements) {
      for (let parent = element.parentElement; parent && parent !== document.body; parent = parent.parentElement) {
        counts.set(parent, (counts.get(parent) ?? 0) + 1)
      }
    }
    return elements.map((element) => {
      let row = null
      for (let parent = element.parentElement; parent && parent !== document.body && counts.get(parent) === 1; parent = parent.parentElement) {
        row = parent
      }
      if (!row) return null
      const text = rowText(row)
      return text.length > ROW_TEXT_MAX ? null : { row: new WeakRef(row), text }
    })
  }

  return {
    inj: undefined,

    // Compact snapshot capture (today's snapshot()).
    capture(settings) {
      return withEpoch(domEpoch(), capture(settings))
    },
    captureWithin(element, settings) {
      return withEpoch(domEpoch(), capture(element, settings))
    },
    // A within root given as a snapshot ref, resolved as actions resolve it (selector chains through shadow roots
    // included). { refStatus } when it doesn't resolve to one element.
    captureRef(id, role, name, selector, settings) {
      const found = this.refResolve(id, role, name, selector)
      if (typeof found === "string") return { refStatus: found }
      return withEpoch(domEpoch(), capture(found, settings))
    },
    // A within root given as a Playwright selector: the only match, else the first visible one with a note, as the
    // CSS path in capture does. null when nothing matches.
    captureSelector(selector, settings) {
      const matches = this.queryAll(selector)
      if (matches.length === 0) return null
      const visible = (element) => element.checkVisibility?.({ visibilityProperty: true }) ?? true
      const root = matches.length === 1 ? matches[0] : (matches.find(visible) ?? matches[0])
      const result = withEpoch(domEpoch(), capture(root, settings))
      if (matches.length > 1) {
        const which = visible(root) ? "the first visible one" : "the first (none is visible)"
        result.notes = [`within "${selector}" matched ${matches.length} elements; showing ${which}`, ...(result.notes || [])]
      }
      return result
    },

    // Selectors (Playwright syntax through the injected script).
    queryAll(selector, root) {
      const inj = this.inj
      return inj.querySelectorAll(inj.parseSelector(selector), root || document)
    },
    // The element, "none", or "multiple:<count>:<preview>|<preview>".
    query(selector, strict, root) {
      const matches = this.queryAll(selector, root)
      if (matches.length === 0) return "none"
      if (strict && matches.length > 1) {
        const previews = matches.slice(0, 4).map((element) => this.inj.previewNode(element))
        return `multiple:${matches.length}:${previews.join("\n")}`
      }
      return matches[0]
    },
    count(selector) {
      return this.queryAll(selector).length
    },
    // What the page has instead, for a selector that matched nothing: { role, items: [{ role, name, ref }] } with up
    // to 5 elements of the selector's role (closest name first), or with the selector's name or text on other roles
    // when the role has none. ref is the last snapshot's ref for the element, if it had one. null when the selector
    // names no role or text to compare (CSS, xpath, test ids).
    nearMisses(selector) {
      const parts = this.inj.parseSelector(selector).parts
      const last = parts[parts.length - 1]
      if (!last || typeof last.body !== "string") return null
      const target = nearMissTarget(last.name, last.body)
      if (!target) return null
      const naming = createNaming()
      const refs = new Map()
      for (const [id, ref] of this.refElements ?? []) {
        const element = ref.deref()
        if (element && element.isConnected) refs.set(element, id)
      }
      const describe = (element, role, distance) => ({ role, name: naming.identityNameFor(element, role) || "", ref: refs.get(element) ?? null, distance })
      const want = target.name == null ? null : textKey(target.name)
      const rank = (list) => list
        .sort((a, b) => a.distance - b.distance)
        .slice(0, 5)
        .map(({ role, name, ref }) => ({ role, name, ref }))
      if (target.role) {
        let sameRole = []
        try {
          sameRole = this.queryAll(`internal:role=${target.role}`)
        } catch {}
        if (sameRole.length > 0) {
          return {
            role: target.role,
            items: rank(sameRole.slice(0, 500).map((element) => {
              const item = describe(element, target.role, 0)
              item.distance = want == null ? 0 : nameDistance(want, textKey(item.name))
              return item
            })),
          }
        }
      }
      if (!want) return { role: target.role, items: [] }
      // Elements of any role whose name is close to the one the selector asked for.
      const close = []
      const all = this.queryAll("*")
      for (let index = 0; index < all.length && index < 5000; index++) {
        const element = all[index]
        const role = naming.roleFor(element)
        if (!nearMissRoles.has(role) || hiddenFromAria(element)) continue
        const name = naming.identityNameFor(element, role) || ""
        if (!name) continue
        const distance = nameDistance(want, textKey(name))
        if (distance <= Math.max(1, Math.floor(want.length / 3))) close.push({ role, name, ref: refs.get(element) ?? null, distance })
      }
      return { role: target.role, items: rank(close) }
    },

    // Snapshot refs: the elements matching the ref's selector that still have its role and exact name and are not
    // hidden from assistive technology.
    refMatches(role, name, selector) {
      const naming = createNaming()
      const bySelector = selector.includes(" >> ") ? this.queryAll(selector) : Array.from(document.querySelectorAll(selector))
      const sameRole = role == null ? bySelector : bySelector.filter((element) => naming.roleFor(element) === role)
      const matches = role == null
        ? sameRole
        : sameRole.filter((element) => !hiddenFromAria(element) && (name == null || naming.identityNameFor(element, role) === name))
      return { naming, sameRole, matches }
    },
    // Remembers the element behind each ref of a snapshot (weakly, in this world only, invisible to the page), so a
    // ref keeps meaning that element even when a lookalike is inserted before it. With merge (a find snapshot, which
    // shows part of the page), the refs it didn't show keep the elements they meant, never looked up again.
    rememberRefs(refs, merge) {
      const kept = new Map()
      const keptRows = new Map()
      const keptTwins = new Set()
      for (const [id, ref] of merge ? this.refElements ?? [] : []) {
        // A ref that had lookalikes stays remembered even once its element is collected: it never falls back to them.
        const twin = this.refTwins?.has(id)
        if (twin) keptTwins.add(id)
        // Keep disconnected WeakRefs too so refResolve still sees the original element was replaced.
        if (!twin && !ref.deref()) continue
        kept.set(id, ref)
        if (this.refRows?.has(id)) keptRows.set(id, this.refRows.get(id))
      }
      this.refElements = kept
      this.refRows = keptRows
      this.refTwins = keptTwins
      // This snapshot's refs that share a role and name with another of its refs, by role and name.
      const lookalikes = new Map()
      // Whether the page has more than one visible element with a ref's tag, role and name, so a snapshot scoped to part
      // of the page (within, find) still knows its ref had lookalikes elsewhere. Counted once per tag and role, checking
      // the role before the costlier visibility and name, and stopping at 2. Lookalikes inside shadow roots aren't seen.
      const pageNames = new Map()
      const naming = createNaming()
      const hasPageTwin = (element, role, name) => {
        const key = `${element.localName}\n${role}`
        if (!pageNames.has(key)) {
          const counts = new Map()
          for (const other of document.querySelectorAll(element.localName)) {
            if (naming.roleFor(other) !== role || hiddenFromAria(other)) continue
            const otherName = naming.identityNameFor(other, role) ?? ""
            counts.set(otherName, Math.min(2, (counts.get(otherName) ?? 0) + 1))
          }
          pageNames.set(key, counts)
        }
        return (pageNames.get(key).get(name ?? "") ?? 0) > 1
      }
      for (const ref of refs) {
        this.refElements.delete(ref.id)
        this.refRows.delete(ref.id)
        this.refTwins.delete(ref.id)
        try {
          const { matches } = this.refMatches(ref.role, ref.name, ref.selector)
          if (matches.length !== 1) continue
          this.refElements.set(ref.id, new WeakRef(matches[0]))
          if (ref.role == null) continue
          if (hasPageTwin(matches[0], ref.role, naming.identityNameFor(matches[0], ref.role))) this.refTwins.add(ref.id)
          const key = `${ref.role}\n${ref.name ?? ""}`
          if (!lookalikes.has(key)) lookalikes.set(key, [])
          lookalikes.get(key).push({ id: ref.id, element: matches[0] })
        } catch {}
      }
      for (const group of lookalikes.values()) {
        if (group.length < 2) continue
        for (const item of group) this.refTwins.add(item.id)
        const rows = lookalikeRows(group.map((item) => item.element))
        // Shared by the group's rows: what each row read at the snapshot.
        const texts = new Set(rows.filter(Boolean).map((row) => row.text))
        group.forEach((item, index) => {
          if (rows[index]) this.refRows.set(item.id, { ...rows[index], texts })
        })
      }
      return this.refElements.size
    },
    // True when the ref's snapshot showed lookalikes of it (one "Delete" per row) and its element has left the page
    // since. Any lookalike left is another item's, so the ref is gone rather than replaced.
    refLostTwin(id, remembered) {
      return Boolean(this.refTwins?.has(id)) && !remembered?.isConnected
    },
    // True when the page reused the remembered element of a lookalike ref for another item: the element left its row,
    // or its row now reads as another row of the group read at the snapshot (the items shifted, as in a list drawn by
    // index after a delete). Other edits inside the row (a progress label, a timer) don't count.
    refMoved(id, element) {
      const entry = this.refRows?.get(id)
      if (!entry) return false
      const row = entry.row.deref()
      if (!row || !row.isConnected || !row.contains(element)) return true
      const text = rowText(row)
      return text !== entry.text && entry.texts.has(text)
    },
    // The element, "hidden" (a match exists but is hidden), "none", or "multiple:<count>:<preview>\n<preview>" when
    // browse can't tell which element the ref meant. The remembered element wins while it is in the page; only when
    // it is gone does the ref fall back to its role, name and selector.
    refResolve(id, role, name, selector) {
      const naming = createNaming()
      const remembered = this.refElements?.get(id)?.deref()
      if (remembered && remembered.isConnected) {
        if (role == null) return remembered
        if (naming.roleFor(remembered) !== role || (name != null && naming.identityNameFor(remembered, role) !== name)) return "none"
        if (this.refMoved(id, remembered)) return "none"
        return hiddenFromAria(remembered) ? "hidden" : remembered
      }
      if (this.refLostTwin(id, remembered)) return "none"
      const { sameRole, matches } = this.refMatches(role, name, selector)
      const preview = (list) => list.slice(0, 4).map((element) => {
        const elementRole = naming.roleFor(element)
        const label = elementRole ? `${elementRole} ${quoted(naming.identityNameFor(element, elementRole) || "")}` : element.localName
        const html = element.outerHTML.replace(/\s+/g, " ")
        return `${label}: ${html.length > 100 ? html.slice(0, 100) + "…" : html}`
      }).join("\n")
      if (matches.length > 1) return `multiple:${matches.length}:${preview(matches)}`
      if (matches.length === 1) {
        // The original element was replaced: accept the new one only when nothing else reads the same.
        if (remembered && role != null) {
          const local = matches[0].localName
          const lookalikes = Array.from(document.querySelectorAll(local)).filter((element) => naming.roleFor(element) === role && !hiddenFromAria(element) && (name == null || naming.identityNameFor(element, role) === name))
          if (lookalikes.length > 1) return `multiple:${lookalikes.length}:${preview(lookalikes)}`
        }
        return matches[0]
      }
      if (role != null && sameRole.some(hiddenFromAria)) return "hidden"
      return "none"
    },
    // The first element for a snapshot selector (CSS, or a `host >> inner` chain through shadow roots).
    first(selector) {
      if (selector.includes(" >> ")) return this.queryAll(selector)[0] ?? "none"
      return document.querySelector(selector) ?? "none"
    },
    refStale(id, role, name, selector) {
      const naming = createNaming()
      const was = name === "" ? `unnamed ${role}` : `${role} ${quoted(name ?? "")}`
      const remembered = this.refElements?.get(id)?.deref()
      if (remembered && remembered.isConnected && this.refMoved(id, remembered)) {
        return `ref ${id} is stale: ${was} is still on the page, but the page reused its row for another item; call snapshot again`
      }
      if (this.refLostTwin(id, remembered)) return `ref ${id} is stale: ${was} is gone; the page removed or re-rendered it; call snapshot again`
      const bySelector = selector.includes(" >> ") ? this.queryAll(selector) : Array.from(document.querySelectorAll(selector))
      const current = bySelector.length === 1 ? bySelector[0] : undefined
      const change = current
        ? naming.roleFor(current) === role
          ? `now reads ${quoted(naming.identityNameFor(current, role))}`
          : `is now ${naming.roleFor(current)} ${quoted(naming.identityNameFor(current, naming.roleFor(current)))}`
        : bySelector.length === 0
        ? "is gone; the page removed or re-rendered it"
        : `is gone; its selector now matches ${bySelector.length} other elements`
      return `ref ${id} is stale: ${was} ${change}; call snapshot again`
    },

    // Aria snapshot (Playwright's AI mode) with editable values redacted, as cli/src/snapshot/aria-snapshot.ts does.
    ariaSnapshot(element, options) {
      const restore = this.redact()
      try {
        return this.inj.ariaSnapshotJSON(element || document.body || document.documentElement, { mode: "ai", ...options })
      } finally {
        restore()
      }
    },
    renderAria(json) {
      return this.inj.__renderYaml(json)
    },
    ariaRef(ref) {
      const matches = this.queryAll(`aria-ref=${ref}`)
      return matches[0] ?? "none"
    },
    // How an iframe reads in an aria snapshot: its title (or aria-label, name, src host) and src host.
    iframeInfo(element) {
      const text = (value) => (value ?? "").trim()
      let src = ""
      const raw = element.getAttribute("src")
      if (raw) {
        try {
          const url = new URL(raw, document.baseURI)
          src = url.host || url.protocol.replace(/:$/, "")
        } catch {}
      }
      const name = text(element.getAttribute("title")) || text(element.getAttribute("aria-label")) || text(element.getAttribute("name"))
      return { name: name || src || "frame", src }
    },
    // The root for a within selector: the only match, else the first visible one. "none" when nothing matches.
    pickRoot(selector) {
      const matches = this.queryAll(selector)
      if (matches.length <= 1) return matches[0] ?? "none"
      return matches.find((element) => element.checkVisibility?.({ visibilityProperty: true }) ?? true) ?? matches[0]
    },
    redact() {
      // Patches this world's prototypes only: the page's world keeps its own.
      const nonTextInputTypes = new Set(["button", "checkbox", "file", "hidden", "image", "radio", "reset", "submit"])
      const editableNameAttributes = new Set(["alt", "aria-description", "aria-describedby", "aria-label", "aria-labelledby", "aria-placeholder", "placeholder", "title"])
      const valueAttributes = new Set(["aria-valuenow", "aria-valuetext", "value"])
      const valueRoles = new Set(["meter", "progressbar", "scrollbar", "separator", "slider", "spinbutton"])
      const readOnlyAutocompleteTokens = new Set(["current-password", "new-password", "one-time-code", "cc-number", "cc-csc", "cc-exp", "cc-exp-month", "cc-exp-year"])
      const saved = {
        inputValue: Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value"),
        textareaValue: Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value"),
        nodeValue: Object.getOwnPropertyDescriptor(Node.prototype, "nodeValue"),
        textContent: Object.getOwnPropertyDescriptor(Node.prototype, "textContent"),
        innerText: Object.getOwnPropertyDescriptor(HTMLElement.prototype, "innerText"),
        getAttribute: Object.getOwnPropertyDescriptor(Element.prototype, "getAttribute"),
      }
      const getAttribute = (element, name) => saved.getAttribute.value.call(element, name)
      // The DOM holds still while redaction is on, so each node's answers are worked out once per redact().
      const explicitStates = new WeakMap()
      const explicitEditableState = (element) => {
        if (explicitStates.has(element)) return explicitStates.get(element)
        let state
        const value = getAttribute(element, "contenteditable")
        if (value !== null) {
          const normalized = value.trim().toLowerCase()
          if (normalized === "false") state = false
          else if (normalized === "" || normalized === "true" || normalized === "plaintext-only") state = true
        }
        explicitStates.set(element, state)
        return state
      }
      const composedParent = (node) => {
        if (node.parentNode) return node.parentNode
        const treeRoot = node.getRootNode?.()
        return treeRoot instanceof ShadowRoot ? treeRoot.host : null
      }
      const editableSubtrees = new WeakMap()
      const isInEditableSubtree = (node) => {
        let current = node.nodeType === Node.TEXT_NODE ? node.parentNode : node
        if (!current) return false
        const known = editableSubtrees.get(current)
        if (known !== undefined) return known
        const walked = []
        let editable = false
        while (current) {
          const cached = editableSubtrees.get(current)
          if (cached !== undefined) {
            editable = cached
            break
          }
          walked.push(current)
          if (current instanceof Element) {
            const explicit = explicitEditableState(current)
            if (explicit !== undefined) {
              editable = explicit
              break
            }
            if (current instanceof HTMLElement && current.isContentEditable) {
              editable = true
              break
            }
          }
          current = composedParent(current)
        }
        for (const visited of walked) editableSubtrees.set(visited, editable)
        return editable
      }
      const isEditableDescendant = (element) => explicitEditableState(element) !== true && isInEditableSubtree(element)
      const isNativeTextControl = (element) => element instanceof HTMLTextAreaElement
        || (element instanceof HTMLInputElement && !nonTextInputTypes.has(element.type))
      const isReadOnlyTextControl = (element) => {
        if (!isNativeTextControl(element) || !element.readOnly) return false
        if (element instanceof HTMLInputElement && element.type === "password") return false
        const autocomplete = getAttribute(element, "autocomplete")
        return autocomplete === null || !autocomplete.trim().toLowerCase().split(/\s+/).some((token) => readOnlyAutocompleteTokens.has(token))
      }
      const isValueRole = (element) => {
        const role = getAttribute(element, "role")
        return role !== null && role.trim().toLowerCase().split(/\s+/).some((candidate) => valueRoles.has(candidate))
      }
      const hasRedactedText = (node) => isInEditableSubtree(node)
        || (node.nodeType === Node.TEXT_NODE && node.parentElement && isNativeTextControl(node.parentElement))
      Object.defineProperty(HTMLInputElement.prototype, "value", {
        ...saved.inputValue,
        get() { return isNativeTextControl(this) && !isReadOnlyTextControl(this) ? "" : saved.inputValue.get.call(this) },
      })
      Object.defineProperty(HTMLTextAreaElement.prototype, "value", {
        ...saved.textareaValue,
        get() { return isReadOnlyTextControl(this) ? saved.textareaValue.get.call(this) : "" },
      })
      Object.defineProperty(Node.prototype, "nodeValue", {
        ...saved.nodeValue,
        get() { return this.nodeType === Node.TEXT_NODE && hasRedactedText(this) ? "" : saved.nodeValue.get.call(this) },
      })
      Object.defineProperty(Node.prototype, "textContent", {
        ...saved.textContent,
        get() { return (this instanceof Element && isNativeTextControl(this)) || hasRedactedText(this) ? "" : saved.textContent.get.call(this) },
      })
      Object.defineProperty(HTMLElement.prototype, "innerText", {
        ...saved.innerText,
        get() { return isNativeTextControl(this) || isInEditableSubtree(this) ? "" : saved.innerText.get.call(this) },
      })
      Object.defineProperty(Element.prototype, "getAttribute", {
        ...saved.getAttribute,
        value(name) {
          const attribute = String(name).toLowerCase()
          if (valueAttributes.has(attribute)
            && (isValueRole(this) || isInEditableSubtree(this)
              || (isNativeTextControl(this) && (attribute !== "value" || !isReadOnlyTextControl(this))))) return null
          if (editableNameAttributes.has(attribute) && isEditableDescendant(this)) return null
          return saved.getAttribute.value.call(this, name)
        },
      })
      return () => {
        Object.defineProperty(HTMLInputElement.prototype, "value", saved.inputValue)
        Object.defineProperty(HTMLTextAreaElement.prototype, "value", saved.textareaValue)
        Object.defineProperty(Node.prototype, "nodeValue", saved.nodeValue)
        Object.defineProperty(Node.prototype, "textContent", saved.textContent)
        Object.defineProperty(HTMLElement.prototype, "innerText", saved.innerText)
        Object.defineProperty(Element.prototype, "getAttribute", saved.getAttribute)
      }
    },

    // Element descriptions for results: `button "Save"`.
    describe(element) {
      const naming = createNaming()
      if (!(element instanceof Element)) return "node"
      const role = naming.roleFor(element)
      const name = naming.accessibleName(element)
      return name ? `${role} ${quoted(name)}` : role
    },
    kind(element) {
      if (element instanceof HTMLSelectElement) return element.multiple ? "select-multiple" : "select"
      if (element instanceof HTMLInputElement) {
        const type = element.type.toLowerCase()
        if (type === "checkbox" || type === "radio" || type === "file" || type === "number") return type
        return textInputTypes.has(type) ? "text-input" : "other"
      }
      if (element instanceof HTMLTextAreaElement) return "textarea"
      if (element instanceof HTMLElement && element.isContentEditable) return "contenteditable"
      const role = element.getAttribute?.("role")
      if (role === "checkbox" || role === "switch" || role === "radio" || role === "menuitemcheckbox" || role === "menuitemradio") return "checkbox"
      if (element instanceof HTMLLabelElement && element.control) return this.kind(element.control)
      return "other"
    },
    isFrameOwner(element) {
      return element instanceof HTMLIFrameElement || element instanceof HTMLFrameElement
    },
    // A selector for an <iframe> or <frame> in hints, checked to match only it the way browse's selectors read it: by
    // id, title or name, else its position among the page's frames of that kind. null when none can be trusted.
    frameSelector(element) {
      const tag = element.localName
      // A bare "frame" piece means "enter the frame" in a chain: never suggest one.
      const base = tag === "frame" ? "css=frame" : tag
      const only = (selector) => {
        try {
          const matches = this.queryAll(selector)
          return matches.length === 1 && matches[0] === element
        } catch {
          return false
        }
      }
      const candidates = []
      if (element.id && /^[A-Za-z_][\w-]*$/.test(element.id)) candidates.push(`${tag}#${element.id}`)
      for (const attribute of ["title", "name"]) {
        const value = element.getAttribute(attribute)
        if (value) candidates.push(`${tag}[${attribute}=${JSON.stringify(value)}]`)
      }
      let all = []
      try {
        all = this.queryAll(base)
      } catch {}
      const index = all.indexOf(element)
      if (index >= 0) candidates.push(all.length === 1 ? base : `${base} >> nth=${index}`)
      return candidates.find(only) ?? null
    },

    // Actionability. "ok", "notconnected", or the first missing state: "visible", "enabled", "editable", "stable".
    async checkStates(element, states) {
      if (!element.isConnected) return "notconnected"
      for (const state of states) {
        if (state === "stable") continue
        const result = this.inj.elementState(element, state)
        if (result.received === "error:notconnected") return "notconnected"
        if (!result.matches) return state
      }
      if (states.includes("stable")) {
        const target = this.inj.retarget(element, "no-follow-label")
        if (!target) return "notconnected"
        let last = rectOf(target)
        if (document.visibilityState === "visible") {
          for (let count = 0; count < 2; count++) {
            await nextFrame()
            if (!target.isConnected) return "notconnected"
            const now = rectOf(target)
            if (now.x !== last.x || now.y !== last.y || now.width !== last.width || now.height !== last.height) return "stable"
            last = now
          }
        } else {
          // Chrome pauses rAF and clamps setTimeout to ~1 Hz on hidden tabs; yield one unthrottled task instead.
          await nextTask()
          if (!target.isConnected) return "notconnected"
          const now = rectOf(target)
          if (now.x !== last.x || now.y !== last.y || now.width !== last.width || now.height !== last.height) return "stable"
        }
      }
      return "ok"
    },
    // Centers the element unless it is already fully in view (clipping scroll containers and iframes included).
    // Returns false when skipped, "moved" when the element shifted inside this frame, or "called" when
    // scrollIntoView ran without moving it locally (an ancestor frame may still have scrolled).
    async scrollIntoView(element) {
      if (document.visibilityState === "visible") {
        // Focus-emulated background tabs report "visible" while throttling IntersectionObserver past its timeout;
        // fall back to the synchronous check only when it timed out (null), never for 0 or partial ratios.
        const ratio = await viewportRatio(element)
        if (ratio === 1 || (ratio === null && isFullyVisibleInViewport(element))) return false
      } else if (isFullyVisibleInViewport(element)) {
        return false
      }
      const before = rectOf(element)
      element.scrollIntoView({ block: "center", inline: "center", behavior: "instant" })
      const after = rectOf(element)
      return Math.hypot(before.x - after.x, before.y - after.y) >= 0.5 ? "moved" : "called"
    },
    // The least scrolling that brings the element into view, so what is on screen with it mostly stays (drag brings its
    // source back this way after scrolling to the target).
    scrollIntoViewNearest(element) {
      element.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" })
    },
    // A point inside the element in this frame's viewport coordinates, or null when it has no box in the viewport.
    clickPoint(element, position) {
      const rects = Array.from(element.getClientRects()).filter((rect) => rect.width > 0 && rect.height > 0)
      const viewport = { width: document.documentElement.clientWidth || innerWidth, height: document.documentElement.clientHeight || innerHeight }
      if (rects.length === 0) return null
      if (position) {
        const box = element.getBoundingClientRect()
        return { x: box.left + position.x, y: box.top + position.y, inViewport: true, viewport }
      }
      // Prefer a box that shows inside its scroll containers; one that only shows in the viewport (an absolutely
      // positioned popup escaping an overflow parent, say) is the fallback.
      let fallback = null
      for (const rect of rects) {
        const inView = { left: Math.max(rect.left, 0), top: Math.max(rect.top, 0), right: Math.min(rect.right, viewport.width), bottom: Math.min(rect.bottom, viewport.height) }
        if (inView.right - inView.left < 1 || inView.bottom - inView.top < 1) continue
        fallback = fallback || inView
        const shown = clipToScrollers(element, inView)
        if (shown) {
          const { left, top, right, bottom } = shown
          return { x: (left + right) / 2, y: (top + bottom) / 2, width: right - left, height: bottom - top, inViewport: true, viewport }
        }
      }
      if (fallback) {
        const { left, top, right, bottom } = fallback
        return { x: (left + right) / 2, y: (top + bottom) / 2, width: right - left, height: bottom - top, inViewport: true, viewport }
      }
      const rect = rects[0]
      return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2, width: rect.width, height: rect.height, inViewport: false, viewport }
    },
    rect(element) {
      return rectOf(element)
    },
    // "done" or a description of the element that would receive the click instead.
    hitTest(element, x, y) {
      const target = this.inj.retarget(element, "button-link")
      if (!target || !target.isConnected) return "notconnected"
      const result = this.inj.expectHitTarget({ x, y }, target)
      if (result === "done") return "done"
      // A <label> for this control placed over it (a floating label): clicking the label focuses or activates the
      // control, so it is not covering it. Look in the element's own root, shadow DOM included.
      const root = element.getRootNode()
      const hit = root && typeof root.elementFromPoint === "function" ? root.elementFromPoint(x, y) : null
      const label = hit && typeof hit.closest === "function" ? hit.closest("label") : null
      if (label && label.control && (label.control === target || label.control === element)) return "done"
      return result.hitTargetDescription
    },
    // Where the iframe's content box starts in this document's viewport, and how much a CSS transform on the iframe
    // (or its ancestors) scales its content: a point at (x, y) in the frame is at (x * scaleX, y * scaleY) from there.
    frameOffset(element) {
      const rect = element.getBoundingClientRect()
      const style = getComputedStyle(element)
      const scaleX = element.offsetWidth > 0 && rect.width > 0 ? rect.width / element.offsetWidth : 1
      const scaleY = element.offsetHeight > 0 && rect.height > 0 ? rect.height / element.offsetHeight : 1
      return {
        x: rect.left + (element.clientLeft + parseFloat(style.paddingLeft || "0")) * scaleX,
        y: rect.top + (element.clientTop + parseFloat(style.paddingTop || "0")) * scaleY,
        scaleX,
        scaleY,
      }
    },
    viewport() {
      return { width: document.documentElement.clientWidth || innerWidth, height: document.documentElement.clientHeight || innerHeight, scrollX, scrollY }
    },

    // Input preparation.
    fill(element, value, selectOnly) {
      if (selectOnly) {
        const target = this.inj.retarget(element, "follow-label")
        if (!target) return "error:notconnected"
        if (
          target.nodeName.toLowerCase() === "input" &&
          typeof target.type === "string" &&
          ["color", "date", "time", "datetime-local", "month", "range", "week"].includes(target.type.toLowerCase())
        ) {
          return "needsvalue"
        }
      }
      return this.inj.fill(element, value)
    },
    focus(element) {
      return this.inj.focusNode(element, true)
    },
    // Focuses a field for typing. A field that wasn't focused gets its caret at the end, so typed text appends;
    // a focused one keeps its caret and selection.
    focusForTyping(element) {
      const target = this.inj.retarget(element, "follow-label") || element
      let active = document.activeElement
      while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement
      if (active === target) return "ok"
      const result = this.inj.focusNode(target, false)
      if (result !== "done") return result
      this.caretToEnd(target)
      return "ok"
    },
    // Puts the caret after the field's text (inputs, textareas, contenteditable).
    caretToEnd(element) {
      const target = this.inj.retarget(element, "follow-label") || element
      try {
        if ((target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) && typeof target.value === "string") {
          const end = target.value.length
          target.setSelectionRange(end, end)
        } else if (target.isContentEditable) {
          const range = document.createRange()
          range.selectNodeContents(target)
          range.collapse(false)
          const selection = target.ownerDocument.getSelection()
          selection.removeAllRanges()
          selection.addRange(range)
        }
      } catch {}
    },
    // Whether a person would click the element to type into it: text fields, textareas and contenteditable. A click
    // on a button, link, checkbox or select activates it, so press/type focus those without one.
    isTextEntry(element) {
      const target = this.inj.retarget(element, "follow-label") || element
      if (target instanceof HTMLTextAreaElement) return true
      if (target instanceof HTMLInputElement) return !clickActivatedInputTypes.has(target.type.toLowerCase())
      return target.isContentEditable === true
    },
    // Whether a fill result may show the value: not for passwords and one-time codes.
    isSecret(element) {
      const target = this.inj.retarget(element, "follow-label") || element
      if (!(target instanceof HTMLInputElement)) return false
      return target.type.toLowerCase() === "password" || /one-time-code|password/.test(target.autocomplete || "")
    },
    optionLabels(element) {
      const select = this.inj.retarget(element, "follow-label")
      if (!(select instanceof HTMLSelectElement)) return []
      return Array.from(select.options).slice(0, 50).map((option) => ({ value: option.value, label: option.label || option.text, disabled: option.disabled }))
    },
    selectText(element) {
      return this.inj.selectText(element)
    },
    isChecked(element) {
      const result = this.inj.elementState(element, "checked")
      return result.matches
    },
    selectOptions(element, options) {
      const select = this.inj.retarget(element, "follow-label")
      if (!select || !select.isConnected) return "error:notconnected"
      // InjectedScript.selectOptions only checks the matched option, so a disabled select (or one inside a disabled
      // fieldset) would still change. Throw instead of returning a new status string: v0.5.1/v0.5.2 callers treat
      // unknown strings as success, while a thrown error fails closed on every driver version.
      if (select instanceof HTMLSelectElement && select.matches(":disabled")) {
        throw new Error("The select is disabled")
      }
      return this.inj.selectOptions(element, options)
    },
    fileInput(element) {
      const target = this.inj.retarget(element, "follow-label")
      if (target instanceof HTMLInputElement && target.type.toLowerCase() === "file") return target
      return "not-file-input"
    },
    // Checks a file input before browse hands it paths on disk; the same statuses uploadFinish returns.
    uploadCheck(input, count) {
      if (count > 1 && !input.multiple) return "not-multiple"
      if (input.disabled) return "disabled"
      return "ok"
    },
    // What a probe input holds now, and proof each file opens: the caller awaits this promise. null when a file can't
    // be read (a path on another filesystem), so browse copies instead.
    async uploadFiles(input) {
      const files = []
      for (const file of Array.from(input.files || [])) {
        try {
          await file.slice(0, 1).arrayBuffer()
        } catch {
          return null
        }
        files.push({ name: file.name, size: file.size, lastModified: file.lastModified })
      }
      return files
    },
    // The text of a file input's first file: the page reading a nonce browse just wrote proves it sees this filesystem.
    async uploadText(input) {
      const file = input.files && input.files[0]
      if (!file) return null
      try {
        return await file.text()
      } catch {
        return null
      }
    },
    // A detached file input for probing paths; browse never inserts it into the page.
    uploadProbeInput() {
      const input = document.createElement("input")
      input.type = "file"
      input.multiple = true
      return input
    },
    // Uploads as in-memory files (like Playwright's setInputFiles with buffers): the bytes arrive in base64 chunks,
    // then become File objects assigned through a DataTransfer, with input and change events.
    uploadChunk(id, base64) {
      this.uploads = this.uploads || new Map()
      const binary = atob(base64)
      const bytes = new Uint8Array(binary.length)
      for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i)
      if (!this.uploads.has(id)) this.uploads.set(id, [])
      this.uploads.get(id).push(bytes)
    },
    uploadFinish(input, files) {
      const uploads = this.uploads || new Map()
      try {
        const check = this.uploadCheck(input, files.length)
        if (check !== "ok") return check
        const transfer = new DataTransfer()
        for (const file of files) {
          transfer.items.add(new File(uploads.get(file.id) || [], file.name, { type: file.mime, lastModified: file.lastModified }))
        }
        input.files = transfer.files
        input.dispatchEvent(new Event("input", { bubbles: true, composed: true }))
        input.dispatchEvent(new Event("change", { bubbles: true }))
        return "ok"
      } finally {
        for (const file of files) uploads.delete(file.id)
      }
    },
    uploadAbort(ids) {
      for (const id of ids) this.uploads?.delete(id)
    },
    // The focused element, through shadow roots; true when it is `element` (or inside it, or a label's control).
    isFocused(element, requireDocumentFocus = false) {
      const target = element instanceof HTMLLabelElement && element.control ? element.control : element
      let active = document.activeElement
      while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement
      // A frame can retain its active element after the browser has moved focus elsewhere.
      if (requireDocumentFocus) return active === target && document.hasFocus()
      return !!active && (active === target || target.contains(active))
    },
    activeElementIsEditable() {
      let active = document.activeElement
      while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement
      if (!active || active === document.body) return false
      return active instanceof HTMLInputElement || active instanceof HTMLTextAreaElement || active.isContentEditable === true
    },

    // Scrolling.
    scrollState(element) {
      const hidden = document.visibilityState === "hidden"
      const target = element || document.scrollingElement || document.documentElement
      const style = getComputedStyle(target)
      const rtl = style.direction === "rtl"
      const vertical = isVerticalWritingMode(style)
      const x = element ? element.scrollLeft : scrollX
      const y = element ? element.scrollTop : scrollY
      return { x, y, width: target.scrollWidth, height: target.scrollHeight, clientWidth: target.clientWidth, clientHeight: target.clientHeight, hidden, rtl, vertical }
    },
    // Scroll positions of the element, every ancestor (through shadow hosts) and the page, so a wheel over the
    // element counts as moved whichever of them it scrolled. With `includeTarget`, also reports synchronous
    // `visible` and the nearest clipping scrollable ancestor (`scroller`) for wheel-first scrolling.
    scrollChain(element, includeTarget, preferred, anchor) {
      const xs = [], ys = []
      for (let e = element; e; e = e.assignedSlot || e.parentElement || e.getRootNode?.()?.host) {
        if (e === document.documentElement || e === document.body) continue
        xs.push(e.scrollLeft), ys.push(e.scrollTop)
      }
      xs.push(scrollX), ys.push(scrollY)
      if (!includeTarget) return { x: xs, y: ys }
      return { x: xs, y: ys, visible: isFullyVisibleInViewport(element), scroller: clippingScroller(element, preferred, anchor) }
    },
    // A viewport point over the page's own scroller, not inside a nested scrollable area; null when none is found.
    // Optional `preferred` ({ x, y }) is tried first when comfortably inside the viewport; optional `anchor`
    // ([fx, fy]) is tried before the default [0.5, 0.5] and fallback grid.
    pageScrollPoint(preferred, anchor) {
      const root = document.scrollingElement || document.documentElement
      const nested = (element) => {
        for (let e = element; e && e !== root && e !== document.body && e !== document.documentElement; e = flatParent(e)) {
          const style = getComputedStyle(e)
          const scrollsY = SCROLL_OVERFLOW.test(style.overflowY) && e.scrollHeight > e.clientHeight + 1
          const scrollsX = SCROLL_OVERFLOW.test(style.overflowX) && e.scrollWidth > e.clientWidth + 1
          if (scrollsY || scrollsX) return true
        }
        return false
      }
      const width = innerWidth, height = innerHeight
      const ok = (x, y) => {
        const element = deepElementFromPoint(x, y)
        return Boolean(element && element.localName !== "iframe" && !nested(element))
      }
      if (preferred && Number.isFinite(preferred.x) && Number.isFinite(preferred.y)) {
        const x = Math.round(preferred.x), y = Math.round(preferred.y)
        const mx = Math.min(24, width * 0.1), my = Math.min(24, height * 0.1)
        if (x >= mx && x < width - mx && y >= my && y < height - my && ok(x, y)) return { x, y }
      }
      const first = Array.isArray(anchor) && Number.isFinite(anchor[0]) && Number.isFinite(anchor[1]) ? anchor : [0.5, 0.5]
      const points = [first]
      if (first[0] !== 0.5 || first[1] !== 0.5) points.push([0.5, 0.5])
      for (const fy of [0.3, 0.7, 0.15, 0.85]) for (const fx of [0.5, 0.25, 0.75, 0.1, 0.9]) points.push([fx, fy])
      for (const [fx, fy] of points) {
        const x = Math.round(width * fx), y = Math.round(height * fy)
        if (ok(x, y)) return { x, y }
      }
      return null
    },
    elementScrollPoint,
    scrollTo(element, edge) {
      const target = element || document.scrollingElement || document.documentElement
      const style = getComputedStyle(target)
      const maxX = Math.max(0, target.scrollWidth - target.clientWidth)
      const negX = isVerticalWritingMode(style) ? style.writingMode.endsWith("-rl") : style.direction === "rtl"
      const minLeft = negX && maxX > 0 ? -maxX : 0
      const maxLeft = negX ? 0 : maxX
      if (edge === "top") target.scrollTo({ top: 0, behavior: "instant" })
      else if (edge === "bottom") target.scrollTo({ top: target.scrollHeight, behavior: "instant" })
      else if (edge === "left") target.scrollTo({ left: minLeft, behavior: "instant" })
      else if (edge === "right") target.scrollTo({ left: maxLeft, behavior: "instant" })
    },

    // Whether code parses as an async function body; compiling runs nothing. null when a policy blocks compiling.
    parses(body) {
      try {
        new (Object.getPrototypeOf(async function () {}).constructor)(body)
        return true
      } catch (error) {
        return error instanceof SyntaxError ? false : null
      }
    },

    // Page state.
    async nextFrame(timeout) {
      // A background tab can miss frames even on a visible workspace.
      const visible = document.visibilityState === "visible"
      if (await nextFrame(timeout)) return true
      return visible && document.visibilityState === "visible" ? false : "hidden"
    },
    // status and redirects come from the navigation timing entry (redirectCount only counts same-origin redirects);
    // Chrome's error page reports the HTTP status or net error it shows.
    frameInfo() {
      const info = { url: location.href, origin: location.origin, title: document.title, readyState: document.readyState, platform: navigator.platform, contentType: document.contentType }
      const entry = performance.getEntriesByType?.("navigation")?.[0]
      if (entry?.responseStatus) info.status = entry.responseStatus
      if (entry?.redirectCount) info.redirects = entry.redirectCount
      if (location.protocol === "chrome-error:") {
        const text = document.body?.innerText || ""
        info.errorPage = true
        const http = /HTTP ERROR (\d{3})/.exec(text)
        if (http) info.status = Number(http[1])
        const net = /\b(ERR_[A-Z_]+)\b/.exec(text)
        if (net) info.netError = `net::${net[1]}`
      }
      return info
    },
    // Like Playwright's text=: whitespace-normalized, case-insensitive substring unless exact. The body's innerText
    // leaves out open shadow roots (text= looks inside them), so their rendered text is added.
    hasText(text, exact) {
      const body = document.body
      if (!body) return false
      const content = [body.innerText || "", ...shadowText(document)].join("\n")
      if (exact) return content.includes(text)
      const normalize = (value) => value.replace(/\s+/g, " ").trim().toLowerCase()
      return normalize(content).includes(normalize(text))
    },
    // Resolves once the document is quiet for `quietMs`, or after `maxMs` at most.
    quiet(quietMs, maxMs) {
      return new Promise((resolve) => {
        let quietTimer = setTimeout(done, quietMs)
        const maxTimer = setTimeout(done, maxMs)
        const observer = new MutationObserver(() => {
          clearTimeout(quietTimer)
          quietTimer = setTimeout(done, Math.min(quietMs, 55))
        })
        function done() {
          observer.disconnect()
          clearTimeout(quietTimer)
          clearTimeout(maxTimer)
          resolve(true)
        }
        if (document.body) observer.observe(document.body, { childList: true, subtree: true, attributes: true })
        else done()
      })
    },

    // Resolves with { epoch } once the document (text included) has not changed for `quietMs`, or after `maxMs` at
    // most. It keeps counting changes until the next capture, which reports the epoch it ran at.
    domQuiet(quietMs, maxMs) {
      if (document.visibilityState !== "visible") {
        // On a hidden tab without focus emulation, Chrome throttles setTimeout to ~1 Hz. Arm the tail observer and
        // let the Rust settle loop wait out quietMs using an unthrottled sleep instead.
        armDomTail()
        return Promise.resolve({ epoch: dom.epoch, hidden: true, scripts: Boolean(document.scripts?.length) })
      }
      domEpoch()
      return new Promise((resolve) => {
        let finished = false
        const observer = new MutationObserver(() => {
          dom.epoch++
          if (finished) return
          clearTimeout(quietTimer)
          quietTimer = setTimeout(done, quietMs)
        })
        let quietTimer = setTimeout(done, quietMs)
        const maxTimer = setTimeout(done, maxMs)
        function done() {
          if (finished) return
          finished = true
          clearTimeout(quietTimer)
          clearTimeout(maxTimer)
          if (observer.takeRecords().length) dom.epoch++
          domEpoch()
          dom.tail = observer
          dom.timer = setTimeout(domEpoch, 5000)
          resolve({ epoch: dom.epoch })
        }
        observer.observe(document, { childList: true, subtree: true, attributes: true, characterData: true })
      })
    },

    // Bot-challenge probe (cli/src/execute/challenge-detection.ts).
    probe(selectors) {
      const body = document.body
      const text = body ? body.innerText ?? "" : ""
      const matched = []
      const visible = []
      for (const selector of selectors) {
        let element = null
        try { element = document.querySelector(selector) } catch { element = null }
        if (!element) continue
        matched.push(selector)
        const rect = element.getBoundingClientRect()
        if (rect.width > 0 && rect.height > 0) visible.push(selector)
      }
      return {
        url: location.href,
        title: document.title.slice(0, 300),
        text: text.slice(0, 3000),
        textLength: text.length,
        scriptSrcs: Array.from(document.scripts, (script) => script.src).filter(Boolean).slice(0, 50),
        selectors: matched,
        visibleSelectors: visible,
      }
    },

    // WebMCP (cli/src/execute/webmcp.ts).
    // A method's source, so it can run in the page's main world for WebMCP polyfills the isolated world can't see.
    methodSource(name) {
      return String(this[name])
    },
    webmcpList() {
      const context = document.modelContext ?? navigator.modelContext
      if (!context?.getTools) return null
      return Promise.resolve(context.getTools()).then((tools) => tools
        .filter((tool) => !("window" in tool) || tool.window === window)
        .map((tool) => {
          let inputSchema = tool.inputSchema
          if (typeof inputSchema === "string") {
            try { inputSchema = JSON.parse(inputSchema) } catch { inputSchema = undefined }
          }
          return {
            name: typeof tool.name === "string" ? tool.name : "",
            ...(typeof tool.title === "string" ? { title: tool.title } : {}),
            description: typeof tool.description === "string" ? tool.description : "",
            ...(inputSchema === undefined ? {} : { inputSchema }),
            ...(tool.annotations ? {
              annotations: {
                readOnly: Boolean(tool.annotations.readOnlyHint ?? tool.annotations.readOnly),
                untrustedContent: Boolean(tool.annotations.untrustedContentHint ?? tool.annotations.untrustedContent),
                consequential: Boolean(tool.annotations.consequentialHint ?? tool.annotations.consequential),
              },
            } : {}),
            ...(typeof tool.origin === "string" ? { origin: tool.origin } : {}),
          }
        }))
    },
    webmcpCall(name, inputJson) {
      const isInputEncodingError = (error) => {
        const message = typeof error === "object" && error !== null && "message" in error ? String(error.message) : String(error)
        return message.includes("parameter 2 is not of type 'object'") || message.includes("Failed to parse input arguments")
      }
      const context = document.modelContext ?? navigator.modelContext
      if (!context?.getTools) throw new Error("WebMCP is not available on this page")
      return Promise.resolve(context.getTools()).then(async (tools) => {
        const tool = tools.filter((candidate) => !("window" in candidate) || candidate.window === window)
          .find((candidate) => candidate.name === name)
        if (!tool) throw new Error(`WebMCP tool ${JSON.stringify(name)} is not registered in this frame`)
        const input = JSON.parse(inputJson)
        let result
        if (context.executeTool) {
          try {
            result = await context.executeTool(tool, input)
          } catch (error) {
            if (!isInputEncodingError(error)) throw error
            result = await context.executeTool(tool, inputJson)
          }
        } else if (context.invokeTool) {
          result = await context.invokeTool(name, input)
        } else {
          throw new Error("WebMCP tool execution is not available on this page")
        }
        if (typeof result !== "string") return result ?? null
        try { return JSON.parse(result) } catch { return result }
      })
    },
  }
})()
