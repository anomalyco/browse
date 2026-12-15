// Stages `dist-firefox/` (for `about:debugging` temporary loading) and writes deterministic, AMO-ready zips:
//   - `release/browse-firefox-<version>.zip` (installable MV2 WebExtension with unminified Vite bundles)
//   - `release/browse-firefox-source-<version>.zip` (reproducible source archive with lockfile, configs, and BUILD.md)
// Bundles `helpers-bundle.js` from `rust/crates/browse-page/js/*` (including InjectedScript with browserName:"firefox")
// at build time so browse's isolated-world helpers never cross the WebSocket wire, and strips any `relay-pairing.json`.

import { $ } from "bun"
import { cp, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises"
import path from "node:path"
import { deflateRawSync } from "node:zlib"
import { firefoxHelperBundleVersion } from "../src/shared/wire.ts"
import { applyManifestVersion } from "./version.ts"

const root = path.resolve(import.meta.dir, "..")
const pageJsDir = path.join(root, "rust", "crates", "browse-page", "js")

const CRC_TABLE = (() => {
  const table = new Uint32Array(256)
  for (let i = 0; i < 256; i++) {
    let c = i
    for (let k = 0; k < 8; k++) c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    table[i] = c >>> 0
  }
  return table
})()

function crc32(data: Uint8Array): number {
  let c = 0xffffffff
  for (let i = 0; i < data.length; i++) c = CRC_TABLE[(c ^ data[i]!) & 0xff]! ^ (c >>> 8)
  return (c ^ 0xffffffff) >>> 0
}

type ZipEntry = { readonly name: string; readonly data: Uint8Array }

/** Deterministic ZIP writer: sorted UTF-8 paths, fixed DOS timestamp (1980-01-01 00:00:00), mode 0644, no extra fields. */
export function buildDeterministicZip(entries: readonly ZipEntry[]): Uint8Array {
  const sorted = [...entries].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
  const localParts: Uint8Array[] = []
  const centralParts: Uint8Array[] = []
  let offset = 0

  // Fixed DOS time/date: 1980-01-01 00:00:00 (time=0x0000, date=0x0021)
  const dosTime = 0x0000
  const dosDate = 0x0021
  // Unix regular file 0644 << 16
  const externalAttrs = (0o100644 << 16) >>> 0

  for (const entry of sorted) {
    const nameBytes = Buffer.from(entry.name, "utf8")
    const crc = crc32(entry.data)
    const compressed = deflateRawSync(entry.data, { level: 9 })
    const useDeflate = compressed.length < entry.data.length
    const method = useDeflate ? 8 : 0
    const payload = useDeflate ? compressed : entry.data

    const local = Buffer.alloc(30 + nameBytes.length)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4) // version needed: 2.0
    local.writeUInt16LE(0x0800, 6) // UTF-8 flag
    local.writeUInt16LE(method, 8)
    local.writeUInt16LE(dosTime, 10)
    local.writeUInt16LE(dosDate, 12)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(payload.length, 18)
    local.writeUInt32LE(entry.data.length, 22)
    local.writeUInt16LE(nameBytes.length, 26)
    local.writeUInt16LE(0, 28)
    nameBytes.copy(local, 30)

    localParts.push(local, payload)

    const central = Buffer.alloc(46 + nameBytes.length)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt16LE((3 << 8) | 20, 4) // made by Unix (3), version 2.0
    central.writeUInt16LE(20, 6)
    central.writeUInt16LE(0x0800, 8) // UTF-8 flag
    central.writeUInt16LE(method, 10)
    central.writeUInt16LE(dosTime, 12)
    central.writeUInt16LE(dosDate, 14)
    central.writeUInt32LE(crc, 16)
    central.writeUInt32LE(payload.length, 20)
    central.writeUInt32LE(entry.data.length, 24)
    central.writeUInt16LE(nameBytes.length, 28)
    central.writeUInt16LE(0, 30)
    central.writeUInt16LE(0, 32)
    central.writeUInt16LE(0, 34)
    central.writeUInt16LE(0, 36)
    central.writeUInt32LE(externalAttrs, 38)
    central.writeUInt32LE(offset, 42)
    nameBytes.copy(central, 46)
    centralParts.push(central)

    offset += local.length + payload.length
  }

  const centralSize = centralParts.reduce((sum, part) => sum + part.length, 0)
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(0, 4)
  eocd.writeUInt16LE(0, 6)
  eocd.writeUInt16LE(sorted.length, 8)
  eocd.writeUInt16LE(sorted.length, 10)
  eocd.writeUInt32LE(centralSize, 12)
  eocd.writeUInt32LE(offset, 16)
  eocd.writeUInt16LE(0, 20)

  return Buffer.concat([...localParts, ...centralParts, eocd])
}

async function collectDirEntries(dir: string, prefix = ""): Promise<ZipEntry[]> {
  const entries: ZipEntry[] = []
  for (const item of await readdir(dir, { recursive: true, withFileTypes: true })) {
    if (!item.isFile()) continue
    const rel = path.relative(dir, path.join(item.parentPath, item.name)).split(path.sep).join("/")
    if (rel.endsWith(".map") || path.basename(rel) === ".DS_Store" || path.basename(rel) === "relay-pairing.json") continue
    const data = await readFile(path.join(dir, rel))
    entries.push({ name: prefix ? `${prefix}/${rel}` : rel, data })
  }
  return entries
}

export async function buildHelpersBundle(jsDir = pageJsDir): Promise<string> {
  const [helpers, naming, capture, injected] = await Promise.all([
    readFile(path.join(jsDir, "helpers.js"), "utf8"),
    readFile(path.join(jsDir, "naming.js"), "utf8"),
    readFile(path.join(jsDir, "capture.js"), "utf8"),
    readFile(path.join(jsDir, "injected-script.js"), "utf8"),
  ])
  const substituted = helpers
    .replace("__NAMING__", () => naming)
    .replace("__CAPTURE__", () => capture)
  return [
    "// Generated by scripts/package-firefox.ts from rust/crates/browse-page/js/*.js — do not edit.",
    "(() => {",
    `  globalThis.__browseFfextHelpersVersion = ${JSON.stringify(firefoxHelperBundleVersion)};`,
    "  if (!globalThis.__browseFfextCreateHelpers) {",
    "    globalThis.__browseFfextCreateHelpers = function () {",
    "      return (",
    substituted,
    "      );",
    "    };",
    "  }",
    "  if (!globalThis.__browseFfextInstallInjected) {",
    "    globalThis.__browseFfextInstallInjected = function (helpersObj, frameSeq) {",
    "      if (helpersObj.inj) return true;",
    "      const module = { exports: {} };",
    injected,
    "      const __BrowseInjected = module.exports.InjectedScript();",
    "      __BrowseInjected.prototype._setupGlobalListenersRemovalDetection = function () {};",
    "      __BrowseInjected.prototype._setupHitTargetInterceptors = function () {};",
    "      helpersObj.inj = new __BrowseInjected(globalThis, {",
    "        isUnderTest: false,",
    "        sdkLanguage: \"javascript\",",
    "        frameSeq: typeof frameSeq === \"number\" ? frameSeq : 0,",
    "        testIdAttributeName: \"data-testid\",",
    "        stableRafCount: 1,",
    "        browserName: \"firefox\",",
    "        shouldPrependErrorPrefix: false,",
    "        isUtilityWorld: true,",
    "        customEngines: [],",
    "      });",
    "      helpersObj.inj.__renderYaml = renderAriaSnapshotAsYaml;",
    "      return true;",
    "    };",
    "  }",
    "})();",
    "",
  ].join("\n")
}

function buildInstructionsMarkdown(version: string, packageManager: string): string {
  return [
    `# Building OpenCode Browse Firefox Add-on (${version})`,
    "",
    "This source archive reproduces `browse-firefox-" + version + ".zip` verbatim.",
    "",
    "## Prerequisites",
    "",
    `- Bun (${packageManager || "bun@1.4.4"})`,
    "",
    "## Build steps",
    "",
    "```bash",
    "bun install --frozen-lockfile",
    "bun run build:firefox",
    "```",
    "",
    "## Outputs",
    "",
    `- \`dist-firefox/\`: unpacked MV2 extension with unminified Vite IIFE bundles (\`background-bundle.js\`, \`content-bundle.js\`, \`ui-bundle.js\`) and \`helpers-bundle.js\`.`,
    `- \`release/browse-firefox-${version}.zip\`: deterministic installable XPI/ZIP archive.`,
    `- \`release/browse-firefox-source-${version}.zip\`: this source archive.`,
    "",
  ].join("\n")
}

async function buildSourceArchive(at: string, version: string, outPath: string): Promise<void> {
  const pkg = JSON.parse(await readFile(path.join(at, "package.json"), "utf8")) as { packageManager?: string }
  const entries: ZipEntry[] = []
  const addFile = async (rel: string) => {
    const full = path.join(at, rel)
    entries.push({ name: rel.split(path.sep).join("/"), data: await readFile(full) })
  }
  const addTree = async (relDir: string) => {
    entries.push(...(await collectDirEntries(path.join(at, relDir), relDir.split(path.sep).join("/"))))
  }

  const staticFiles = [
    "package.json",
    "bun.lock",
    "tsconfig.json",
    "vite.firefox.config.ts",
    "cli/package.json",
    "LICENSE",
    "firefox-ext/manifest.json",
    "firefox-ext/popup.html",
    "firefox-ext/options.html",
    "firefox-ext/ui.css",
    "src/agent-relay/protocol.ts",
    "scripts/package-firefox.ts",
    "scripts/version.ts",
    "scripts/check-artifacts.ts",
    "store/firefox-permissions.json",
    "rust/crates/browse-page/js/helpers.js",
    "rust/crates/browse-page/js/naming.js",
    "rust/crates/browse-page/js/capture.js",
    "rust/crates/browse-page/js/injected-script.js",
    "public/icons/icon-16.png",
    "public/icons/icon-32.png",
    "public/icons/icon-48.png",
    "public/icons/icon-128.png",
  ]
  for (const rel of staticFiles) await addFile(rel)
  await addTree("src/shared")
  await addTree("firefox-ext/src")

  entries.push({
    name: "BUILD.md",
    data: Buffer.from(buildInstructionsMarkdown(version, pkg.packageManager ?? ""), "utf8"),
  })

  await writeFile(outPath, buildDeterministicZip(entries))
}

export async function packageFirefox(
  at = root,
  options: { distDir?: string; releaseDir?: string } = {},
): Promise<{ distDir: string; zip: string; sourceZip: string; version: string }> {
  const src = path.join(at, "firefox-ext")
  const dist = options.distDir ?? path.join(at, "dist-firefox")
  const release = options.releaseDir ?? path.join(at, "release")
  const version: string = (await Bun.file(path.join(at, "cli", "package.json")).json()).version

  await rm(dist, { recursive: true, force: true })
  await mkdir(path.join(dist, "icons"), { recursive: true })
  await mkdir(release, { recursive: true })

  // Build readable, unminified classic IIFE bundles from TypeScript via Vite.
  for (const entry of ["background", "content", "ui"] as const) {
    await $`bunx vite build -c vite.firefox.config.ts`
      .cwd(at)
      .env({ ...process.env, BROWSE_FF_ENTRY: entry, BROWSE_FF_OUT_DIR: dist })
      .quiet()
  }

  for (const entry of await readdir(src, { withFileTypes: true })) {
    if (!entry.isFile()) continue
    if (entry.name === "README.md" || entry.name === "ui.css" || entry.name === "relay-pairing.json" || entry.name === ".DS_Store") continue
    await cp(path.join(src, entry.name), path.join(dist, entry.name))
  }

  for (const icon of ["icon-16.png", "icon-32.png", "icon-48.png", "icon-128.png"]) {
    await cp(path.join(at, "public", "icons", icon), path.join(dist, "icons", icon))
  }

  const bundle = await buildHelpersBundle(path.join(at, "rust", "crates", "browse-page", "js"))
  await writeFile(path.join(dist, "helpers-bundle.js"), bundle)

  const manifest = await Bun.file(path.join(dist, "manifest.json")).json()
  applyManifestVersion(manifest, version)
  await writeFile(path.join(dist, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n")

  const zip = path.join(release, `browse-firefox-${version}.zip`)
  const sourceZip = path.join(release, `browse-firefox-source-${version}.zip`)
  await rm(zip, { force: true })
  await rm(sourceZip, { force: true })

  const distEntries = await collectDirEntries(dist)
  await writeFile(zip, buildDeterministicZip(distEntries))
  await buildSourceArchive(at, version, sourceZip)

  return { distDir: dist, zip, sourceZip, version }
}

if (import.meta.main) {
  const { zip, sourceZip } = await packageFirefox(root)
  console.log(zip)
  console.log(sourceZip)
}