// In-page status for tabs agents use through the browse relay: a "your turn" card when an agent hands
// the page to the user (logins, 2FA, passkeys, payments). Other extensions' injected frames, which make Chrome
// drop the debugger, are removed only on explicit relay eviction (press Escape or an autofill menu mid-fill/type):
// doing it preemptively would abort passkey prompts or delete a page's own decoys. The background injects it (a classic
// script: content scripts cannot import modules) only into the top frame of tabs agents use, again after
// each navigation (src/background/page-scripts.ts). An eviction also injects it into the tab's other frames, whose
// documents the top frame can't reach when they are cross-site: there it only answers eviction, never shows the card.
//
// Pages must not be able to tell that agents use the tab, or to fake the user's answer: the script lives in
// the extension's isolated world, adds nothing to the page's DOM until a handoff waits for the user, and then
// shows the card in a closed shadow root on a host element without an id, in the top layer, restoring it when
// the page removes, hides or restyles it, and back on top when the page opens a modal dialog, a fullscreen element,
// or a popover or dialog over the card after it. Only the user's own click on Continue completes the handoff, and it
// does so even when the page stops clicks before they reach the card (onPress). The top-layer host is only as big as
// the card and its pill, and the blue edge around the page is drawn outside the top layer: a password manager's menu
// elsewhere in the page (its own popover) stays on top and uncovered, so the user can sign in with it during the
// handoff.
// The toolbar badge shows the other states (ON, RUN).
import { pageStatusFromJson, type PageStatus } from "../agent-relay/protocol"

type Loaded = { __opencodeBrowserPageStatus?: true }

let current: PageStatus | undefined
let completing: string | undefined
let host: HTMLElement | undefined
let root: ShadowRoot | undefined
/** The blue edge around the page while the card shows: a plain fixed element, not in the top layer. */
let edge: HTMLElement | undefined
let observer: MutationObserver | undefined
/** A subframe copy only answers eviction: the card, and asking for the page status, belong to the top frame. */
const subframe = typeof window !== "undefined" && window.top !== window

// The background injects again after navigations; a document that already has the script keeps the first copy.
if (!(globalThis as Loaded).__opencodeBrowserPageStatus) {
  ;(globalThis as Loaded).__opencodeBrowserPageStatus = true
  chrome.runtime.onMessage.addListener((message: unknown, _sender, sendResponse) => {
    if (typeof message !== "object" || message === null || !("action" in message)) return
    // Explicit relay eviction only (press Escape or autofill mid-fill/type): never run autonomously on detach or
    // passive commands, so passkey prompts and a site's decoy frames stay untouched.
    if (message.action === "evict-extension-frames") {
      sendResponse({ removed: evictForeignFrames(document) })
      return
    }
    if (subframe) return
    if (message.action === "page-status.clear") return clear()
    const status = "status" in message ? pageStatusFromJson(message.status) : undefined
    if (message.action !== "page-status.set" || !status) return
    current = status
    completing = undefined
    render()
  })
  if (!subframe) void chrome.runtime.sendMessage({ action: "page-status.ready" }).catch(() => undefined)
}

// A recorded tab never shows the card (the background sends it without one, and a notification instead).
function waiting() {
  return current?.state === "waiting" && current.handoffId !== undefined && !current.recording
}

/** An extension reload invalidates this isolated world; drop its orphaned card instead of fighting the new copy. */
function alive() {
  if (chrome.runtime?.id) return true
  clear()
  return false
}

function render() {
  if (!current) return
  const showing = waiting()
  if (!showing) removeHost()
  else if (document.documentElement) {
    const shadow = root ?? create()
    const pill = shadow.getElementById("pill")!
    pill.dataset.state = "waiting"
    shadow.getElementById("label")!.textContent = "Waiting for you"
    pill.title = [
      current.owner === "session" ? "An agent opened this tab" : "You let agents use this tab",
      current.sessionId ? `Session ${current.sessionId}` : undefined,
    ]
      .filter(Boolean)
      .join(" · ")
    shadow.getElementById("message")!.textContent = current.message ?? "Finish this step, then continue."
    shadow.getElementById("origin")!.textContent = pageOrigin()
    const button = shadow.getElementById("continue") as HTMLButtonElement
    button.disabled = completing === current.handoffId
    button.textContent = completing === current.handoffId ? "Continuing…" : "Continue"
    raise()
  }
  // The observer watches only while the card shows, and sees only this world's view of the DOM: the page can't see
  // or disconnect it.
  if (showing && document.documentElement) {
    observer ??= new MutationObserver((records) => {
      if (!alive() || !current || !waiting()) return
      const needsRepair = records.some((record) => record.target === host || record.target === edge || !host?.isConnected || !edge?.isConnected)
      if (needsRepair) repair()
      // A dialog the page opens (showModal sets `open`) goes into the top layer above the card.
      if (records.some((record) => record.attributeName === "open" && record.target !== host && opened(record.target) && covers(record.target)))
        retop()
      else if (needsRepair && host && !isPopoverOpen(host)) scheduleReopen()
    })
    observer.observe(document.documentElement, { childList: true, subtree: true, attributeFilter: ["open"] })
    if (host) observer.observe(host, { attributes: true })
    if (edge) observer.observe(edge, { attributes: true })
  } else {
    observer?.disconnect()
    observer = undefined
  }
  watchTopLayer(showing)
}

/** Whether `node` is an open dialog, which may be modal and so above the card. */
function opened(node: Node) {
  return node instanceof HTMLDialogElement && node.open
}

/**
 * Whether `element`, just put in the top layer, is over the card: a modal dialog (its backdrop covers the page) or
 * anything whose box meets the card's or the pill's. A popover elsewhere in the page (a password manager's menu under
 * a field, a site's dropdown) is left on top: raising the card over it would only start a fight for the top with
 * it.
 */
function covers(element: Node) {
  if (!(element instanceof Element)) return true
  try {
    if (element.matches(":modal")) return true
  } catch {
    // An engine without :modal: judge by the box.
  }
  const box = element.getBoundingClientRect()
  return [root?.getElementById("card"), root?.getElementById("pill")].some((part) => {
    if (!part) return false
    const own = part.getBoundingClientRect()
    return box.left < own.right && own.left < box.right && box.top < own.bottom && own.top < box.bottom
  })
}

const ALIVE_CHECK_MS = 500
let watching = false
let aliveTimer: ReturnType<typeof setInterval> | undefined
/**
 * While the card shows, puts it back on top when the page puts something in the top layer after it: a popover or
 * modal dialog (toggle events, which don't bubble but reach a capturing listener; dialogs fire them in recent
 * Chrome, the observer above catches them in older ones) or a fullscreen element. Also checks `chrome.runtime.id`
 * while the card is visible so an invalidated copy clears its orphaned card on a static page without touching the
 * DOM or emitting page-visible events. Over a modal dialog or a fullscreen element the card shows but Chrome makes it
 * inert like the rest of the page, so Continue takes clicks again once the dialog closes; the toolbar button works
 * anyway.
 */
function watchTopLayer(on: boolean) {
  if (on === watching) return
  watching = on
  const method = on ? "addEventListener" : "removeEventListener"
  document[method]("toggle", onTopLayer, true)
  document[method]("fullscreenchange", onTopLayer, true)
  if (on) {
    aliveTimer ??= setInterval(alive, ALIVE_CHECK_MS)
  } else if (aliveTimer !== undefined) {
    clearInterval(aliveTimer)
    aliveTimer = undefined
  }
}

function onTopLayer(event: Event) {
  if (!alive() || !waiting() || event.target === host) return
  if (event.type === "toggle" && ((event as ToggleEvent).newState !== "open" || !covers(event.target as Node))) return
  if (event.type === "fullscreenchange" && !document.fullscreenElement) return
  retop()
}

/** Re-tops or reopens at most this often per second, so a page can't loop with the card. */
const RETOPS_PER_SECOND = 10
let retops = { second: 0, count: 0 }
let reopenQueued: HTMLElement | undefined
let reopenTimer: ReturnType<typeof setTimeout> | undefined

function allowRetop() {
  const second = Math.floor(performance.now() / 1000)
  if (retops.second !== second) retops = { second, count: 0 }
  return ++retops.count <= RETOPS_PER_SECOND
}

function isPopoverOpen(element: HTMLElement) {
  try {
    return element.matches(":popover-open")
  } catch {
    return false
  }
}

function cancelReopen() {
  reopenQueued = undefined
  if (reopenTimer === undefined) return
  clearTimeout(reopenTimer)
  reopenTimer = undefined
}

function scheduleReopenRetry(target: HTMLElement) {
  if (reopenTimer !== undefined) return
  const delay = Math.max(1, Math.ceil((retops.second + 1) * 1000 - performance.now()))
  reopenTimer = setTimeout(() => {
    reopenTimer = undefined
    tryReopen(target)
  }, delay)
}

function tryReopen(target: HTMLElement) {
  if (!alive() || !waiting() || host !== target || isPopoverOpen(target)) return
  if (allowRetop()) raise()
  else scheduleReopenRetry(target)
}

/** Reopens the popover after the page closes it, coalesced and rate-limited with retop(). */
function scheduleReopen() {
  if (!alive() || !waiting() || !host || reopenQueued === host) return
  const target = host
  reopenQueued = target
  queueMicrotask(() => {
    if (reopenQueued !== target) return
    reopenQueued = undefined
    tryReopen(target)
  })
}

/** Moves the card to the top of the top layer: closing and opening a popover puts it last. */
function retop() {
  if (!host?.isConnected) {
    repair()
    if (host && !isPopoverOpen(host)) tryReopen(host)
    return
  }
  if (!allowRetop()) {
    if (!isPopoverOpen(host)) scheduleReopenRetry(host)
    return
  }
  try {
    if (isPopoverOpen(host)) host.hidePopover()
  } catch {
    // Not open; raise() opens it.
  }
  raise()
}

/** The page's origin as the user should read it: the site asking them to act. */
function pageOrigin() {
  const origin = location.origin
  return origin && origin !== "null" ? origin : location.protocol === "file:" ? location.href : "This page"
}

/** Puts the host and edge back in the document, without attributes a page may have set on them. */
function repair() {
  if (!host || !document.documentElement) return
  for (const name of host.getAttributeNames()) if (name !== "popover") host.removeAttribute(name)
  if (host.getAttribute("popover") !== "manual") host.setAttribute("popover", "manual")
  if (!host.isConnected) document.documentElement.append(host)
  if (edge) {
    for (const name of edge.getAttributeNames()) edge.removeAttribute(name)
    if (!edge.isConnected) document.documentElement.append(edge)
  }
}

/** Puts the host back in the document and the top layer, without attributes a page may have set on it. */
function raise() {
  repair()
  if (!host || !document.documentElement) return
  try {
    if (!host.matches(":popover-open")) {
      cancelReopen()
      host.showPopover()
    }
  } catch {
    // Another top-layer element (a modal dialog) can refuse it; the host still shows above the page.
  }
}

/**
 * Bitwarden's inline autofill button and list: a custom element with a random tag name, `popover="manual"`, no
 * id, class or children, a closed shadow root holding its extension frame, and inline `all: initial` plus fixed,
 * block, top z-index styles, all `!important`. browse's own popover host is a plain `div`, so it never matches.
 */
function isBitwardenInlineMenu(element: Element, tag: string): boolean {
  // Not `instanceof HTMLElement`: an element in a same-origin frame comes from that frame's realm.
  if (!("style" in element) || !tag.includes("-")) return false
  if (element.shadowRoot || element.childNodes.length > 0 || element.id || element.className) return false
  if (element.getAttribute("popover") !== "manual") return false
  const style = (element as HTMLElement).style
  const important = (name: string, value: string) =>
    style.getPropertyValue(name) === value && style.getPropertyPriority(name) === "important"
  return (
    important("position", "fixed") &&
    important("display", "block") &&
    important("z-index", "2147483647") &&
    // `all: initial !important`: once longhands are set after it, Chromium reports each remaining longhand as
    // "initial" but keeps the priority on `all`.
    style.getPropertyValue("color") === "initial" &&
    (style.getPropertyPriority("all") === "important" || style.getPropertyPriority("color") === "important")
  )
}

/** Built-in HTML tags that may host an author shadow root per DOM spec (plus any hyphenated custom element). */
const SHADOW_HOST_TAGS = new Set([
  "article",
  "aside",
  "blockquote",
  "body",
  "div",
  "footer",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "header",
  "main",
  "nav",
  "p",
  "section",
  "span",
])

function canHostShadowRoot(element: Element): boolean {
  const tag = element.tagName.toLowerCase()
  return tag.includes("-") || SHADOW_HOST_TAGS.has(tag)
}

/**
 * The element's shadow root, open or closed (password managers mount their frames in closed ones), or null. browse's
 * own card and edge are never looked into, and tags that cannot host author shadow roots skip `openOrClosedShadowRoot`.
 */
function shadowOf(element: Element): ShadowRoot | null {
  if (element === host || element === edge) return null
  if (element.shadowRoot) return element.shadowRoot
  if (!canHostShadowRoot(element)) return null
  try {
    // Chrome throws for an element that can't host a shadow root.
    const closed: unknown = chrome.dom?.openOrClosedShadowRoot?.(element as HTMLElement)
    return isShadowRoot(closed) ? closed : null
  } catch {
    return null
  }
}

/**
 * A shadow root from any realm: one inside a same-origin frame isn't `instanceof` this window's ShadowRoot, so the
 * node itself is asked.
 */
function isShadowRoot(value: unknown): value is ShadowRoot {
  return typeof value === "object" && value !== null && (value as { nodeType?: unknown }).nodeType === 11 && "host" in value
}

/** A same-origin frame's document, or null (cross-origin frames throw or give null). */
function frameDocument(element: Element): Document | null {
  if (element.tagName.toLowerCase() !== "iframe") return null
  try {
    return (element as HTMLIFrameElement).contentDocument ?? null
  } catch {
    return null
  }
}

/** What an overlay's shadow root may hold besides the foreign frames themselves: styles and inert wrappers. */
const OVERLAY_WRAPPER = /^(div|span|style)$/i
const INERT_ROLE = /^(presentation|none)$/i
const INTERACTIVE_ATTR = /^(tabindex|aria-label|aria-labelledby|aria-description|title|contenteditable|draggable)$/i

function isInertOverlayElement(element: Element): boolean {
  for (const name of element.getAttributeNames()) {
    const lower = name.toLowerCase()
    if (lower === "role") {
      if (!INERT_ROLE.test((element.getAttribute(name) ?? "").trim())) return false
      continue
    }
    if (lower.startsWith("on") || INTERACTIVE_ATTR.test(lower)) return false
  }
  return true
}

/**
 * A host that only exists to hold another extension's overlay: no light-DOM children, no interactive/accessible
 * attributes, and a shadow root holding nothing but foreign frames, styles and inert wrappers that actually contain
 * those frames (no text, no empty icon siblings, no other element, no nested shadow root). Removing it leaves no empty
 * top-layer box over the page, and the extension builds a fresh host next time. Anything else in the root may be the
 * site's, so then only the frame goes.
 */
function isOverlayHost(shadowHost: Element, shadow: ShadowRoot, isForeignFrame: (element: Element) => boolean): boolean {
  if (shadowHost === host || shadowHost === edge) return false
  if ((shadowHost.childNodes?.length ?? 0) > 0) return false
  if (!isInertOverlayElement(shadowHost)) return false
  const inspect = (node: Node): { ok: boolean; hasFrame: boolean } => {
    let hasFrame = false
    for (const child of Array.from(node.childNodes ?? [])) {
      // Comments say nothing; text is something the site shows.
      if (child.nodeType === 8) continue
      if (child.nodeType === 3) {
        if (child.textContent?.trim()) return { ok: false, hasFrame: false }
        continue
      }
      if (child.nodeType !== 1) return { ok: false, hasFrame: false }
      const element = child as Element
      if (isForeignFrame(element)) {
        hasFrame = true
        continue
      }
      if (!OVERLAY_WRAPPER.test(element.tagName) || shadowOf(element)) return { ok: false, hasFrame: false }
      if (element.tagName.toLowerCase() === "style") continue
      if (!isInertOverlayElement(element)) return { ok: false, hasFrame: false }
      const inner = inspect(element)
      if (!inner.ok || !inner.hasFrame) return { ok: false, hasFrame: false }
      hasFrame = true
    }
    return { ok: true, hasFrame }
  }
  const result = inspect(shadow)
  return result.ok && result.hasFrame
}

/**
 * Removes other extensions' frames and password-manager hosts (1Password's custom elements, Dashlane's webcard and
 * Bitwarden's inline menu and notification bar keep their UI in closed shadow roots, so the host itself goes) from
 * `root`, the open and closed shadow roots inside it, and its same-origin frames. A frame from another extension
 * makes Chrome refuse debugger commands or detach the debugger. Runs only on explicit relay eviction (`press Escape`
 * or an autofill menu mid-`fill`/`type`), so passkey prompts and normal pages stay untouched. Returns how many
 * elements it removed.
 */
function evictForeignFrames(root: Node): number {
  const own = `chrome-extension://${chrome.runtime.id}`
  const isExtFrame = (element: Element) => {
    const tag = element.tagName.toLowerCase()
    if (tag !== "iframe" && tag !== "frame" && tag !== "object" && tag !== "embed") return false
    const src = element.getAttribute("src") ?? element.getAttribute("data") ?? ""
    return src.startsWith("chrome-extension://") && !src.startsWith(own)
  }
  const isPasswordManagerHost = (element: Element) => {
    const tag = element.tagName.toLowerCase()
    return (
      tag.startsWith("com-1password-") ||
      element.hasAttribute("data-onepassword-extension") ||
      element.hasAttribute("data-lastpass-root") ||
      element.id.startsWith("bitwarden-") ||
      // Bitwarden's save/update notification bar keeps its extension frame in a closed shadow root.
      tag === "bit-notification-bar-root" ||
      isBitwardenInlineMenu(element, tag) ||
      // Dashlane's webcard host keeps its extension frame in a (usually closed) shadow root.
      (element.hasAttribute("data-dashlanecreated") && element.getAttribute("aria-label") === "dashlane webcard")
    )
  }
  /** Removes what `predicate` matches; with `overlays`, a match inside an overlay-only shadow host takes the host. */
  const sweep = (predicate: (element: Element) => boolean, overlays: boolean) => {
    let removed = 0
    /** Walks `node`; false once the shadow host it belongs to was removed, so the rest of that tree is left. */
    const visit = (node: Element | Document | ShadowRoot, shadowHost?: Element): boolean => {
      const elements = Array.from(node.querySelectorAll("*"))
      // Node types, not `instanceof`: nodes in a same-origin frame come from that frame's realm.
      for (const element of node.nodeType === 1 ? [node as Element, ...elements] : elements) {
        // Skip what went with an element removed earlier in this walk.
        if (element !== node && !node.contains(element)) continue
        if (predicate(element)) {
          if (overlays && shadowHost && isShadowRoot(node) && isOverlayHost(shadowHost, node, predicate)) {
            shadowHost.remove()
            removed++
            return false
          }
          element.remove()
          removed++
          continue
        }
        const shadow = shadowOf(element)
        if (shadow) visit(shadow, element)
        const frame = frameDocument(element)
        if (frame) visit(frame)
      }
      return true
    }
    if (root.nodeType === 1 || root.nodeType === 9 || root.nodeType === 11) visit(root as Element | Document | ShadowRoot)
    return removed
  }
  // Remove concrete chrome-extension:// frames first; only touch password-manager hosts if none were found, avoiding
  // needless DOM mutation of unrelated elements.
  const framesRemoved = sweep(isExtFrame, true)
  if (framesRemoved > 0) return framesRemoved
  return sweep(isPasswordManagerHost, false)
}

/** Tells the background the user pressed Continue, once per handoff. */
function complete(handoffId: string | undefined) {
  if (!alive() || !handoffId || handoffId !== current?.handoffId || completing === handoffId) return
  completing = handoffId
  render()
  void chrome.runtime.sendMessage({ action: "handoff.complete", handoffId }).catch(() => {
    completing = undefined
    render()
  })
}

/** How long a press waits for its click, which a touch screen sends a moment after the finger lifts. */
const CLICK_WAIT_MS = 300

/**
 * Completes the handoff when the user presses `button`. Page scripts can't reach the closed root, but a capturing
 * listener on window runs before the button's own and can keep the click from it, so two more signs of it count:
 * - the button's built-in action, asking to open `activated` (never shown): it happens even when no listener here
 *   got the click, and the page doesn't see it. Only canceling the click (preventDefault) stops it.
 * - a pointer pressed and released on the button with no click after it.
 */
function onPress(button: HTMLElement, activated: HTMLElement) {
  let pressed = false
  let fallback: ReturnType<typeof setTimeout> | undefined
  button.addEventListener("click", (event) => {
    clearTimeout(fallback)
    // A script's click must not run the built-in action either.
    if (!event.isTrusted) return event.preventDefault()
    complete(current?.handoffId)
  })
  activated.addEventListener("beforetoggle", (event) => {
    event.preventDefault()
    clearTimeout(fallback)
    // This event is trusted even after a script's click, so ask for a recent user gesture too.
    if (event.isTrusted && navigator.userActivation.isActive) complete(current?.handoffId)
  })
  button.addEventListener("pointerdown", (event) => {
    pressed = event.isTrusted && event.button === 0
  })
  for (const type of ["pointerleave", "pointercancel"]) button.addEventListener(type, () => (pressed = false))
  button.addEventListener("pointerup", (event) => {
    if (!pressed || !event.isTrusted) return
    pressed = false
    const handoffId = current?.handoffId
    clearTimeout(fallback)
    fallback = setTimeout(() => complete(handoffId), CLICK_WAIT_MS)
  })
}

function create() {
  edge = document.createElement("div")
  edge.attachShadow({ mode: "closed" }).innerHTML = `<style>${EDGE_STYLE}</style><div id="vignette"></div>`
  host = document.createElement("div")
  host.setAttribute("popover", "manual")
  root = host.attachShadow({ mode: "closed" })
  root.innerHTML = `<style>${STYLE}</style>
    <div id="card" role="dialog" aria-labelledby="title" aria-describedby="message">
      <div id="head"><span id="dot"></span><span id="title">Your turn</span><span id="source">${MARK}browse</span></div>
      <p id="origin"></p>
      <p id="message"></p>
      <div id="actions"><button id="continue" type="button" popovertarget="activated">Continue</button></div>
    </div>
    <div id="activated" popover="manual"></div>
    <div id="pill" role="status" aria-live="polite">${MARK}<span id="label"></span><span id="light"></span></div>`
  onPress(root.getElementById("continue")!, root.getElementById("activated")!)
  // The page can close the popover (hidePopover); open it again while the handoff waits, rate-limited with retop().
  const element = host
  element.addEventListener("toggle", (event) => {
    if (host === element && (event as ToggleEvent).newState === "closed") scheduleReopen()
  })
  return root
}

function removeHost() {
  cancelReopen()
  host?.remove()
  edge?.remove()
  edge = undefined
  host = undefined
  root = undefined
}

function clear() {
  current = undefined
  completing = undefined
  observer?.disconnect()
  observer = undefined
  watchTopLayer(false)
  removeHost()
}

const MARK = `<svg class="mark" viewBox="0 0 16 20" width="9" height="11" aria-hidden="true"><path d="M12 16H4V8h8v8Z" fill="currentColor" opacity=".45"/><path d="M12 4H4v12h8V4Zm4 16H0V0h16v20Z" fill="currentColor"/></svg>`

// Colors follow the color scheme preference; the page itself may be light or dark either way, so both
// surfaces are opaque enough to read on anything. Fonts are system fonts only: a page's own @font-face
// rules apply inside the shadow root, so a family like "Inter" could resolve to the site's file.
const STYLE = `
  :host { all: initial !important; display: flex !important; flex-direction: column !important;
    align-items: flex-end !important; gap: 10px !important; position: fixed !important; inset: auto 0 0 auto !important;
    width: max-content !important; height: auto !important; max-width: 100vw !important; margin: 0 !important;
    padding: 0 12px 12px !important; border: 0 !important; box-sizing: border-box !important;
    background: transparent !important; overflow: visible !important; z-index: 2147483647 !important;
    pointer-events: none !important; }
  * { box-sizing: border-box; }
  #pill, #card { --bg: #161616; --fg: #ededed; --muted: #a0a0a0; --faint: #707070; --ring: rgba(255,255,255,.09);
    --running: #f5a524; --waiting: #4c8dff; --idle: #7a7a7a; --button: #ededed; --button-fg: #111; --button-hover: #fff;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif; font-style: normal;
    font-synthesis: none; text-transform: none; text-align: left; -webkit-font-smoothing: antialiased; color: var(--fg); }
  #pill { position: relative; display: inline-flex; align-items: center; gap: 7px; height: 26px;
    padding: 0 10px 0 9px; border-radius: 999px; background: color-mix(in srgb, var(--bg) 92%, transparent);
    box-shadow: 0 0 0 1px var(--ring), 0 6px 16px rgba(0,0,0,.22); backdrop-filter: blur(10px);
    font-size: 12px; font-weight: 500; line-height: 26px; letter-spacing: -.01em; white-space: nowrap; }
  .mark { flex: none; display: block; }
  #pill .mark { color: var(--fg); }
  #label { display: block; }
  #light { flex: none; width: 6px; height: 6px; border-radius: 999px; background: var(--idle); }
  #pill[data-state="waiting"] #light { background: var(--waiting); box-shadow: 0 0 0 3px color-mix(in srgb, var(--waiting) 24%, transparent); }
  #card { position: relative; width: 320px; max-width: calc(100vw - 24px); padding: 12px 12px 12px 14px;
    border-radius: 12px; background: var(--bg); pointer-events: auto; user-select: text;
    box-shadow: 0 0 0 1px var(--ring), 0 18px 44px rgba(0,0,0,.34); animation: enter .22s cubic-bezier(.2,.8,.2,1) both; }
  #head { display: flex; align-items: center; gap: 8px; height: 20px; }
  #dot { flex: none; width: 7px; height: 7px; border-radius: 999px; background: var(--waiting);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--waiting) 24%, transparent); }
  #title { font-size: 13px; font-weight: 600; line-height: 20px; letter-spacing: -.01em; }
  #source { margin-left: auto; display: inline-flex; align-items: center; gap: 5px; color: var(--faint); font-size: 11.5px;
    font-weight: 500; line-height: 20px; }
  #source .mark { width: 7px; height: 9px; }
  #origin { margin: 6px 0 0; color: var(--fg); font-size: 12px; font-weight: 500; line-height: 17px; overflow-wrap: anywhere; }
  #message { margin: 6px 0 12px; color: var(--muted); font-size: 13px; line-height: 19px; overflow-wrap: anywhere; }
  #actions { display: flex; justify-content: flex-end; }
  #continue { all: unset; box-sizing: border-box; cursor: pointer; height: 28px; padding: 0 12px; border-radius: 7px;
    background: var(--button); color: var(--button-fg); font-family: inherit; font-size: 13px; font-weight: 500; line-height: 28px;
    transition: background-color .12s; }
  #continue:hover { background: var(--button-hover); }
  #continue:focus-visible { outline: 2px solid var(--waiting); outline-offset: 2px; }
  #continue:disabled { cursor: default; opacity: .6; }
  @media (prefers-color-scheme: light) {
    #pill, #card { --bg: #ffffff; --fg: #171717; --muted: #5f5f5f; --faint: #8f8f8f; --ring: rgba(0,0,0,.09);
      --running: #d97706; --waiting: #2563eb; --idle: #a3a3a3; --button: #171717; --button-fg: #fff; --button-hover: #000; }
    #pill { box-shadow: 0 0 0 1px var(--ring), 0 6px 16px rgba(0,0,0,.10); }
    #card { box-shadow: 0 0 0 1px var(--ring), 0 18px 44px rgba(0,0,0,.14); }
  }
  @keyframes enter { from { opacity: 0; transform: translateY(6px) scale(.98); } }
  @media (prefers-reduced-motion: reduce) { #light, #card { animation: none !important; } }
`

// The edge isn't in the top layer: whatever the page or another extension puts there (a password manager's menu) is
// drawn over it, unobscured. pointer-events: none, so it never takes a click.
const EDGE_STYLE = `
  :host { all: initial !important; display: block !important; position: fixed !important; inset: 0 !important;
    margin: 0 !important; padding: 0 !important; border: 0 !important; background: transparent !important;
    z-index: 2147483647 !important; pointer-events: none !important; }
  #vignette { position: absolute; inset: 0; pointer-events: none; box-shadow: inset 0 0 0 2px rgba(76,141,255,.55), inset 0 0 80px rgba(76,141,255,.10);
    animation: fade .3s ease-out both; }
  @keyframes fade { from { opacity: 0; } }
  @media (prefers-reduced-motion: reduce) { #vignette { animation: none !important; } }
`
