import { $ } from "bun"
import { afterAll, describe, expect, test } from "bun:test"
import { createHash } from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import vm from "node:vm"
import {
  checkFirefoxSourceZip,
  checkFirefoxZip,
  FIREFOX_DATA_COLLECTION_REQUIRED,
  FIREFOX_EXTENSION_ID,
  FIREFOX_MIN_VERSION,
} from "../scripts/check-artifacts"
import { buildHelpersBundle } from "../scripts/package-firefox"
import { packageFirefox } from "../scripts/webextension"
import { manifestVersionFields } from "../scripts/version"
import { formatPairingCode, normalizePairingCode, pairingCodeMaterial, pairingProof } from "../src/shared/pairing"
import { createBackgroundController } from "../firefox-ext/src/background"
import { deepActiveElement, handleKey, handlePointer, insertIntoEditable, resetInputState } from "../firefox-ext/src/content/input"
import { createContentDispatcher } from "../firefox-ext/src/content/main"
import { createNetworkManager } from "../firefox-ext/src/network"
import { computeBadge } from "../firefox-ext/src/relay-client"
import {
  buildTabAuthorizationMessage,
  computeUiViewModel,
  formatCodeInput,
  hostnameLabel,
  parsePairBannerMode,
} from "../firefox-ext/src/ui"
import { extensionRoute, firefoxExtensionRoute, firefoxHelperBundleVersion } from "../src/shared/wire"

const root = path.resolve(import.meta.dir, "..")
const tempDirs: string[] = []

afterAll(() => {
  for (const dir of tempDirs) fs.rmSync(dir, { recursive: true, force: true })
})

function tmpDir(prefix: string) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  tempDirs.push(dir)
  return dir
}

function sha256(file: string): string {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex")
}

async function repack(fromZip: string, mutate: (dir: string) => void | Promise<void>) {
  const work = tmpDir("browse-ff-mutate-")
  const outZip = path.join(tmpDir("browse-ff-out-"), "test.zip")
  await $`unzip -q ${fromZip} -d ${work}`.quiet()
  await mutate(work)
  await $`zip -qrX ${outZip} .`.cwd(work).quiet()
  return outZip
}

function packageIsolated() {
  return packageFirefox(root, {
    distDir: tmpDir("browse-ff-dist-"),
    releaseDir: tmpDir("browse-ff-rel-"),
  })
}

describe("Firefox WebExtension packaging, source archive, and reproducibility", () => {
  test("packageFirefox builds deterministic AMO install + source zips that pass all checks", async () => {
    const first = await packageIsolated()
    const second = await packageIsolated()

    expect(fs.existsSync(first.zip)).toBe(true)
    expect(fs.existsSync(first.sourceZip)).toBe(true)
    expect(fs.existsSync(path.join(first.distDir, "helpers-bundle.js"))).toBe(true)
    expect(fs.existsSync(path.join(first.distDir, "background-bundle.js"))).toBe(true)
    expect(fs.existsSync(path.join(first.distDir, "content-bundle.js"))).toBe(true)
    expect(fs.existsSync(path.join(first.distDir, "ui-bundle.js"))).toBe(true)

    expect(await checkFirefoxZip(first.zip, first.version)).toEqual([])
    expect(await checkFirefoxSourceZip(first.sourceZip, first.version)).toEqual([])
    const reviewer = JSON.parse(await $`unzip -p ${first.sourceZip} package.json`.quiet().text())
    expect(reviewer.scripts["build:firefox"]).toBe("bun scripts/package-firefox.ts")
    expect(reviewer.scripts["build:safari"]).toBeUndefined()

    // Reproducibility: two independent builds produce byte-identical install & source zips.
    expect(sha256(first.zip)).toBe(sha256(second.zip))
    expect(sha256(first.sourceZip)).toBe(sha256(second.sourceZip))

    // Bundles are readable / unminified (contain multi-line formatting & clear identifiers).
    const bgBundle = fs.readFileSync(path.join(first.distDir, "background-bundle.js"), "utf8")
    expect(bgBundle.split("\n").length).toBeGreaterThan(200)
    expect(bgBundle).toContain("assertGrantStillValid")
    expect(bgBundle).toContain("loadReplace: true")

    const manifest = JSON.parse(fs.readFileSync(path.join(first.distDir, "manifest.json"), "utf8"))
    const expected = manifestVersionFields(first.version)
    expect(manifest.manifest_version).toBe(2)
    expect(manifest.version).toBe(expected.version)
    expect(manifest.version_name).toBe(expected.version_name)
    expect(manifest.browser_specific_settings.gecko.id).toBe(FIREFOX_EXTENSION_ID)
    expect(Number.parseFloat(manifest.browser_specific_settings.gecko.strict_min_version)).toBeGreaterThanOrEqual(
      FIREFOX_MIN_VERSION,
    )
    expect([...manifest.browser_specific_settings.gecko.data_collection_permissions.required].sort()).toEqual(
      [...FIREFOX_DATA_COLLECTION_REQUIRED].sort(),
    )

    // Simulated dev release version
    const devVersion = "0.4.1-dev.42"
    const devExpected = manifestVersionFields(devVersion)
    const devZip = await repack(first.zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.version = devExpected.version
      m.version_name = devExpected.version_name
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(devZip, devVersion)).toEqual([])
  })

  test("checkFirefoxZip and checkFirefoxSourceZip reject tampered manifests, secrets, and missing files", async () => {
    const { zip, sourceZip, version } = await packageIsolated()

    expect(await checkFirefoxZip(zip, "9.9.9")).toEqual(
      expect.arrayContaining([expect.stringContaining("manifest version")]),
    )

    const badId = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.id = "wrong@example.com"
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badId, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("browser_specific_settings.gecko.id")]),
    )

    const badDataConsent = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.data_collection_permissions.required = ["none"]
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badDataConsent, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("data_collection_permissions.required")]),
    )

    const oldMinVer = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.strict_min_version = "128.0"
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(oldMinVer, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("strict_min_version")]),
    )

    const withSecret = await repack(zip, (dir) => {
      fs.writeFileSync(path.join(dir, "relay-pairing.json"), JSON.stringify({ code: "ABCD1234" }))
    })
    expect(await checkFirefoxZip(withSecret, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("relay-pairing.json")]),
    )

    const badPerm = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.permissions.push("webRequestBlocking")
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badPerm, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("webRequestBlocking")]),
    )

    const noHelpers = await repack(zip, (dir) => {
      fs.rmSync(path.join(dir, "helpers-bundle.js"))
    })
    expect(await checkFirefoxZip(noHelpers, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("missing helpers-bundle.js")]),
    )

    const srcWithSecret = await repack(sourceZip, (dir) => {
      fs.writeFileSync(path.join(dir, "relay-pairing.json"), JSON.stringify({ code: "ABCD1234" }))
    })
    expect(await checkFirefoxSourceZip(srcWithSecret, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("relay-pairing.json")]),
    )

    const contaminated = await repack(sourceZip, (dir) => {
      for (const name of ["src/shared/.env.local", "firefox-ext/src/node_modules/a.ts", "rust/target/b", ".git/config"]) {
        fs.mkdirSync(path.dirname(path.join(dir, name)), { recursive: true })
        fs.writeFileSync(path.join(dir, name), "unexpected")
      }
    })
    expect((await checkFirefoxSourceZip(contaminated, version)).filter((p) => p.includes("unexpected source file"))).toHaveLength(4)

    const srcMissingBuildMd = await repack(sourceZip, (dir) => {
      fs.rmSync(path.join(dir, "BUILD.md"))
    })
    expect(await checkFirefoxSourceZip(srcMissingBuildMd, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("missing BUILD.md")]),
    )
  })
})

describe("Shared pairing crypto and packaged content-script privilege isolation (P0-1)", () => {
  test("shared pairing.ts binds proofs per route and rejects legacy codes when allowLegacy is false", async () => {
    expect(normalizePairingCode("oiL1-2345", { allowLegacy: false })).toEqual({ code: "01112345", legacy: false })
    expect(normalizePairingCode("ABCDEFGU", { allowLegacy: false })).toBeUndefined()
    expect(normalizePairingCode("A".repeat(32), { allowLegacy: false })).toBeUndefined()
    expect(normalizePairingCode("A".repeat(32), { allowLegacy: true })).toEqual({ code: "A".repeat(32), legacy: true })
    expect(formatPairingCode("01112345")).toBe("0111-2345")

    const code = normalizePairingCode("0111-2345", { allowLegacy: false })!
    const mat = await pairingCodeMaterial(code)
    expect(mat).toHaveLength(64)

    const token = "a".repeat(43)
    const own = "n".repeat(32)
    const peer = "p".repeat(32)
    const chromeProof = await pairingProof(token, "extension", 19988, own, peer, extensionRoute)
    const ffProof = await pairingProof(token, "extension", 19988, own, peer, firefoxExtensionRoute)
    expect(ffProof).not.toBe(chromeProof)
    expect(await pairingProof(token, "extension", 19988, own, peer)).toBe(chromeProof)
  })

  test("built helpers-bundle.js + content-bundle.js refuse arbitrary eval/call, protect browser.storage, and run packaged ops with browserName:firefox", async () => {
    const { distDir } = await packageIsolated()
    const bundleSrc = await buildHelpersBundle()
    expect(bundleSrc).not.toContain("__NAMING__")
    expect(bundleSrc).not.toContain("__CAPTURE__")
    expect(bundleSrc).toContain('browserName: "firefox"')
    expect(bundleSrc).toContain(firefoxHelperBundleVersion)

    const contentBundleSrc = fs.readFileSync(path.join(distDir, "content-bundle.js"), "utf8")
    // No raw eval or Function constructor in the built content bundle!
    expect(contentBundleSrc).not.toContain("(0, eval)")
    expect(contentBundleSrc).not.toContain("new Function")

    let storageAccessed = false
    const iframeA = {
      tagName: "IFRAME",
      src: "https://same.example/frame",
      name: "",
      clientWidth: 200,
      clientHeight: 100,
      getAttribute: () => "https://same.example/frame",
      getBoundingClientRect: () => ({ left: 100, top: 50, width: 208, height: 112 }),
    }
    const iframeB = {
      tagName: "IFRAME",
      src: "https://same.example/frame",
      name: "",
      clientWidth: 200,
      clientHeight: 100,
      getAttribute: () => "https://same.example/frame",
      getBoundingClientRect: () => ({ left: 300, top: 50, width: 208, height: 112 }),
    }
    const frameIds = new Map<unknown, number>([
      [iframeA, 11],
      [iframeB, 22],
    ])

    let listener: ((msg: unknown, sender: unknown) => Promise<unknown> | undefined) | undefined
    const sandbox: Record<string, unknown> = {
      Symbol, Map, Error, SyntaxError, Object, Array, JSON, Math, Number, String, Boolean, Set, RegExp, Promise, Date,
      crypto: globalThis.crypto,
      parseFloat: globalThis.parseFloat,
      navigator: { platform: "MacIntel", userAgent: "Firefox" },
      performance: { getEntriesByType: () => [] },
      setTimeout,
      clearTimeout,
      requestAnimationFrame: (cb: () => void) => queueMicrotask(cb),
      getComputedStyle: () => ({
        borderLeftWidth: "4px",
        borderRightWidth: "4px",
        borderTopWidth: "6px",
        borderBottomWidth: "6px",
        paddingLeft: "2px",
        paddingTop: "3px",
        transform: "none",
      }),
      browser: {
        storage: {
          local: {
            get: async () => {
              storageAccessed = true
              return { bfxTokens: { "127.0.0.1:19988": "SUPER-SECRET-TOKEN" } }
            },
          },
        },
        runtime: {
          id: "browse@anoma.ly",
          getFrameId: (el: unknown) => frameIds.get(el) ?? -1,
          onMessage: {
            addListener: (fn: (msg: unknown, sender: unknown) => Promise<unknown> | undefined) => {
              listener = fn
            },
          },
        },
      },
      window: { name: "top-win", visualViewport: null, scrollX: 0, scrollY: 0, innerWidth: 1024, innerHeight: 768, devicePixelRatio: 1 },
      document: {
        title: "Test Page",
        URL: "https://example.com/",
        readyState: "complete",
        contentType: "text/html",
        querySelector: () => null,
        documentElement: null,
        body: null,
        activeElement: iframeB,
        elementFromPoint: () => iframeB,
        querySelectorAll: () => [iframeA, iframeB],
      },
      location: { href: "https://example.com/" },
      history: { length: 1, go: () => {} },
    }
    sandbox.globalThis = sandbox

    vm.runInNewContext(bundleSrc, sandbox)
    vm.runInNewContext(contentBundleSrc, sandbox)

    const own = { id: "browse@anoma.ly" }
    expect(listener!({ __bfx: true, action: "ping", payload: {} }, { id: "evil@other.ext" })).toBeUndefined()
    expect(listener!({ __bfx: true, action: "ping", payload: {} }, undefined)).toBeUndefined()

    // P0-1 negative regression: arbitrary evaluate and call are REFUSED and cannot touch browser.storage!
    const evalAttempt = (await listener!(
      { __bfx: true, action: "evaluate", payload: { expression: "browser.storage.local.get('bfxTokens')", awaitPromise: true } },
      own,
    )) as { ok: boolean; error: { code: string } }
    expect(evalAttempt.ok).toBe(false)
    expect(evalAttempt.error.code).toBe("unsupported")

    const callAttempt = (await listener!(
      { __bfx: true, action: "call", payload: { functionDecl: "async () => browser.storage.local.get()", args: [] } },
      own,
    )) as { ok: boolean; error: { code: string } }
    expect(callAttempt.ok).toBe(false)
    expect(callAttempt.error.code).toBe("unsupported")
    expect(storageAccessed).toBe(false)

    // ping reports docToken and helpersVersion
    const pingRes = (await listener!({ __bfx: true, action: "ping", payload: {} }, own)) as {
      ok: boolean
      docToken: string
      result: { docToken: string; helpersVersion: string }
    }
    expect(pingRes.ok).toBe(true)
    expect(pingRes.docToken).toBeTruthy()
    expect(pingRes.result.helpersVersion).toBe(firefoxHelperBundleVersion)

    // installHelpers produces a document-namespaced handle token
    const helpersRes = (await listener!({ __bfx: true, action: "installHelpers", payload: {} }, own)) as {
      ok: boolean
      docToken: string
      result: { kind: string; token: string }
    }
    expect(helpersRes.ok).toBe(true)
    expect(helpersRes.result.kind).toBe("object")
    expect(helpersRes.result.token).toMatch(/:h1$/)

    // callHelper runs allowlisted packaged methods (e.g. frameInfo) and returns null for parses without compiling JS
    const frameInfoRes = (await listener!(
      {
        __bfx: true,
        action: "callHelper",
        payload: { receiverToken: helpersRes.result.token, method: "frameInfo", specJson: "[]", handleTokens: [] },
      },
      own,
    )) as { ok: boolean; result: { value: { title: string } } }
    expect(frameInfoRes.ok).toBe(true)
    expect(frameInfoRes.result.value.title).toBe("Test Page")

    const frame = (await listener!(
      {
        __bfx: true,
        action: "callHelper",
        payload: { receiverToken: helpersRes.result.token, method: "nextFrame", specJson: '[{"v":500}]', awaitPromise: true },
      },
      own,
    )) as { ok: boolean; result: { value: boolean } }
    expect(frame.ok).toBe(true)
    expect(frame.result.value).toBe(true)

    const parsesRes = (await listener!(
      {
        __bfx: true,
        action: "callHelper",
        payload: { receiverToken: helpersRes.result.token, method: "parses", specJson: '[{"v":"1+1"}]', handleTokens: [] },
      },
      own,
    )) as { ok: boolean; result: { value: unknown } }
    expect(parsesRes.ok).toBe(true)
    expect(parsesRes.result.value).toBeNull()

    // Non-allowlisted or prototype methods on callHelper are REFUSED
    const protoRes = (await listener!(
      {
        __bfx: true,
        action: "callHelper",
        payload: { receiverToken: helpersRes.result.token, method: "constructor", specJson: "[]", handleTokens: [] },
      },
      own,
    )) as { ok: boolean; error: { code: string } }
    expect(protoRes.ok).toBe(false)
    expect(protoRes.error.code).toBe("unsupported")

    // Stale expectedDocToken fails closed
    const staleRes = (await listener!(
      { __bfx: true, action: "probe", payload: { expectedDocToken: "wrong-doc-token" } },
      own,
    )) as { ok: boolean; error: { code: string } }
    expect(staleRes.ok).toBe(false)
    expect(staleRes.error.code).toBe("stale")

    // iframeHit uses getFrameId, accounts for border + padding, and reports transformed:false for unscaled iframe
    const hit = (await listener!({ __bfx: true, action: "iframeHit", payload: { x: 310, y: 60 } }, own)) as {
      ok: boolean
      result: { isIframe: boolean; frameId: number; left: number; top: number; transformed: boolean }
    }
    expect(hit.result).toMatchObject({ isIframe: true, frameId: 22, left: 306, top: 59, transformed: false })

    // findFrameElement disambiguates identical sibling iframes using getFrameId and refuses unknown frameId
    const foundB = (await listener!(
      { __bfx: true, action: "findFrameElement", payload: { frameId: 22, url: "https://same.example/frame", name: "" } },
      own,
    )) as { ok: boolean; result: { token: string } }
    const infoB = (await listener!({ __bfx: true, action: "iframeInfo", payload: { token: foundB.result.token } }, own)) as {
      ok: boolean
      result: { isIframe: boolean; frameId: number }
    }
    expect(infoB.result).toMatchObject({ isIframe: true, frameId: 22 })
    expect(storageAccessed).toBe(false)
  })
})

describe("Firefox WebExtension UI state transitions, stone theme, and toolbar badge", () => {
  test("popup hides pairing form in disclosure when connected, hides empty tabs when unpaired, and toggles current tab", () => {
    // 1. Unpaired popup: shows pairing card directly, hides empty agent tabs / connected view
    const unpaired = computeUiViewModel(
      { status: "unpaired", pairing: "none", address: "127.0.0.1:19988", tabs: [] },
      { isPopup: true, pairMode: "none" },
    )
    expect(unpaired.showPairCard).toBe(true)
    expect(unpaired.showConnectedView).toBe(false)
    expect(unpaired.showTabsSection).toBe(false)
    expect(unpaired.showUnpair).toBe(false)
    expect(unpaired.statusLabel).toBe("Not paired")

    // 2. Connected popup with 0 tabs and unshared active web tab: hides pair card, shows hero lend button, quiet empty state
    const connectedIdle = computeUiViewModel(
      {
        status: "connected",
        pairing: "token",
        address: "127.0.0.1:19988",
        browserName: "Firefox",
        tabs: [],
        activeTab: { id: 42, title: "Example Docs", url: "https://www.example.com/docs", authorized: false, shareable: true },
      },
      { isPopup: true, pairMode: "none" },
    )
    expect(connectedIdle.showPairCard).toBe(false)
    expect(connectedIdle.showConnectedView).toBe(true)
    expect(connectedIdle.showTabsHeading).toBe(false)
    expect(connectedIdle.currentTab).toMatchObject({
      title: "Example Docs",
      host: "example.com",
      authorized: false,
      buttonLabel: "Share this tab",
      buttonDisabled: false,
      showHint: false,
    })
    expect(buildTabAuthorizationMessage({ id: 42, authorized: false })).toEqual({
      bfxUi: "setTabAuthorization",
      tabId: 42,
      authorized: true,
    })

    // 3. Connected popup after lending active tab: toggles to "Stop sharing" with explicit authorized:false intent
    const connectedShared = computeUiViewModel(
      {
        status: "connected",
        pairing: "token",
        address: "127.0.0.1:19988",
        tabs: [{ id: 42, title: "Example Docs", url: "https://www.example.com/docs", source: "lent" }],
        activeTab: { id: 42, title: "Example Docs", url: "https://www.example.com/docs", authorized: true, source: "lent", shareable: true },
      },
      { isPopup: true, pairMode: "none" },
    )
    expect(connectedShared.showTabsHeading).toBe(true)
    expect(connectedShared.currentTab.authorized).toBe(true)
    expect(connectedShared.currentTab.buttonLabel).toBe("Stop sharing")
    expect(connectedShared.currentTab.buttonDisabled).toBe(false)
    expect(buildTabAuthorizationMessage({ id: 42, authorized: true })).toEqual({
      bfxUi: "setTabAuthorization",
      tabId: 42,
      authorized: false,
    })

    // 4. Restricted about:/moz-extension: page disables lend button with muted hint
    const restricted = computeUiViewModel(
      {
        status: "connected",
        pairing: "token",
        address: "127.0.0.1:19988",
        tabs: [],
        activeTab: { id: 9, title: "Debugging", url: "about:debugging#/runtime/this-firefox", authorized: false, shareable: false },
      },
      { isPopup: true, pairMode: "none" },
    )
    expect(restricted.currentTab.buttonDisabled).toBe(true)
    expect(restricted.currentTab.showHint).toBe(true)

    // 5. Options page pairing banners for prompt, scrubbed, blocked, and connected states
    expect(parsePairBannerMode("?pair=prompt")).toBe("prompt")
    expect(parsePairBannerMode("?pair=scrubbed")).toBe("scrubbed")
    expect(parsePairBannerMode("?pair=blocked")).toBe("blocked")
    expect(parsePairBannerMode("")).toBe("none")

    const optsPrompt = computeUiViewModel(
      { status: "unpaired", address: "127.0.0.1:19988", pendingPair: { address: "127.0.0.1:19990" }, tabs: [] },
      { isPopup: false, pairMode: "prompt" },
    )
    expect(optsPrompt.pairedBanner).toMatchObject({ visible: true, tone: "warn" })
    expect(optsPrompt.pairedBanner.text).toContain("127.0.0.1:19990")

    const optsScrubbed = computeUiViewModel(
      { status: "unpaired", address: "127.0.0.1:19988", tabs: [] },
      { isPopup: false, pairMode: "scrubbed" },
    )
    expect(optsScrubbed.pairedBanner).toMatchObject({ visible: true, tone: "warn" })
    expect(optsScrubbed.pairedBanner.text).toContain("scrubbed")

    const optsBlocked = computeUiViewModel(
      { status: "connected", address: "127.0.0.1:19988", tabs: [] },
      { isPopup: false, pairMode: "blocked" },
    )
    expect(optsBlocked.pairedBanner).toMatchObject({ visible: true, tone: "warn" })
    expect(optsBlocked.pairedBanner.text).toContain("already paired")

    const optsPaired = computeUiViewModel(
      { status: "connected", address: "127.0.0.1:19988", tabs: [] },
      { isPopup: false, pairMode: "prompt" },
    )
    expect(optsPaired.pairedBanner).toMatchObject({ visible: true, tone: "success" })
    expect(optsPaired.pairedBanner.text).toContain("paired with OpenCode Browse")
  })

  test("code auto-formatter, hostname helper, badge states, and HTML/CSS design invariants hold", () => {
    expect(formatCodeInput("abcd1234")).toBe("ABCD-1234")
    expect(formatCodeInput("ab cd-ef gh 99")).toBe("ABCD-EFGH")
    expect(formatCodeInput("abc")).toBe("ABC")
    expect(hostnameLabel("https://www.github.com/anomalyco/browse")).toBe("github.com")
    expect(hostnameLabel("about:debugging")).toBe("about:debugging")

    expect(computeBadge("connected", true, 1)).toMatchObject({ text: "ON", color: "#16a34a" })
    expect(computeBadge("connected", false, 2)).toMatchObject({ text: "2", color: "#3b3b3b" })
    expect(computeBadge("connected", false, 0)).toMatchObject({ text: "" })
    expect(computeBadge("unpaired", false, 0)).toMatchObject({ text: "!" })
    expect(computeBadge("offline", false, 0)).toMatchObject({ text: "" })

    const css = fs.readFileSync(path.join(root, "firefox-ext", "ui.css"), "utf8")
    const popupHtml = fs.readFileSync(path.join(root, "firefox-ext", "popup.html"), "utf8")
    const optionsHtml = fs.readFileSync(path.join(root, "firefox-ext", "options.html"), "utf8")

    // Stone palette (no generic Bootstrap blue) and single-row field headers (never display:grid on <label>)
    expect(css).not.toContain("#2563eb")
    expect(css).not.toMatch(/label\s*\{\s*display:\s*grid/)
    expect(css).toContain('@import "@opencode/ui/styles/tokens"')
    expect(css).toContain('@import "@opencode/ui/button.css"')
    expect(popupHtml).toContain('<details id="connection-disclosure" class="disclosure">')
    expect(popupHtml).toContain('<div class="field-head">')
    expect(optionsHtml).toContain('<div class="field-head">')
  })

  test("popups from user-lent tabs stay unauthorized until explicit relay attach and revoke cleanly on release", async () => {
    const g = globalThis as Record<string, unknown>
    const prevBrowser = g.browser
    const onCreatedListeners: Array<(tab: { id?: number; openerTabId?: number; windowId?: number; url?: string }) => void> = []
    const noopEvent = { addListener: () => {}, removeListener: () => {} }
    g.browser = {
      tabs: {
        onCreated: {
          addListener: (fn: (tab: { id?: number; openerTabId?: number; windowId?: number; url?: string }) => void) =>
            onCreatedListeners.push(fn),
          removeListener: () => {},
        },
        onRemoved: noopEvent,
        get: async (id: number) => ({ id, windowId: 1, url: `https://example.test/tab-${id}` }),
      },
      webNavigation: {
        onBeforeNavigate: noopEvent,
        onCommitted: noopEvent,
        onDOMContentLoaded: noopEvent,
        onCompleted: noopEvent,
        onReferenceFragmentUpdated: noopEvent,
        onHistoryStateUpdated: noopEvent,
        onErrorOccurred: noopEvent,
      },
      webRequest: {
        onBeforeRequest: noopEvent,
        onSendHeaders: noopEvent,
        onBeforeRedirect: noopEvent,
        onResponseStarted: noopEvent,
        onCompleted: noopEvent,
        onErrorOccurred: noopEvent,
      },
    }

    try {
      const emitted: Array<{ event: string; params: Record<string, unknown> }> = []
      const net = createNetworkManager()
      const ctrl = createBackgroundController(net, () => {})
      net.attachListeners((event, params) => emitted.push({ event, params }))

      // Lent tab 50 opens personal popup 51 while idle: NEVER granted upfront!
      net.grantTab(50, "lent")
      for (const fn of onCreatedListeners) {
        fn({ id: 51, openerTabId: 50, windowId: 1, url: "https://personal.test/popup" })
      }
      expect(net.isAuthorized(51)).toBe(false)
      expect(emitted).toContainEqual({
        event: "tab.created",
        params: { tabId: 51, openerTabId: 50, windowId: 1, url: "https://personal.test/popup" },
      })
      await expect(ctrl.handleRpc("tabs.frames", { tabId: 51 })).rejects.toMatchObject({ code: "refused" })
      await expect(ctrl.handleRpc("tabs.screenshot", { tabId: 51 })).rejects.toMatchObject({ code: "refused" })
      expect(await ctrl.handleRpc("tabs.windows", { tabIds: [51] })).toEqual({})

      // Relay rejects adoption and sends tabs.release -> even tabs.attach is now permanently refused.
      await ctrl.handleRpc("tabs.release", { tabId: 51 })
      await expect(ctrl.handleRpc("tabs.attach", { tabId: 51, leaseId: "l-51" })).rejects.toMatchObject({ code: "refused" })

      // Lent tab 50 opens popup 52 while busy: relay explicitly calls tabs.attach -> promotes cleanly to popup grant.
      for (const fn of onCreatedListeners) {
        fn({ id: 52, openerTabId: 50, windowId: 1, url: "https://agent.test/popup" })
      }
      expect(net.isAuthorized(52)).toBe(false)
      const attached = (await ctrl.handleRpc("tabs.attach", { tabId: 52, leaseId: "l-52" })) as { tabId: number }
      expect(attached.tabId).toBe(52)
      expect(net.getTabGrant(52)?.source).toBe("popup")
    } finally {
      g.browser = prevBrowser
    }
  })

  test("tabs.create falls back to windows.create only when no normal window exists and cleans up on disconnect", async () => {
    const g = globalThis as Record<string, unknown>
    const prevBrowser = g.browser
    let normalWindows: Array<{ id: number }> = []
    let tabsCreateError: Error = new Error("An unexpected error occurred")
    const getAllCalls: unknown[] = []
    const winCreateCalls: unknown[] = []
    const removedTabs: number[] = []
    let nextWindowCreateHook: ((win: { id: number; tabs: Array<{ id: number; windowId: number }> }) => Promise<{ id: number; tabs: Array<{ id: number; windowId: number }> }>) | null = null

    g.browser = {
      tabs: {
        get: async (id: number) => ({ id, windowId: 7, url: "https://example.test/" }),
        create: async () => {
          throw tabsCreateError
        },
        remove: async (tabId: number) => {
          removedTabs.push(tabId)
        },
      },
      windows: {
        getAll: async (info?: unknown) => {
          getAllCalls.push(info)
          return normalWindows
        },
        create: async (opts: unknown) => {
          winCreateCalls.push(opts)
          const win = { id: 90, tabs: [{ id: 901, windowId: 90 }] }
          if (nextWindowCreateHook) {
            const hook = nextWindowCreateHook
            nextWindowCreateHook = null
            return hook(win)
          }
          return win
        },
      },
    }

    try {
      const net = createNetworkManager()
      const ctrl = createBackgroundController(net, () => {})

      // (a) No normal window open: falls back to windows.create, grants tab, and returns { tabId, windowId }.
      normalWindows = []
      const created = await ctrl.handleRpc("tabs.create", { url: "https://example.com/", active: false })
      expect(created).toEqual({ tabId: 901, windowId: 90 })
      expect(getAllCalls).toEqual([{ windowTypes: ["normal"] }])
      expect(winCreateCalls).toEqual([{ focused: false, url: "https://example.com/" }])
      expect(net.getTabGrant(901)?.source).toBe("created")

      // (b) Normal window exists: genuine tabs.create error propagates without opening a spurious window.
      normalWindows = [{ id: 1 }]
      tabsCreateError = new Error("Illegal URL: about:config")
      winCreateCalls.length = 0
      await expect(ctrl.handleRpc("tabs.create", { url: "about:config", active: false })).rejects.toThrow(
        "Illegal URL: about:config",
      )
      expect(winCreateCalls).toEqual([])

      // Explicit besideTabId never falls back to a new window even if 0 normal windows remain.
      normalWindows = []
      tabsCreateError = new Error("Invalid window ID: 7")
      net.grantTab(70, "created")
      getAllCalls.length = 0
      await expect(ctrl.handleRpc("tabs.create", { besideTabId: 70, url: "https://example.com/", active: false })).rejects.toThrow(
        "Invalid window ID: 7",
      )
      expect(getAllCalls).toEqual([])
      expect(winCreateCalls).toEqual([])

      // (c) Connection closes mid-fallback windows.create: created tab is removed, not granted, and disconnected is thrown.
      normalWindows = []
      tabsCreateError = new Error("An unexpected error occurred")
      let connected = true
      nextWindowCreateHook = async (win) => {
        connected = false
        return { id: 91, tabs: [{ id: 902, windowId: 91 }] }
      }
      await expect(
        ctrl.handleRpc("tabs.create", { url: "https://example.com/dc", active: true }, () => connected),
      ).rejects.toMatchObject({ code: "disconnected" })
      expect(winCreateCalls).toEqual([{ focused: true, url: "https://example.com/dc" }])
      expect(removedTabs).toEqual([902])
      expect(net.isAuthorized(902)).toBe(false)
    } finally {
      g.browser = prevBrowser
    }
  })
})

describe("Firefox WebExtension value-input editing, Shadow DOM focus, and pointer stealth fidelity", () => {
  test("email/number value editing, no-op edit suppression, Shadow DOM activeElement, and pointer chrome/movement fidelity", async () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevWin = g.window
    const prevInputCtor = g.HTMLInputElement
    const prevTextareaCtor = g.HTMLTextAreaElement
    const prevMouse = g.MouseEvent
    const prevPointer = g.PointerEvent
    const prevKey = g.KeyboardEvent
    const prevInputEv = g.InputEvent

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }

    let nativeSetterCalls = 0
    class FakeInput {
      nodeType = 1
      tagName = "INPUT"
      type: string
      disabled = false
      readOnly = false
      selectionStart: number | null
      selectionEnd: number | null
      #value: string
      sanitize: ((v: string) => string) | null = null
      cancelBeforeInput = false
      events: FakeEvent[] = []
      setSelectionRange?: (start: number, end: number) => void

      constructor(type: string, value = "", withSelection = false) {
        this.type = type
        this.#value = value
        this.selectionStart = withSelection ? value.length : null
        this.selectionEnd = withSelection ? value.length : null
        if (withSelection) {
          this.setSelectionRange = (s, e) => {
            this.selectionStart = s
            this.selectionEnd = e
          }
        }
      }
      get value() {
        return this.#value
      }
      set value(v: string) {
        nativeSetterCalls++
        this.#value = this.sanitize ? this.sanitize(v) : v
      }
      select() {}
      dispatchEvent(ev: FakeEvent) {
        this.events.push(ev)
        if (ev.type === "beforeinput" && this.cancelBeforeInput) ev.preventDefault()
        return !ev.defaultPrevented
      }
    }

    g.HTMLInputElement = FakeInput
    g.HTMLTextAreaElement = class FakeTextarea {}
    g.MouseEvent = FakeEvent
    g.PointerEvent = FakeEvent
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent

    try {
      resetInputState()

      // 1. <input type="email">: insertIntoEditable, native setter, per-char typing, Ctrl+A + replace, Backspace/Delete, beforeinput cancel
      const email = new FakeInput("email", "", false)
      // Shadow instance setter (like React's value tracker) to prove native HTMLInputElement.prototype setter is invoked.
      let instanceSetterCalls = 0
      Object.defineProperty(email, "value", {
        get: () => Object.getOwnPropertyDescriptor(FakeInput.prototype, "value")!.get!.call(email),
        set: (v: string) => {
          instanceSetterCalls++
          Object.getOwnPropertyDescriptor(FakeInput.prototype, "value")!.set!.call(email, v)
        },
        configurable: true,
      })
      g.window = { screenX: 100, screenY: 50, outerWidth: 1280, innerWidth: 1280, outerHeight: 885, innerHeight: 800, scrollBy: () => {} }
      g.document = { activeElement: email, body: null, documentElement: null, elementFromPoint: () => email }

      expect(insertIntoEditable(email as unknown as Element, "hi")).toEqual({ ok: true })
      expect(email.value).toBe("hi")
      expect(nativeSetterCalls).toBeGreaterThan(0)
      expect(instanceSetterCalls).toBe(0)
      expect(email.events.map((e) => e.type)).toEqual(["beforeinput", "input"])

      // Per-char handleKey typing appends cleanly
      for (const ch of "@a.co") {
        expect(handleKey({ down: true, key: ch, text: ch })).toEqual({ ok: true })
      }
      expect(email.value).toBe("hi@a.co")

      // Normal Backspace deletes last char; Delete at end is a no-op without firing spurious `input`
      expect(handleKey({ down: true, key: "Backspace" })).toEqual({ ok: true })
      expect(email.value).toBe("hi@a.c")
      email.events.length = 0
      expect(handleKey({ down: true, key: "Delete" })).toEqual({ ok: true })
      expect(email.value).toBe("hi@a.c")
      expect(email.events.map((e) => e.type)).toEqual(["keydown", "beforeinput"])

      // Ctrl+A + Shift + uppercase char replaces entire value
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(handleKey({ down: false, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "Shift", modifiers: 8 })).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "X", text: "X", modifiers: 8 })).toEqual({ ok: true })
      expect(email.value).toBe("X")

      // Ctrl+A + Delete clears to ""
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "Delete" })).toEqual({ ok: true })
      expect(email.value).toBe("")

      // Backspace on empty value does NOT fire spurious `input`
      email.events.length = 0
      expect(handleKey({ down: true, key: "Backspace" })).toEqual({ ok: true })
      expect(email.events.map((e) => e.type)).toEqual(["keydown", "beforeinput"])

      // Ctrl+A + Backspace clears, and pointer down clears selectAllTarget
      expect(insertIntoEditable(email as unknown as Element, "keep")).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      handlePointer({ kind: "down", x: 10, y: 10, button: "left" })
      expect(insertIntoEditable(email as unknown as Element, "!")).toEqual({ ok: true })
      expect(email.value).toBe("keep!")
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "Backspace" })).toEqual({ ok: true })
      expect(email.value).toBe("")

      // beforeinput cancellation refuses edit cleanly
      expect(insertIntoEditable(email as unknown as Element, "stay")).toEqual({ ok: true })
      email.cancelBeforeInput = true
      email.events.length = 0
      expect(insertIntoEditable(email as unknown as Element, "nope")).toMatchObject({ ok: false, code: "refused" })
      expect(email.value).toBe("stay")
      expect(email.events.map((e) => e.type)).toEqual(["beforeinput"])

      // 2. <input type="number">: valid edits succeed; sanitized/invalid ("abc", trailing ".", leading "-") revert
      const num = new FakeInput("number", "42", false)
      num.sanitize = (v) => (v === "" || /^-?\d+(\.\d+)?$/.test(v) ? v : "")
      g.document = { activeElement: num, body: null, documentElement: null, elementFromPoint: () => num }
      expect(insertIntoEditable(num as unknown as Element, "5")).toEqual({ ok: true })
      expect(num.value).toBe("425")
      num.events.length = 0
      expect(insertIntoEditable(num as unknown as Element, "abc")).toMatchObject({ ok: false, code: "unsupported" })
      expect(num.value).toBe("425")
      expect(num.events.map((e) => e.type)).toEqual(["beforeinput"])
      expect(insertIntoEditable(num as unknown as Element, ".")).toMatchObject({ ok: false, code: "unsupported" })
      expect(num.value).toBe("425")
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(insertIntoEditable(num as unknown as Element, "-")).toMatchObject({ ok: false, code: "unsupported" })
      expect(num.value).toBe("425")
      expect(handleKey({ down: true, key: "a", modifiers: 2 })).toEqual({ ok: true })
      expect(insertIntoEditable(num as unknown as Element, "-12.5")).toEqual({ ok: true })
      expect(num.value).toBe("-12.5")

      // 3. Selection text input: no-op Backspace at 0 and Delete at end do NOT fire spurious `input`
      const textInput = new FakeInput("text", "abc", true)
      textInput.selectionStart = 0
      textInput.selectionEnd = 0
      g.document = { activeElement: textInput, body: null, documentElement: null, elementFromPoint: () => textInput }
      textInput.events.length = 0
      expect(handleKey({ down: true, key: "Backspace" })).toEqual({ ok: true })
      expect(textInput.value).toBe("abc")
      expect(textInput.events.map((e) => e.type)).toEqual(["keydown", "beforeinput"])
      textInput.selectionStart = 3
      textInput.selectionEnd = 3
      textInput.events.length = 0
      expect(handleKey({ down: true, key: "Delete" })).toEqual({ ok: true })
      expect(textInput.events.map((e) => e.type)).toEqual(["keydown", "beforeinput"])

      // 4. Shadow DOM deepActiveElement() routes keystrokes & main.ts insertText into open shadow root (and avoids cycles)
      const shadowInput = new FakeInput("email", "", false)
      const innerHost = { nodeType: 1, tagName: "INNER-HOST", shadowRoot: { activeElement: shadowInput }, dispatchEvent: () => true }
      const outerHost = { nodeType: 1, tagName: "OUTER-HOST", shadowRoot: { activeElement: innerHost }, dispatchEvent: () => true }
      g.document = { activeElement: outerHost, body: null, documentElement: null, elementFromPoint: () => outerHost }
      expect(deepActiveElement()).toBe(shadowInput as unknown as Element)
      expect(handleKey({ down: true, key: "z", text: "z" })).toEqual({ ok: true })
      expect(shadowInput.value).toBe("z")
      const dispatcher = createContentDispatcher()
      await expect(dispatcher.dispatch("insertText", { text: "@x.io" })).resolves.toEqual({ ok: true })
      expect(shadowInput.value).toBe("z@x.io")
      const cyclic: { shadowRoot?: { activeElement: unknown } } = {}
      cyclic.shadowRoot = { activeElement: cyclic }
      g.document = { activeElement: cyclic, body: null, documentElement: null }
      expect(deepActiveElement()).toBe(cyclic as unknown as Element)

      // 5. handlePointer: chrome screenOffset, movementX/Y deltas, isPrimary=true, button=-1, boundary pressure
      resetInputState()
      const makeTarget = () => {
        const events: FakeEvent[] = []
        return {
          nodeType: 1,
          tagName: "DIV",
          tabIndex: -1,
          parentElement: null,
          events,
          dispatchEvent(ev: FakeEvent) {
            events.push(ev)
            return true
          },
        }
      }
      const elA = makeTarget()
      const elB = makeTarget()
      let hovered = elA
      // Bordered window (chromeX = (1296 - 1280) / 2 = 8, chromeY = 893 - 800 - 8 = 85)
      g.window = { screenX: 100, screenY: 50, outerWidth: 1296, innerWidth: 1280, outerHeight: 893, innerHeight: 800, scrollBy: () => {} }
      g.document = { activeElement: elA, body: elA, documentElement: elA, elementFromPoint: () => hovered }

      handlePointer({ kind: "move", x: 20, y: 30 })
      const pm1 = elA.events.find((e) => e.type === "pointermove")!
      const mm1 = elA.events.find((e) => e.type === "mousemove")!
      expect(pm1.init).toMatchObject({ screenX: 128, screenY: 165, movementX: 0, movementY: 0, isPrimary: true, button: -1, pressure: 0 })
      expect(mm1.init).toMatchObject({ screenX: 128, screenY: 165, movementX: 0, movementY: 0 })
      for (const bEv of elA.events.filter((e) => e.type === "pointerover" || e.type === "pointerenter")) {
        expect(bEv.init).toMatchObject({ isPrimary: true, button: -1, pressure: 0 })
      }

      // Press left button, then move onto elB: boundary events carry pressure=0.5, isPrimary=true, button=-1, deltas=(15, -10)
      elA.events.length = 0
      handlePointer({ kind: "down", x: 20, y: 30, button: "left" })
      expect(elA.events.find((e) => e.type === "pointerdown")!.init).toMatchObject({ isPrimary: true, button: 0, pressure: 0.5 })
      hovered = elB
      handlePointer({ kind: "move", x: 35, y: 20 })
      for (const bEv of [
        ...elA.events.filter((e) => e.type === "pointerout" || e.type === "pointerleave"),
        ...elB.events.filter((e) => e.type === "pointerover" || e.type === "pointerenter"),
      ]) {
        expect(bEv.init).toMatchObject({ isPrimary: true, button: -1, pressure: 0.5 })
      }
      expect(elB.events.find((e) => e.type === "pointermove")!.init).toMatchObject({
        screenX: 143,
        screenY: 155,
        movementX: 15,
        movementY: -10,
        isPrimary: true,
        button: -1,
        pressure: 0.5,
      })
      expect(elB.events.find((e) => e.type === "mousemove")!.init).toMatchObject({ movementX: 15, movementY: -10 })
      handlePointer({ kind: "up", x: 35, y: 20, button: "left" })
      expect(elB.events.find((e) => e.type === "pointerup")!.init).toMatchObject({ isPrimary: true, button: 0, pressure: 0 })
    } finally {
      resetInputState()
      g.document = prevDoc
      g.window = prevWin
      g.HTMLInputElement = prevInputCtor
      g.HTMLTextAreaElement = prevTextareaCtor
      g.MouseEvent = prevMouse
      g.PointerEvent = prevPointer
      g.KeyboardEvent = prevKey
      g.InputEvent = prevInputEv
    }
  })
})
