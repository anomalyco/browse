import { describe, expect, test } from "bun:test"
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises"
import os from "node:os"
import path from "node:path"
import { protocolParityProblems } from "../scripts/release-check"
import { parseFeatures, protocolTableProblems, protocolTargets } from "../scripts/gen-tables"
import { taggedError, wireErrorOf } from "../src/shared/wire"
import {
  classifyChromeDebuggerError,
  classifyChromeTabError,
  errorReply,
  tagChromeDebuggerError,
  tagChromeTabError,
} from "../src/background/agent-relay/wire"
import { UserSettings } from "../src/background/user-settings"
import { agentSettings, labs, relayLabs } from "../src/shared/features.gen"
import { wireErrorCodes } from "../src/shared/protocol.gen"

const root = path.resolve(import.meta.dir, "..")

describe("extension and Rust relay protocol parity", () => {
  test("shared protocol constants agree and src/ has no imports from cli/", async () => {
    expect(await protocolTableProblems()).toEqual([])
    expect(await protocolParityProblems()).toEqual([])
  })

  test("protocol.json error codes match generated WireErrorCode table", async () => {
    const spec = JSON.parse(await readFile(path.join(root, "protocol.json"), "utf8")) as { errors: string[] }
    expect<readonly string[]>(wireErrorCodes).toEqual(spec.errors)
  })

  test("features.json tables separate handshake labs from relay labs and match settings", async () => {
    const spec = JSON.parse(await readFile(path.join(root, "features.json"), "utf8")) as {
      labs: Array<{ id: string; scope: string }>
      settings: Array<{ id: string }>
    }
    expect<string[]>(labs.map((lab) => lab.id)).toEqual(spec.labs.map((lab) => lab.id))
    expect(labs.some((lab) => lab.id === "profileNames")).toBe(true)
    expect<string[]>(relayLabs.map((lab) => lab.id)).not.toContain("profileNames")
    expect<string[]>(relayLabs.map((lab) => lab.id)).toEqual(spec.labs.filter((lab) => lab.scope === "relay").map((lab) => lab.id))
    expect<string[]>(agentSettings.map((setting) => setting.id)).toEqual(spec.settings.map((setting) => setting.id))
  })

  test("LAB_ARGS preserves original ordering independently of labs UI order", async () => {
    const labIds = labs.map((lab) => lab.id)
    expect(labIds.indexOf("inputFrame")).toBeLessThan(labIds.indexOf("shiftEnter"))

    const rust = (await readFile(path.join(root, "rust/crates/browse-core/src/features_gen.rs"), "utf8")).replaceAll("\r\n", "\n")
    const match = rust.match(/pub const LAB_ARGS: \[[^\]]+\] = \[\n([\s\S]*?)\n\];/)
    expect(match).not.toBeNull()
    const entries = match![1]!.split("\n").map((line) => line.trim().replace(/,$/, ""))
    expect(entries).toEqual([
      '("click", "hold", "hold")',
      '("type", "shiftEnter", "shiftEnter")',
      '("click", "frame", "inputFrame")',
      '("fill", "frame", "inputFrame")',
      '("type", "frame", "inputFrame")',
      '("press", "frame", "inputFrame")',
      '("select", "frame", "inputFrame")',
      '("hover", "frame", "inputFrame")',
    ])
  })

  test("parseFeatures rejects malformed gates, duplicates, unsafe keys, and unknown fields", async () => {
    const base = JSON.parse(await readFile(path.join(root, "features.json"), "utf8"))
    const clone = () => structuredClone(base)
    expect(() => parseFeatures(clone())).not.toThrow()

    // Malformed gate tuples (including strings that would otherwise destructure to single chars).
    for (const bad of ["click", ["click"], ["click", "hold"], ["click", "hold", "hold", "extra"], ["", "hold", "hold"], [1, "hold", "hold"]]) {
      const spec = clone()
      spec.gates.args = [bad]
      expect(() => parseFeatures(spec)).toThrow()
    }
    for (const bad of ["pdf", ["pdf"], ["pdf", "pdf", "extra"], ["pdf", 1]]) {
      const spec = clone()
      spec.gates.tools = [bad]
      expect(() => parseFeatures(spec)).toThrow()
    }
    const badAction = clone()
    badAction.gates.actions = ["tabs"]
    expect(() => parseFeatures(badAction)).toThrow()

    // Duplicate gates and non-relay / unknown lab references.
    const dupTool = clone()
    dupTool.gates.tools.push(["pdf", "hold"])
    expect(() => parseFeatures(dupTool)).toThrow("duplicate tool gate")

    const dupArg = clone()
    dupArg.gates.args.push(["click", "hold", "inputFrame"])
    expect(() => parseFeatures(dupArg)).toThrow("duplicate arg gate")

    const dupAction = clone()
    dupAction.gates.actions.push(["tabs", "restrict", "hold"])
    expect(() => parseFeatures(dupAction)).toThrow("duplicate action gate")

    const nonRelay = clone()
    nonRelay.gates.args.push(["click", "other", "profileNames"])
    expect(() => parseFeatures(nonRelay)).toThrow("non-relay lab profileNames")

    const unknownLab = clone()
    unknownLab.gates.args.push(["click", "other", "missingLab"])
    expect(() => parseFeatures(unknownLab)).toThrow("unknown lab")

    // Prototype-sensitive and invalid identifiers for storage keys and ids.
    for (const unsafe of ["__proto__", "constructor", "prototype", "toString", "valueOf", "hasOwnProperty", "bad-key", ""]) {
      const badLabKey = clone()
      badLabKey.labs[0].key = unsafe
      expect(() => parseFeatures(badLabKey)).toThrow("unsafe or invalid storage key")

      const badSettingKey = clone()
      badSettingKey.settings[0].key = unsafe
      expect(() => parseFeatures(badSettingKey)).toThrow("unsafe or invalid storage key")

      const badLabId = clone()
      badLabId.labs[0].id = unsafe
      expect(() => parseFeatures(badLabId)).toThrow("unsafe or invalid lab id")

      const badSettingId = clone()
      badSettingId.settings[0].id = unsafe
      expect(() => parseFeatures(badSettingId)).toThrow("unsafe or invalid setting id")
    }

    // Dead / unexpected metadata fields are rejected rather than silently ignored.
    const extraSetting = clone()
    extraSetting.settings[0].env = "OPENCODE_BROWSER_AGENT_WINDOW"
    expect(() => parseFeatures(extraSetting)).toThrow('unexpected field "env"')

    const extraLab = clone()
    extraLab.labs[0].args = ["click"]
    expect(() => parseFeatures(extraLab)).toThrow('unexpected field "args"')
  })

  test("UserSettings.write rejects prototype keys as unknown settings", async () => {
    await expect(UserSettings.write({ toString: "x" })).rejects.toThrow("Unknown setting: toString")
    await expect(UserSettings.write({ constructor: "x" })).rejects.toThrow("Unknown setting: constructor")
  })

  test("errorReply defaults untagged rejections to protocol and preserves origin-tagged codes", () => {
    const nav = errorReply(
      7,
      taggedError("Navigation detached the debugger; the tab is at https://example.com", {
        code: "nav_detached",
        url: "https://example.com",
        cause: { code: "protected_ui", interrupted: false },
      }),
    )
    expect(typeof nav.error).toBe("string")
    expect(nav).toEqual({
      id: 7,
      error: "Navigation detached the debugger; the tab is at https://example.com",
      err: { code: "nav_detached", url: "https://example.com", cause: { code: "protected_ui", interrupted: false } },
    })

    // Arbitrary untagged rejections are never promoted by substring matching.
    const untagged = errorReply(8, new Error("No tab with given id 42."))
    expect(untagged).toEqual({
      id: 8,
      error: "No tab with given id 42.",
      err: { code: "protocol", message: "No tab with given id 42." },
    })

    const taggedTab = errorReply(9, tagChromeTabError(new Error("No tab with given id 42.")))
    expect(taggedTab).toEqual({ id: 9, error: "No tab with given id 42.", err: { code: "missing_tab" } })

    const taggedDbg = errorReply(10, tagChromeDebuggerError(new Error("Detached while handling command.")))
    expect(taggedDbg).toEqual({
      id: 10,
      error: "Detached while handling command.",
      err: { code: "detached", interrupted: true },
    })

    const interrupted = taggedError("Detached while handling command.", { code: "detached", interrupted: true })
    expect(wireErrorOf(interrupted)).toEqual({ code: "detached", interrupted: true })

    expect(classifyChromeDebuggerError("Cannot access a chrome-extension:// URL of different extension")).toEqual({
      code: "protected_ui",
    })
    expect(classifyChromeDebuggerError("Debugger is not attached to the tab with id: 7.")).toEqual({
      code: "not_attached",
    })
    expect(classifyChromeDebuggerError("Detached while handling command.")).toEqual({
      code: "detached",
      interrupted: true,
    })
    expect(classifyChromeDebuggerError("Another debugger is already attached to the tab")).toEqual({
      code: "already_attached",
      ours: false,
    })
    expect(classifyChromeDebuggerError("Cannot attach to this target.")).toEqual({ code: "unattachable" })
    expect(classifyChromeDebuggerError("Node is not attached to a document")).toBeUndefined()
    expect(classifyChromeDebuggerError("Prefix: Cannot access a chrome-extension:// URL")).toBeUndefined()
    expect(classifyChromeDebuggerError("Prefix: Detached while handling command.")).toBeUndefined()
    expect(classifyChromeDebuggerError("unknown error")).toBeUndefined()

    expect(classifyChromeTabError("No tab with id: 7.")).toEqual({ code: "missing_tab" })
    expect(classifyChromeTabError("Cannot access contents of url \"file:///etc/hosts\"")).toEqual({
      code: "unattachable",
    })
    expect(classifyChromeTabError("Prefix: No tab with id: 7.")).toBeUndefined()
  })

  test("protocolTableProblems accepts CRLF line endings from Windows checkouts", async () => {
    const tmp = await mkdtemp(path.join(os.tmpdir(), "browse-protocol-crlf-"))
    try {
      const targets = await protocolTargets()
      for (const target of targets) {
        const dest = path.join(tmp, target.rel)
        await mkdir(path.dirname(dest), { recursive: true })
        await writeFile(dest, target.content.replaceAll("\n", "\r\n"), "utf8")
      }
      expect(await protocolTableProblems(tmp)).toEqual([])

      const first = targets[0]!
      await writeFile(path.join(tmp, first.rel), "// stale\r\n", "utf8")
      const staleProtocol = await protocolTableProblems(tmp)
      expect(staleProtocol).toHaveLength(1)
      expect(staleProtocol[0]).toContain("protocol.json")

      await writeFile(path.join(tmp, first.rel), first.content, "utf8")
      const featuresTarget = targets.find((t) => t.source === "features.json")!
      await writeFile(path.join(tmp, featuresTarget.rel), "// stale\r\n", "utf8")
      const staleFeatures = await protocolTableProblems(tmp)
      expect(staleFeatures).toHaveLength(1)
      expect(staleFeatures[0]).toContain("features.json")
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })
})
