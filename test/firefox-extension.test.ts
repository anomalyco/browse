import { $ } from "bun"
import { afterAll, describe, expect, test } from "bun:test"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import vm from "node:vm"
import { checkFirefoxZip, FIREFOX_EXTENSION_ID } from "../scripts/check-artifacts"
import { buildHelpersBundle, packageFirefox } from "../scripts/package-firefox"
import {
  normalizePairingCode as chromeNormalize,
  pairingCodeMaterial as chromeCodeMaterial,
  pairingProof as chromeProof,
} from "../src/background/pairing"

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

async function repack(fromZip: string, mutate: (dir: string) => void | Promise<void>) {
  const work = tmpDir("browse-ff-mutate-")
  const outZip = path.join(tmpDir("browse-ff-out-"), "test.zip")
  await $`unzip -q ${fromZip} -d ${work}`.quiet()
  await mutate(work)
  await $`zip -qrX ${outZip} .`.cwd(work).quiet()
  return outZip
}

describe("Firefox WebExtension packaging and artifact checks", () => {
  test("packageFirefox builds an AMO-ready zip that passes checkFirefoxZip", async () => {
    const { zip, distDir, version } = await packageFirefox(root)
    expect(fs.existsSync(zip)).toBe(true)
    expect(fs.existsSync(path.join(distDir, "helpers-bundle.js"))).toBe(true)
    expect(await checkFirefoxZip(zip, version)).toEqual([])

    const manifest = JSON.parse(fs.readFileSync(path.join(distDir, "manifest.json"), "utf8"))
    expect(manifest.manifest_version).toBe(2)
    expect(manifest.version).toBe(version)
    expect(manifest.browser_specific_settings.gecko.id).toBe(FIREFOX_EXTENSION_ID)
    expect(manifest.browser_specific_settings.gecko.strict_min_version).toBe("128.0")
    expect(manifest.browser_specific_settings.gecko.data_collection_permissions).toEqual({ required: ["none"] })
  })

  test("checkFirefoxZip rejects version mismatch, bad gecko id, relay-pairing.json, permission drift, and missing helpers", async () => {
    const { zip, version } = await packageFirefox(root)

    // Version mismatch
    expect(await checkFirefoxZip(zip, "9.9.9")).toEqual(
      expect.arrayContaining([expect.stringContaining("manifest version")]),
    )

    // Wrong gecko id
    const badId = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.id = "wrong@example.com"
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badId, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("browser_specific_settings.gecko.id")]),
    )

    // Bundled relay-pairing.json leaked into zip
    const withSecret = await repack(zip, (dir) => {
      fs.writeFileSync(path.join(dir, "relay-pairing.json"), JSON.stringify({ code: "ABCD1234" }))
    })
    expect(await checkFirefoxZip(withSecret, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("relay-pairing.json")]),
    )

    // Permission drift (webRequestBlocking added)
    const badPerm = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.permissions.push("webRequestBlocking")
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badPerm, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("webRequestBlocking")]),
    )

    // Missing helpers-bundle.js
    const noHelpers = await repack(zip, (dir) => {
      fs.rmSync(path.join(dir, "helpers-bundle.js"))
    })
    expect(await checkFirefoxZip(noHelpers, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("missing helpers-bundle.js")]),
    )
  })
})

describe("Firefox WebExtension pairing crypto & content boundary", () => {
  test("pairing-crypto.js matches PBKDF2/HMAC vectors and binds proofs to /firefox-extension", async () => {
    const src = fs.readFileSync(path.join(root, "firefox-ext", "pairing-crypto.js"), "utf8")
    const sandbox: Record<string, unknown> = {
      crypto: globalThis.crypto,
      TextEncoder: globalThis.TextEncoder,
      Uint8Array: globalThis.Uint8Array,
      atob: globalThis.atob,
      btoa: globalThis.btoa,
    }
    sandbox.globalThis = sandbox
    vm.runInNewContext(src, sandbox)
    const BfxCrypto = sandbox.BfxCrypto as {
      ROUTE: string
      normalizePairingCode: (s: string) => string | undefined
      pairingCodeMaterial: (c: string) => Promise<string>
      pairingProof: (t: string, r: string, p: number, o: string, peer: string, route?: string) => Promise<string>
    }

    expect(BfxCrypto.ROUTE).toBe("/firefox-extension")
    expect(BfxCrypto.normalizePairingCode("oiL1-2345")).toBe("01112345")
    expect(BfxCrypto.normalizePairingCode("ABCDEFGU")).toBeUndefined()

    const chromeCode = chromeNormalize("0111-2345")!
    expect(await BfxCrypto.pairingCodeMaterial("01112345")).toBe(await chromeCodeMaterial(chromeCode))

    const token = "a".repeat(43)
    const own = "n".repeat(32)
    const peer = "p".repeat(32)
    const ffProof = await BfxCrypto.pairingProof(token, "extension", 19988, own, peer)
    const chromeRouteProof = await chromeProof(token, "extension", 19988, own, peer)
    const explicitChromeProof = await BfxCrypto.pairingProof(token, "extension", 19988, own, peer, "/extension")
    expect(explicitChromeProof).toBe(chromeRouteProof)
    expect(ffProof).not.toBe(chromeRouteProof)
  })

  test("content.js enforces sender.id === browser.runtime.id and installs bundled helpers without eval", async () => {
    const bundleSrc = await buildHelpersBundle()
    expect(bundleSrc).not.toContain("__NAMING__")
    expect(bundleSrc).not.toContain("__CAPTURE__")

    const contentInputSrc = fs.readFileSync(path.join(root, "firefox-ext", "content-input.js"), "utf8")
    const contentSrc = fs.readFileSync(path.join(root, "firefox-ext", "content.js"), "utf8")

    let listener: ((msg: unknown, sender: unknown) => Promise<unknown> | undefined) | undefined
    const sandbox: Record<string, unknown> = {
      Symbol,
      Map,
      Error,
      SyntaxError,
      Object,
      Array,
      JSON,
      Math,
      Number,
      String,
      Boolean,
      Set,
      RegExp,
      Promise,
      browser: {
        runtime: {
          id: "browse@opencode.ai",
          onMessage: {
            addListener: (fn: (msg: unknown, sender: unknown) => Promise<unknown> | undefined) => {
              listener = fn
            },
          },
        },
      },
      window: { name: "", visualViewport: null, scrollX: 0, scrollY: 0, innerWidth: 1024, innerHeight: 768, devicePixelRatio: 1 },
      document: { documentElement: null, body: null, activeElement: null },
      location: { href: "https://example.com/" },
      history: { length: 1, go: () => {} },
    }
    sandbox.globalThis = sandbox

    vm.runInNewContext(bundleSrc, sandbox)
    vm.runInNewContext(contentInputSrc, sandbox)
    vm.runInNewContext(contentSrc, sandbox)

    expect(typeof sandbox.__browseFfextCreateHelpers).toBe("function")
    expect(typeof listener).toBe("function")

    // Foreign extension sender is ignored
    const foreign = listener!({ __bfx: true, action: "ping", payload: {} }, { id: "evil@other.ext" })
    expect(foreign).toBeUndefined()

    // Missing sender is ignored
    const missing = listener!({ __bfx: true, action: "ping", payload: {} }, undefined)
    expect(missing).toBeUndefined()

    // Own extension sender succeeds for installHelpers
    const res = (await listener!(
      { __bfx: true, action: "installHelpers", payload: {} },
      { id: "browse@opencode.ai" },
    )) as { ok: boolean; result: { kind: string; token: string } }
    expect(res.ok).toBe(true)
    expect(res.result.kind).toBe("object")
    expect(res.result.token).toBe("h1")
  })
})