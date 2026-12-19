(maxLabels) => {
  const selectors = ["button","a[href]","input","textarea","select","summary",'[role="button"]','[role="link"]','[role="tab"]','[role="menuitem"]','[role="menuitemcheckbox"]','[role="menuitemradio"]','[role="option"]','[role="switch"]','[role="checkbox"]','[role="radio"]','[role="combobox"]','[role="searchbox"]','[role="textbox"]','[role="slider"]','[role="spinbutton"]','[role="treeitem"]',"[onclick]","[contenteditable]"].join(",")
  const isShadowRoot = (node) => typeof ShadowRoot !== "undefined" && node instanceof ShadowRoot
  const results = []
  const visit = (node) => {
    for (let child = node.firstElementChild; child; child = child.nextElementSibling) {
      if (child.matches(selectors)) results.push(child)
      if (child.shadowRoot) visit(child.shadowRoot)
      if (child.firstElementChild) visit(child)
    }
  }
  visit(document)
  const candidates = results.filter((element) => {
    const rect = element.getBoundingClientRect()
    const style = window.getComputedStyle(element)
    if (rect.width < 4 || rect.height < 4) return false
    if (rect.right < 0 || rect.bottom < 0 || rect.left > window.innerWidth || rect.top > window.innerHeight) return false
    return style.visibility !== "hidden" && style.display !== "none" && style.opacity !== "0"
  }).slice(0, maxLabels)
  const local = (element, scope) => {
    const id = element.getAttribute("id")
    if (id) return `#${CSS.escape(id)}`
    for (const attr of ["data-testid", "data-test-id", "data-test"]) {
      const value = element.getAttribute(attr)
      if (value) return `[${attr}="${CSS.escape(value)}"]`
    }
    const name = element.getAttribute("name")
    if (name) return `${element.tagName.toLowerCase()}[name="${CSS.escape(name)}"]`
    const parent = element.parentElement
    if (!parent) {
      if (isShadowRoot(scope)) {
        const siblings = Array.from(scope.children).filter((child) => child.tagName === element.tagName)
        return `${element.tagName.toLowerCase()}:nth-of-type(${siblings.indexOf(element) + 1})`
      }
      return element.tagName.toLowerCase()
    }
    const siblings = Array.from(parent.children).filter((child) => child.tagName === element.tagName)
    return `${local(parent, scope)} > ${element.tagName.toLowerCase()}:nth-of-type(${siblings.indexOf(element) + 1})`
  }
  const selectorFor = (element) => {
    const root = element.getRootNode?.()
    if (isShadowRoot(root)) return `${selectorFor(root.host)} >> ${local(element, root)}`
    return local(element, document)
  }
  const roleFor = (element) => {
    const role = element.getAttribute("role")
    if (role) return role
    if (element instanceof HTMLAnchorElement) return "link"
    if (element instanceof HTMLButtonElement) return "button"
    if (element instanceof HTMLInputElement) return element.type || "input"
    if (element instanceof HTMLTextAreaElement) return "textarea"
    if (element instanceof HTMLSelectElement) return "select"
    if (element instanceof HTMLElement && element.isContentEditable) return "contenteditable"
    return element.getAttribute("onclick") ? "onclick" : element.tagName.toLowerCase()
  }
  const normalize = (value) => value.replace(/\s+/g, " ").trim()
  const textFor = (element) => {
    const value = element instanceof HTMLInputElement && element.type !== "password" ? element.value : ""
    return normalize(element.getAttribute("aria-label") || element.getAttribute("placeholder") || value || element.getAttribute("title") || element.textContent || "").slice(0, 80)
  }
  const accessibleText = (element) => {
    const label = element.getAttribute("aria-label")
    if (label) return label
    const labelledBy = element.getAttribute("aria-labelledby")
    if (labelledBy) {
      const text = labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.textContent ?? "").join(" ")
      if (normalize(text)) return text
    }
    if (element instanceof HTMLFieldSetElement) {
      const legend = element.querySelector(":scope > legend")
      if (legend?.textContent) return legend.textContent
    }
    const heading = element.querySelector(":scope > h1, :scope > h2, :scope > h3, :scope > h4, :scope > h5, :scope > h6")
    if (heading?.textContent) return heading.textContent
    return element.textContent ?? ""
  }
  const nearestHeading = (element) => {
    const box = element.getBoundingClientRect()
    let nearest, distance = Infinity
    for (const heading of document.querySelectorAll("h1, h2, h3, h4, h5, h6, [role='heading']")) {
      const rect = heading.getBoundingClientRect()
      if (rect.bottom > box.top || rect.right < 0 || rect.left > window.innerWidth) continue
      if (box.top - rect.bottom < distance) { nearest = heading; distance = box.top - rect.bottom }
    }
    return nearest?.textContent ?? ""
  }
  const contextFor = (element, own) => {
    const container = element.closest("tr, [role='row'], li, [role='listitem'], fieldset, section, article, form, [aria-label], [aria-labelledby]")
    const context = normalize(container && container !== element ? accessibleText(container) : nearestHeading(element)).slice(0, 60)
    return !context || context.toLowerCase() === normalize(own).slice(0, 60).toLowerCase() ? undefined : context
  }
  const labels = candidates.map((element, index) => {
    const rect = element.getBoundingClientRect()
    const text = textFor(element)
    const context = contextFor(element, text)
    return {
      label: index + 1,
      role: roleFor(element),
      text,
      ...(context ? { context } : {}),
      selector: selectorFor(element),
      rect: [Math.round(rect.left), Math.round(rect.top), Math.round(rect.width), Math.round(rect.height)],
    }
  })
  return { labels }
}
