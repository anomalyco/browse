// Checks the two release artifacts before anything is published, the same way locally (`bun run release:check`) and in
// the release workflow:
//   extension zip  no `update_url`, no relay-pairing.json, no source maps, no test-only hooks, the default relay port,
//                  the release version, and exactly the capabilities in store/permissions.json; the store zip (stable)
//                  has no manifest `key`, the dev zip (loaded unpacked) has the checkout's key and a build.json
//   npm tarball    @opencode/browse at the release version: the launcher dist/cli.mjs and package metadata, an optional
//                  dependency on each platform package, no install scripts; with --platform-tarball, it installs with
//                  npm next to that platform package and starts its relay and MCP server
//   bun scripts/check-artifacts.ts --version 0.1.0 --zip release/browse-extension-0.1.0.zip --tarball release/opencode-browse-0.1.0.tgz \
//     [--platform-tarball opencode-browse-linux-x64-0.1.0.tgz]
import { $ } from "bun"
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { parseArgs } from "node:util"
import { firefoxExtensionId } from "../src/shared/protocol.gen.ts"
import { manifestVersionFields } from "./version.ts"

const root = path.resolve(import.meta.dir, "..")
export const PACKAGE_NAME = "@opencode/browse"
export const FIREFOX_EXTENSION_ID = firefoxExtensionId
export const FIREFOX_MIN_VERSION = 140
export const FIREFOX_DATA_COLLECTION_REQUIRED = ["browsingActivity", "websiteContent"] as const
const DEFAULT_RELAY_PORT = "19988"

/** Strings that only development or test builds contain. */
const TEST_ONLY_MARKERS = [
  "sourceMappingURL",
  "@vite/client",
  "import.meta.hot",
  "__vite_ping",
  "OPENCODE_BROWSER_TEST",
  "__OPENCODE_BROWSER_TEST",
  "BROWSE_TEST_",
  // The stress harness's hooks (vite.config.ts OPENCODE_BROWSER_TEST_HOOKS).
  "__opencodeBrowserTest",
]
const STORE_FILE_TYPES = /\.(js|css|html|json|png|svg)$/

type Allowlist = Record<"permissions" | "optional_permissions" | "host_permissions" | "optional_host_permissions" | "content_scripts" | "web_accessible_resources", unknown[]> & {
  externally_connectable: unknown
}

export async function readAllowlist(file = path.join(root, "store", "permissions.json")): Promise<Allowlist> {
  return JSON.parse(await readFile(file, "utf8")) as Allowlist
}

export async function readFirefoxAllowlist(file = path.join(root, "store", "firefox-permissions.json")): Promise<Allowlist> {
  return JSON.parse(await readFile(file, "utf8")) as Allowlist
}

const sorted = (value: unknown) => (Array.isArray(value) ? [...value].map((item) => JSON.stringify(item)).sort() : value)

/** Every difference between a manifest's capabilities and the allowlist, in words. */
export function capabilityProblems(manifest: Record<string, unknown>, allowlist: Allowlist, label: string): string[] {
  const problems: string[] = []
  const lists = ["permissions", "optional_permissions", "host_permissions", "optional_host_permissions", "content_scripts", "web_accessible_resources"] as const
  for (const key of lists) {
    const actual = (sorted(manifest[key] ?? []) as string[])
    const allowed = (sorted(allowlist[key]) as string[])
    const added = actual.filter((item) => !allowed.includes(item))
    const removed = allowed.filter((item) => !actual.includes(item))
    if (added.length) problems.push(`${label}: ${key} adds ${added.join(", ")} (not in store/permissions.json; review it, then add it there and justify it in store/listing.md)`)
    if (removed.length) problems.push(`${label}: ${key} no longer has ${removed.join(", ")} (remove it from store/permissions.json)`)
  }
  if (JSON.stringify(manifest.externally_connectable ?? null) !== JSON.stringify(allowlist.externally_connectable ?? null))
    problems.push(`${label}: externally_connectable differs from store/permissions.json`)
  return problems
}

function versionProblems(manifest: Record<string, unknown>, version: string, label: string) {
  const expected = manifestVersionFields(version)
  const problems: string[] = []
  if (manifest.version !== expected.version) problems.push(`${label}: manifest version ${String(manifest.version)} should be ${expected.version} for ${version}`)
  if ((manifest.version_name ?? undefined) !== expected.version_name)
    problems.push(`${label}: manifest version_name ${String(manifest.version_name)} should be ${String(expected.version_name)}`)
  return problems
}

const relative = (directory: string, entry: { parentPath: string; name: string }) => path.relative(directory, path.join(entry.parentPath, entry.name)).split(path.sep).join("/")

async function files(directory: string): Promise<string[]> {
  return (await readdir(directory, { recursive: true, withFileTypes: true })).filter((entry) => entry.isFile()).map((entry) => relative(directory, entry))
}

/** What no artifact may contain anywhere: symbolic links (and anything else that isn't a file or folder) and source maps. */
async function structureProblems(directory: string, label: string): Promise<string[]> {
  const problems: string[] = []
  for (const entry of await readdir(directory, { recursive: true, withFileTypes: true })) {
    const name = relative(directory, entry)
    if (entry.isSymbolicLink()) problems.push(`${label}: ${name} is a symbolic link`)
    else if (!entry.isFile() && !entry.isDirectory()) problems.push(`${label}: ${name} isn't a regular file`)
    else if (entry.isFile() && name.endsWith(".map")) problems.push(`${label}: contains source map ${name}`)
  }
  return problems
}

async function extracted<T>(prefix: string, extract: (directory: string) => Promise<void>, use: (directory: string) => Promise<T>) {
  const directory = await mkdtemp(path.join(os.tmpdir(), prefix))
  try {
    await extract(directory)
    return await use(directory)
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}

/** Problems in the extension's files: pairing code, source maps, development markers. */
async function extensionContentProblems(directory: string, label: string) {
  const problems: string[] = []
  const names = await files(directory)
  for (const name of names) {
    if (path.basename(name) === "relay-pairing.json") problems.push(`${label}: contains ${name}, this machine's pairing code`)
    if (name.endsWith(".map")) problems.push(`${label}: contains source map ${name}`)
  }
  for (const name of names.filter((file) => /\.(js|html|css)$/.test(file))) {
    const text = await readFile(path.join(directory, name), "utf8")
    for (const marker of TEST_ONLY_MARKERS) if (text.includes(marker)) problems.push(`${label}: ${name} contains the development/test marker ${JSON.stringify(marker)}`)
  }
  const scripts = await Promise.all(names.filter((file) => file.endsWith(".js")).map((file) => readFile(path.join(directory, file), "utf8")))
  if (!scripts.some((text) => text.includes(DEFAULT_RELAY_PORT))) problems.push(`${label}: no script uses the default relay port ${DEFAULT_RELAY_PORT} (a port-patched test build?)`)
  return { names, problems }
}

/** The manifest key that pins the unpacked ID the relay trusts (public/manifest.json). */
async function unpackedKey() {
  return (JSON.parse(await readFile(path.join(root, "public", "manifest.json"), "utf8")) as { key?: string }).key
}

/**
 * The extension zip: the store zip for a stable release, or for a dev build (`unpacked`) the zip dev installs load
 * unpacked, which must carry the checkout's manifest key (the ID the relay trusts) and passes every other check.
 */
export async function checkStoreZip(zip: string, version: string, allowlist?: Allowlist, unpacked = false): Promise<string[]> {
  const key = unpacked ? await unpackedKey() : undefined
  const allowed = allowlist ?? (await readAllowlist())
  const label = path.basename(zip)
  const listing = (await $`unzip -Z1 ${zip}`.quiet().text()).split("\n").filter(Boolean)
  const unsafe = listing.filter((name) => name.startsWith("/") || name.split("/").includes(".."))
  if (unsafe.length) return [`${label}: unsafe entry paths ${unsafe.join(", ")}`]
  // Symbolic links, found in the archive listing (unzip would follow or refuse them).
  const links = (await $`unzip -Z ${zip}`.quiet().text()).split("\n").filter((line) => /^l[rwx-]{9}/.test(line)).map((line) => line.split(/\s+/).pop())
  if (links.length) return links.map((name) => `${label}: ${name} is a symbolic link`)
  return extracted("browse-zip-", async (directory) => void (await $`unzip -q ${zip} -d ${directory}`.quiet()), async (directory) => {
    const structure = await structureProblems(directory, label)
    if (structure.length) return structure
    const { names, problems } = await extensionContentProblems(directory, label)
    if (!names.includes("manifest.json")) return [...problems, `${label}: no manifest.json at the top level`]
    const manifest = JSON.parse(await readFile(path.join(directory, "manifest.json"), "utf8")) as Record<string, unknown>
    if (unpacked) {
      if (!key || manifest.key !== key) problems.push(`${label}: manifest \`key\` isn't public/manifest.json's, so it wouldn't load with the unpacked ID the relay trusts`)
      if (!names.includes("build.json")) problems.push(`${label}: missing build.json (the relay reloads a dev extension by its build)`)
    } else if ("key" in manifest) problems.push(`${label}: manifest has \`key\` (the store assigns the ID and rejects it)`)
    if ("update_url" in manifest) problems.push(`${label}: manifest has \`update_url\` (the store rejects it)`)
    if (manifest.manifest_version !== 3) problems.push(`${label}: manifest_version is not 3`)
    for (const name of names) if (!STORE_FILE_TYPES.test(name)) problems.push(`${label}: unexpected file type ${name}`)
    for (const required of ["background.js", "content.js", "welcome.html", "onboarding.html", "settings.html"]) if (!names.includes(required)) problems.push(`${label}: missing ${required}`)
    problems.push(...versionProblems(manifest, version, label), ...capabilityProblems(manifest, allowed, label))
    return problems
  })
}

const FIREFOX_REQUIRED_FILES = [
  "manifest.json",
  "background-bundle.js",
  "helpers-bundle.js",
  "content-bundle.js",
  "popup.html",
  "options.html",
  "ui-bundle.js",
  "ui.css",
]

/** browse's fixed isolated-world scripts (`rust/crates/browse-page/js/packaged/<name>.js`, `browse_page::packaged`). */
export const FIREFOX_PACKAGED_SCRIPTS = [
  "demonstrate-install",
  "demonstrate-remove",
  "demonstrate-take",
  "handoff-install",
  "handoff-remove",
  "handoff-wait",
  "labels",
  "tab-info",
] as const

// Exhaustive: never sweep local credentials, build output or dependency trees into the reviewer archive.
export const FIREFOX_SOURCE_FILES = [
  "LICENSE",
  "bun.lock",
  "cli/package.json",
  "firefox-ext/manifest.json",
  "firefox-ext/options.html",
  "firefox-ext/popup.html",
  "firefox-ext/src/autopair.ts",
  "firefox-ext/src/background.ts",
  "firefox-ext/src/browser.ts",
  "firefox-ext/src/content/input.ts",
  "firefox-ext/src/content/main.ts",
  "firefox-ext/src/globals.d.ts",
  "firefox-ext/src/network.ts",
  "firefox-ext/src/relay-client.ts",
  "firefox-ext/src/ui.ts",
  "firefox-ext/ui.css",
  "package.json",
  "public/icons/icon-128.png",
  "public/icons/icon-16.png",
  "public/icons/icon-32.png",
  "public/icons/icon-48.png",
  "rust/crates/browse-page/js/capture.js",
  "rust/crates/browse-page/js/helpers.js",
  "rust/crates/browse-page/js/injected-script.js",
  "rust/crates/browse-page/js/naming.js",
  ...FIREFOX_PACKAGED_SCRIPTS.map((name) => `rust/crates/browse-page/js/packaged/${name}.js`),
  "scripts/check-artifacts.ts",
  "scripts/package-firefox.ts",
  "scripts/version.ts",
  "src/agent-relay/protocol.ts",
  "src/shared/connection.ts",
  "src/shared/features.gen.ts",
  "src/shared/pairing.ts",
  "src/shared/protocol.gen.ts",
  "src/shared/protocol.ts",
  "src/shared/wire.ts",
  "store/firefox-listing.md",
  "store/firefox-permissions.json",
  "tsconfig.json",
  "vite.firefox.config.ts",
]

/** Checks the AMO-ready Firefox MV2 WebExtension zip (`release/browse-firefox-<version>.zip`). */
export async function checkFirefoxZip(zip: string, version: string, allowlist?: Allowlist): Promise<string[]> {
  const allowed = allowlist ?? (await readFirefoxAllowlist())
  const label = path.basename(zip)
  const listing = (await $`unzip -Z1 ${zip}`.quiet().text()).split("\n").filter(Boolean)
  const unsafe = listing.filter((name) => name.startsWith("/") || name.split("/").includes(".."))
  if (unsafe.length) return [`${label}: unsafe entry paths ${unsafe.join(", ")}`]
  const links = (await $`unzip -Z ${zip}`.quiet().text()).split("\n").filter((line) => /^l[rwx-]{9}/.test(line)).map((line) => line.split(/\s+/).pop())
  if (links.length) return links.map((name) => `${label}: ${name} is a symbolic link`)
  return extracted("browse-ffzip-", async (directory) => void (await $`unzip -q ${zip} -d ${directory}`.quiet()), async (directory) => {
    const structure = await structureProblems(directory, label)
    if (structure.length) return structure
    const { names, problems } = await extensionContentProblems(directory, label)
    if (!names.includes("manifest.json")) return [...problems, `${label}: no manifest.json at the top level`]
    const manifest = JSON.parse(await readFile(path.join(directory, "manifest.json"), "utf8")) as Record<string, unknown>
    if ("update_url" in manifest) problems.push(`${label}: manifest has \`update_url\` (AMO rejects it)`)
    if (manifest.manifest_version !== 2) problems.push(`${label}: manifest_version is not 2`)
    const bss = manifest.browser_specific_settings as { gecko?: { id?: unknown; strict_min_version?: unknown; data_collection_permissions?: { required?: unknown } } } | undefined
    if (bss?.gecko?.id !== FIREFOX_EXTENSION_ID)
      problems.push(`${label}: browser_specific_settings.gecko.id is ${String(bss?.gecko?.id)}, expected ${FIREFOX_EXTENSION_ID}`)
    const minVer = typeof bss?.gecko?.strict_min_version === "string" ? Number.parseFloat(bss.gecko.strict_min_version) : Number.NaN
    if (!Number.isFinite(minVer) || minVer < FIREFOX_MIN_VERSION)
      problems.push(`${label}: browser_specific_settings.gecko.strict_min_version must be >= ${FIREFOX_MIN_VERSION}.0 (got ${String(bss?.gecko?.strict_min_version)})`)
    const requiredData = Array.isArray(bss?.gecko?.data_collection_permissions?.required)
      ? [...bss.gecko.data_collection_permissions.required].sort()
      : null
    const expectedData = [...FIREFOX_DATA_COLLECTION_REQUIRED].sort()
    if (JSON.stringify(requiredData) !== JSON.stringify(expectedData))
      problems.push(`${label}: browser_specific_settings.gecko.data_collection_permissions.required must be ${JSON.stringify(expectedData)}`)
    for (const name of names) if (!STORE_FILE_TYPES.test(name)) problems.push(`${label}: unexpected file type ${name}`)
    for (const required of FIREFOX_REQUIRED_FILES) if (!names.includes(required)) problems.push(`${label}: missing ${required}`)
    problems.push(...versionProblems(manifest, version, label), ...capabilityProblems(manifest, allowed, label))
    return problems
  })
}

/** Checks the AMO source archive (`release/browse-firefox-source-<version>.zip`). */
export async function checkFirefoxSourceZip(zip: string, version: string): Promise<string[]> {
  const label = path.basename(zip)
  const listing = (await $`unzip -Z1 ${zip}`.quiet().text()).split("\n").filter(Boolean)
  const unsafe = listing.filter((name) => name.startsWith("/") || name.split("/").includes(".."))
  if (unsafe.length) return [`${label}: unsafe entry paths ${unsafe.join(", ")}`]
  const links = (await $`unzip -Z ${zip}`.quiet().text()).split("\n").filter((line) => /^l[rwx-]{9}/.test(line)).map((line) => line.split(/\s+/).pop())
  if (links.length) return links.map((name) => `${label}: ${name} is a symbolic link`)
  return extracted("browse-ffsrc-", async (directory) => void (await $`unzip -q ${zip} -d ${directory}`.quiet()), async (directory) => {
    const structure = await structureProblems(directory, label)
    if (structure.length) return structure
    const names = await files(directory)
    const problems: string[] = []
    for (const name of names) {
      if (path.basename(name) === "relay-pairing.json") problems.push(`${label}: contains ${name}, this machine's pairing code`)
      else if (name !== "BUILD.md" && !FIREFOX_SOURCE_FILES.includes(name)) problems.push(`${label}: unexpected source file ${name}`)
    }
    for (const required of ["BUILD.md", ...FIREFOX_SOURCE_FILES]) {
      if (!names.includes(required)) problems.push(`${label}: missing ${required}`)
    }
    if (names.includes("firefox-ext/manifest.json")) {
      const manifest = JSON.parse(await readFile(path.join(directory, "firefox-ext", "manifest.json"), "utf8")) as Record<string, unknown>
      problems.push(...versionProblems(manifest, version, label))
    }
    return problems
  })
}

/**
 * @opencode/browse (scripts/npm-package.ts): only the launcher dist/cli.mjs and package metadata, the bins the
 * TypeScript package had (agent configs it wrote run `node .../dist/cli.mjs mcp`), an exact optional dependency on
 * every platform package, no other dependencies and no install scripts.
 */
export async function checkPackageTarball(tarball: string, version: string): Promise<string[]> {
  const label = path.basename(tarball)
  return extracted("browse-tgz-", async (directory) => void (await $`tar -xzf ${tarball} -C ${directory}`.quiet()), async (directory) => {
    const packageDir = path.join(directory, "package")
    const structure = await structureProblems(directory, label)
    if (structure.length) return structure
    const names = await files(packageDir)
    const problems: string[] = []
    const allowed = ["dist/cli.mjs", "package.json", "LICENSE", "README.md"]
    for (const name of names) if (!allowed.includes(name)) problems.push(`${label}: unexpected file ${name}`)
    const pkg = JSON.parse(await readFile(path.join(packageDir, "package.json"), "utf8")) as {
      name?: string
      version?: string
      bin?: Record<string, string>
      scripts?: Record<string, string>
      dependencies?: Record<string, string>
      optionalDependencies?: Record<string, string>
      publishConfig?: Record<string, unknown>
    }
    if (pkg.name !== PACKAGE_NAME) problems.push(`${label}: package name ${String(pkg.name)} should be ${PACKAGE_NAME}`)
    if (pkg.version !== version) problems.push(`${label}: package version ${String(pkg.version)} should be ${version}`)
    if (pkg.scripts && Object.keys(pkg.scripts).length) problems.push(`${label}: has scripts; installs must not run code`)
    if (pkg.dependencies && Object.keys(pkg.dependencies).length) problems.push(`${label}: has dependencies; the launcher needs only Node`)
    if (Object.keys(pkg.publishConfig ?? {}).some((key) => key !== "access")) problems.push(`${label}: sets publishConfig beyond access`)
    for (const bin of ["browse", "opencode-browser", "opencode-browser-cli"]) if (pkg.bin?.[bin] !== "dist/cli.mjs") problems.push(`${label}: bin ${bin} should be dist/cli.mjs`)
    const { LAUNCHER_TARGETS } = await import("./npm-package.ts")
    const expected = Object.fromEntries(LAUNCHER_TARGETS.map((item) => [`@opencode/browse-${item.name}`, version]))
    if (JSON.stringify(pkg.optionalDependencies ?? {}) !== JSON.stringify(expected))
      problems.push(`${label}: optionalDependencies are ${JSON.stringify(pkg.optionalDependencies ?? {})}, expected ${JSON.stringify(expected)}`)
    if (!names.includes("dist/cli.mjs")) problems.push(`${label}: missing dist/cli.mjs`)
    else {
      const cli = await readFile(path.join(packageDir, "dist", "cli.mjs"), "utf8")
      if (!cli.startsWith("#!/usr/bin/env node")) problems.push(`${label}: dist/cli.mjs has no node shebang`)
      for (const marker of TEST_ONLY_MARKERS) if (cli.includes(marker)) problems.push(`${label}: dist/cli.mjs contains the development/test marker ${JSON.stringify(marker)}`)
    }
    return problems
  })
}

/**
 * @opencode/browse installed the way users get it (`npm install`, no lockfile) together with this machine's platform
 * package from the same build (`platformTarball`: npm doesn't have it yet), then through the launcher: `--version`, the
 * relay started on a free port with a throwaway home, and its MCP server asked for its tools.
 */
export async function checkPackageInstall(tarball: string, version: string, platformTarball: string): Promise<string[]> {
  const file = path.resolve(tarball)
  const label = path.basename(file)
  const directory = await mkdtemp(path.join(os.tmpdir(), "browse-install-"))
  try {
    await writeFile(path.join(directory, "package.json"), JSON.stringify({ private: true }))
    // npm resolves every optional dependency, and the other platforms' packages of an unreleased version aren't on npm
    // yet: --omit=optional with the platform package as an explicit dependency checks exactly what would install here.
    const install = await $`npm install --ignore-scripts --no-audit --no-fund --no-package-lock --omit=optional file:${file} file:${path.resolve(platformTarball)}`.cwd(directory).quiet().nothrow()
    if (install.exitCode !== 0) return [`${label}: npm install failed:\n${tail(install.stderr.toString())}`]
    const cli = path.join(directory, "node_modules", PACKAGE_NAME, "dist", "cli.mjs")
    const port = await freePort()
    const env = {
      ...Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith("OPENCODE_BROWSER_"))),
      OPENCODE_BROWSER_HOME: path.join(directory, "home"),
      OPENCODE_BROWSER_PORT: String(port),
      OPENCODE_BROWSER_UPDATE_CHECK: "0",
      TMPDIR: directory,
    }
    const reported = await $`node ${cli} --version`.cwd(directory).env(env).quiet().nothrow()
    if (reported.exitCode !== 0) return [`${label}: \`browse --version\` through the launcher failed:\n${tail(reported.stderr.toString())}`]
    if (reported.stdout.toString().trim() !== version) return [`${label}: the launcher's binary reports version ${reported.stdout.toString().trim()}, expected ${version}`]
    const relay = Bun.spawn(["node", cli, "serve"], { cwd: directory, env, stdout: "ignore", stderr: "pipe" })
    const relayErrors = new Response(relay.stderr).text()
    try {
      const running = await relayVersion(port, relay)
      if (running === undefined) {
        relay.kill("SIGTERM")
        return [`${label}: after npm install, \`browse serve\` didn't start:\n${tail(await relayErrors)}`]
      }
      if (running !== version) return [`${label}: the installed relay reports version ${running}, expected ${version}`]
      const tools = await mcpTools(cli, directory, env)
      return typeof tools === "number" && tools > 0 ? [] : [`${label}: after npm install, \`browse mcp\` listed no tools:\n${tail(String(tools))}`]
    } finally {
      relay.kill("SIGTERM")
      await relay.exited
    }
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}

const tail = (text: string) => text.trim().split("\n").slice(-8).join("\n")

/** The version a relay reports once it answers /version, or undefined if it exits or 30 seconds pass first. */
async function relayVersion(port: number, relay: Bun.Subprocess) {
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline && relay.exitCode === null) {
    const response = await fetch(`http://127.0.0.1:${port}/version`, { signal: AbortSignal.timeout(2_000) }).catch(() => undefined)
    if (response?.ok) return String(((await response.json()) as { version?: unknown }).version)
    await Bun.sleep(250)
  }
  return undefined
}

/** How many tools the MCP server lists after initialize, or what it printed when it didn't answer in 30 seconds. */
async function mcpTools(cli: string, cwd: string, env: Record<string, string | undefined>): Promise<number | string> {
  const mcp = Bun.spawn(["node", cli, "mcp"], { cwd, env, stdin: "pipe", stdout: "pipe", stderr: "pipe" })
  const errors = new Response(mcp.stderr).text()
  const reader = mcp.stdout.getReader()
  const decoder = new TextDecoder()
  let output = ""
  type Response = { id?: number; result?: { protocolVersion?: string; tools?: unknown[] } }
  const response = async (id: number): Promise<Response | undefined> => {
    for (;;) {
      for (const line of output.split("\n")) {
        try {
          const message = JSON.parse(line) as Response
          if (message.id === id) return message
        } catch {}
      }
      const chunk = await reader.read()
      if (chunk.done) return undefined
      output += decoder.decode(chunk.value, { stream: true })
    }
  }
  const send = (message: object) => mcp.stdin.write(`${JSON.stringify(message)}\n`)
  const timeout = Promise.withResolvers<undefined>()
  const timer = setTimeout(() => timeout.resolve(undefined), 30_000)
  try {
    const listed = await Promise.race([
      (async () => {
        send({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "release-check", version: "0" } } })
        if (!(await response(1))?.result?.protocolVersion) return undefined
        send({ jsonrpc: "2.0", method: "notifications/initialized" })
        send({ jsonrpc: "2.0", id: 2, method: "tools/list" })
        return (await response(2))?.result?.tools?.length
      })(),
      timeout.promise,
    ])
    if (listed !== undefined) return listed
    mcp.kill("SIGTERM")
    return `${output}\n${await errors}`
  } finally {
    clearTimeout(timer)
    mcp.kill("SIGTERM")
    await mcp.exited
  }
}

function freePort() {
  return new Promise<number>((resolve, reject) => {
    const server = net.createServer().once("error", reject)
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address() as net.AddressInfo
      server.close(() => resolve(port))
    })
  })
}

/**
 * A platform package (scripts/npm-package.ts): @opencode/browse-<target> at the release version with exactly
 * package/bin/browse (browse.exe on Windows, mode 755), package.json and LICENSE, the os/cpu/libc npm installs by, and
 * no install scripts. The install script (../install) downloads it from npm and runs package/bin/browse.
 */
export async function checkBinaryTarball(tarball: string, version: string, target: string): Promise<string[]> {
  const label = path.basename(tarball)
  const [os, arch, ...rest] = target.split("-")
  const musl = rest.includes("musl")
  const executable = `package/bin/${os === "windows" ? "browse.exe" : "browse"}`
  const problems: string[] = []
  const listing = (await $`tar -tvzf ${tarball}`.quiet().text()).split("\n").filter(Boolean)
  const entries = new Map(listing.map((line) => [line.split(/\s+/).pop()!, line.slice(0, 10)]))
  const expected = ["package/package.json", "package/LICENSE", executable]
  for (const name of entries.keys()) if (!expected.includes(name)) problems.push(`${label}: unexpected entry ${name}`)
  for (const name of expected) if (!entries.has(name)) problems.push(`${label}: missing ${name}`)
  if (entries.has(executable) && entries.get(executable) !== "-rwxr-xr-x") problems.push(`${label}: ${executable} has mode ${entries.get(executable)}, expected -rwxr-xr-x`)
  if (problems.length) return problems
  const pkg = JSON.parse(await $`tar -xzOf ${tarball} package/package.json`.quiet().text()) as {
    name?: string
    version?: string
    os?: string[]
    cpu?: string[]
    libc?: string[]
    bin?: unknown
    scripts?: Record<string, string>
    publishConfig?: Record<string, unknown>
  }
  const want = { name: `@opencode/browse-${target}`, version, os: [os === "windows" ? "win32" : os], cpu: [arch], libc: os === "linux" ? [musl ? "musl" : "glibc"] : undefined }
  for (const key of ["name", "version", "os", "cpu", "libc"] as const)
    if (JSON.stringify(pkg[key]) !== JSON.stringify(want[key])) problems.push(`${label}: ${key} is ${JSON.stringify(pkg[key])}, expected ${JSON.stringify(want[key])}`)
  if (pkg.scripts && Object.keys(pkg.scripts).length) problems.push(`${label}: has scripts; installs must not run code`)
  if (pkg.bin !== undefined) problems.push(`${label}: has bin; the install script runs package/bin directly`)
  if (Object.keys(pkg.publishConfig ?? {}).some((key) => key !== "access")) problems.push(`${label}: sets publishConfig beyond access`)
  const head = Buffer.from(await $`tar -xzOf ${tarball} ${executable} | head -c 4`.quiet().nothrow().arrayBuffer())
  const magic = os === "windows" ? "4d5a" : os === "darwin" ? "cffaedfe" : "7f454c46"
  if (!head.toString("hex").startsWith(magic)) problems.push(`${label}: ${executable} isn't a ${os} executable`)
  return problems
}

if (import.meta.main) {
  const { values } = parseArgs({ options: { version: { type: "string" }, zip: { type: "string" }, "firefox-zip": { type: "string" }, tarball: { type: "string" }, "platform-tarball": { type: "string" } } })
  if (!values.version || (!values.zip && !values["firefox-zip"] && !values.tarball)) {
    console.error("usage: bun scripts/check-artifacts.ts --version <version> [--zip <file>] [--firefox-zip <file>] [--tarball <file> [--platform-tarball <file>]]")
    process.exit(2)
  }
  const problems = [
    ...(values.zip ? await checkStoreZip(values.zip, values.version, undefined, values.version.includes("-dev.")) : []),
    ...(values["firefox-zip"] ? await checkFirefoxZip(values["firefox-zip"], values.version) : []),
    ...(values.tarball ? await checkPackageTarball(values.tarball, values.version) : []),
    ...(values.tarball && values["platform-tarball"] ? await checkPackageInstall(values.tarball, values.version, values["platform-tarball"]) : []),
  ]
  for (const problem of problems) console.error(`✗ ${problem}`)
  if (problems.length) process.exit(1)
  console.log(`✓ ${[values.zip, values["firefox-zip"], values.tarball].filter(Boolean).map((file) => path.basename(file!)).join(", ")} passed the release checks for ${values.version}`)
}
