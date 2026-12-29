import { snapshotNamingInBrowser, type SnapshotNaming } from "./naming.ts"
import type { SnapshotCaptureResult, SnapshotCaptureSettings, SnapshotEntry } from "./types.ts"

// Self-contained browser evaluation script: serialized via Function.prototype.toString() into page.evaluate().
// Do not reference module-level runtime imports inside captureSnapshotInBrowser; browserCapture passes `naming`.
const captureSnapshotInBrowser = (
  rootOrSettings: Element | SnapshotCaptureSettings,
  locatorSettings: SnapshotCaptureSettings | undefined,
  naming: SnapshotNaming,
): SnapshotCaptureResult => {
  type BrowserEntry = SnapshotEntry
  const settings = locatorSettings ?? rootOrSettings as SnapshotCaptureSettings

  const truncate = (value: string, maxLength: number): string => {
    if (value.length <= maxLength) return value
    const prefix = value.slice(0, maxLength + 1)
    const boundary = prefix.lastIndexOf(" ")
    return `${prefix.slice(0, boundary >= Math.floor(maxLength * 0.6) ? boundary : maxLength).trimEnd()}...`
  }
  const quote = (value: string): string => value.replace(/\\/g, "\\\\").replace(/"/g, '\\"')
  const {
    normalize,
    styleOf,
    isVisible,
    visibleAssociatedLabel,
    explicitAriaName,
    labelledName,
    safeText,
    accessibleName,
    roleFor,
    identityNameFor,
  } = naming
  const isRowCell = (child: Element): boolean => {
    const local = child.localName
    if (local === "th" || local === "td") return true
    const role = child.getAttribute("role")
    return role === "columnheader" || role === "rowheader" || role === "cell" || role === "gridcell"
  }
  const isColumnHeaderCell = (child: Element): boolean =>
    child.localName === "th" || child.getAttribute("role") === "columnheader"
  const isAnyHeaderCell = (child: Element): boolean => {
    if (child.localName === "th") return true
    const role = child.getAttribute("role")
    return role === "columnheader" || role === "rowheader"
  }
  const tableHeaderRowsCache = new WeakMap<Element, ReadonlyArray<{ readonly row: Element; readonly headers: readonly string[] }>>()
  const headerRowFor = (table: Element, currentRow: Element): { readonly row: Element; readonly headers: readonly string[] } | undefined => {
    let cached = tableHeaderRowsCache.get(table)
    if (!cached) {
      const found: Array<{ readonly row: Element; readonly headers: readonly string[] }> = []
      const rows = table.querySelectorAll("tr, [role='row']")
      for (let i = 0; i < rows.length && found.length < 2; i++) {
        const row = rows[i]!
        const rowCells: Element[] = []
        let allColHeaders = true
        let hasScopedColHeader = false
        for (let child = row.firstElementChild; child; child = child.nextElementSibling) {
          if (!isRowCell(child)) continue
          rowCells.push(child)
          const isCol = isColumnHeaderCell(child)
          if (!isCol) allColHeaders = false
          if (child.getAttribute("role") === "columnheader" || (child.localName === "th" && child.getAttribute("scope")?.toLowerCase() === "col")) {
            hasScopedColHeader = true
          }
        }
        if (rowCells.length > 0 && (allColHeaders || hasScopedColHeader)) {
          const headers: string[] = []
          for (let child = row.firstElementChild; child; child = child.nextElementSibling) {
            if (isColumnHeaderCell(child)) headers.push(safeText(child))
          }
          found.push({ row, headers })
        }
      }
      cached = found
      tableHeaderRowsCache.set(table, cached)
    }
    return cached[0]?.row === currentRow ? cached[1] : cached[0]
  }
  const structuralName = (element: Element, role: string): string => {
    const labelled = labelledName(element)
    if (labelled) return labelled
    if (element instanceof HTMLFieldSetElement) return normalize(element.querySelector(":scope > legend")?.textContent ?? "")
    if (element instanceof HTMLTableElement) return normalize(element.caption?.textContent ?? "")
    if (element instanceof HTMLDetailsElement) return normalize(element.querySelector(":scope > summary")?.textContent ?? "")
    if (role === "dialog" || role === "alertdialog" || role === "group") {
      const headingSelector = "h1, h2, h3, h4, h5, h6, [role='heading' i]"
      let heading: Element | null = null
      const findHeading = (child: Element): boolean | void => {
        if (skippedDeepTags.has(child.localName)) return
        if (child.matches(headingSelector)) {
          heading = child
          return false
        }
        return forEachFlatChild(child, findHeading)
      }
      forEachFlatChild(element, findHeading)
      const found = heading as Element | null
      return found ? (safeText(found) || normalize(found.textContent ?? "")) : ""
    }
    if (role === "code") return normalize(element.textContent ?? "")
    if (role === "row") {
      const cells: Element[] = []
      const headerCells: Element[] = []
      for (let child = element.firstElementChild; child; child = child.nextElementSibling) {
        if (!isRowCell(child)) continue
        cells.push(child)
        if (isAnyHeaderCell(child)) headerCells.push(child)
      }
      const values = cells.map((cell) => safeText(cell))
      if (values.length === 0) return safeText(element)
      const table = element.closest("table, [role='table'], [role='grid']")
      const headerRow = table ? headerRowFor(table, element) : undefined
      if (headerRow) {
        const headers = headerRow.headers
        if (headers.length === values.length && headers.every(Boolean)) {
          // The header row prints as its own line above, so a data row carries only its values. When it won't print
          // (hidden, or outside a `within` root), each value keeps its column name.
          const headerShown = isVisible(headerRow.row) && Boolean(root && containsFlat(root, headerRow.row))
          return headerShown ? values.join(" | ") : values.map((value, index) => `${headers[index]}: ${value}`).join(" | ")
        }
      }
      if (headerCells.length === cells.length) return values.join(" | ")
      if (headerCells.length > 0) {
        const headers = headerCells.map((cell) => safeText(cell)).filter(Boolean)
        const data = cells.filter((cell) => !headerCells.includes(cell)).map((cell) => safeText(cell)).filter(Boolean)
        return headers.length === 1 && data.length > 0 ? `${headers[0]}: ${data.join(" | ")}` : values.join(" | ")
      }
      return values.join(" | ")
    }
    if (role === "listitem") return safeText(element)
    return ""
  }
  const isShadowRoot = (node: unknown): node is ShadowRoot =>
    typeof ShadowRoot !== "undefined" && node instanceof ShadowRoot
  const isSlotElement = (node: unknown): node is HTMLSlotElement =>
    typeof HTMLSlotElement !== "undefined" && node instanceof HTMLSlotElement
  const forEachFlatChild = (node: Element | ShadowRoot, visit: (child: Element) => boolean | void): boolean => {
    if (isSlotElement(node)) {
      const assigned = node.assignedNodes()
      if (assigned.length > 0) {
        for (const item of assigned) {
          if (item instanceof Element && visit(item) === false) return false
        }
        return true
      }
    }
    const container = node instanceof Element && node.shadowRoot ? node.shadowRoot : node
    for (let child = container.firstElementChild; child; child = child.nextElementSibling) {
      if (visit(child) === false) return false
    }
    return true
  }
  const parentElementOrHost = (node: Element | null): Element | null => {
    if (!node) return null
    if (node.parentElement) return node.parentElement
    const rootNode = node.getRootNode?.()
    return isShadowRoot(rootNode) ? rootNode.host : null
  }
  const flatParentElement = (node: Element | null): Element | null =>
    node ? (node.assignedSlot ?? parentElementOrHost(node)) : null
  const containsFlat = (ancestor: Element, node: Element | null): boolean => {
    if (!node) return false
    if (ancestor.contains?.(node)) return true
    for (let current: Element | null = node; current; current = flatParentElement(current)) {
      if (current === ancestor) return true
    }
    return false
  }
  const closestDeep = (element: Element, selector: string): Element | null => {
    let current: Element | null = element
    while (current) {
      if (current.matches?.(selector)) return current
      current = flatParentElement(current)
    }
    return null
  }
  const skippedDeepTags = new Set(["script", "style", "noscript", "template"])
  const querySelectorAllDeep = (scope: Element | Document | ShadowRoot, selector: string): Element[] => {
    if (!scope.children) {
      return Array.from(scope.querySelectorAll(selector))
    }
    const results: Element[] = []
    const visit = (node: Element | Document | ShadowRoot) => {
      for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
        if (skippedDeepTags.has(child.localName)) continue
        if (child.matches(selector)) results.push(child)
        if (child.shadowRoot) visit(child.shadowRoot)
        if (child.firstElementChild) visit(child)
      }
    }
    if (scope instanceof Element && scope.shadowRoot) visit(scope.shadowRoot)
    visit(scope)
    return results
  }
  let autoScopedMain = false
  let rootNote: string | undefined
  const root = rootOrSettings instanceof Element
    ? rootOrSettings
    : (() => {
        if (settings.rootSelector) {
          const matches = Array.from(document.querySelectorAll(settings.rootSelector))
          if (matches.length === 1) return matches[0]!
          // Only a `within` selector is forgiven; a ref root must still identify exactly one element.
          if (!settings.reportRootFallback) {
            throw new Error(`snapshot within expects exactly one match for selector: ${settings.rootSelector}; got ${matches.length}`)
          }
          const firstMatch = matches.find(isVisible) ?? matches[0]
          if (firstMatch) {
            rootNote = `within "${settings.rootSelector}" matched ${matches.length} elements; showing the first`
            return firstMatch
          }
          rootNote = `within "${settings.rootSelector}" matched nothing; showing the whole page`
          return (document.body ?? document.documentElement) as Element | null
        }
        const fallbackRoot = (document.body ?? document.documentElement) as Element | null
        if (!fallbackRoot) return null
        const isInertOrAriaHidden = (element: Element): boolean => {
          if (closestDeep(element, "[aria-hidden='true' i]")) return true
          if ((styleOf(element) as CSSStyleDeclaration & { interactivity?: string }).interactivity === "inert") return true
          // A native :modal dialog escapes ancestor [inert] (and shields its own subtree), unless inert itself.
          for (let current: Element | null = element; current; current = flatParentElement(current)) {
            if (current.hasAttribute("inert")) return true
            if (current.matches?.(":modal")) break
          }
          return false
        }
        const dialogs = querySelectorAllDeep(document, "dialog, [role='dialog' i], [role='alertdialog' i]")
          .filter((dialog) => isVisible(dialog) && !isInertOrAriaHidden(dialog))
        const modals = dialogs.filter((dialog) =>
          dialog.matches(":modal, [aria-modal='true' i]") || Boolean(closestDeep(dialog, "[data-focus-lock-disabled='false']")),
        )
        if (modals.length === 1) return modals[0]!
        if (modals.length > 1) {
          type HitTree = (Document | ShadowRoot) & {
            elementFromPoint?: (x: number, y: number) => Element | null
            elementsFromPoint?: (x: number, y: number) => Element[]
          }
          const maxModalHitTest = 32
          const maxModalOverlap = 16
          const innermostOf = (candidates: Element[]): Element[] => {
            if (candidates.length <= 1) return candidates
            const candidateSet = new Set(candidates)
            const hasDescendant = new Set<Element>()
            const visited = new Set<Element>()
            for (const dialog of candidates) {
              for (let current = flatParentElement(dialog); current && !visited.has(current); current = flatParentElement(current)) {
                visited.add(current)
                if (candidateSet.has(current)) hasDescendant.add(current)
              }
            }
            const innermost = candidates.filter((dialog) => !hasDescendant.has(dialog))
            return innermost.length > 0 ? innermost : candidates
          }
          const deepElementFromPoint = (x: number, y: number): Element | null => {
            let tree: HitTree = document
            let hit: Element | null = null
            while (true) {
              const next: Element | null = tree.elementFromPoint?.(x, y) ?? null
              if (!next || next === hit) return hit
              hit = next
              if (!hit.shadowRoot) return hit
              tree = hit.shadowRoot
            }
          }
          const retargetTo = (target: Element, rootNode: Node): Element => {
            const chain = new Set<Node>()
            for (let r: Node | null = rootNode; r; r = isShadowRoot(r) ? r.host.getRootNode() : null) chain.add(r)
            let current = target
            while (true) {
              const r = current.getRootNode()
              if (chain.has(r) || !isShadowRoot(r)) return current
              current = r.host
            }
          }
          const pickTopmost = (candidates: Element[]): Element[] => {
            if (candidates.length <= 1) return candidates
            const preFiltered = candidates.length > maxModalHitTest
            let pool = preFiltered ? innermostOf(candidates) : candidates
            if (pool.length <= 1 || pool.length > maxModalHitTest || typeof document.elementFromPoint !== "function") {
              return preFiltered ? pool : innermostOf(pool)
            }
            const vw = window.innerWidth || document.documentElement.clientWidth
            const vh = window.innerHeight || document.documentElement.clientHeight
            const clippedRects = new Map<Element, { left: number; right: number; top: number; bottom: number }>()
            const centerUnoccluded = new Set<Element>()
            const poolSet = new Set(pool)
            const hitsAnyCandidate = (hit: Element | null): boolean => {
              for (let current = hit; current; current = flatParentElement(current)) {
                if (poolSet.has(current)) return true
              }
              return false
            }
            const surviving = pool.filter((dialog) => {
              const rect = dialog.getBoundingClientRect()
              const left = Math.max(0, rect.left)
              const right = Math.min(vw, rect.right)
              const top = Math.max(0, rect.top)
              const bottom = Math.min(vh, rect.bottom)
              if (right <= left || bottom <= top) return false
              clippedRects.set(dialog, { left, right, top, bottom })
              const hit = deepElementFromPoint((left + right) / 2, (top + bottom) / 2)
              if (hit !== null && containsFlat(dialog, hit)) {
                centerUnoccluded.add(dialog)
                return true
              }
              // Keep dialogs whose center is covered only by an unrelated overlay until overlap comparison runs.
              return !hitsAnyCandidate(hit)
            })
            if (surviving.length > 0) pool = surviving
            pool = innermostOf(pool)
            const exposedCache = new Map<Element, boolean>()
            const isExposed = (dialog: Element): boolean => {
              if (centerUnoccluded.has(dialog)) return true
              const cached = exposedCache.get(dialog)
              if (cached !== undefined) return cached
              const r = clippedRects.get(dialog)
              if (!r) return false
              const mx = (r.left + r.right) / 2
              const my = (r.top + r.bottom) / 2
              const qx = (r.right - r.left) / 4
              const qy = (r.bottom - r.top) / 4
              const dx = Math.min(2, qx)
              const dy = Math.min(2, qy)
              const points: ReadonlyArray<readonly [number, number]> = [
                [mx, r.top + dy], [mx, r.bottom - dy], [r.left + dx, my], [r.right - dx, my],
                [r.left + qx, r.top + qy], [r.right - qx, r.top + qy], [r.left + qx, r.bottom - qy], [r.right - qx, r.bottom - qy],
              ]
              const exposed = points.some(([px, py]) => {
                const hit = deepElementFromPoint(px, py)
                return hit !== null && containsFlat(dialog, hit)
              })
              exposedCache.set(dialog, exposed)
              return exposed
            }
            if (pool.length > 1 && pool.length <= maxModalOverlap) {
              // Partially overlapping siblings can both pass their own center-point probe; compare paint order at the
              // center of each overlapping pair's viewport-clipped intersection.
              const occluded = new Set<Element>()
              const markOccluded = (winner: Element, loser: Element) => {
                // A dialog completely covered by an unrelated overlay must not eliminate an exposed sibling.
                if (!isExposed(winner) && isExposed(loser)) return
                occluded.add(loser)
              }
              const compareInStack = (stack: Element[], selfIdx: number, other: Element, selfRoot: Node): number => {
                const otherTarget = retargetTo(other, selfRoot)
                let first = -1
                let last = -1
                for (let k = 0; k < stack.length; k++) {
                  const el = stack[k]!
                  if (el === otherTarget || containsFlat(other, el)) {
                    if (first < 0) first = k
                    last = k
                  }
                }
                if (first < 0) return 0
                if (last < selfIdx) return 1
                if (first > selfIdx) return -1
                return 0
              }
              for (let i = 0; i < pool.length; i++) {
                const a = pool[i]!
                const ra = clippedRects.get(a)
                if (!ra) continue
                for (let j = i + 1; j < pool.length; j++) {
                  const b = pool[j]!
                  const rb = clippedRects.get(b)
                  if (!rb) continue
                  const left = Math.max(ra.left, rb.left)
                  const right = Math.min(ra.right, rb.right)
                  const top = Math.max(ra.top, rb.top)
                  const bottom = Math.min(ra.bottom, rb.bottom)
                  if (right <= left || bottom <= top) continue
                  const x = (left + right) / 2
                  const y = (top + bottom) / 2
                  const aRoot = a.getRootNode() as HitTree
                  const bRoot = b.getRootNode() as HitTree
                  const aStack = aRoot.elementsFromPoint?.(x, y)
                  const bStack = aRoot === bRoot ? aStack : bRoot.elementsFromPoint?.(x, y)
                  if (aStack && bStack) {
                    const aIdx = aStack.findIndex((el) => containsFlat(a, el))
                    const bIdx = bStack.findIndex((el) => containsFlat(b, el))
                    if (aIdx < 0 || bIdx < 0) continue
                    const topHit = deepElementFromPoint(x, y)
                    if (topHit && containsFlat(a, topHit)) { exposedCache.set(a, true); occluded.add(b); continue }
                    if (topHit && containsFlat(b, topHit)) { exposedCache.set(b, true); occluded.add(a); continue }
                    if (aRoot === bRoot) {
                      if (aIdx < bIdx) markOccluded(a, b)
                      else if (bIdx < aIdx) markOccluded(b, a)
                      continue
                    }
                    const cmp = compareInStack(aStack, aIdx, b, aRoot) || -compareInStack(bStack, bIdx, a, bRoot)
                    if (cmp < 0) markOccluded(a, b)
                    else if (cmp > 0) markOccluded(b, a)
                  } else {
                    const topHit = deepElementFromPoint(x, y)
                    if (topHit && containsFlat(a, topHit)) occluded.add(b)
                    else if (topHit && containsFlat(b, topHit)) occluded.add(a)
                  }
                }
              }
              if (occluded.size > 0 && occluded.size < pool.length) {
                pool = pool.filter((dialog) => !occluded.has(dialog))
              }
            }
            if (pool.length > 1) {
              const exposed = pool.filter(isExposed)
              if (exposed.length > 0) pool = exposed
            }
            if (pool.length > 1) {
              const unoccluded = pool.filter((dialog) => centerUnoccluded.has(dialog))
              if (unoccluded.length > 0) pool = unoccluded
            }
            return pool
          }
          const nearestNativeModal = (element: Element): Element | null => {
            for (let current = flatParentElement(element); current; current = flatParentElement(current)) {
              if (current.matches?.(":modal")) return current
            }
            return null
          }
          // Native :modal dialogs sit in the top layer and block dialogs outside them, but not ARIA modals nested inside.
          const native = modals.filter((dialog) => dialog.matches(":modal"))
          if (native.length > 0) {
            const topNative = pickTopmost(native)
            if (topNative.length === 1) {
              const activeNative = topNative[0]!
              const nested = modals.filter((dialog) => !dialog.matches(":modal") && nearestNativeModal(dialog) === activeNative)
              if (nested.length === 0) return activeNative
              const topNested = pickTopmost(nested)
              return topNested.length === 1 ? topNested[0]! : activeNative
            }
          } else {
            const pool = pickTopmost(modals)
            if (pool.length === 1) return pool[0]!
          }
        }
        const isOpenListboxOrMenu = (menu: Element): boolean => {
          if (!isVisible(menu)) return false
          if (menu.getAttribute("aria-label") === "slider" || menu.getAttribute("aria-roledescription") === "carousel") return false
          const items = Array.from(menu.querySelectorAll("[role='option'], [role^='menuitem']")).filter(isVisible)
          return items.length > 0 && !items.some((item) => item.getAttribute("role") === "option" && item.querySelector?.("a[href], button"))
        }
        const portalMenus = Array.from(document.querySelectorAll("[role='listbox'], [role='menu']")).filter(isOpenListboxOrMenu)
        // A main the page switched off (inert or aria-hidden, e.g. behind a full-screen game or app) isn't what the
        // user is looking at, so it doesn't scope the snapshot.
        const mains = Array.from(document.querySelectorAll("main")).filter((main) => isVisible(main) && !main.closest?.("[inert], [aria-hidden='true']"))
        if (dialogs.length > 0 || (mains.length === 1 && portalMenus.some((menu) => !mains[0]!.contains?.(menu)))) {
          return fallbackRoot
        }
        if (mains.length === 1) {
          autoScopedMain = true
          return mains[0] as Element
        }
        return fallbackRoot
      })()
  if (!root) {
    return { entries: [], truncated: false, ...(rootNote ? { notes: [rootNote] } : {}) }
  }
  if (
    settings.rootRole &&
    (roleFor(root) !== settings.rootRole || (settings.rootName != null && identityNameFor(root, settings.rootRole) !== settings.rootName))
  ) {
    throw new Error("Snapshot ref no longer identifies the captured element; call snapshot() again")
  }
  const nonTextInputTypes = new Set(["button", "checkbox", "file", "hidden", "image", "radio", "reset", "submit"])
  const isNativeTextControl = (element: Element): element is HTMLInputElement | HTMLTextAreaElement =>
    element instanceof HTMLTextAreaElement || (element instanceof HTMLInputElement && !nonTextInputTypes.has(element.type))
  const hiddenReadonlyAutocompleteTokens = new Set([
    "current-password", "new-password", "one-time-code",
    "cc-number", "cc-csc", "cc-exp", "cc-exp-month", "cc-exp-year",
  ])
  const detailsFor = (element: Element): string | undefined => {
    const details: string[] = []
    if (element instanceof HTMLInputElement) {
      // A native checkbox's indeterminate state (the "some selected" dash) is mixed, whatever its checked value.
      if (element.type === "checkbox" && element.indeterminate) details.push("checked=mixed")
      else if (element.type === "checkbox" || element.type === "radio") details.push(element.checked ? "checked" : "unchecked")
    }
    const ariaChecked = element.getAttribute("aria-checked")
    if ((ariaChecked === "true" || ariaChecked === "false" || ariaChecked === "mixed") && !(element instanceof HTMLInputElement)) {
      details.push(ariaChecked === "true" ? "checked" : ariaChecked === "false" ? "unchecked" : "checked=mixed")
    }
    if (isNativeTextControl(element)) {
      const autocomplete = (element.getAttribute("autocomplete") ?? "").toLowerCase().split(/\s+/)
      const isPassword = element instanceof HTMLInputElement && element.type === "password"
      if (element.readOnly && !isPassword && !autocomplete.some((token) => hiddenReadonlyAutocompleteTokens.has(token))) {
        details.push("readonly")
        const value = normalize(element.value)
        if (value) details.push(`value="${quote(truncate(value, 80))}"`)
      }
    }
    if (element instanceof HTMLSelectElement) {
      const selected = element.selectedOptions[0]?.textContent
      if (selected) details.push(`selected="${quote(normalize(selected).slice(0, 80))}"`)
      details.push(`${element.options.length} options`)
    }
    if (element instanceof HTMLButtonElement || element instanceof HTMLInputElement || element instanceof HTMLSelectElement || element instanceof HTMLTextAreaElement) {
      // :disabled also covers controls disabled by an enclosing <fieldset disabled> (outside its first legend).
      if (element.matches(":disabled")) details.push("disabled")
    }
    if (element.getAttribute("aria-disabled") === "true" && !details.includes("disabled")) {
      details.push("disabled")
    }
    const expanded = element.getAttribute("aria-expanded")
    if (expanded) details.push(`expanded=${expanded}`)
    if (element instanceof HTMLDetailsElement) details.push(`expanded=${element.open}`)
    if (element instanceof HTMLDialogElement) {
      details.push(`open=${element.open}`)
      const modal = element.getAttribute("aria-modal")
      if (modal) details.push(`modal=${modal}`)
    }
    if (element.tagName === "SUMMARY" && element.parentElement instanceof HTMLDetailsElement) details.push(`expanded=${element.parentElement.open}`)
    const selected = element.getAttribute("aria-selected")
    if (selected) details.push(`selected=${selected}`)
    const current = element.getAttribute("aria-current")
    if (current) details.push(`current=${current}`)
    if (element instanceof HTMLTableElement) details.push(`${element.rows.length} rows`)
    if (element instanceof HTMLUListElement || element instanceof HTMLOListElement) details.push(`${element.children.length} items`)
    if (element instanceof HTMLFieldSetElement) details.push(`${element.elements.length} controls`)
    return details.length ? details.join(" ") : undefined
  }
  const uniqueSelectorCache = new WeakMap<Document | ShadowRoot, Map<string, boolean>>()
  const isUniqueSelector = (scope: Document | ShadowRoot, selector: string): boolean => {
    let bySelector = uniqueSelectorCache.get(scope)
    if (!bySelector) {
      bySelector = new Map<string, boolean>()
      uniqueSelectorCache.set(scope, bySelector)
    }
    const cached = bySelector.get(selector)
    if (cached !== undefined) return cached
    const unique = scope.querySelectorAll(selector).length === 1
    bySelector.set(selector, unique)
    return unique
  }
  const attributeStatsCache = new WeakMap<Document | ShadowRoot, Map<string, { misses: number; counts?: Map<string, number> }>>()
  const isUniqueAttributeValue = (scope: Document | ShadowRoot, attribute: string, value: string): boolean => {
    let byAttr = attributeStatsCache.get(scope)
    if (!byAttr) {
      byAttr = new Map()
      attributeStatsCache.set(scope, byAttr)
    }
    let state = byAttr.get(attribute)
    if (!state) {
      state = { misses: 0 }
      byAttr.set(attribute, state)
    }
    if (state.counts) {
      return state.counts.get(value) === 1
    }
    const candidate = `[${attribute}="${CSS.escape(value)}"]`
    let bySelector = uniqueSelectorCache.get(scope)
    const cached = bySelector?.get(candidate)
    if (cached !== undefined) return cached
    if (++state.misses >= 4) {
      const counts = new Map<string, number>()
      const elements = scope.querySelectorAll(`[${attribute}]`)
      for (let i = 0; i < elements.length; i++) {
        const attrVal = elements[i]!.getAttribute(attribute)
        if (attrVal !== null) counts.set(attrVal, (counts.get(attrVal) ?? 0) + 1)
      }
      state.counts = counts
      return counts.get(value) === 1
    }
    return isUniqueSelector(scope, candidate)
  }
  const nthOfTypeByContainer = new WeakMap<Element | ShadowRoot, WeakMap<Element, number>>()
  const nthOfType = (element: Element, container: Element | ShadowRoot): number => {
    let byElement = nthOfTypeByContainer.get(container)
    if (!byElement) {
      byElement = new WeakMap<Element, number>()
      const counts = new Map<string, number>()
      for (let child = container.firstElementChild; child; child = child.nextElementSibling) {
        const next = (counts.get(child.tagName) ?? 0) + 1
        counts.set(child.tagName, next)
        byElement.set(child, next)
      }
      nthOfTypeByContainer.set(container, byElement)
    }
    return byElement.get(element) ?? 1
  }
  const localCssCache = new WeakMap<Element, string>()
  const localCssPath = (element: Element, scope: Document | ShadowRoot): string => {
    const cached = localCssCache.get(element)
    if (cached !== undefined) return cached
    const compute = (): string => {
      const id = element.getAttribute("id")
      if (id) {
        const candidate = `#${CSS.escape(id)}`
        if (isUniqueSelector(scope, candidate)) return candidate
      }
      for (const attribute of ["data-testid", "data-test-id", "data-test", "name", "aria-label", "placeholder"]) {
        const value = element.getAttribute(attribute)
        if (value) {
          if (isUniqueAttributeValue(scope, attribute, value)) return `[${attribute}="${CSS.escape(value)}"]`
        }
      }
      const tag = element.tagName.toLowerCase()
      const role = element.getAttribute("role")
      const roleSuffix = role ? `[role="${quote(role)}"]` : ""
      let checkedClasses = 0
      for (const className of element.classList ?? []) {
        if (className.includes(":") || className.includes("[") || className.includes("/")) continue
        if (++checkedClasses > 4) break
        const candidate = `${tag}.${CSS.escape(className)}${roleSuffix}`
        if (isUniqueSelector(scope, candidate)) return candidate
      }
      const parent = element.parentElement
      if (!parent) {
        if (isShadowRoot(scope)) {
          return `${tag}:nth-of-type(${nthOfType(element, scope)})`
        }
        return tag
      }
      return `${localCssPath(parent, scope)} > ${tag}:nth-of-type(${nthOfType(element, parent)})`
    }
    const result = compute()
    localCssCache.set(element, result)
    return result
  }
  const cssPath = (element: Element): string => {
    const rootNode = element.getRootNode?.()
    if (isShadowRoot(rootNode)) {
      return `${cssPath(rootNode.host)} >> ${localCssPath(element, rootNode)}`
    }
    return localCssPath(element, document)
  }
  const frameTags = new Set(["iframe", "frame"])
  // Host or protocol only: a path, query or data/blob body can carry a session token into the transcript.
  const frameHost = (element: Element): string => {
    const src = element.getAttribute("src")
    if (!src) return ""
    try {
      const url = new URL(src, document.baseURI)
      return url.host || url.protocol.replace(/:$/, "")
    } catch {
      return ""
    }
  }
  const frameName = (element: Element): string => {
    const labelled = labelledName(element)
    if (labelled) return labelled
    const name = normalize(element.getAttribute("name") ?? "")
    if (name) return name
    return frameHost(element) || "Frame"
  }
  const frameSource = (element: Element): string | undefined => {
    const host = frameHost(element)
    return host ? `src=${truncate(host, 80)}` : undefined
  }
  // A readable frame selector survives small DOM changes better than `iframe:nth-of-type(3)`. It is read with
  // document.querySelector, which doesn't enter shadow roots, so its one match must be this frame: an iframe in a
  // shadow root that shares its title, name or src with one in the document would otherwise get the other's selector.
  const frameSelector = (element: Element): string => {
    const tag = element.localName
    for (const attribute of ["title", "name", "src"]) {
      const value = element.getAttribute(attribute)
      if (!value) continue
      const candidate = `${tag}[${attribute}="${quote(value)}"]`
      if (isUniqueSelector(document, candidate) && document.querySelector(candidate) === element) return candidate
    }
    return cssPath(element)
  }
  const roleAttr = (element: Element): string | null => element.getAttribute("role")?.trim().toLowerCase() ?? null
  // An element's own heading level: aria-level on a role=heading element (2 when missing, as ARIA says), else h1-h6.
  const ownHeadingLevel = (element: Element): number | undefined => {
    if (roleAttr(element) === "heading") {
      const level = Number.parseInt(element.getAttribute("aria-level") ?? "", 10)
      return Number.isFinite(level) && level >= 1 ? level : 2
    }
    const tagLevel = /^H([1-6])$/.exec(element.tagName)?.[1]
    return tagLevel ? Number(tagLevel) : undefined
  }
  // Populated in flat-tree pre-order by iterateCandidates so assigned and shadow headings indent following elements
  // and inactive slot fallback headings are ignored.
  const headingDepthCache = new WeakMap<Element, number>()
  let lastHeadingLevel = 0
  const headingDepth = (element: Element): number => {
    const cached = headingDepthCache.get(element)
    if (cached !== undefined) return cached
    const ownLevel = ownHeadingLevel(element)
    const depth = ownLevel !== undefined ? ownLevel - 1 : 0
    headingDepthCache.set(element, depth)
    return depth
  }

  const structuralTags = new Set(["fieldset", "dialog", "details", "table", "tr", "ul", "ol", "li", "pre"])
  const structuralRoles = new Set(["group", "radiogroup", "dialog", "alertdialog", "listbox", "menu", "tablist", "table", "row", "list", "listitem"])
  const interactiveTags = new Set(["button", "input", "textarea", "select", "summary"])
  const interactiveRoles = new Set([
    "button", "link", "tab",
    "menuitem", "menuitemcheckbox", "menuitemradio",
    "option", "switch", "checkbox", "radio",
    "combobox", "searchbox", "textbox",
    "slider", "spinbutton", "treeitem",
  ])
  // contenteditable="false" (mentions and other read-only spans in rich text editors) is not an editing host, so only
  // the values that turn editing on make an element a control. isContentEditable would also match inherited descendants.
  const editableSelector = "[contenteditable=''], [contenteditable='true' i], [contenteditable='plaintext-only' i]"
  const isEditingHost = (element: Element): boolean => {
    const value = element.getAttribute("contenteditable")?.toLowerCase()
    return value === "" || value === "true" || value === "plaintext-only"
  }
  const controlSelector = ["a[href]", editableSelector, ...interactiveTags, ...Array.from(interactiveRoles, (role) => `[role='${role}']`)].join(", ")
  const extraCandidateTags = new Set(["h1", "h2", "h3", "h4", "h5", "h6", "nav", "p"])
  const extraCandidateRoles = new Set(["heading", "navigation", "alert", "status"])
  const isStructuralElement = (element: Element): boolean => {
    if (structuralTags.has(element.localName)) return true
    const role = roleAttr(element)
    return role !== null && structuralRoles.has(role)
  }
  const isInteractiveElement = (element: Element): boolean => {
    const local = element.localName
    if (interactiveTags.has(local)) return true
    if (local === "a" && element.hasAttribute("href")) return true
    if (isEditingHost(element)) return true
    const role = roleAttr(element)
    if (role !== null && interactiveRoles.has(role)) return true
    if (roleFor(element) === "heading") {
      const tabIndex = element.getAttribute("tabindex")
      if (tabIndex !== null && Number.parseInt(tabIndex, 10) >= 0) return true
    }
    return false
  }
  const isCandidateElement = (element: Element): boolean => {
    const local = element.localName
    if (frameTags.has(local)) return true
    if (extraCandidateTags.has(local) || structuralTags.has(local) || interactiveTags.has(local)) return true
    if (local === "a" && element.hasAttribute("href")) return true
    if (isEditingHost(element)) return true
    const role = roleAttr(element)
    return role !== null && (extraCandidateRoles.has(role) || structuralRoles.has(role) || interactiveRoles.has(role))
  }
  const isLinkElement = (element: Element): boolean => roleFor(element) === "link"
  const structuralKeys = new WeakMap<Element, string>()
  let nextStructuralKey = 1
  const structuralKey = (element: Element): string => {
    const existing = structuralKeys.get(element)
    if (existing) return existing
    const key = `s${nextStructuralKey++}`
    structuralKeys.set(element, key)
    return key
  }
  const parentChainCache = new WeakMap<Element, readonly string[]>()
  const structuralChainFrom = (node: Element | null): readonly string[] => {
    if (!node || node === root) return []
    const cached = parentChainCache.get(node)
    if (cached !== undefined) return cached
    const tail = structuralChainFrom(flatParentElement(node))
    const result = isStructuralElement(node) ? [structuralKey(node), ...tail] : tail
    parentChainCache.set(node, result)
    return result
  }
  const structuralParentKeys = (element: Element): readonly string[] =>
    element === root ? [] : structuralChainFrom(flatParentElement(element))
  const primaryLinks = new WeakMap<Element, Element | null>()
  const isPrimaryLink = (element: Element): boolean => {
    if (
      element.closest?.("h1, h2, h3, h4, h5, h6, [role='heading']") ||
      (element.firstElementChild !== null && element.querySelector?.("h1, h2, h3, h4, h5, h6, [role='heading']"))
    ) {
      return true
    }
    const group = element.closest("article, li, tr, dt, [role='listitem'], [role='row']")
    if (!group || !containsFlat(root, group)) return false
    if (!primaryLinks.has(group)) {
      const rawLinks = Array.from(group.querySelectorAll("a[href]"))
      if ((group.localName === "article" || group.getAttribute("role") === "article") && rawLinks.length > 12) {
        primaryLinks.set(group, null)
        return false
      }
      const links = rawLinks.filter(isVisible)
      let primary: Element | null = null
      let primaryScore = -1
      for (const link of links) {
        const name = accessibleName(link)
        const headingBonus = link.closest("h1, h2, h3, h4, h5, h6, [role='heading']") ? 1_000 : 0
        const commentBonus = /\b\d+\s+comments?\b/i.test(name) ? 500 : 0
        const score = name.length + headingBonus + commentBonus
        if (score > primaryScore) {
          primary = link
          primaryScore = score
        }
      }
      primaryLinks.set(group, primary)
    }
    if (primaryLinks.get(group) !== element) return false
    if (group.localName === "tr" || group.getAttribute("role") === "row") {
      const groupTextLength = safeText(group).length
      return groupTextLength > 0 && accessibleName(element).length / groupTextLength >= 0.15
    }
    return true
  }
  const nestedTableCache = new WeakMap<Element, boolean>()
  const hasNestedTable = (table: Element): boolean => {
    const cached = nestedTableCache.get(table)
    if (cached !== undefined) return cached
    const result = Boolean(table.querySelector?.("table, [role='table']"))
    nestedTableCache.set(table, result)
    return result
  }
  const layoutTableCache = new WeakMap<Element, boolean>()
  const isLayoutTable = (table: Element | null): boolean => {
    if (!table || !settings.compact) return false
    const cached = layoutTableCache.get(table)
    if (cached !== undefined) return cached
    let result: boolean
    if (hasNestedTable(table)) {
      result = true
    } else {
      const hasHeaders = Boolean(
        labelledName(table) ||
        (table as HTMLTableElement).caption ||
        table.querySelector?.("th, [role='columnheader'], [role='rowheader']"),
      )
      if (hasHeaders) {
        result = false
      } else {
        const rowCount = table instanceof HTMLTableElement
          ? table.rows.length
          : table.querySelectorAll("tr, [role='row']").length
        result = rowCount <= 1 || rowCount >= 20
      }
    }
    layoutTableCache.set(table, result)
    return result
  }
  const isRedundantHeadingForLink = (element: Element): boolean => {
    if (!settings.compact || element === root) return false
    const parentInteractive = element.closest?.("a[href], button, [role='button'], [role='option'], [role='menuitem'], [role='menuitemradio'], [role='menuitemcheckbox']")
    if (parentInteractive && containsFlat(root, parentInteractive) && isVisible(parentInteractive)) {
      return true
    }
    const headingText = accessibleName(element)
    if (!headingText) return false
    const childLinks = Array.from(element.querySelectorAll?.("a[href]") ?? []).filter(isVisible)
    if (childLinks.length === 1) {
      const linkText = accessibleName(childLinks[0]!)
      if (linkText && (linkText === headingText || linkText.startsWith(headingText))) {
        return true
      }
    }
    const card = element.closest?.("article, [role='article']")
    if (card && containsFlat(root, card)) {
      const rawCardLinks = Array.from(card.querySelectorAll("a[href]"))
      if (rawCardLinks.length <= 12 && rawCardLinks.filter(isVisible).some((link) => accessibleName(link) === headingText)) {
        return true
      }
    }
    return false
  }
  const seenCardLinks = new WeakMap<Element, Set<string>>()
  const isDuplicateCardLink = (element: Element, displayName: string): boolean => {
    if (!settings.compact || !displayName || element.localName !== "a" || !element.hasAttribute("href")) return false
    const card = element.closest?.("article, [role='article'], li, [role='listitem'], tr, [role='row']")
    if (!card || !containsFlat(root, card)) return false
    const href = element.getAttribute("href") ?? ""
    if (!href) return false
    let seen = seenCardLinks.get(card)
    if (!seen) {
      seen = new Set<string>()
      seenCardLinks.set(card, seen)
    }
    const key = `${href}\0${displayName}`
    if (seen.has(key)) return true
    seen.add(key)
    return false
  }
  const redundantListItemCache = new WeakMap<Element, boolean>()
  const isRedundantListItem = (element: Element): boolean => {
    if (!settings.compact || element === root) return false
    const cached = redundantListItemCache.get(element)
    if (cached !== undefined) return cached
    let result = false
    if (element.querySelector?.("ul, ol, [role='list'], h1, h2, h3, h4, h5, h6, [role='heading']")) {
      result = true
    } else if (!element.querySelector?.("p")) {
      const controls = Array.from(element.querySelectorAll?.("a[href], button") ?? []).filter(isVisible)
      if (controls.length > 0) {
        const itemLength = safeText(element).length
        result = itemLength > 0 && controls.some((control) => accessibleName(control).length >= itemLength * 0.65)
      }
    }
    redundantListItemCache.set(element, result)
    return result
  }
  const priorityFor = (options: { readonly role: string; readonly interactive: boolean; readonly primaryLink: boolean; readonly structuralEssential: boolean; readonly inActiveOverlay: boolean }): number => {
    if (options.role === "alert" || options.role === "status" || options.role === "navigation" || options.structuralEssential || options.inActiveOverlay) return -1
    if (options.role === "heading" && (!settings.interactive || options.primaryLink)) return 0
    if (options.role === "link" && options.primaryLink) return 0
    if (options.interactive && (options.role !== "link" || options.primaryLink)) return 1
    if (options.role === "link") return 3
    return 2
  }

  type PendingEntry = BrowserEntry & { readonly interactiveElement?: Element; readonly frameElement?: Element }
  const entries: PendingEntry[] = []
  let truncated = false
  const add = (entry: PendingEntry): boolean => {
    if (entry.depth > settings.depth) return false
    if (entries.length >= settings.maxCandidates) {
      truncated = true
      return false
    }
    entries.push(entry)
    return true
  }
  // Elements whose line carries their own text, and the names printed, so the text note counts only what no line shows.
  const coveringElements = new Set<Element>()
  const shownNames = new Set<string>()
  const headerSelector = "input, textarea, select, button, [role='searchbox'], [role='combobox'], [role='button'], a[href][aria-label]"
  const headerRoots = autoScopedMain && typeof document.querySelectorAll === "function"
    ? Array.from(document.querySelectorAll("header, [role='banner']")).filter((h) => isVisible(h) && !root.contains?.(h))
    : []
  const headerCandidateSet = new Set(
    headerRoots.flatMap((h) =>
      querySelectorAllDeep(h, headerSelector).filter((el) => !el.closest?.("nav, [role='navigation']")),
    ),
  )
  const collapsedNavigation = new Set<Element>()
  const nonCollapsibleNavigation = new WeakSet<Element>()
  let reservedLists = 0
  const scopeNote = (() => {
    // A frame document's notes are discarded, and `within: "body"` would not mean that frame anyway.
    if (settings.discardNotes || !autoScopedMain || window.top !== window) return undefined
    const scope = (document.body ?? document.documentElement) as Element | null
    if (!scope) return undefined
    const landmarkSelector = "nav, [role='navigation'], aside, [role='complementary'], [role='search'], [role='region'], form, [role='form'], footer, [role='contentinfo'], search, header, [role='banner']"
    const maxScopeControls = 200
    const headerLandmarks = new Set<Element>()
    for (const candidate of headerCandidateSet) {
      for (let node = parentElementOrHost(candidate); node; node = parentElementOrHost(node)) {
        if (node === root || node.contains?.(root)) break
        if (node.matches(landmarkSelector)) headerLandmarks.add(node)
      }
    }
    const landmarks = new Set<Element>()
    let controls = 0
    let frames = 0
    let capped = false
    const skipsToMain = (element: Element): boolean => {
      if (element.localName !== "a") return false
      const href = element.getAttribute("href") ?? ""
      if (!href.startsWith("#") || href.length === 1) return false
      let id = href.slice(1)
      try {
        id = decodeURIComponent(id)
      } catch {
        return false
      }
      const target = document.getElementById(id)
      return target !== null && (target === root || root.contains?.(target) || target.contains?.(root))
    }
    const countControl = (element: Element): boolean => {
      if (headerCandidateSet.has(element) || skipsToMain(element) || element.contains?.(root) || !isVisible(element)) return true
      if (controls >= maxScopeControls) {
        capped = true
        return false
      }
      controls++
      for (let node = parentElementOrHost(element); node; node = parentElementOrHost(node)) {
        if (node === root) break
        // A landmark that wraps main is the page, not something outside it.
        if (node.contains?.(root)) break
        if (!node.matches(landmarkSelector)) continue
        if (headerLandmarks.has(node)) break
        // A form is a landmark only when it has a name; unnamed forms are just boxes.
        if ((node.localName === "form" || node.getAttribute("role") === "form") && !labelledName(node)) continue
        if (!isVisible(node)) continue
        landmarks.add(node)
        break
      }
      return true
    }
    const walk = (node: Element | ShadowRoot | Document): boolean => {
      for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
        if (child === root) continue
        if (child.localName === "iframe" && isVisible(child)) frames++
        if (child.matches(controlSelector) && !countControl(child)) return false
        if (child.shadowRoot && !walk(child.shadowRoot)) return false
        if (child.firstElementChild && !walk(child)) return false
      }
      return true
    }
    if (scope.shadowRoot) walk(scope.shadowRoot)
    if (!capped) walk(scope)
    if (controls === 0 && frames === 0) return undefined
    const count = capped ? `${controls}+` : String(controls)
    const landmarkCount = capped ? `${landmarks.size}+` : String(landmarks.size)
    const parts = [
      ...(landmarks.size > 0 ? [`${landmarkCount} ${landmarks.size === 1 ? "landmark" : "landmarks"}`] : []),
      // An iframe outside main can be the whole app (a game or editor over the page), so it's always named.
      ...(frames > 0 ? [`${frames} ${frames === 1 ? "iframe" : "iframes"}`] : []),
      ...(controls > 0 ? [`${count} ${controls === 1 && !capped ? "control" : "controls"}`] : []),
    ]
    const omitted = landmarks.size + frames + controls
    return `scoped to <main>; ${parts.join(" and ")} outside it ${omitted === 1 && !capped ? "is" : "are"} not shown (within: "body" to include them)`
  })()

  function* iterateCandidates(scope: Element): Generator<Element> {
    for (const headerEl of headerCandidateSet) yield headerEl
    // Walk the flat tree so slotted light-DOM content is visited when scoped inside a shadow root or to a <slot>
    // itself (and only once when scoped above its host), while still walking light-DOM children of closed-shadow hosts.
    function* visitChildren(node: Element | ShadowRoot): Generator<Element> {
      if (isSlotElement(node)) {
        const assigned = node.assignedNodes()
        if (assigned.length > 0) {
          for (const item of assigned) {
            if (item instanceof Element) yield* visitElement(item)
          }
          return
        }
      }
      const container = node instanceof Element && node.shadowRoot ? node.shadowRoot : node
      for (let child = container.firstElementChild; child; child = child.nextElementSibling) {
        yield* visitElement(child)
      }
    }
    function* visitElement(child: Element): Generator<Element> {
      const ownLevel = ownHeadingLevel(child)
      if (ownLevel !== undefined) {
        headingDepthCache.set(child, ownLevel - 1)
        if (isVisible(child)) lastHeadingLevel = ownLevel
      } else {
        headingDepthCache.set(child, lastHeadingLevel)
      }
      if (isCandidateElement(child)) yield child
      if (collapsedNavigation.has(child)) return
      yield* visitChildren(child)
    }
    if (isCandidateElement(scope)) yield scope
    yield* visitChildren(scope)
  }

  for (const element of iterateCandidates(root)) {
    if (entries.length >= settings.maxCandidates) {
      truncated = true
      break
    }
    if (settings.compact && settings.expandNavigation !== true && !settings.interactive && !headerCandidateSet.has(element)) {
      const navigation = closestDeep(element, "nav, [role='navigation'], aside, [role='complementary'], [data-slot='sidebar'], [data-sidebar='sidebar']")
      if (navigation && collapsedNavigation.has(navigation)) {
        continue
      }
      if (navigation && navigation !== root && !containsFlat(navigation, root) && !nonCollapsibleNavigation.has(navigation)) {
        if (!isVisible(navigation)) {
          // isVisible doesn't inherit, so an invisible landmark can still have visible positioned children:
          // skip the summary but let the current element go through normal processing.
          nonCollapsibleNavigation.add(navigation)
        } else {
          // Only visible controls decide: a display:none mobile menu button does not keep the whole nav open.
          const controls = querySelectorAllDeep(navigation, controlSelector).filter(isVisible)
          // Only a pure link list is a landmark worth summarising. A nav of buttons (a conversation list, a
          // toolbar) is content: collapsing it would hide every control, and the summary carries no ref.
          const isLinkList = controls.length > 0 && controls.every(isLinkElement)
          const isCollapsibleNav = isLinkList && (
            navigation.matches("nav, [role='navigation']") ||
            (controls.length >= 8 && !navigation.querySelector?.("h1, main, [role='main'], input, textarea, select"))
          )
          if (isCollapsibleNav) {
            collapsedNavigation.add(navigation)
            // Keep the heading-based depth its expanded children would have, plus any structural parents.
            const parentKeys = structuralParentKeys(navigation)
            const baseDepth = headingDepth(navigation)
            const count = controls.length
            coveringElements.add(navigation)
            add({
              depth: baseDepth + parentKeys.length,
              baseDepth,
              ...(parentKeys.length > 0 ? { parentKeys } : {}),
              role: "navigation",
              name: truncate(labelledName(navigation), 100) || "Navigation",
              details: `${count} ${count === 1 ? "link" : "links"}, collapsed`,
              priority: 0,
            })
            continue
          }
          nonCollapsibleNavigation.add(navigation)
        }
      }
    }
    if (!isVisible(element)) continue
    const isFrame = frameTags.has(element.localName)
    // A frame is a frame first: contenteditable or a control role on it must not turn it into an action target and
    // hide its document from the frame walk.
    const role = isFrame ? element.localName : roleFor(element)
    const isHeading = role === "heading"
    // A 1-2px tracking iframe is not worth a line or a document capture; real embeds are larger.
    if (isFrame) {
      const rect = element.getBoundingClientRect()
      if (rect.width < 20 && rect.height < 20) continue
    }
    if (
      role === "combobox" &&
      !(element instanceof HTMLInputElement || element instanceof HTMLButtonElement || element instanceof HTMLSelectElement || element instanceof HTMLTextAreaElement) &&
      element.querySelector?.("input, textarea, select")
    ) {
      continue
    }
    if (role === "option" && element.querySelector?.("a[href], button")) {
      continue
    }
    const isInteractive = !isFrame && isInteractiveElement(element)
    if (isHeading && !isInteractive && isRedundantHeadingForLink(element)) continue
    const isSafetyText = role === "alert" || role === "status" || role === "alertdialog"
    const isParagraph = element.localName === "p"
    const isStructural = isFrame || (!isInteractive && isStructuralElement(element))
    // Interactive mode keeps only controls, alerts/status/alertdialogs, and frames (so controls inside iframes stay reachable).
    if (settings.interactive) {
      if (!isInteractive && !isSafetyText && !isFrame) continue
    } else if (!isHeading && !isInteractive && !isSafetyText && !isStructural && !isParagraph) {
      continue
    }
    if (isStructural) {
      if (role === "listbox" && (element.getAttribute("aria-label") === "slider" || element.getAttribute("aria-roledescription") === "carousel")) {
        continue
      }
      if (role === "listitem" && isRedundantListItem(element)) {
        continue
      }
      if (role === "table" && isLayoutTable(element)) {
        continue
      }
      if (role === "row") {
        const parentTable = element.closest?.("table, [role='table']") ?? null
        if (parentTable ? (isLayoutTable(parentTable) || (hasNestedTable(parentTable) && Boolean(element.querySelector?.("table, [role='table']")))) : Boolean(element.querySelector?.("table, [role='table']"))) {
          continue
        }
      }
    }
    if (
      settings.compact &&
      isParagraph &&
      !isInteractive &&
      !isSafetyText &&
      element.parentElement !== null &&
      (element.parentElement.localName === "li" || element.parentElement.getAttribute("role") === "listitem") &&
      !isRedundantListItem(element.parentElement) &&
      safeText(element).length >= safeText(element.parentElement).length * 0.8
    ) {
      continue
    }
    const displayName = isFrame ? frameName(element) : isStructural ? structuralName(element, role) : accessibleName(element)
    if (isInteractive && isDuplicateCardLink(element, displayName)) continue
    const identityName = isInteractive ? identityNameFor(element, role) : displayName
    const isDisabled = element.matches(":disabled") || element.getAttribute("aria-disabled") === "true"
    if (isInteractive && isDisabled && !displayName && !element.getAttribute("name") && !isNativeTextControl(element)) continue
    const fallbackName = role === "group" ? "Group"
      : role === "dialog" || role === "alertdialog" ? "Dialog"
      : role === "listbox" ? "Listbox"
      : role === "menu" ? "Menu"
      : role === "table" ? "Table"
      : role === "list" ? "List"
      : role === "tablist" ? "Tab list"
      : isInteractive ? element.getAttribute("name") || element.getAttribute("data-testid") || element.getAttribute("data-test-id") || element.getAttribute("data-test") || role
      : ""
    const name = truncate(displayName || fallbackName, isParagraph || isSafetyText || isStructural ? 180 : 120)
    if (!name) continue
    // A stand-in like "List" or the role itself isn't a name the element has, so it isn't printed as one.
    const unnamed = !displayName && (!isInteractive || fallbackName === role)
    const details = isHeading ? `level=${headingDepth(element) + 1}` : isFrame ? frameSource(element) : detailsFor(element)
    const primaryLink = (role === "link" && isPrimaryLink(element)) || headerCandidateSet.has(element)
    const baseDepth = headingDepth(element)
    const parentKeys = structuralParentKeys(element)
    const overlayAncestor = closestDeep(element, "dialog, [role='dialog' i], [role='alertdialog' i], [role='listbox' i], [role='menu' i]")
    const inActiveOverlay = Boolean(
      (isInteractive || role === "dialog" || role === "alertdialog" || role === "listbox" || role === "menu") &&
      overlayAncestor &&
      overlayAncestor.getAttribute("aria-label") !== "slider" &&
      overlayAncestor.getAttribute("aria-roledescription") !== "carousel",
    )
    const labelProxy = (() => {
      if (!isInteractive) return undefined
      const label = visibleAssociatedLabel(element)
      if (!label) return undefined
      const rect = element.getBoundingClientRect()
      if (rect.width < 1 || rect.height < 1) return label
      if (styleOf(element).opacity !== "0") return undefined
      const hit = document.elementFromPoint?.(rect.left + rect.width / 2, rect.top + rect.height / 2)
      return hit === element ? undefined : label
    })()
    // Keep empty names for roles checked by ref resolution. A plain contenteditable div's text is its value.
    const checkName = identityName !== "" || interactiveRoles.has(role) || role === "listbox"
    const added = add({
      depth: baseDepth + parentKeys.length,
      baseDepth: settings.interactive ? 0 : baseDepth,
      ...(isStructural ? { key: structuralKey(element) } : {}),
      ...(parentKeys.length > 0 ? { parentKeys } : {}),
      role,
      name,
      ...(unnamed ? { unnamed: true } : {}),
      ...(element === root ? { root: true } : {}),
      ...(isInteractive && checkName && !labelProxy ? { identityName } : {}),
      ...(labelProxy ? { selectorRole: "label" } : {}),
      ...(isInteractive ? { interactiveElement: labelProxy ?? element } : isFrame ? { frameElement: element } : {}),
      ...(details ? { details } : {}),
      priority: priorityFor({
        role: headerCandidateSet.has(element) ? "heading" : role,
        interactive: isInteractive,
        primaryLink,
        inActiveOverlay,
        structuralEssential: isStructural &&
          role !== "iframe" &&
          role !== "row" &&
          role !== "listitem" &&
          role !== "code" &&
          (role !== "group" || Boolean(displayName)) &&
          (role !== "list" || reservedLists++ < Math.max(1, Math.floor(settings.maxItems / 10))),
      }),
    })
    // The text note is the only reader of this coverage; a child frame's notes are discarded.
    if (added && displayName && !settings.discardNotes) {
      shownNames.add(displayName)
      // Lists, tables, groups and dialogs are named by a label, not by the text inside them.
      if (!isFrame && (!isStructural || role === "listitem" || role === "row")) coveringElements.add(element)
      // A control's label text is its name.
      for (const label of Array.from((element as HTMLInputElement).labels ?? [])) coveringElements.add(label)
      const rootNode = element.getRootNode() as Document | ShadowRoot
      for (const id of (element.getAttribute("aria-labelledby") ?? "").split(/\s+/).filter(Boolean)) {
        const label = rootNode.getElementById?.(id) ?? document.getElementById(id)
        if (label) coveringElements.add(label)
      }
    }
  }
  const finish = ({ interactiveElement, frameElement, ...rest }: PendingEntry): BrowserEntry => ({
    ...rest,
    ...(interactiveElement
      ? { selector: cssPath(interactiveElement) }
      : frameElement
      ? { selector: frameSelector(frameElement), iframe: true }
      : {}),
  })
  // A find snapshot matches its query over every candidate, in page order, instead of the first maxItems by priority,
  // which a long page fills before reaching a late match. The caller matches (with a linear-time regex engine, never
  // the page's), so a match is judged on the line as the snapshot renders it.
  const selected: BrowserEntry[] = settings.findAll
    ? entries.map(finish)
    : entries
      .map((entry, index) => ({ entry, index }))
      .sort((left, right) => left.entry.priority - right.entry.priority || left.index - right.index)
      .slice(0, settings.maxItems)
      .sort((left, right) => left.index - right.index)
      .map(({ entry }) => finish(entry))
  const needsSettle = Boolean(
    !settings.rootSelector &&
    typeof MutationObserver !== "undefined" &&
    document.body &&
    (
      Boolean(document.querySelector?.("[aria-busy='true'], .skeleton:not(.no-skeleton)")) ||
      (!selected.some((entry) => Boolean(entry.selector)) && typeof performance !== "undefined" && performance.now() < 2_500)
    ),
  )
  // Text in plain divs and spans gets no line. Say how much visible text that leaves out, so a snapshot with no
  // match for some text isn't read as the page not having it. A truncated or controls-only snapshot already says
  // it isn't the whole page. A child frame's notes are printed only when it has no lines, where the note is all that
  // says the frame isn't empty; one with lines skips the walk.
  const textNote = (() => {
    if ((settings.discardNotes && selected.length > 0) || settings.interactive || truncated || selected.length < entries.length || coveringElements.has(root)) return undefined
    const skippedTags = new Set(["script", "style", "noscript", "template", "input", "textarea", "select", "svg"])
    const isInline = (element: Element): boolean => {
      const display = styleOf(element).display
      return display.startsWith("inline") || display === "contents"
    }
    const blocks = new Map<Element, string[]>()
    // Candidates come from open shadow roots too, so their text counts as well. Slotted light DOM text is walked once,
    // in the light DOM, and grouped by where its slot renders it; a slot's fallback is skipped once something is
    // assigned to it, and a shadow host's light DOM children that aren't slotted aren't rendered at all.
    // The parent across a shadow boundary is the host, and slotted content renders where its slot is.
    const parentOf = (node: Node): Element | null =>
      node.parentElement ?? (node.parentNode instanceof ShadowRoot ? node.parentNode.host : null)
    const flatParentOf = (node: Node): Element | null => (node as Element | Text).assignedSlot ?? parentOf(node)
    const excluded = (element: Element): boolean => {
      if (skippedTags.has(element.localName) || coveringElements.has(element)) return true
      const style = styleOf(element)
      return (
        element.hasAttribute("hidden") ||
        element.getAttribute("aria-hidden") === "true" ||
        style.display === "none" ||
        style.visibility === "hidden" ||
        style.opacity === "0"
      )
    }
    // Slotted text is left out like the slot's shadow ancestors are.
    const slotShown = (slot: HTMLSlotElement, host: Element): boolean => {
      for (let element: Element | null = slot; element; element = flatParentOf(element)) {
        if (excluded(element)) return false
        if (element === host || element === root) break
      }
      return true
    }
    const scopes: Array<Element | ShadowRoot | Text> = []
    if (isSlotElement(root) && root.assignedNodes().length > 0) {
      for (const node of root.assignedNodes({ flatten: true })) {
        const parent = flatParentOf(node)
        if (isSlotElement(parent) && !slotShown(parent, root)) continue
        if (node instanceof Element) {
          if (excluded(node)) continue
          scopes.push(node)
          if (node.shadowRoot) scopes.push(node.shadowRoot)
        } else if (node.nodeType === Node.TEXT_NODE) {
          scopes.push(node as Text)
        }
      }
    } else {
      scopes.push(root)
      if (root.shadowRoot) scopes.push(root.shadowRoot)
    }
    const filter = {
      acceptNode(node: Node) {
        const host = node.parentElement?.shadowRoot ? node.parentElement : undefined
        const slot = (node as Element | Text).assignedSlot
        if (host && (!slot || !slotShown(slot, host))) return NodeFilter.FILTER_REJECT
        if (node instanceof Element) {
          if (node instanceof HTMLSlotElement && node.assignedNodes().length > 0) return NodeFilter.FILTER_REJECT
          if (excluded(node)) return NodeFilter.FILTER_REJECT
          if (node.shadowRoot) scopes.push(node.shadowRoot)
          return NodeFilter.FILTER_SKIP
        }
        return NodeFilter.FILTER_ACCEPT
      },
    }
    const recordText = (node: Node) => {
      const text = node.textContent ?? ""
      if (!/[\p{L}\p{N}]/u.test(text)) return
      let block = flatParentOf(node)
      while (block && block !== root && isInline(block)) block = flatParentOf(block)
      if (!block) return
      const parts = blocks.get(block) ?? []
      parts.push(text)
      blocks.set(block, parts)
    }
    for (let index = 0; index < scopes.length; index++) {
      const scope = scopes[index]!
      if (scope.nodeType === Node.TEXT_NODE) {
        recordText(scope)
        continue
      }
      const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT, filter)
      for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        recordText(node)
      }
    }
    let count = 0
    for (const [block, parts] of blocks) {
      const text = normalize(parts.join(" "))
      if (!text || shownNames.has(text)) continue
      // Visually hidden text (a 1px clipped screen reader label) isn't on screen. A display:contents root (such as a
      // default <slot>) has no box of its own, so measure its nearest flat ancestor that generates one.
      let box: Element | null = block
      while (box && styleOf(box).display === "contents") box = flatParentOf(box)
      const rect = box?.getBoundingClientRect()
      if (!rect || rect.width < 2 || rect.height < 2) continue
      count++
    }
    if (count === 0) return undefined
    return `${count} visible text ${count === 1 ? "block is" : "blocks are"} not shown: plain text outside headings, paragraphs and controls (read it with eval and innerText, or a screenshot)`
  })()
  const notes = [...(rootNote ? [rootNote] : []), ...(scopeNote ? [scopeNote] : []), ...(textNote ? [textNote] : [])]
  return {
    entries: selected,
    truncated: truncated || selected.length < entries.length,
    ...(needsSettle ? { needsSettle: true } : {}),
    ...(notes.length > 0 ? { notes } : {}),
  }
}

export const browserCapture = new Function(
  "rootOrSettings",
  "locatorSettings",
  `const __name = (target) => target
const naming = (${snapshotNamingInBrowser.toString()})()
return (${captureSnapshotInBrowser.toString()})(rootOrSettings, locatorSettings, naming)`,
) as (rootOrSettings: Element | SnapshotCaptureSettings, locatorSettings?: SnapshotCaptureSettings) => SnapshotCaptureResult
