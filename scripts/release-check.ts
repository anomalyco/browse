// Builds and checks the release artifacts exactly as the release workflow does, without publishing anything:
//   bun run release:check [--tag v0.1.0] [--require-changelog] [--versions-only]
// 1. the version is one release version everywhere: cli/package.json, package.json, public/manifest.json, the Rust
//    workspace (rust/Cargo.toml and every workspace crate in rust/Cargo.lock), and the tag
// 2. the extension zip (scripts/package.ts): release/browse-extension-<version>.zip, the store build (stable) or the
//    release service's unpacked build (dev); then release/opencode-browse-<version>.tgz, the npm launcher package
//    (scripts/npm-package.ts)
// 3. scripts/check-artifacts.ts on both, then release/SHA256SUMS. The npm install check needs a platform package, so
//    the release workflow runs it once the binaries are built (--platform-tarball here runs it too).
import { $ } from "bun"
import { createHash } from "node:crypto"
import { existsSync } from "node:fs"
import { readFile, rm, writeFile } from "node:fs/promises"
import path from "node:path"
import { parseArgs } from "node:util"
import * as extensionProtocol from "../src/agent-relay/protocol.ts"
import {
  checkFirefoxSourceZip,
  checkFirefoxZip,
  checkPackageInstall,
  checkPackageTarball,
  checkStoreZip,
  FIREFOX_EXTENSION_ID,
} from "./check-artifacts.ts"
import { packMain } from "./npm-package.ts"
import { packageFirefox } from "./package-firefox.ts"
import { cargoLockMemberVersions, cargoWorkspaceVersion, manifestVersionFields, parseReleaseVersion } from "./version.ts"

const root = path.resolve(import.meta.dir, "..")
const release = path.join(root, "release")
const json = async (file: string) => JSON.parse(await readFile(path.join(root, file), "utf8")) as Record<string, unknown>

/** Everything that must agree before a release: the versions, the tag, and the changelog entry. */
export async function versionProblems(options: { tag?: string; requireChangelog?: boolean } = {}) {
  const cli = (await json("cli/package.json")).version as string
  const problems: string[] = []
  try {
    parseReleaseVersion(cli)
  } catch (error) {
    problems.push(`cli/package.json: ${(error as Error).message}`)
  }
  const rootVersion = (await json("package.json")).version
  if (rootVersion !== cli) problems.push(`package.json version ${String(rootVersion)} differs from cli/package.json ${cli}`)
  const manifest = await json("public/manifest.json")
  const expected = manifestVersionFields(cli)
  if (manifest.version !== expected.version || (manifest.version_name ?? undefined) !== expected.version_name)
    problems.push(`public/manifest.json version ${String(manifest.version)}${manifest.version_name ? ` (${String(manifest.version_name)})` : ""} should be ${expected.version}${expected.version_name ? ` (${expected.version_name})` : ""}`)
  const ffManifest = await json("firefox-ext/manifest.json")
  if (ffManifest.version !== expected.version || (ffManifest.version_name ?? undefined) !== expected.version_name)
    problems.push(`firefox-ext/manifest.json version ${String(ffManifest.version)}${ffManifest.version_name ? ` (${String(ffManifest.version_name)})` : ""} should be ${expected.version}${expected.version_name ? ` (${expected.version_name})` : ""}`)
  const geckoId = (ffManifest.browser_specific_settings as { gecko?: { id?: unknown } } | undefined)?.gecko?.id
  if (geckoId !== FIREFOX_EXTENSION_ID)
    problems.push(`firefox-ext/manifest.json gecko.id is ${String(geckoId)}, expected ${FIREFOX_EXTENSION_ID}`)
  const cargo = cargoWorkspaceVersion(await readFile(path.join(root, "rust", "Cargo.toml"), "utf8"))
  if (cargo !== cli) problems.push(`rust/Cargo.toml workspace version ${String(cargo)} differs from cli/package.json ${cli}`)
  for (const member of cargoLockMemberVersions(await readFile(path.join(root, "rust", "Cargo.lock"), "utf8")))
    if (member.version !== cli) problems.push(`rust/Cargo.lock has ${member.name} ${member.version}, not ${cli} (crates take version.workspace = true; bun scripts/version.ts set ${cli})`)
  if (options.tag !== undefined && options.tag !== `v${cli}`) problems.push(`tag ${options.tag} doesn't match cli/package.json version ${cli} (expected v${cli})`)
  if (options.requireChangelog && !existsSync(path.join(root, "changelog", `${cli}.md`))) problems.push(`changelog/${cli}.md is missing`)
  return { version: cli, problems }
}

const PROTOCOL_PARITY: ReadonlyArray<readonly [string, unknown, string]> = [
  ["extensionProtocolVersion", extensionProtocol.extensionProtocolVersion, "EXTENSION_PROTOCOL_VERSION"],
  ["extensionCapabilityTabRelease", extensionProtocol.extensionCapabilityTabRelease, "CAPABILITY_TAB_RELEASE"],
  ["extensionCapabilityTabWindows", extensionProtocol.extensionCapabilityTabWindows, "CAPABILITY_TAB_WINDOWS"],
  ["extensionCapabilityKeepOpen", extensionProtocol.extensionCapabilityKeepOpen, "CAPABILITY_KEEP_OPEN"],
  ["extensionCapabilityTabPages", extensionProtocol.extensionCapabilityTabPages, "CAPABILITY_TAB_PAGES"],
  ["extensionCapabilityNetQuiet", extensionProtocol.extensionCapabilityNetQuiet, "CAPABILITY_NET_QUIET"],
  ["unpackedExtensionId", extensionProtocol.unpackedExtensionId, "UNPACKED_EXTENSION_ID"],
  ["unpackedReloadAdvice", extensionProtocol.unpackedReloadAdvice, "UNPACKED_RELOAD_ADVICE"],
  ["defaultRelayPort", extensionProtocol.defaultRelayPort, "DEFAULT_PORT"],
  ["relayFallbackPorts", extensionProtocol.relayFallbackPorts, "FALLBACK_PORTS"],
  ["extensionRoute", extensionProtocol.extensionRoute, "EXTENSION_ROUTE"],
  ["firefoxExtensionRoute", extensionProtocol.firefoxExtensionRoute, "FIREFOX_EXTENSION_ROUTE"],
  ["extensionCapabilityFfextHelpers", extensionProtocol.extensionCapabilityFfextHelpers, "CAPABILITY_FFEXT_HELPERS"],
  ["closeCodeUserDisconnect", extensionProtocol.closeCodeUserDisconnect, "CLOSE_USER_DISCONNECT"],
  ["firefoxExtensionId", FIREFOX_EXTENSION_ID, "FIREFOX_EXTENSION_ID"],
]

/** Verifies the extension's TypeScript protocol matches the Rust relay and never imports legacy `cli/` sources. */
export async function protocolParityProblems(): Promise<string[]> {
  const problems: string[] = []
  const rs = await readFile(path.join(root, "rust", "crates", "browse-relay", "src", "protocol.rs"), "utf8")

  for (const [tsName, tsValue, rsName] of PROTOCOL_PARITY) {
    const match = new RegExp(`pub const ${rsName}\\s*:[^=]+=\\s*([\\s\\S]*?);`).exec(rs)
    if (!match) {
      problems.push(`protocol constant missing in Rust: ${rsName}`)
      continue
    }
    let rsValue: unknown
    try {
      rsValue = JSON.parse(match[1]!)
    } catch {
      problems.push(`protocol constant ${rsName} is not a plain literal: ${match[1]!.trim()}`)
      continue
    }
    if (JSON.stringify(tsValue) !== JSON.stringify(rsValue)) {
      problems.push(`protocol mismatch: ${tsName}=${JSON.stringify(tsValue)} vs ${rsName}=${JSON.stringify(rsValue)}`)
    }
  }

  const srcDir = path.join(root, "src")
  for await (const rel of new Bun.Glob("**/*.{ts,tsx}").scan(srcDir)) {
    const text = await readFile(path.join(srcDir, rel), "utf8")
    if (/(?:from\s+|import\s*\(?)\s*["'](?:\.\.\/)+cli(?:\/|["'])/.test(text)) {
      problems.push(`src/${rel} imports from legacy cli/; share extension protocol constants in src/agent-relay/protocol.ts instead`)
    }
  }
  return problems
}

async function sha256(file: string) {
  return createHash("sha256").update(await readFile(file)).digest("hex")
}

if (import.meta.main) {
  const { values } = parseArgs({ options: { tag: { type: "string" }, "require-changelog": { type: "boolean" }, "versions-only": { type: "boolean" }, "platform-tarball": { type: "string" } } })
  const fail = (problems: string[]) => {
    for (const problem of problems) console.error(`✗ ${problem}`)
    process.exit(1)
  }
  const { version, problems } = await versionProblems({ ...(values.tag ? { tag: values.tag } : {}), requireChangelog: values["require-changelog"] ?? false })
  const parityProblems = await protocolParityProblems()
  if (problems.length || parityProblems.length) fail([...problems, ...parityProblems])
  console.log(`✓ version ${version} agrees across cli/package.json, package.json, public/manifest.json and the Rust workspace${values.tag ? ` and ${values.tag}` : ""}`)
  if (values["versions-only"]) process.exit(0)
  const dev = parseReleaseVersion(version).channel === "dev"
  // The Rust CLI has the public store item built in (rust/crates/browse-relay/src/protocol.rs PUBLIC_STORE_ID), where
  // the TypeScript CLI took it from OPENCODE_BROWSER_STORE_ID (the CWS_ITEM_ID repository variable) at build time.
  const storeId = process.env.OPENCODE_BROWSER_STORE_ID?.trim()
  const builtIn = /PUBLIC_STORE_ID: &str = "([a-p]{32})"/.exec(await readFile(path.join(root, "rust", "crates", "browse-relay", "src", "protocol.rs"), "utf8"))?.[1]
  if (storeId && storeId !== builtIn) fail([`OPENCODE_BROWSER_STORE_ID is ${storeId}, but the Rust CLI points installs at ${String(builtIn)} (PUBLIC_STORE_ID)`])

  // The stress harness's hooks must never be built into a release (vite.config.ts).
  if (process.env.OPENCODE_BROWSER_TEST_HOOKS === "1") fail(["OPENCODE_BROWSER_TEST_HOOKS=1 is set; unset it, test hooks never ship"])
  await rm(release, { recursive: true, force: true })
  const zip = (await $`bun scripts/package.ts`.cwd(root).text()).trim().split("\n").pop()!
  const { zip: firefoxZip, sourceZip: firefoxSourceZip } = await packageFirefox(root)
  const tarball = await packMain(version, release)
  const artifactProblems = [
    ...(await checkStoreZip(zip, version, undefined, dev)),
    ...(await checkFirefoxZip(firefoxZip, version)),
    ...(await checkFirefoxSourceZip(firefoxSourceZip, version)),
    ...(await checkPackageTarball(tarball, version)),
  ]
  if (artifactProblems.length) fail(artifactProblems)
  if (values["platform-tarball"]) {
    const installProblems = await checkPackageInstall(tarball, version, values["platform-tarball"])
    if (installProblems.length) fail(installProblems)
  }
  const sums = await Promise.all(
    [zip, firefoxZip, firefoxSourceZip, tarball].map(async (file) => `${await sha256(file)}  ${path.basename(file)}`),
  )
  await writeFile(path.join(release, "SHA256SUMS"), sums.join("\n") + "\n")
  console.log(`✓ ${path.basename(zip)}, ${path.basename(firefoxZip)}, ${path.basename(firefoxSourceZip)} and ${path.basename(tarball)} passed the release checks`)
  console.log(sums.join("\n"))
}
