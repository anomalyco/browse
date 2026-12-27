// Headless check of how snapshot refs behave after the page changes, in a plain page with no extension or relay:
//   PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=<chrome> bun test/snapshot-refs-browser.ts [--browser <chrome>]
// Runs under Bun because it loads cli/src TypeScript directly. The browser is --browser, else
// PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH, else patchright-core's own Chromium.
import assert from "node:assert/strict"
import { parseArgs } from "node:util"
import { chromium, type Page } from "patchright-core"
import { createSnapshotHelpers, type SnapshotRefRegistry } from "../src/snapshot.ts"
import { registerRefSelector } from "../src/snapshot/ref-selector.ts"

const { values: options } = parseArgs({ options: { browser: { type: "string" } } })
const executablePath = options.browser || process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || chromium.executablePath()
const browser = await chromium.launch({ executablePath })
const context = await browser.newContext()
await registerRefSelector(context)

// Each page records clicks in window.clicked and exposes window.mutate() for the change under test. execute runs
// actions with a 30 s timeout, and so does every page here.
async function open(html: string) {
  const page = await context.newPage()
  page.setDefaultTimeout(30_000)
  await page.setContent(`<!doctype html><title>t</title>${html}<script>window.clicked ??= []</script>`)
  const registry: SnapshotRefRegistry = { selectors: new Map() }
  const helpers = createSnapshotHelpers(page, registry)
  const text = await helpers.snapshot()
  const refFor = (line: RegExp): string => {
    const id = new RegExp(`${line.source} \\[ref=(e\\d+)`).exec(text)?.[1]
    assert.ok(id, `no ref for ${line} in:\n${text}`)
    return id
  }
  return { page, helpers, text, refFor, registry }
}
// Patchright evaluates in an isolated world, so page script globals are reached through script tags and the DOM.
const clicked = async (page: Page): Promise<string[]> => {
  await page.addScriptTag({ content: "document.body.dataset.clicked = JSON.stringify(clicked)" })
  return JSON.parse(await page.evaluate(() => document.body.dataset.clicked ?? "[]"))
}
const run = (page: Page, code: string) => page.addScriptTag({ content: code })
async function timed<T>(action: () => Promise<T>): Promise<{ ms: number; value?: T; error?: string }> {
  const started = Date.now()
  try {
    const value = await action()
    return { ms: Date.now() - started, value }
  } catch (error) {
    return { ms: Date.now() - started, error: error instanceof Error ? error.message : String(error) }
  }
}
const fast = (ms: number) => assert.ok(ms >= 2_500 && ms < 6_000, `took ${ms}ms`)
const results: Record<string, string> = {}

try {
  {
    // An empty identity is checked even though the outline uses a stand-in. Label proxies omit identity.
    const { page, helpers, text, refFor, registry } = await open(`
      <button id="action" style="width:100px;height:40px"></button>
      <label><input type="checkbox" style="width:0;height:0">Remember me</label>
      <div role="textbox" contenteditable style="height:40px"></div>
      <div contenteditable style="height:40px"></div>`)
    const action = refFor(/button "button"/)
    const proxy = refFor(/checkbox "Remember me"/)
    const editor = refFor(/textbox "textbox"/)
    const plain = refFor(/div "div"/)
    assert.doesNotMatch(text, /button ""/)
    const entry = (id: string) => registry.latestSnapshot?.entries.find((item) => item.refId === id)
    assert.equal(entry(action)?.identityName, "")
    assert.equal(entry(proxy)?.role, "label")
    assert.equal(entry(proxy)?.identityName, undefined)
    assert.equal(entry(plain)?.identityName, undefined)
    await helpers.ref(plain).fill("First")
    await helpers.ref(plain).fill("Second")
    await helpers.ref(editor).fill("First")
    await helpers.ref(editor).fill("Second")
    assert.equal(await helpers.ref(action).count(), 1)
    await page.locator("#action").evaluate((button) => { button.textContent = "Delete" })
    assert.equal(await helpers.ref(action).count(), 0)
    await assert.rejects(helpers.snapshot({ within: helpers.ref(action) }), /no longer identifies/)
    results.unnamed = "PASS"
  }

  {
    // Unlabeled file inputs inside open shadow roots use the shared naming engine (not Patchright's "Choose File"),
    // go stale once given an ARIA label, and hide when their shadow host gains aria-hidden (case-insensitively).
    const { page, helpers, refFor, registry } = await open(`
      <div id="host"></div>
      <div id="hidden-host"></div>
      <script>
        const root = document.getElementById("host").attachShadow({ mode: "open" })
        root.innerHTML = '<input id="file" type="file"><span id="del">Delete</span><button id="save" aria-label="Save" style="width:80px;height:30px"></button>'
        root.getElementById("file").onclick = (event) => { event.preventDefault(); clicked.push("file") }
        root.getElementById("save").onclick = () => clicked.push("save")
        const hiddenRoot = document.getElementById("hidden-host").attachShadow({ mode: "open" })
        hiddenRoot.innerHTML = "<button>Secret</button>"
        hiddenRoot.querySelector("button").onclick = () => clicked.push("secret")
      </script>`)
    const file = refFor(/button "button"/)
    const save = refFor(/button "Save"/)
    const secret = refFor(/button "Secret"/)
    assert.ok(registry.selectors.get(file)?.selector.includes(" >> "))
    assert.equal(await helpers.ref(file).count(), 1)
    await helpers.ref(file).click()
    assert.deepEqual(await clicked(page), ["file"])
    assert.equal(await helpers.ref(secret).count(), 1)
    for (const value of ["true", "TRUE", "True"]) {
      await run(page, `document.getElementById("hidden-host").setAttribute("aria-hidden", ${JSON.stringify(value)})`)
      assert.equal(await helpers.ref(secret).count(), 0)
    }
    await assert.rejects(helpers.ref(secret).click({ timeout: 300 }))
    await run(page, `document.getElementById("hidden-host").setAttribute("aria-hidden", "FALSE")`)
    assert.equal(await helpers.ref(secret).count(), 1)
    await run(page, `document.getElementById("host").shadowRoot.getElementById("file").setAttribute("aria-label", "Upload")`)
    assert.equal(await helpers.ref(file).count(), 0)
    const stale = await timed(() => helpers.ref(file).click())
    assert.match(stale.error ?? "", new RegExp(`ref ${file} is stale: unnamed button now reads "Upload"; call snapshot\\(\\) again`))
    fast(stale.ms)
    assert.deepEqual(await clicked(page), ["file"])
    await run(page, `document.getElementById("host").shadowRoot.getElementById("save").setAttribute("aria-labelledby", "del")`)
    assert.equal(await helpers.ref(save).count(), 0)
    const relabeled = await timed(() => helpers.ref(save).click())
    assert.match(relabeled.error ?? "", new RegExp(`ref ${save} is stale: button "Save" now reads "Delete"; call snapshot\\(\\) again`))
    fast(relabeled.ms)
    assert.deepEqual(await clicked(page), ["file"])
    const after = await helpers.snapshot()
    const fresh = /button "Upload" \[ref=(e\d+)/.exec(after)?.[1]
    assert.ok(fresh && fresh !== file, after)
    assert.equal(await helpers.ref(fresh).count(), 1)
    await helpers.ref(fresh).click()
    assert.deepEqual(await clicked(page), ["file", "file"])
    results.shadowFile = `PASS ${stale.ms}ms`
  }

  {
    // Image inputs are buttons named by alt/title/"Submit", so swapping an unnamed input to an image button (or
    // renaming its alt) makes the old ref stale. An empty button gaining an external <label for> also goes stale.
    const dot = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
    const { page, helpers, refFor } = await open(`
      <input id="x" style="width:80px;height:30px">
      <input id="img" type="image" alt="Go" src="${dot}" style="width:40px;height:40px" onclick="event.preventDefault(); clicked.push('img')">
      <button id="ext" style="width:80px;height:30px" onclick="clicked.push('ext')"></button>`)
    const x = refFor(/textbox "textbox"/)
    const img = refFor(/button "Go"/)
    const ext = refFor(/button "button"/)
    await helpers.ref(img).click()
    await run(page, `
      document.getElementById("x").outerHTML = '<input id="x" type="image" alt="Delete" src="${dot}" style="width:40px;height:40px">'
      document.getElementById("x").onclick = (event) => { event.preventDefault(); clicked.push("delete") }
      document.getElementById("img").alt = "Delete"
      const label = document.createElement("label")
      label.htmlFor = "ext"
      label.textContent = "Remove"
      document.body.append(label)`)
    const swapped = await timed(() => helpers.ref(x).click())
    assert.match(swapped.error ?? "", new RegExp(`ref ${x} is stale: unnamed textbox is now button "Delete"; call snapshot\\(\\) again`))
    fast(swapped.ms)
    const renamed = await timed(() => helpers.ref(img).click())
    assert.match(renamed.error ?? "", new RegExp(`ref ${img} is stale: button "Go" now reads "Delete"; call snapshot\\(\\) again`))
    fast(renamed.ms)
    assert.equal(await helpers.ref(ext).count(), 0)
    await assert.rejects(helpers.snapshot({ within: helpers.ref(ext) }), /no longer identifies/)
    assert.deepEqual(await clicked(page), ["img"])
    results.imageInput = `PASS ${swapped.ms}ms`
  }

  {
    // Implicit links require href: removing href from an unnamed <a> makes its ref stale instead of clicking it.
    // Mixed-case aria-hidden hides unnamed refs rather than letting clicks through.
    const { page, helpers, refFor } = await open(`
      <a id="x" href="/safe" style="display:inline-block;width:80px;height:30px"></a>
      <button id="hidden" style="width:80px;height:30px" onclick="clicked.push('hidden')"></button>`)
    const link = refFor(/link "link"/)
    const hidden = refFor(/button "button"/)
    assert.equal(await helpers.ref(link).count(), 1)
    assert.equal(await helpers.ref(hidden).count(), 1)
    await run(page, `
      const a = document.getElementById("x")
      a.removeAttribute("href")
      a.onclick = () => clicked.push("danger")
      document.getElementById("hidden").setAttribute("aria-hidden", "TRUE")`)
    assert.equal(await helpers.ref(link).count(), 0)
    assert.equal(await helpers.ref(hidden).count(), 0)
    const stale = await timed(() => helpers.ref(link).click())
    assert.match(stale.error ?? "", new RegExp(`ref ${link} is stale: unnamed link is now a ""; call snapshot\\(\\) again`))
    fast(stale.ms)
    await assert.rejects(helpers.ref(hidden).click({ timeout: 300 }))
    await run(page, `document.getElementById("hidden").setAttribute("aria-hidden", "True")`)
    assert.equal(await helpers.ref(hidden).count(), 0)
    assert.deepEqual(await clicked(page), [])
    results.anchorHrefAndAriaHidden = `PASS ${stale.ms}ms`
  }

  {
    // A control whose name changed fails within the grace period, says what changed and clicks nothing.
    const { page, helpers, refFor } = await open(`<a data-test="shopping-cart-link" role="button" href="#cart" aria-label="Cart, empty" onclick="clicked.push('cart')">cart</a>`)
    const cart = refFor(/button "Cart, empty"/)
    await run(page, `document.querySelector("a").setAttribute("aria-label", "Cart, 2 items")`)
    const result = await timed(() => helpers.ref(cart).click())
    assert.match(result.error ?? "", new RegExp(`^click: Error: ref ${cart} is stale: button "Cart, empty" now reads "Cart, 2 items"; call snapshot\\(\\) again\n`))
    assert.doesNotMatch(result.error ?? "", /page\.locator|\{"/)
    fast(result.ms)
    assert.deepEqual(await clicked(page), [])
    results.renamed = `PASS ${result.ms}ms`
  }

  {
    // A form re-mounted with a new structure fails fast instead of acting on the look-alike "Search" button.
    const { page, helpers, refFor } = await open(`<form id="searchform"><input type="search" aria-label="Search site"><button type="button">Search</button></form>`)
    const box = refFor(/searchbox "Search site"/)
    const button = refFor(/button "Search"/)
    await run(page, `
      const form = document.getElementById("searchform")
      form.innerHTML = '<div><input role="combobox" aria-label="Search site"><span><button type="button" onclick="clicked.push(1)">Search</button></span></div>'`)
    const filled = await timed(() => helpers.ref(box).fill("eiffel"))
    assert.match(filled.error ?? "", new RegExp(`ref ${box} is stale: searchbox "Search site" is now combobox "Search site"; call snapshot\\(\\) again`))
    const result = await timed(() => helpers.ref(button).click())
    assert.match(result.error ?? "", new RegExp(`ref ${button} is stale: button "Search" is gone`))
    fast(result.ms)
    assert.deepEqual(await clicked(page), [])
    results.remount = `PASS ${result.ms}ms`
  }

  {
    // Re-running a click on a "Delete" that opened a confirm dialog never reaches the dialog's own "Delete".
    const { page, helpers, refFor } = await open(`
      <main><button onclick="this.remove(); document.querySelector('dialog').showModal(); clicked.push('delete')">Delete</button></main>
      <dialog><p>Sure?</p><button onclick="clicked.push('confirm')">Delete</button></dialog>`)
    const remove = refFor(/button "Delete"/)
    await helpers.ref(remove).click()
    const again = await timed(() => helpers.ref(remove).click())
    assert.match(again.error ?? "", /is stale: button "Delete" is gone/)
    assert.deepEqual(await clicked(page), ["delete"])
    results.hiddenTwin = `PASS ${again.ms}ms`
  }

  {
    // A twin with the same role and name inside a closed shadow root isn't the ref's element either.
    const { page, helpers, refFor } = await open(`<div id="host"><button onclick="clicked.push('light')">Go</button></div>`)
    const go = refFor(/button "Go"/)
    await run(page, `
      const host = document.getElementById("host")
      host.innerHTML = ""
      const shadow = host.attachShadow({ mode: "closed" })
      shadow.innerHTML = '<span><button>Go</button></span>'
      shadow.querySelector("button").onclick = () => clicked.push("shadow")`)
    const result = await timed(() => helpers.ref(go).click())
    assert.match(result.error ?? "", /is stale: button "Go" is gone/)
    fast(result.ms)
    assert.deepEqual(await clicked(page), [])
    results.closedShadow = `PASS ${result.ms}ms`
  }

  {
    // Slotted block children keep their word boundary and inline ones stay joined, even around hidden siblings.
    const { page, helpers, refFor } = await open(`
      <x-action id="reports"><span style="display:block">Open</span><span style="display:block">Reports</span></x-action>
      <x-action id="rainbow"><span>Rain</span><span>bow</span></x-action>
      <x-action id="sunset"><span>Sun</span><span hidden>x</span><span style="display:none">y</span><span>set</span></x-action>
      <script>
        for (const el of document.querySelectorAll("x-action")) {
          el.attachShadow({ mode: "open" }).innerHTML = "<button><slot></slot></button>"
          el.shadowRoot.querySelector("button").onclick = () => clicked.push(el.id)
        }
      </script>`)
    await helpers.ref(refFor(/button "Open Reports"/)).click()
    await helpers.ref(refFor(/button "Rainbow"/)).click()
    await helpers.ref(refFor(/button "Sunset"/)).click()
    assert.deepEqual(await clicked(page), ["reports", "rainbow", "sunset"])
    results.slottedBlocks = "PASS"
  }

  {
    // Slot fallback is read once: replaced when the slot is filled, used when it is empty, and text after the slot
    // is still read.
    const { page, helpers, refFor } = await open(`
      <x-action id="save">Save</x-action><x-action id="empty"></x-action>
      <x-suffix id="suffix">Open</x-suffix>
      <script>
        for (const el of document.querySelectorAll("x-action")) {
          el.attachShadow({ mode: "open" }).innerHTML = "<button><slot>Default</slot></button>"
          el.shadowRoot.querySelector("button").onclick = () => clicked.push(el.id)
        }
        const suffix = document.querySelector("x-suffix")
        suffix.attachShadow({ mode: "open" }).innerHTML = "<button><slot>Fallback</slot> now</button>"
        suffix.shadowRoot.querySelector("button").onclick = () => clicked.push(suffix.id)
      </script>`)
    await helpers.ref(refFor(/button "Save"/)).click()
    await helpers.ref(refFor(/button "Default"/)).click()
    await helpers.ref(refFor(/button "Open now"/)).click()
    assert.deepEqual(await clicked(page), ["save", "empty", "suffix"])
    results.slotFallback = "PASS"
  }

  {
    // Reads never throw: polling isVisible() and count() on a stale ref for longer than the grace period keeps
    // returning false and 0, and an aria-hidden control is matched no more than getByRole matched it.
    const { page, helpers, refFor } = await open(`<div><button>Save</button></div><div aria-hidden="true"><button>Hidden</button></div>`)
    const save = refFor(/button "Save"/)
    const hidden = refFor(/button "Hidden"/)
    await run(page, `document.querySelector("button").textContent = "Saved"`)
    const ref = helpers.ref(save)
    const started = Date.now()
    while (Date.now() - started < 4_000) {
      assert.equal(await ref.isVisible(), false)
      assert.equal(await ref.count(), 0)
      await page.waitForTimeout(250)
    }
    assert.equal(await helpers.ref(hidden).count(), 0)
    results.reads = "PASS"
  }

  {
    // Content skipped by content-visibility (a closed <details>, hidden="until-found") gets no ref, so snapshot never
    // offers a control the click would wait on as hidden (#786); opening the <details> brings the ref back.
    const html = `<details><summary>Cancel order</summary><p>This cannot be undone.</p><button>Cancel now</button></details>
      <div hidden="until-found"><button>Found</button></div><div style="content-visibility:hidden"><button>Skipped</button></div>`
    const { page, helpers, text } = await open(html)
    assert.match(text, /summary "Cancel order" \[ref=e\d+/)
    assert.doesNotMatch(text, /Cancel now|cannot be undone|Found|Skipped/)
    await run(page, `document.querySelector("details").open = true`)
    assert.match(await helpers.snapshot(), /button "Cancel now" \[ref=e\d+/)
    results.contentVisibility = "PASS"
  }

  {
    // Each action gets its own grace period: an earlier miss on the same locator doesn't shorten the next one.
    const { page, helpers, refFor } = await open(`<div><button onclick="clicked.push('save')">Save</button></div>`)
    const ref = helpers.ref(refFor(/button "Save"/))
    await run(page, `const save = document.querySelector("button"); save.textContent = "Saving…"; setTimeout(() => save.textContent = "Save", 5000)`)
    const first = await timed(() => ref.click())
    assert.match(first.error ?? "", /now reads "Saving…"/)
    const second = await timed(() => ref.click())
    assert.equal(second.error, undefined)
    assert.ok(second.ms >= 1_000, `took ${second.ms}ms`)
    assert.deepEqual(await clicked(page), ["save"])
    results.perCallGrace = `PASS ${first.ms}ms then ${second.ms}ms`
  }

  for (const [label, html, line, change] of [
    // A label that reads "Saving…" for 2 s still gets clicked.
    ["savingLabel", `<div><button onclick="clicked.push('clicked')">Save</button></div>`, /button "Save"/,
      `const save = document.querySelector("button"); save.textContent = "Saving…"; setTimeout(() => save.textContent = "Save", 2000)`],
    // So does a control that's gone for 2 s while its form re-mounts.
    ["remountGap", `<div id="root"><form><button type="button" onclick="clicked.push('clicked')">Go</button></form></div>`, /button "Go"/,
      `const root = document.getElementById("root"); const html = root.innerHTML; root.innerHTML = "<p>Loading…</p>"; setTimeout(() => root.innerHTML = html, 2000)`],
    // A ref that still matches but is hidden for longer than the grace period keeps waiting, as before.
    ["hiddenWait", `<div><button onclick="clicked.push('clicked')">Open</button></div>`, /button "Open"/,
      `const open = document.querySelector("button"); open.style.display = "none"; setTimeout(() => open.style.display = "", 5000)`],
    // So does a match covered by an overlay.
    ["overlay", `<button id="go" onclick="clicked.push('clicked')">Go</button>`, /button "Go"/,
      `const overlay = document.createElement("div"); overlay.style.cssText = "position:fixed;inset:0"; document.body.append(overlay); setTimeout(() => overlay.remove(), 4000)`],
  ] as const) {
    const { page, helpers, refFor } = await open(html)
    const id = refFor(line)
    await run(page, change)
    const result = await timed(() => helpers.ref(id).click())
    assert.equal(result.error, undefined, label)
    assert.ok(result.ms >= 1_500, `${label} took ${result.ms}ms`)
    assert.deepEqual(await clicked(page), ["clicked"], label)
    results[label] = `PASS ${result.ms}ms`
  }

  {
    // An action that passes its own timeout waits that long, like a plain locator, instead of failing after 3 s.
    const { page, helpers, refFor } = await open(`<div><button onclick="clicked.push('save')">Save</button></div>`)
    const save = refFor(/button "Save"/)
    await run(page, `const save = document.querySelector("button"); save.textContent = "Saving…"; setTimeout(() => save.textContent = "Save", 4500)`)
    const result = await timed(() => helpers.ref(save).click({ timeout: 10_000 }))
    assert.equal(result.error, undefined)
    assert.ok(result.ms >= 4_000, `took ${result.ms}ms`)
    assert.deepEqual(await clicked(page), ["save"])
    results.explicitTimeout = `PASS ${result.ms}ms`
  }

  {
    // A ref inside a same-origin iframe resolves in that frame, and fails fast there once its control is renamed.
    const frame = `<button onclick="parent.clicked.push('pay')">Pay</button><button onclick="parent.clicked.push('back')">Back</button>`
    const { page, helpers, refFor } = await open(`<iframe title="Checkout" style="width:300px;height:120px" srcdoc="${frame.replaceAll('"', "&quot;")}"></iframe>`)
    const pay = refFor(/button "Pay"/)
    const back = refFor(/button "Back"/)
    await helpers.ref(back).click()
    await run(page, `document.querySelector("iframe").contentDocument.querySelector("button").textContent = "Paid"`)
    const result = await timed(() => helpers.ref(pay).click())
    assert.match(result.error ?? "", new RegExp(`ref ${pay} is stale: button "Pay" now reads "Paid"; call snapshot\\(\\) again`))
    fast(result.ms)
    assert.equal(await helpers.ref(pay).count(), 0)
    assert.deepEqual(await clicked(page), ["back"])
    results.iframe = `PASS ${result.ms}ms`
  }

  {
    // A plain locator keeps Playwright's normal wait: it's still waiting well past the grace period.
    const { page } = await open(`<main></main>`)
    const pending = timed(() => page.locator("#late").click())
    await page.waitForTimeout(6_000)
    await run(page, `const late = document.createElement("button"); late.id = "late"; late.textContent = "Late"; late.onclick = () => clicked.push("late"); document.body.append(late)`)
    const result = await pending
    assert.equal(result.error, undefined)
    assert.ok(result.ms >= 6_000, `took ${result.ms}ms`)
    assert.deepEqual(await clicked(page), ["late"])
    results.plainLocator = `PASS ${result.ms}ms`
  }

  {
    // Refs keep their ids into a snapshot with different options, still scope snapshot({ within }), and stay strict
    // about a page change.
    const { page, helpers, text, refFor } = await open(`<main><button>One</button><button>Two</button></main>`)
    const one = refFor(/button "One"/)
    const smaller = await helpers.snapshot({ maxItems: 1 })
    assert.match(smaller, new RegExp(`button "One" \\[ref=${one}\\]`), `${text}\n---\n${smaller}`)
    assert.match(await helpers.snapshot({ within: helpers.ref(one) }), /button "One"/)
    await page.evaluate(() => history.pushState({}, "", "#moved"))
    assert.throws(() => helpers.ref(one), /Snapshot refs are stale after a page change; call snapshot\(\) again/)
    results.ids = "PASS"
  }

  console.log(JSON.stringify(results))
} finally {
  await browser.close()
}
