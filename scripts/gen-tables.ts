// Generates Rust and TypeScript protocol constant tables from protocol.json.
// Usage: bun scripts/gen-tables.ts [--check]
import { readFile, writeFile } from "node:fs/promises"
import path from "node:path"

type CloseCodeEntry = {
  readonly code: number
  readonly name: string
  readonly terminal: boolean
  readonly description: string
}

type ProtocolSpec = {
  readonly version: number
  readonly minVersion: number
  readonly pairingScheme: string
  readonly storeId: string
  readonly unpackedExtensionId: string
  readonly firefoxExtensionId: string
  readonly unpackedReloadAdvice: string
  readonly defaultPort: number
  readonly fallbackPorts: readonly number[]
  readonly routes: {
    readonly extension: string
    readonly firefoxExtension: string
  }
  readonly capabilities: Record<string, string>
  readonly closeCodes: readonly CloseCodeEntry[]
  readonly errors: readonly string[]
  readonly internalSchemes: readonly string[]
  readonly restrictedSchemes: readonly string[]
  readonly webSchemes: readonly string[]
  readonly storeHosts: readonly string[]
}

const root = path.resolve(import.meta.dir, "..")
const HEADER = "// Generated from protocol.json by scripts/gen-tables.ts. Do not edit."

const rsStr = (value: string) => JSON.stringify(value)
const rsStrList = (items: readonly string[]) => items.map(rsStr).join(", ")
const tsUpperFirst = (value: string) => value.charAt(0).toUpperCase() + value.slice(1)
const screamingToPascal = (value: string) =>
  value
    .toLowerCase()
    .split("_")
    .map(tsUpperFirst)
    .join("")
const camelToScreaming = (value: string) => value.replace(/[A-Z]/g, (ch) => `_${ch}`).toUpperCase()

function renderRust(spec: ProtocolSpec): string {
  const terminal = spec.closeCodes.filter((entry) => entry.terminal).map((entry) => entry.code)
  const capLines = Object.entries(spec.capabilities).map(
    ([key, value]) => `pub const CAPABILITY_${camelToScreaming(key)}: &str = ${rsStr(value)};`,
  )
  const closeLines = spec.closeCodes.map(
    (entry) => `pub const CLOSE_${entry.name}: u16 = ${entry.code};`,
  )
  return [
    HEADER,
    "",
    `pub const EXTENSION_PROTOCOL_VERSION: i64 = ${spec.version};`,
    `pub const MIN_EXTENSION_PROTOCOL_VERSION: i64 = ${spec.minVersion};`,
    `pub const PAIRING_SCHEME: &str = ${rsStr(spec.pairingScheme)};`,
    `pub const PUBLIC_STORE_ID: &str = ${rsStr(spec.storeId)};`,
    `pub const UNPACKED_EXTENSION_ID: &str = ${rsStr(spec.unpackedExtensionId)};`,
    `pub const FIREFOX_EXTENSION_ID: &str = ${rsStr(spec.firefoxExtensionId)};`,
    `pub const UNPACKED_RELOAD_ADVICE: &str = ${rsStr(spec.unpackedReloadAdvice)};`,
    `pub const DEFAULT_PORT: u16 = ${spec.defaultPort};`,
    `pub const FALLBACK_PORTS: [u16; ${spec.fallbackPorts.length}] = [${spec.fallbackPorts.join(", ")}];`,
    `pub const EXTENSION_ROUTE: &str = ${rsStr(spec.routes.extension)};`,
    `pub const FIREFOX_EXTENSION_ROUTE: &str = ${rsStr(spec.routes.firefoxExtension)};`,
    "",
    ...capLines,
    "",
    ...closeLines,
    `pub const TERMINAL_CLOSE_CODES: &[u16] = &[${terminal.join(", ")}];`,
    "",
    `pub const WIRE_ERROR_CODES: &[&str] = &[${rsStrList(spec.errors)}];`,
    `pub const INTERNAL_SCHEMES: &[&str] = &[${rsStrList(spec.internalSchemes)}];`,
    `pub const RESTRICTED_SCHEMES: &[&str] = &[${rsStrList(spec.restrictedSchemes)}];`,
    `pub const WEB_SCHEMES: &[&str] = &[${rsStrList(spec.webSchemes)}];`,
    `pub const STORE_HOSTS: &[&str] = &[${rsStrList(spec.storeHosts)}];`,
    "",
  ].join("\n")
}

function renderTs(spec: ProtocolSpec): string {
  const terminal = spec.closeCodes.filter((entry) => entry.terminal).map((entry) => entry.code)
  const capLines = Object.entries(spec.capabilities).map(
    ([key, value]) => `export const extensionCapability${tsUpperFirst(key)} = ${JSON.stringify(value)}`,
  )
  const closeLines = spec.closeCodes.map(
    (entry) => `export const closeCode${screamingToPascal(entry.name)} = ${entry.code}`,
  )
  const closeMapLines = spec.closeCodes.map(
    (entry) => `  ${entry.code}: ${JSON.stringify(entry.description)},`,
  )
  return [
    HEADER,
    "",
    `export const extensionProtocolVersion = ${spec.version}`,
    `export const minExtensionProtocolVersion = ${spec.minVersion}`,
    `export const pairingScheme = ${JSON.stringify(spec.pairingScheme)}`,
    `export const publicStoreId = ${JSON.stringify(spec.storeId)}`,
    `export const unpackedExtensionId = ${JSON.stringify(spec.unpackedExtensionId)}`,
    `export const firefoxExtensionId = ${JSON.stringify(spec.firefoxExtensionId)}`,
    `export const unpackedReloadAdvice = ${JSON.stringify(spec.unpackedReloadAdvice)}`,
    `export const defaultRelayPort = ${spec.defaultPort}`,
    `export const relayFallbackPorts = [${spec.fallbackPorts.join(", ")}] as const`,
    `export const extensionRoute = ${JSON.stringify(spec.routes.extension)}`,
    `export const firefoxExtensionRoute = ${JSON.stringify(spec.routes.firefoxExtension)}`,
    "",
    ...capLines,
    "",
    ...closeLines,
    `export const protocolCloseCodes: Record<number, string> = {`,
    ...closeMapLines,
    `}`,
    `export const terminalCloseCodes = [${terminal.join(", ")}] as const`,
    "",
    `export const wireErrorCodes = [${spec.errors.map((e) => JSON.stringify(e)).join(", ")}] as const`,
    `export type WireErrorCode = (typeof wireErrorCodes)[number]`,
    `export const internalSchemes = [${spec.internalSchemes.map((s) => JSON.stringify(s)).join(", ")}] as const`,
    `export const restrictedSchemes = [${spec.restrictedSchemes.map((s) => JSON.stringify(s)).join(", ")}] as const`,
    `export const webSchemes = [${spec.webSchemes.map((s) => JSON.stringify(s)).join(", ")}] as const`,
    `export const storeHosts = [${spec.storeHosts.map((s) => JSON.stringify(s)).join(", ")}] as const`,
    "",
  ].join("\n")
}

export async function protocolTargets(): Promise<ReadonlyArray<{ readonly rel: string; readonly content: string }>> {
  const spec = JSON.parse(await readFile(path.join(root, "protocol.json"), "utf8")) as ProtocolSpec
  return [
    { rel: "rust/crates/browse-core/src/protocol_gen.rs", content: renderRust(spec) },
    { rel: "src/shared/protocol.gen.ts", content: renderTs(spec) },
  ]
}

const normalizeLf = (value: string) => value.replaceAll("\r\n", "\n")

export async function protocolTableProblems(baseDir = root): Promise<string[]> {
  const problems: string[] = []
  for (const target of await protocolTargets()) {
    const actual = await readFile(path.join(baseDir, target.rel), "utf8").catch(() => null)
    if (actual === null || normalizeLf(actual) !== target.content) {
      problems.push(`${target.rel} is out of date with protocol.json (run \`bun run gen:protocol\`)`)
    }
  }
  return problems
}

if (import.meta.main) {
  const check = process.argv.includes("--check")
  if (check) {
    const problems = await protocolTableProblems()
    if (problems.length) {
      for (const problem of problems) console.error(`✗ ${problem}`)
      process.exit(1)
    }
    process.exit(0)
  }
  for (const target of await protocolTargets()) {
    await writeFile(path.join(root, target.rel), target.content, "utf8")
  }
}
