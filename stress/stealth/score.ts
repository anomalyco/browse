// Deterministic 0-100 stealth scorecard for browse's local probe (probe.html v2).
// Pure TypeScript (no browser or network I/O) so it can be unit-tested and used for baseline diffing.
import { mdEscape, oneLine } from "../lib/results.ts"

export type BrowserKind = "chromium" | "firefox" | "other"
export type CheckStatus = "pass" | "warn" | "fail" | "skip"
export type GroupId = "flags" | "input" | "kinematics" | "runtime" | "parity"

export type CheckResult = {
  readonly id: string
  readonly group: GroupId
  readonly weight: number
  readonly status: CheckStatus
  readonly hardFail?: boolean
  readonly value: unknown
  readonly threshold: string
  readonly detail: string
}

export type GroupSummary = {
  readonly id: GroupId
  readonly label: string
  readonly weight: number
  readonly score: number
  readonly pass: number
  readonly warn: number
  readonly fail: number
  readonly skip: number
}

export type BaselineDiff = {
  readonly regressions: readonly { readonly id: string; readonly before: CheckStatus; readonly after: CheckStatus; readonly detail: string }[]
  readonly improvements: readonly { readonly id: string; readonly before: CheckStatus; readonly after: CheckStatus }[]
  readonly scoreDelta: number
}

export type Scorecard = {
  readonly version: 1
  readonly browserKind: BrowserKind
  readonly score: number
  readonly uncappedScore: number
  readonly hardFailed: readonly string[]
  readonly grade: "pass" | "warn" | "fail"
  readonly summary: { readonly pass: number; readonly warn: number; readonly fail: number; readonly skip: number }
  readonly groups: readonly GroupSummary[]
  readonly checks: readonly CheckResult[]
  readonly baselineDiff?: BaselineDiff
}

const GROUP_META: readonly { readonly id: GroupId; readonly label: string; readonly weight: number }[] = [
  { id: "flags", label: "Automation & browser flags", weight: 25 },
  { id: "input", label: "Input & form provenance", weight: 30 },
  { id: "kinematics", label: "Kinematics & timing realism", weight: 15 },
  { id: "runtime", label: "Runtime & execution integrity", weight: 15 },
  { id: "parity", label: "Environment & network parity", weight: 15 },
]

export type EvictedDecoy = {
  readonly tag?: string
  readonly id?: string
  readonly t?: number
}

export type DecoyIframeCheck = {
  readonly status: "kept" | "evicted" | "blocked" | "error"
  readonly evictedDecoys?: readonly EvictedDecoy[]
  readonly error?: string
  readonly closeError?: string
}

const PROTECTED_UI_PATTERN =
  /another extension's popup|chrome blocks browse from the tab|cannot access a chrome-extension:\/\//i

/** Classify an untruncated error from decoy-tab navigation or evaluation. */
export function classifyDecoyError(error: unknown): "blocked" | "error" {
  const raw = String(error instanceof Error ? error.message : error)
  return PROTECTED_UI_PATTERN.test(raw) ? "blocked" : "error"
}

/** Validate the isolated ?decoy=1 probe payload before reporting kept or evicted. */
export function evaluateDecoyReport(payload: {
  readonly error?: unknown
  readonly decoyIframeIncluded?: unknown
  readonly evictedDecoys?: unknown
  readonly present?: unknown
} | null | undefined): DecoyIframeCheck {
  if (!payload || typeof payload !== "object") {
    return { status: "error", error: "decoy probe returned no report" }
  }
  if (payload.error !== undefined && payload.error !== null && payload.error !== false) {
    return { status: "error", error: `decoy probe report failed: ${oneLine(payload.error)}` }
  }
  if (payload.decoyIframeIncluded !== true) {
    return { status: "error", error: "decoy probe report missing decoyIframeIncluded === true" }
  }
  if (!Array.isArray(payload.evictedDecoys)) {
    return { status: "error", error: "decoy probe report missing evictedDecoys array" }
  }
  if (typeof payload.present !== "boolean") {
    return { status: "error", error: "decoy probe report missing boolean present flag" }
  }
  const evictedDecoys = payload.evictedDecoys as readonly EvictedDecoy[]
  const iframeEvicted = !payload.present || evictedDecoys.some((d) => d?.tag === "iframe")
  return { status: iframeEvicted ? "evicted" : "kept", evictedDecoys }
}

export function detectBrowserKind(report: any, hint?: string): BrowserKind {
  if (hint) {
    if (/firefox|gecko|nightly|dev/i.test(hint)) return "firefox"
    if (/chrom|edge|brave|arc|helium|vivaldi|opera/i.test(hint)) return "chromium"
  }
  const kind = report?.browserKind
  if (kind === "firefox" || kind === "chromium") return kind
  const ua = String(report?.workers?.window?.userAgent ?? "")
  if (/Firefox\//i.test(ua)) return "firefox"
  if (/(Chrome|Chromium|Edg)\//i.test(ua)) return "chromium"
  return "other"
}

const round3 = (n: number): number => Math.round(n * 1000) / 1000
const statusRank: Record<CheckStatus, number> = { fail: 0, warn: 1, skip: 2, pass: 3 }

export function scoreProbe(
  report: any,
  options: { readonly browser?: BrowserKind; readonly strict?: boolean; readonly baseline?: Scorecard } = {},
): Scorecard {
  const browser = options.browser ?? detectBrowserKind(report)
  const checks: CheckResult[] = []
  const add = (check: CheckResult) => {
    const status = options.strict && check.status === "warn" ? "fail" : check.status
    checks.push({ ...check, status })
  }

  const misc = report?.misc ?? {}
  const input = report?.input ?? {}
  const runtime = report?.runtime ?? {}
  const artifacts = report?.artifacts ?? {}
  const win = report?.window ?? {}
  const nav = report?.navigation ?? {}
  const workers = report?.workers ?? {}
  const iframes = report?.iframes ?? {}
  const nativeMap = (report?.native ?? {}) as Record<string, string>

  // ---- 1. Automation & browser flags (25 pts) -------------------------------------------------------
  add({
    id: "flags.webdriver",
    group: "flags",
    weight: 6,
    hardFail: misc.webdriver === true,
    status: misc.webdriver === false ? "pass" : misc.webdriver === true ? "fail" : "warn",
    value: misc.webdriver ?? null,
    threshold: "false",
    detail: misc.webdriver === true ? "navigator.webdriver is true" : "navigator.webdriver is false",
  })

  if (browser === "firefox") {
    const dumpOn = misc.windowDumpFunction === true
    add({
      id: "flags.firefox.window-dump",
      group: "flags",
      weight: 5,
      hardFail: dumpOn,
      status: dumpOn ? "fail" : "pass",
      value: dumpOn,
      threshold: "false",
      detail: dumpOn ? "typeof window.dump === 'function' (remote.prefs.recommended active)" : "window.dump absent",
    })
    const trapped = runtime.browseDocumentTrapped === true
    add({
      id: "flags.firefox.browse-document-trap",
      group: "flags",
      weight: 4,
      hardFail: trapped,
      status: trapped ? "fail" : "pass",
      value: trapped,
      threshold: "false",
      detail: trapped ? "BiDi sandbox touched window.__browseDocument prototype trap" : "no __browseDocument leak",
    })
  } else {
    add({ id: "flags.firefox.window-dump", group: "flags", weight: 5, status: "skip", value: null, threshold: "firefox only", detail: "Firefox-only check" })
    add({ id: "flags.firefox.browse-document-trap", group: "flags", weight: 4, status: "skip", value: null, threshold: "firefox only", detail: "Firefox-only check" })
  }

  const evicted = Array.isArray(artifacts.evictedDecoys) ? (artifacts.evictedDecoys as any[]) : []
  const evictedPmDecoys = evicted.filter((d) => d?.tag !== "iframe")
  const evictedExtFrames = evicted.filter((d) => d?.tag === "iframe")
  const decoyIframeIncluded = typeof artifacts.decoyIframeIncluded === "boolean" ? artifacts.decoyIframeIncluded : undefined
  const decoyCheck = report?.decoyIframeCheck as { status?: string; evictedDecoys?: any[]; error?: string; closeError?: string } | undefined
  const isolatedEvicted = Array.isArray(decoyCheck?.evictedDecoys) ? decoyCheck.evictedDecoys : []
  const isolatedPmCount = isolatedEvicted.filter((d) => d?.tag !== "iframe").length
  const isolatedExtCount = decoyCheck?.status === "evicted"
    ? Math.max(1, isolatedEvicted.filter((d) => d?.tag === "iframe").length)
    : isolatedEvicted.filter((d) => d?.tag === "iframe").length
  const totalPmEvicted = evictedPmDecoys.length + isolatedPmCount
  const totalExtEvicted = evictedExtFrames.length + isolatedExtCount
  const iframeDecoyState: "evicted" | "blocked" | "kept" | "skipped" | "error" | undefined =
    totalExtEvicted > 0
      ? "evicted"
      : decoyCheck?.status === "blocked"
        ? "blocked"
        : decoyCheck?.status === "kept"
          ? "kept"
          : decoyCheck?.status === "error"
            ? "error"
            : decoyIframeIncluded === false
              ? "skipped"
              : decoyIframeIncluded === true
                ? "kept"
                : undefined
  const decoyDetail = totalPmEvicted > 0
    ? `removed ${totalPmEvicted} password-manager decoy(s) + ${totalExtEvicted} extension iframe(s) (evictForeignFrames oracle)`
    : totalExtEvicted > 0
      ? `reactive recovery removed ${totalExtEvicted} chrome-extension:// iframe (0 password-manager decoys touched)${isolatedExtCount > 0 ? " [isolated ?decoy=1 tab]" : ""}`
      : iframeDecoyState === "skipped"
        ? "no decoy DOM nodes evicted (extension iframe decoy skipped; isolated behind ?decoy=1)"
        : iframeDecoyState === "blocked"
          ? "no decoy DOM nodes evicted (isolated ?decoy=1 extension iframe blocked by browser debugger)"
          : iframeDecoyState === "error"
            ? `no decoy DOM nodes evicted (isolated ?decoy=1 check errored: ${decoyCheck?.error ?? "unknown"})`
            : decoyCheck?.status === "kept"
              ? "no decoy DOM nodes evicted (isolated ?decoy=1 extension iframe kept)"
              : "no decoy DOM nodes evicted"
  add({
    id: "flags.dom.foreign-frame-eviction",
    group: "flags",
    weight: 5,
    hardFail: totalPmEvicted > 0,
    status: totalPmEvicted > 0 ? "fail" : totalExtEvicted > 0 ? "warn" : "pass",
    value: {
      total: totalPmEvicted + totalExtEvicted,
      passwordManagerDecoys: totalPmEvicted,
      extensionIframes: totalExtEvicted,
      ...(iframeDecoyState !== undefined ? { iframeDecoy: iframeDecoyState } : {}),
    },
    threshold: "0 evicted (0 password-manager decoys, 0 extension iframes)",
    detail: decoyCheck?.closeError ? `${decoyDetail}; decoy tab close failed: ${decoyCheck.closeError}` : decoyDetail,
  })

  const handoffNodes = Array.isArray(artifacts.handoffNodes) ? artifacts.handoffNodes : []
  const unexpectedNodes = Array.isArray(artifacts.unexpectedNodes) ? artifacts.unexpectedNodes : []
  const unexpectedAttrs = Array.isArray(artifacts.unexpectedAttributes) ? artifacts.unexpectedAttributes : []
  add({
    id: "flags.dom.unexpected-nodes",
    group: "flags",
    weight: 3,
    status: handoffNodes.length > 0 ? "fail" : unexpectedNodes.length > 0 || unexpectedAttrs.length > 0 ? "warn" : "pass",
    value: {
      handoff: handoffNodes.length,
      unexpected: unexpectedNodes.length,
      ...(unexpectedAttrs.length > 0 ? { unexpectedAttributes: unexpectedAttrs.length } : {}),
    },
    threshold: "0 handoff, 0 unexpected",
    detail: handoffNodes.length
      ? `handoff DOM injected (${handoffNodes.length})`
      : unexpectedNodes.length && unexpectedAttrs.length
        ? `${unexpectedNodes.length} unexpected DOM node(s), ${unexpectedAttrs.length} unexpected attribute mutation(s)`
        : unexpectedNodes.length
          ? `${unexpectedNodes.length} unexpected DOM node(s)`
          : unexpectedAttrs.length
            ? `${unexpectedAttrs.length} unexpected attribute mutation(s)`
            : "DOM clean",
  })

  const autoGlobals = [...(artifacts.automationGlobals ?? []), ...(artifacts.documentAutomationKeys ?? [])]
  add({
    id: "flags.globals.automation",
    group: "flags",
    weight: 4,
    status: autoGlobals.length === 0 ? "pass" : "fail",
    value: autoGlobals,
    threshold: "[]",
    detail: autoGlobals.length ? `automation globals exposed: ${autoGlobals.join(", ")}` : "no known automation globals",
  })

  if (browser === "chromium") {
    const cs = artifacts.chromeSurface
    const extRes = Array.isArray(artifacts.extensionResources) ? artifacts.extensionResources : []
    const leaked = Boolean(cs?.runtimeId || cs?.hasGetManifest || extRes.length > 0)
    add({
      id: "flags.chrome.extension-surface",
      group: "flags",
      weight: 3,
      status: leaked ? "fail" : "pass",
      value: { runtimeId: cs?.runtimeId ?? null, extResources: extRes.length },
      threshold: "no runtimeId, 0 chrome-extension:// resources",
      detail: leaked ? "extension runtime or resources visible in main world" : "no extension surface exposed in main world",
    })
  } else {
    add({ id: "flags.chrome.extension-surface", group: "flags", weight: 3, status: "skip", value: null, threshold: "chromium only", detail: "Chromium-only check" })
  }

  // ---- 2. Input & form provenance (30 pts) ----------------------------------------------------------
  const untrustedByType = (input.untrustedByType ?? {}) as Record<string, number>
  const untrustedInput = untrustedByType.input ?? 0
  const untrustedChange = untrustedByType.change ?? 0
  const untrustedDrop = (untrustedByType.drop ?? 0) + (untrustedByType.dragstart ?? 0)
  const totalUntrusted = typeof input.untrusted === "number" ? input.untrusted : 0
  add({
    id: "input.events.trusted",
    group: "input",
    weight: 6,
    hardFail: untrustedInput > 0,
    status: totalUntrusted === 0 ? "pass" : untrustedInput > 0 ? "fail" : "warn",
    value: { total: totalUntrusted, input: untrustedInput, change: untrustedChange, dragDrop: untrustedDrop },
    threshold: "0 untrusted",
    detail: totalUntrusted === 0 ? "all events isTrusted=true" : `untrusted events: ${JSON.stringify(untrustedByType)}`,
  })

  const keylessText = typeof input.keylessTextInputs === "number" ? input.keylessTextInputs : 0
  const nonInputEvent = typeof input.nonInputEventInputs === "number" ? input.nonInputEventInputs : 0
  add({
    id: "input.form.key-backed",
    group: "input",
    weight: 4,
    status: nonInputEvent > 0 ? "fail" : keylessText > 0 ? "warn" : "pass",
    value: { keylessTextInputs: keylessText, nonInputEventInputs: nonInputEvent },
    threshold: "0 keyless text inputs, 0 non-InputEvent inputs",
    detail: nonInputEvent > 0 ? `${nonInputEvent} input event(s) not instanceof InputEvent` : keylessText > 0 ? `${keylessText} text/email input(s) lacked beforeinput/keydown (fill insertText)` : "text inputs backed by key events",
  })

  const hiddenInput = typeof input.inputWhileHidden === "number" ? input.inputWhileHidden : 0
  const unfocusedKey = typeof input.keyWhileUnfocused === "number" ? input.keyWhileUnfocused : 0
  const hiddenFocused = typeof input.hiddenWhileFocusedSamples === "number" ? input.hiddenWhileFocusedSamples : 0
  const silentStateChange = typeof input.stateChangedWithoutEvent === "number" ? input.stateChangedWithoutEvent : 0
  add({
    id: "input.focus.visibility-coherence",
    group: "input",
    weight: 6,
    hardFail: hiddenInput > 0 || hiddenFocused > 0,
    status: hiddenInput > 0 || hiddenFocused > 0 || unfocusedKey > 0 ? "fail" : silentStateChange > 0 ? "warn" : "pass",
    value: { inputWhileHidden: hiddenInput, keyWhileUnfocused: unfocusedKey, hiddenWhileFocusedSamples: hiddenFocused, stateChangedWithoutEvent: silentStateChange },
    threshold: "0 hidden input, 0 hidden&&focused, 0 unfocused keys, 0 silent flips",
    detail: hiddenFocused > 0
      ? `document.hidden && document.hasFocus() observed ${hiddenFocused}x (focus emulation contradiction)`
      : hiddenInput > 0
        ? `${hiddenInput} trusted input event(s) delivered while tab was hidden`
        : unfocusedKey > 0
          ? `${unfocusedKey} trusted keydown(s) while unfocused`
          : silentStateChange > 0
            ? `${silentStateChange} visibility/focus change(s) without event`
            : "visibility and focus coherent during input",
  })

  const clickDetail = Array.isArray(input.clickDetail) ? (input.clickDetail as number[]) : []
  const zeroDetail = clickDetail.filter((d) => d === 0).length
  add({
    id: "input.mouse.click-detail",
    group: "input",
    weight: 3,
    status: clickDetail.length === 0 ? "warn" : zeroDetail === 0 ? "pass" : "fail",
    value: clickDetail,
    threshold: "all >= 1",
    detail: zeroDetail > 0 ? `${zeroDetail} click(s) had UIEvent.detail === 0` : "all clicks have detail >= 1",
  })

  const zeroPressure = typeof input.pressedZeroPressureRatio === "number" ? input.pressedZeroPressureRatio : null
  add({
    id: "input.mouse.pressed-pressure",
    group: "input",
    weight: 3,
    status: zeroPressure === null ? "skip" : zeroPressure === 0 ? "pass" : zeroPressure < 0.25 ? "warn" : "fail",
    value: zeroPressure,
    threshold: "0 (pressed pointer pressure > 0)",
    detail: zeroPressure === null ? "no pressed pointer events recorded" : zeroPressure === 0 ? "pressed pointer events carry non-zero pressure" : `${Math.round(zeroPressure * 100)}% of pressed pointer events had pressure === 0`,
  })

  const dpr = typeof win.devicePixelRatio === "number" ? win.devicePixelRatio : 1
  const tenthLattice = typeof input.decimalTenthLatticeRatio === "number" ? input.decimalTenthLatticeRatio : null
  add({
    id: "input.mouse.coord-quantisation",
    group: "input",
    weight: 3,
    status: tenthLattice === null ? "skip" : dpr === 1 && tenthLattice > 0.5 ? "fail" : tenthLattice > 0.7 ? "warn" : "pass",
    value: { dpr, decimalTenthLatticeRatio: tenthLattice },
    threshold: "no fixed 0.1-px lattice at DPR=1",
    detail: tenthLattice !== null && tenthLattice > 0.5 ? `${Math.round(tenthLattice * 100)}% of mouse coords fall on a 0.1-px fractional grid (DPR=${dpr})` : "mouse coordinates match display pixel grid",
  })

  const screenEqClient = typeof input.screenEqualsClient === "number" ? input.screenEqualsClient : null
  const expOffset = input.expectedScreenOffset
  const expectNonZeroOffset = expOffset && (Math.abs(expOffset.dx) > 5 || Math.abs(expOffset.dy) > 5)
  add({
    id: "input.mouse.screen-offset",
    group: "input",
    weight: 3,
    status: screenEqClient === null ? "skip" : expectNonZeroOffset && screenEqClient > 0.8 ? "fail" : screenEqClient > 0.95 ? "warn" : "pass",
    value: { screenEqualsClient: screenEqClient, expected: expOffset ?? null, seenMedian: input.screenOffset ? { dx: input.screenOffset.dx?.median, dy: input.screenOffset.dy?.median } : null },
    threshold: "screenX/Y != clientX/Y when window chrome present",
    detail: expectNonZeroOffset && (screenEqClient ?? 0) > 0.8 ? "screenX/Y equals clientX/Y (Crbug 40280325 / headless offset leak)" : "screen coordinates reflect window frame offset",
  })

  const coalescedMulti = typeof input.coalescedMultiRatio === "number" ? input.coalescedMultiRatio : null
  const rawRatio = typeof input.pointerrawupdateRatio === "number" ? input.pointerrawupdateRatio : null
  if (browser === "chromium") {
    add({
      id: "input.mouse.hardware-pipeline",
      group: "input",
      weight: 2,
      status: rawRatio !== null && rawRatio > 0 && (coalescedMulti ?? 0) > 0 ? "pass" : "warn",
      value: { pointerrawupdateRatio: rawRatio, coalescedMultiRatio: coalescedMulti, predictedEmpty: input.predictedEmpty ?? null },
      threshold: "pointerrawupdate > 0 and multi-sample coalesced events",
      detail: rawRatio === 0 ? "no pointerrawupdate events (CDP synthetic input ceiling)" : "hardware pointerrawupdate/coalescing observed",
    })
  } else {
    add({ id: "input.mouse.hardware-pipeline", group: "input", weight: 2, status: "skip", value: { coalescedMultiRatio: coalescedMulti }, threshold: "chromium only", detail: "pointerrawupdate is Chromium-only" })
  }

  // ---- 3. Kinematics & timing realism (15 pts) ------------------------------------------------------
  const dwellMedian = input.keyDwellMs?.median ?? null
  add({
    id: "kinematics.key.dwell",
    group: "kinematics",
    weight: 4,
    status: dwellMedian === null ? "skip" : dwellMedian < 15 ? "fail" : dwellMedian >= 35 && dwellMedian <= 180 ? "pass" : "warn",
    value: input.keyDwellMs ?? null,
    threshold: "median 35..180 ms (fail < 15 ms)",
    detail: dwellMedian === null ? "no keystrokes recorded" : dwellMedian < 15 ? `key dwell median ${dwellMedian} ms (instantaneous down/up)` : `key dwell median ${dwellMedian} ms`,
  })

  const keyCv = input.keyIntervalMs?.cv ?? null
  add({
    id: "kinematics.key.interval-variance",
    group: "kinematics",
    weight: 3,
    status: keyCv === null ? "skip" : keyCv < 0.15 ? "fail" : keyCv >= 0.22 ? "pass" : "warn",
    value: input.keyIntervalMs ?? null,
    threshold: "CV >= 0.22",
    detail: keyCv === null ? "insufficient keystrokes" : `key interval CV=${keyCv} (median=${input.keyIntervalMs?.median} ms)`,
  })

  const pathEff = input.kinematics?.pathEfficiency?.median ?? null
  add({
    id: "kinematics.mouse.path-efficiency",
    group: "kinematics",
    weight: 3,
    status: pathEff === null ? "skip" : pathEff >= 0.998 ? "fail" : pathEff >= 0.55 && pathEff <= 0.99 ? "pass" : "warn",
    value: input.kinematics?.pathEfficiency ?? null,
    threshold: "median 0.55..0.99 (fail >= 0.998 straight line)",
    detail: pathEff === null ? "insufficient move segments" : `path efficiency median=${round3(pathEff)}`,
  })

  const downEqUp = typeof input.downEqualsUpRatio === "number" ? input.downEqualsUpRatio : null
  const rxMedian = input.clickCenterOffsetRatio?.rx?.median ?? null
  add({
    id: "kinematics.mouse.click-scatter",
    group: "kinematics",
    weight: 2,
    status: rxMedian === null ? "skip" : rxMedian < 0.03 && (downEqUp ?? 1) === 1 ? "warn" : "pass",
    value: { rxMedian, ryMedian: input.clickCenterOffsetRatio?.ry?.median ?? null, downEqualsUpRatio: downEqUp },
    threshold: "size-scaled scatter, occasional down!=up drift",
    detail: rxMedian !== null && rxMedian < 0.03 && (downEqUp ?? 1) === 1 ? "clicks tightly cluster on exact center with identical down/up coords" : "click scatter plausible",
  })

  const progScrolls = typeof input.programmaticCenterScrolls === "number" ? input.programmaticCenterScrolls : 0
  add({
    id: "kinematics.scroll.no-center-jump",
    group: "kinematics",
    weight: 3,
    status: progScrolls === 0 ? "pass" : "fail",
    value: progScrolls,
    threshold: "0",
    detail: progScrolls > 0 ? `${progScrolls} click(s) preceded by programmatic instant center-scroll` : "no programmatic pre-click center-scrolls",
  })

  // ---- 4. Runtime & execution integrity (15 pts) ----------------------------------------------------
  const nonNative = Object.entries(nativeMap).filter(([, v]) => v !== "native" && v !== "missing").map(([k]) => k)
  add({
    id: "runtime.native-functions",
    group: "runtime",
    weight: 4,
    status: nonNative.length === 0 ? "pass" : "fail",
    value: nonNative,
    threshold: "[]",
    detail: nonNative.length ? `non-native functions detected: ${nonNative.join(", ")}` : "all probed built-ins report [native code]",
  })

  const runtimeLeaked =
    runtime.consoleSerializedStack === true ||
    (typeof runtime.prepareStackTraceCalls === "number" && runtime.prepareStackTraceCalls > 0) ||
    (typeof runtime.errorNameReads === "number" && runtime.errorNameReads >= 2) ||
    runtime.proxyOwnKeysTriggered === true
  add({
    id: "runtime.console-enable-canaries",
    group: "runtime",
    weight: 4,
    status: runtimeLeaked ? "fail" : "pass",
    value: {
      stackGetter: runtime.consoleSerializedStack ?? false,
      prepareStackTraceCalls: runtime.prepareStackTraceCalls ?? null,
      errorNameReads: runtime.errorNameReads ?? 0,
      proxyOwnKeysTriggered: runtime.proxyOwnKeysTriggered ?? false,
    },
    threshold: "stackGetter=false, prepareStackTrace=0, errorNameReads<=1, proxyOwnKeys=false",
    detail: runtimeLeaked ? "Runtime.enable / console inspector serialization detected" : "no Runtime.enable console serialization tells",
  })

  const preAct = runtime.activationBeforeFirstInput
  const preActiveLeaked = Boolean(preAct && (preAct.isActive || preAct.hasBeenActive))
  add({
    id: "runtime.pre-gesture-activation",
    group: "runtime",
    weight: 3,
    status: preAct === null || preAct === undefined ? "skip" : preActiveLeaked ? "fail" : "pass",
    value: { atLoad: runtime.activationAtLoad ?? null, beforeFirstInput: preAct ?? null },
    threshold: "isActive=false, hasBeenActive=false prior to first input",
    detail: preActiveLeaked ? "navigator.userActivation became active before any user gesture (eval userGesture=true leak)" : "no synthetic user activation before input",
  })

  const trappedCalls = Array.isArray(artifacts.trappedForeignCalls) ? artifacts.trappedForeignCalls : []
  const sourceLeaks = Array.isArray(artifacts.sourceUrlLeaks) ? artifacts.sourceUrlLeaks : []
  add({
    id: "runtime.main-world-isolation",
    group: "runtime",
    weight: 4,
    status: trappedCalls.length === 0 && sourceLeaks.length === 0 ? "pass" : "fail",
    value: { trappedForeignCalls: trappedCalls.length, sourceUrlLeaks: sourceLeaks.length },
    threshold: "0 trapped foreign calls, 0 sourceURL leaks",
    detail: trappedCalls.length || sourceLeaks.length ? `${trappedCalls.length} foreign main-world call(s), ${sourceLeaks.length} sourceURL leak(s)` : "main world unpolluted by automation calls",
  })

  const mainStack = Array.isArray(report?.mainWorldEvaluateStack) ? (report.mainWorldEvaluateStack as unknown[]).map(String) : null
  const stackLeakPattern = /(?:pptr:|__playwright|puppeteer|__browse|sourceURL|chrome-extension:\/\/|moz-extension:\/\/)/i
  const leakedFrames = mainStack ? mainStack.filter((line) => stackLeakPattern.test(line)) : []
  add({
    id: "runtime.main-world-stack",
    group: "runtime",
    weight: 3,
    status: mainStack === null ? "skip" : leakedFrames.length === 0 ? "pass" : "fail",
    value: mainStack === null ? null : { frames: mainStack.length, leaked: leakedFrames },
    threshold: "0 automation/sourceURL frames in main-world evaluate stack",
    detail: mainStack === null
      ? "mainWorldEvaluateStack not captured"
      : leakedFrames.length > 0
        ? `automation/sourceURL marker in stack: ${leakedFrames[0]}`
        : "main-world evaluate stack clean",
  })

  // ---- 5. Environment & network parity (15 pts) -----------------------------------------------------
  const workerMismatches = Array.isArray(workers.mismatches) ? workers.mismatches : []
  add({
    id: "parity.workers",
    group: "parity",
    weight: 6,
    status: workerMismatches.length === 0 ? "pass" : "fail",
    value: workerMismatches.length,
    threshold: "0 mismatches across Dedicated/Shared/Service workers",
    detail: workerMismatches.length ? `${workerMismatches.length} window/worker mismatch(es): ${workerMismatches.slice(0, 4).map((m: any) => `${m.scope}.${m.key}`).join(", ")}` : "window and workers agree across navigator/Intl/graphics",
  })

  const docProto = nav.documentNextHopProtocol ?? ""
  const subProtos = Array.isArray(nav.subresources) ? (nav.subresources as any[]).map((s) => s.nextHopProtocol).filter(Boolean) : []
  const intercepted = !docProto && subProtos.length > 0
  add({
    id: "parity.navigation.next-hop",
    group: "parity",
    weight: 3,
    status: intercepted ? "fail" : "pass",
    value: { document: docProto, subresources: subProtos },
    threshold: "document nextHopProtocol matches subresources",
    detail: intercepted ? "empty document nextHopProtocol while subresources have one (document interception tell)" : `document nextHopProtocol=${JSON.stringify(docProto)}`,
  })

  const so = iframes.sameOrigin
  const sb = iframes.sandboxed
  const iframeMismatch = Boolean(
    (so && !so.error && (!so.webdriverMatch || !so.userAgentMatch || !so.languagesMatch || !so.chromeTypeMatch)) ||
      (sb && !sb.error && (sb.webdriver !== misc.webdriver || sb.userAgent !== workers.window?.userAgent))
  )
  add({
    id: "parity.iframes",
    group: "parity",
    weight: 3,
    status: !so && !sb ? "skip" : iframeMismatch ? "fail" : "pass",
    value: { sameOrigin: so ?? null, sandboxedMatch: sb && !sb.error ? sb.webdriver === misc.webdriver && sb.userAgent === workers.window?.userAgent : null },
    threshold: "same-origin and sandboxed iframes match main window",
    detail: iframeMismatch ? "iframe environment disagrees with top window" : "iframe parity clean",
  })

  const outerMinusInner = Array.isArray(win.outerMinusInner) ? (win.outerMinusInner as number[]) : [0, 0]
  const zeroChrome = win.zeroOuter === true || ((outerMinusInner[0] ?? 0) === 0 && (outerMinusInner[1] ?? 0) === 0)
  add({
    id: "parity.window.geometry",
    group: "parity",
    weight: 3,
    status: win.zeroOuter === true ? "fail" : zeroChrome ? "warn" : "pass",
    value: { outerMinusInner, zeroOuter: win.zeroOuter ?? false },
    threshold: "outer > inner (real browser chrome)",
    detail: win.zeroOuter ? "outerWidth or outerHeight is 0" : zeroChrome ? "outer === inner (possible headless/fullscreen frame)" : `window chrome delta ${JSON.stringify(outerMinusInner)}`,
  })

  const docHeaders = report?.headers?.document as Record<string, string> | null | undefined
  if (docHeaders) {
    const rawAl = String(docHeaders["accept-language"] ?? "")
    const wireTags = rawAl.split(",").map((part) => part.split(";")[0]!.trim().toLowerCase()).filter(Boolean)
    const navLangs: string[] = Array.isArray(workers.window?.languages) ? workers.window.languages.map((l: unknown) => String(l).toLowerCase()) : []
    const intlLocale = typeof workers.window?.intl?.locale === "string" ? workers.window.intl.locale.toLowerCase() : null
    const wirePrimary = wireTags[0] ?? ""
    const navPrimary = navLangs[0] ?? ""
    const primaryMatch = !navPrimary || wirePrimary === navPrimary || wirePrimary.split("-")[0] === navPrimary.split("-")[0]
    const reducedSingle = wireTags.length === 1 || (navLangs.length === 1 && wireTags.length <= 1)
    add({
      id: "parity.headers.accept-language",
      group: "parity",
      weight: 3,
      status: !wirePrimary || !primaryMatch ? "fail" : reducedSingle ? "warn" : "pass",
      value: { acceptLanguage: rawAl, wireTags, navigatorLanguages: navLangs, intlLocale },
      threshold: "non-empty multi-tag Accept-Language matching navigator.languages",
      detail: !wirePrimary
        ? "missing Accept-Language header"
        : !primaryMatch
          ? `wire Accept-Language primary (${wirePrimary}) disagrees with navigator.languages (${navPrimary})`
          : reducedSingle
            ? `Accept-Language truncated to single tag (${rawAl}; ReduceAcceptLanguage signal)`
            : `Accept-Language coherent (${rawAl})`,
    })
  } else {
    add({ id: "parity.headers.accept-language", group: "parity", weight: 3, status: "skip", value: null, threshold: "document headers captured", detail: "document headers not captured" })
  }

  if (browser === "chromium" && docHeaders) {
    const wireCh = String(docHeaders["sec-ch-ua"] ?? "")
    const wirePlat = String(docHeaders["sec-ch-ua-platform"] ?? "").replace(/^"|"$/g, "")
    const navCh = workers.window?.userAgentData
    const navPlat = typeof navCh?.platform === "string" ? navCh.platform : null
    const navBrands = Array.isArray(navCh?.brands) ? navCh.brands : null
    const chEmpty = !wireCh.trim()
    const platMismatch = Boolean(wirePlat && navPlat && wirePlat.toLowerCase() !== navPlat.toLowerCase())
    const brandsEmpty = navBrands !== null && navBrands.length === 0
    add({
      id: "parity.headers.sec-ch-ua",
      group: "parity",
      weight: 3,
      status: chEmpty || platMismatch || brandsEmpty ? "fail" : "pass",
      value: { secChUa: wireCh, secChUaPlatform: wirePlat, navPlatform: navPlat, navBrandCount: navBrands?.length ?? null },
      threshold: "non-empty Sec-CH-UA matching navigator.userAgentData",
      detail: chEmpty
        ? "wire Sec-CH-UA header missing/empty on Chromium"
        : brandsEmpty
          ? "navigator.userAgentData.brands is empty on Chromium"
          : platMismatch
            ? `Sec-CH-UA-Platform (${wirePlat}) disagrees with navigator.userAgentData.platform (${navPlat})`
            : `Sec-CH-UA coherent (${wirePlat || "ok"})`,
    })
  } else {
    add({ id: "parity.headers.sec-ch-ua", group: "parity", weight: 3, status: "skip", value: null, threshold: "chromium with document headers", detail: browser === "chromium" ? "document headers not captured" : "Chromium-only check" })
  }

  if (docHeaders) {
    const fetchMeta = {
      secFetchSite: docHeaders["sec-fetch-site"] ?? null,
      secFetchMode: docHeaders["sec-fetch-mode"] ?? null,
      secFetchUser: docHeaders["sec-fetch-user"] ?? null,
      referer: docHeaders["referer"] ?? null,
    }
    const ok = fetchMeta.secFetchMode === "navigate" && Boolean(fetchMeta.secFetchSite)
    add({
      id: "parity.headers.fetch-metadata",
      group: "parity",
      weight: 1,
      status: ok ? "pass" : "warn",
      value: fetchMeta,
      threshold: "Sec-Fetch-Mode=navigate and Sec-Fetch-Site present",
      detail: ok ? `Sec-Fetch-Site=${fetchMeta.secFetchSite}, Mode=${fetchMeta.secFetchMode}` : "missing Sec-Fetch-* navigation metadata headers",
    })
  } else {
    add({ id: "parity.headers.fetch-metadata", group: "parity", weight: 1, status: "skip", value: null, threshold: "document headers captured", detail: "document headers not captured" })
  }

  const uaOvr = report?.uaOverride
  if (browser === "chromium" && uaOvr && !uaOvr.error) {
    const requested = String(uaOvr.requestedUa ?? "")
    const winUa = String(uaOvr.window?.userAgent ?? "")
    const winBrands = Array.isArray(uaOvr.window?.userAgentData?.brands) ? uaOvr.window.userAgentData.brands : []
    const winPlat = String(uaOvr.window?.userAgentData?.platform ?? "")
    const wireCh = String(uaOvr.headers?.["sec-ch-ua"] ?? "")
    const wirePlat = String(uaOvr.headers?.["sec-ch-ua-platform"] ?? "").replace(/^"|"$/g, "")
    const worker = uaOvr.worker && !uaOvr.worker.error ? uaOvr.worker : null
    const workerOk = !worker || (worker.userAgent === winUa && Array.isArray(worker.userAgentData?.brands) && worker.userAgentData.brands.length > 0)
    const issues: string[] = []
    if (requested && winUa !== requested) issues.push("window.userAgent did not apply")
    if (winBrands.length === 0) issues.push("navigator.userAgentData.brands wiped by UA override")
    if (!wireCh.trim()) issues.push("wire Sec-CH-UA header wiped by UA override")
    if (wirePlat && winPlat && wirePlat.toLowerCase() !== winPlat.toLowerCase()) issues.push(`Sec-CH-UA-Platform (${wirePlat}) != userAgentData.platform (${winPlat})`)
    if (!workerOk) issues.push("worker userAgent/userAgentData diverged from window")
    add({
      id: "parity.ua-override",
      group: "parity",
      weight: 3,
      status: issues.length === 0 ? "pass" : "fail",
      value: { windowBrands: winBrands.length, windowPlatform: winPlat, wireSecChUa: wireCh, wirePlatform: wirePlat, workerMatch: workerOk },
      threshold: "UA override preserves non-empty Client Hints across window, worker, and headers",
      detail: issues.length === 0 ? "UA override preserves coherent Client Hints and worker parity" : issues.join("; "),
    })
  } else {
    add({ id: "parity.ua-override", group: "parity", weight: 3, status: "skip", value: null, threshold: "chromium UA-override probe", detail: browser === "chromium" ? "UA-override probe not captured" : "Chromium-only check" })
  }

  // ---- Aggregate groups & composite score -----------------------------------------------------------
  checks.sort((a, b) => a.id.localeCompare(b.id))

  const groups: GroupSummary[] = GROUP_META.map((meta) => {
    const items = checks.filter((c) => c.group === meta.id)
    let earned = 0
    let possible = 0
    let pass = 0, warn = 0, fail = 0, skip = 0
    for (const item of items) {
      if (item.status === "pass") { pass++; earned += item.weight; possible += item.weight }
      else if (item.status === "warn") { warn++; earned += item.weight * 0.5; possible += item.weight }
      else if (item.status === "fail") { fail++; possible += item.weight }
      else { skip++ }
    }
    const score = possible > 0 ? round3(earned / possible) : 1
    return { id: meta.id, label: meta.label, weight: meta.weight, score, pass, warn, fail, skip }
  })

  let weightedSum = 0
  let totalWeight = 0
  for (const g of groups) {
    if (g.pass + g.warn + g.fail === 0) continue
    weightedSum += g.weight * g.score
    totalWeight += g.weight
  }
  const uncappedScore = totalWeight > 0 ? Math.round((100 * weightedSum) / totalWeight) : 0
  const hardFailed = checks.filter((c) => c.hardFail && c.status === "fail").map((c) => c.id)
  const score = hardFailed.length > 0 ? Math.min(uncappedScore, 49) : uncappedScore

  const summary = {
    pass: checks.filter((c) => c.status === "pass").length,
    warn: checks.filter((c) => c.status === "warn").length,
    fail: checks.filter((c) => c.status === "fail").length,
    skip: checks.filter((c) => c.status === "skip").length,
  }
  const grade: "pass" | "warn" | "fail" = summary.fail > 0 ? "fail" : summary.warn > 0 ? "warn" : "pass"

  let baselineDiff: BaselineDiff | undefined
  if (options.baseline) {
    const prevById = new Map(options.baseline.checks.map((c) => [c.id, c]))
    const regressions: { id: string; before: CheckStatus; after: CheckStatus; detail: string }[] = []
    const improvements: { id: string; before: CheckStatus; after: CheckStatus }[] = []
    for (const c of checks) {
      const prev = prevById.get(c.id)
      if (!prev || prev.status === c.status) continue
      if (statusRank[c.status] < statusRank[prev.status]) {
        regressions.push({ id: c.id, before: prev.status, after: c.status, detail: c.detail })
      } else {
        improvements.push({ id: c.id, before: prev.status, after: c.status })
      }
    }
    baselineDiff = { regressions, improvements, scoreDelta: score - options.baseline.score }
  }

  return {
    version: 1,
    browserKind: browser,
    score,
    uncappedScore,
    hardFailed,
    grade,
    summary,
    groups,
    checks,
    ...(baselineDiff ? { baselineDiff } : {}),
  }
}

export function formatScorecardMarkdown(title: string, card: Scorecard): string {
  const lines = [
    `## ${title}`,
    "",
    `Score: **${card.score}/100** (${card.grade})${card.hardFailed.length ? ` — capped ≤49 by hard-fail oracle(s): \`${card.hardFailed.join("`, `")}\`` : ""} · pass ${card.summary.pass}, warn ${card.summary.warn}, fail ${card.summary.fail}, skip ${card.summary.skip}`,
    "",
    "| Group | Weight | Score | Pass | Warn | Fail | Skip |",
    "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ...card.groups.map((g) => `| ${g.label} | ${g.weight} | ${Math.round(g.score * 100)}% | ${g.pass} | ${g.warn} | ${g.fail} | ${g.skip} |`),
    "",
    "| Check | Status | Value | Detail |",
    "| --- | --- | --- | --- |",
    ...card.checks.map((c) => `| \`${c.id}\` | ${c.status}${c.hardFail && c.status === "fail" ? " (P0)" : ""} | \`${mdEscape(JSON.stringify(c.value)).slice(0, 120)}\` | ${mdEscape(c.detail)} |`),
    "",
  ]
  if (card.baselineDiff) {
    lines.push(
      `Baseline diff: score delta **${card.baselineDiff.scoreDelta >= 0 ? "+" : ""}${card.baselineDiff.scoreDelta}**, ${card.baselineDiff.regressions.length} regression(s), ${card.baselineDiff.improvements.length} improvement(s).`,
      "",
    )
  }
  return lines.join("\n")
}
