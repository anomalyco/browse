import assert from "node:assert/strict"
import test from "node:test"
import { formatScorecardMarkdown, scoreProbe } from "./score.ts"

function cleanReport(browserKind: "chromium" | "firefox" = "chromium") {
  return {
    probeVersion: 2,
    browserKind,
    input: {
      untrusted: 0,
      untrustedByType: {},
      nonInputEventInputs: 0,
      keylessTextInputs: 0,
      programmaticCenterScrolls: 0,
      inputWhileHidden: 0,
      keyWhileUnfocused: 0,
      hiddenWhileFocusedSamples: 0,
      stateChangedWithoutEvent: 0,
      screenEqualsClient: 0,
      expectedScreenOffset: { dx: 100, dy: 120 },
      screenOffset: { dx: { median: 100 }, dy: { median: 120 } },
      coalescedMultiRatio: 0.4,
      predictedEmpty: 0.5,
      pointerrawupdateRatio: browserKind === "chromium" ? 0.9 : 0,
      decimalTenthLatticeRatio: 0,
      pressedZeroPressureRatio: 0,
      clickCenterOffsetRatio: { rx: { median: 0.12 }, ry: { median: 0.14 } },
      downEqualsUpRatio: 0.5,
      clickDetail: [1, 1, 1],
      keyIntervalMs: { median: 110, cv: 0.38 },
      keyDwellMs: { median: 82, cv: 0.25 },
      kinematics: { pathEfficiency: { median: 0.89 } },
    },
    navigation: {
      documentNextHopProtocol: "http/1.1",
      subresources: [{ path: "/snapshot.js", nextHopProtocol: "http/1.1" }],
    },
    workers: {
      window: { userAgent: browserKind === "firefox" ? "Mozilla/5.0 Firefox/138.0" : "Mozilla/5.0 Chrome/145.0" },
      mismatches: [],
    },
    iframes: {
      sameOrigin: { webdriverMatch: true, userAgentMatch: true, languagesMatch: true, chromeTypeMatch: true },
      sandboxed: { webdriver: false, userAgent: browserKind === "firefox" ? "Mozilla/5.0 Firefox/138.0" : "Mozilla/5.0 Chrome/145.0" },
    },
    window: { outerMinusInner: [0, 88], devicePixelRatio: 1, zeroOuter: false },
    native: { fetch: "native", "navigator.webdriver getter": "native" },
    runtime: {
      consoleSerializedStack: false,
      prepareStackTraceCalls: browserKind === "chromium" ? 0 : null,
      errorNameReads: 0,
      proxyOwnKeysTriggered: false,
      browseDocumentTrapped: false,
      activationAtLoad: { isActive: false, hasBeenActive: false },
      activationBeforeFirstInput: { isActive: false, hasBeenActive: false },
    },
    artifacts: {
      automationGlobals: [],
      documentAutomationKeys: [],
      evictedDecoys: [],
      handoffNodes: [],
      unexpectedNodes: [],
      trappedForeignCalls: [],
      sourceUrlLeaks: [],
      extensionResources: [],
      chromeSurface: browserKind === "chromium" ? { hasRuntime: false, runtimeId: null, hasGetManifest: false } : null,
    },
    misc: {
      webdriver: false,
      windowDumpFunction: false,
    },
  }
}

test("clean Chromium report scores 100 and skips Firefox-only checks", () => {
  const card = scoreProbe(cleanReport("chromium"))
  assert.equal(card.score, 100)
  assert.equal(card.grade, "pass")
  assert.equal(card.hardFailed.length, 0)
  assert.equal(card.checks.find((c) => c.id === "flags.firefox.window-dump")?.status, "skip")
  assert.equal(card.checks.find((c) => c.id === "flags.chrome.extension-surface")?.status, "pass")
  assert.match(formatScorecardMarkdown("Chrome", card), /\*\*100\/100\*\*/)
})

test("clean Firefox report scores 100 and skips Chromium-only checks", () => {
  const card = scoreProbe(cleanReport("firefox"))
  assert.equal(card.score, 100)
  assert.equal(card.grade, "pass")
  assert.equal(card.checks.find((c) => c.id === "input.mouse.hardware-pipeline")?.status, "skip")
  assert.equal(card.checks.find((c) => c.id === "flags.chrome.extension-surface")?.status, "skip")
  assert.equal(card.checks.find((c) => c.id === "flags.firefox.window-dump")?.status, "pass")
})

test("P0 hard-fail oracle caps composite score at <= 49", () => {
  const report = cleanReport("chromium")
  report.artifacts.evictedDecoys = [{ tag: "iframe", id: "decoy-ext-frame", t: 120 }] as any
  const card = scoreProbe(report)
  assert.ok(card.uncappedScore > 49)
  assert.ok(card.score <= 49)
  assert.deepEqual(card.hardFailed, ["flags.dom.foreign-frame-eviction"])
  assert.equal(card.grade, "fail")
})

test("2026 Runtime.enable Proxy ownKeys canary fails runtime check", () => {
  const report = cleanReport("chromium")
  report.runtime.proxyOwnKeysTriggered = true
  const card = scoreProbe(report)
  assert.equal(card.checks.find((c) => c.id === "runtime.console-enable-canaries")?.status, "fail")
})

test("baseline diff detects regressions and strict promotes warn to fail", () => {
  const baseline = scoreProbe(cleanReport("chromium"))
  const degraded = cleanReport("chromium")
  degraded.input.keylessTextInputs = 1
  const warnCard = scoreProbe(degraded, { baseline })
  assert.equal(warnCard.checks.find((c) => c.id === "input.form.key-backed")?.status, "warn")
  assert.equal(warnCard.baselineDiff?.regressions.length, 1)

  const strictCard = scoreProbe(degraded, { baseline, strict: true })
  assert.equal(strictCard.checks.find((c) => c.id === "input.form.key-backed")?.status, "fail")
})
