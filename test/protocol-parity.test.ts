import { describe, expect, test } from "bun:test"
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises"
import os from "node:os"
import path from "node:path"
import { protocolParityProblems } from "../scripts/release-check"
import { protocolTableProblems, protocolTargets } from "../scripts/gen-tables"
import { taggedError, wireErrorOf } from "../src/shared/wire"
import {
  classifyChromeDebuggerError,
  classifyChromeTabError,
  errorReply,
  tagChromeDebuggerError,
  tagChromeTabError,
} from "../src/background/agent-relay/wire"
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
      expect(await protocolTableProblems(tmp)).toHaveLength(1)
    } finally {
      await rm(tmp, { recursive: true, force: true })
    }
  })
})
