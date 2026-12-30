// Generates Rust and TypeScript tables from protocol.json and features.json.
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

type LabEntry = {
  readonly id: string
  readonly key: string
  readonly scope: "relay" | "handshake" | "extension"
  readonly label: string
  readonly description: string
}

type LabGates = {
  readonly tools: readonly (readonly [string, string])[]
  readonly args: readonly (readonly [string, string, string])[]
  readonly actions: readonly (readonly [string, string, string])[]
}

type SettingEntry = {
  readonly id: string
  readonly key: string
  readonly label: string
  readonly values: readonly string[]
  readonly storageValues?: readonly (string | number)[]
  readonly default: string | number
}

export type FeaturesSpec = {
  readonly labs: readonly LabEntry[]
  readonly gates: LabGates
  readonly settings: readonly SettingEntry[]
}

type DriverProtocolSpec = {
  readonly driverVersion: number
  readonly route: string
  readonly id: string
  readonly key: string
  readonly name: string
  readonly protocol: string
  readonly transport: string
  readonly maxSessions: number
  readonly maxVersionLen: number
  readonly capabilities: readonly string[]
  readonly urlSources: readonly string[]
  readonly errors: readonly string[]
  readonly closeCodes: readonly string[]
}

function renderDriverProtocolRust(spec: DriverProtocolSpec, protocol: ProtocolSpec): string {
  const closeByName = new Map(protocol.closeCodes.map((entry) => [entry.name, entry.code]))
  const closeCodes = spec.closeCodes.map((name) => {
    const code = closeByName.get(name)
    if (code === undefined) throw new Error(`driver-protocol.json: unknown closeCode ${JSON.stringify(name)}`)
    return code
  })
  const capLines = spec.capabilities.map(
    (cap) => `pub const DRIVER_CAPABILITY_${cap.replaceAll("-", "_").toUpperCase()}: &str = ${rsStr(cap)};`,
  )
  return [
    header("driver-protocol.json"),
    "",
    `pub const DRIVER_VERSION: u32 = ${spec.driverVersion};`,
    `pub const DRIVER_ROUTE: &str = ${rsStr(spec.route)};`,
    `pub const DRIVER_ID: &str = ${rsStr(spec.id)};`,
    `pub const DRIVER_KEY: &str = ${rsStr(spec.key)};`,
    `pub const DRIVER_NAME: &str = ${rsStr(spec.name)};`,
    `pub const DRIVER_PROTOCOL: &str = ${rsStr(spec.protocol)};`,
    `pub const DRIVER_TRANSPORT: &str = ${rsStr(spec.transport)};`,
    `pub const MAX_DRIVER_SESSIONS: usize = ${spec.maxSessions};`,
    `pub const MAX_DRIVER_VERSION_LEN: usize = ${spec.maxVersionLen};`,
    "",
    ...capLines,
    `pub const DRIVER_CAPABILITIES: &[&str] = &[${rsStrList(spec.capabilities)}];`,
    `pub const DRIVER_URL_SOURCES: &[&str] = &[${rsStrList(spec.urlSources)}];`,
    `pub const DRIVER_ERROR_CODES: &[&str] = &[${rsStrList(spec.errors)}];`,
    `pub const DRIVER_CLOSE_CODES: &[u16] = &[${closeCodes.join(", ")}];`,
    "",
  ].join("\n")
}

export type TableTarget = {
  readonly rel: string
  readonly source: string
  readonly content: string
}

const root = path.resolve(import.meta.dir, "..")
const header = (source: string) => `// Generated from ${source} by scripts/gen-tables.ts. Do not edit.`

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

const SAFE_KEY = /^[a-z][a-zA-Z0-9]*$/
const SAFE_GATE_NAME = /^[a-zA-Z][a-zA-Z0-9_-]*$/

function isUnsafeObjectKey(value: string): boolean {
  return value === "__proto__" || value === "prototype" || value === "constructor" || Object.hasOwn(Object.prototype, value)
}

function asRecord(value: unknown, where: string, allowed: readonly string[]): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    throw new Error(`features.json: ${where} must be an object`)
  const record = value as Record<string, unknown>
  for (const key of Object.keys(record)) {
    if (!allowed.includes(key)) throw new Error(`features.json: unexpected field ${JSON.stringify(key)} in ${where}`)
  }
  return record
}

function asArray(value: unknown, where: string): readonly unknown[] {
  if (!Array.isArray(value)) throw new Error(`features.json: ${where} must be an array`)
  return value
}

function asNonEmptyString(value: unknown, where: string): string {
  if (typeof value !== "string" || value.trim().length === 0)
    throw new Error(`features.json: ${where} must be a non-empty string`)
  return value
}

function asSafeKey(value: unknown, kind: string): string {
  if (typeof value !== "string" || !SAFE_KEY.test(value) || isUnsafeObjectKey(value))
    throw new Error(`features.json: unsafe or invalid ${kind} ${JSON.stringify(value)}`)
  return value
}

function asGateName(value: unknown, where: string): string {
  if (typeof value !== "string" || !SAFE_GATE_NAME.test(value))
    throw new Error(`features.json: invalid ${where} ${JSON.stringify(value)}`)
  return value
}

function asTuple(value: unknown, length: number, where: string): string[] {
  if (!Array.isArray(value) || value.length !== length)
    throw new Error(`features.json: ${where} must be a ${length}-element [string, ...] tuple`)
  return value.map((item, i) => asGateName(item, `${where}[${i}]`))
}

export function parseFeatures(raw: unknown): FeaturesSpec {
  const doc = asRecord(raw, "root", ["labs", "gates", "settings"])
  const labIds = new Set<string>()
  const relayLabIds = new Set<string>()
  const settingIds = new Set<string>()
  const keys = new Set<string>()
  const addUnique = (set: Set<string>, value: string, kind: string) => {
    if (set.has(value)) throw new Error(`features.json: duplicate ${kind} ${JSON.stringify(value)}`)
    set.add(value)
  }

  const labs: LabEntry[] = asArray(doc.labs, "labs").map((item, i) => {
    const where = `labs[${i}]`
    const entry = asRecord(item, where, ["id", "key", "scope", "label", "description"])
    const id = asSafeKey(entry.id, "lab id")
    const key = asSafeKey(entry.key, "storage key")
    addUnique(labIds, id, "lab id")
    addUnique(keys, key, "storage key")
    if (entry.scope !== "relay" && entry.scope !== "handshake" && entry.scope !== "extension")
      throw new Error(`features.json: lab ${id} has invalid scope ${JSON.stringify(entry.scope)}`)
    if (entry.scope === "relay") relayLabIds.add(id)
    return {
      id,
      key,
      scope: entry.scope,
      label: asNonEmptyString(entry.label, `${where}.label`),
      description: asNonEmptyString(entry.description, `${where}.description`),
    }
  })

  const requireRelayLab = (lab: string, where: string) => {
    if (relayLabIds.has(lab)) return
    if (labIds.has(lab)) throw new Error(`features.json: non-relay lab ${lab} cannot gate tools, args, or actions`)
    throw new Error(`features.json: ${where} references unknown lab ${JSON.stringify(lab)}`)
  }

  const gatesDoc = asRecord(doc.gates, "gates", ["tools", "args", "actions"])
  const toolGates = new Set<string>()
  const tools = asArray(gatesDoc.tools, "gates.tools").map((item, i): readonly [string, string] => {
    const where = `gates.tools[${i}]`
    const [tool, lab] = asTuple(item, 2, where) as [string, string]
    requireRelayLab(lab, where)
    addUnique(toolGates, tool, "tool gate")
    return [tool, lab]
  })
  const argGates = new Set<string>()
  const args = asArray(gatesDoc.args, "gates.args").map((item, i): readonly [string, string, string] => {
    const where = `gates.args[${i}]`
    const [tool, arg, lab] = asTuple(item, 3, where) as [string, string, string]
    requireRelayLab(lab, where)
    addUnique(argGates, `${tool}\0${arg}`, "arg gate")
    return [tool, arg, lab]
  })
  const actionGates = new Set<string>()
  const actions = asArray(gatesDoc.actions, "gates.actions").map((item, i): readonly [string, string, string] => {
    const where = `gates.actions[${i}]`
    const [tool, action, lab] = asTuple(item, 3, where) as [string, string, string]
    requireRelayLab(lab, where)
    addUnique(actionGates, `${tool}\0${action}`, "action gate")
    return [tool, action, lab]
  })

  const settings: SettingEntry[] = asArray(doc.settings, "settings").map((item, i) => {
    const where = `settings[${i}]`
    const entry = asRecord(item, where, ["id", "key", "label", "values", "storageValues", "default"])
    const id = asSafeKey(entry.id, "setting id")
    const key = asSafeKey(entry.key, "storage key")
    addUnique(settingIds, id, "setting id")
    addUnique(keys, key, "storage key")
    const label = asNonEmptyString(entry.label, `${where}.label`)
    const values = asArray(entry.values, `${where}.values`).map((v, j) => asNonEmptyString(v, `${where}.values[${j}]`))
    if (!values.length) throw new Error(`features.json: setting ${id} has empty values`)
    if (new Set(values).size !== values.length) throw new Error(`features.json: setting ${id} has duplicate values`)
    let storageValues: (string | number)[] | undefined
    if (entry.storageValues !== undefined) {
      storageValues = asArray(entry.storageValues, `${where}.storageValues`).map((v, j) => {
        if (typeof v === "number" && Number.isFinite(v)) return v
        if (typeof v === "string" && v.trim().length > 0) return v
        throw new Error(`features.json: ${where}.storageValues[${j}] must be a non-empty string or finite number`)
      })
      if (storageValues.length !== values.length)
        throw new Error(`features.json: setting ${id} has mismatched storageValues length`)
      if (new Set(storageValues).size !== storageValues.length)
        throw new Error(`features.json: setting ${id} has duplicate storageValues`)
    }
    const def = entry.default
    if (typeof def !== "string" && (typeof def !== "number" || !Number.isFinite(def)))
      throw new Error(`features.json: setting ${id} default ${JSON.stringify(def)} is not in allowed values`)
    const parsed: SettingEntry = storageValues ? { id, key, label, values, storageValues, default: def } : { id, key, label, values, default: def }
    canonicalSettingDefault(parsed)
    return parsed
  })

  return { labs, gates: { tools, args, actions }, settings }
}

function renderRust(spec: ProtocolSpec): string {
  const terminal = spec.closeCodes.filter((entry) => entry.terminal).map((entry) => entry.code)
  const capLines = Object.entries(spec.capabilities).map(
    ([key, value]) => `pub const CAPABILITY_${camelToScreaming(key)}: &str = ${rsStr(value)};`,
  )
  const closeLines = spec.closeCodes.map(
    (entry) => `pub const CLOSE_${entry.name}: u16 = ${entry.code};`,
  )
  return [
    header("protocol.json"),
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
    header("protocol.json"),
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

function canonicalSettingDefault(setting: SettingEntry): string {
  const allowed: readonly (string | number)[] = setting.storageValues ?? setting.values
  const index = allowed.indexOf(setting.default)
  const resolved = index === -1 ? undefined : setting.values[index]
  if (resolved === undefined)
    throw new Error(`features.json: setting ${setting.id} default ${JSON.stringify(setting.default)} is not in allowed values`)
  return resolved
}

function renderFeaturesRust(spec: FeaturesSpec): string {
  const relay = spec.labs.filter((lab) => lab.scope === "relay")
  const labConsts = spec.labs.map((lab) => `pub const LAB_${camelToScreaming(lab.id)}: &str = ${rsStr(lab.id)};`)
  const tools = spec.gates.tools.map(([tool, lab]) => `(${rsStr(tool)}, ${rsStr(lab)})`)
  const args = spec.gates.args.map(([tool, arg, lab]) => `    (${rsStr(tool)}, ${rsStr(arg)}, ${rsStr(lab)}),`)
  const actions = spec.gates.actions.map(([tool, action, lab]) => `(${rsStr(tool)}, ${rsStr(action)}, ${rsStr(lab)})`)
  const settings = spec.settings.map(
    (s) =>
      `    SettingSpec { id: ${rsStr(s.id)}, label: ${rsStr(s.label)}, values: &[${rsStrList(s.values)}], default: ${rsStr(canonicalSettingDefault(s))} },`,
  )
  return [
    header("features.json"),
    "",
    ...labConsts,
    "",
    `pub const LABS: [&str; ${relay.length}] = [${rsStrList(relay.map((lab) => lab.id))}];`,
    `pub const LAB_TOOLS: &[(&str, &str)] = &[${tools.join(", ")}];`,
    `pub const LAB_ARGS: [(&str, &str, &str); ${args.length}] = [`,
    ...args,
    `];`,
    `pub const LAB_ACTIONS: [(&str, &str, &str); ${actions.length}] = [${actions.join(", ")}];`,
    "",
    `pub const AGENT_KEYS: [&str; ${spec.settings.length}] = [${rsStrList(spec.settings.map((s) => s.id))}];`,
    "",
    "pub struct SettingSpec {",
    "    pub id: &'static str,",
    "    pub label: &'static str,",
    "    pub values: &'static [&'static str],",
    "    pub default: &'static str,",
    "}",
    "",
    "pub const SETTINGS: &[SettingSpec] = &[",
    ...settings,
    "];",
    "",
  ].join("\n")
}

function renderFeaturesTs(spec: FeaturesSpec): string {
  const labLines = spec.labs.map(
    (lab) =>
      `  { id: ${JSON.stringify(lab.id)}, key: ${JSON.stringify(lab.key)}, scope: ${JSON.stringify(lab.scope)}, label: ${JSON.stringify(lab.label)}, description: ${JSON.stringify(lab.description)} },`,
  )
  const settingLines = spec.settings.map((s) => {
    const values = (s.storageValues ?? s.values).map((v) => JSON.stringify(v)).join(", ")
    return `  { id: ${JSON.stringify(s.id)}, key: ${JSON.stringify(s.key)}, values: [${values}], default: ${JSON.stringify(s.default)} },`
  })
  return [
    header("features.json"),
    "",
    "export const labs = [",
    ...labLines,
    "] as const",
    "",
    "export type Lab = (typeof labs)[number]",
    'export const relayLabs: readonly Extract<Lab, { scope: "relay" }>[] = labs.filter(',
    '  (lab): lab is Extract<Lab, { scope: "relay" }> => lab.scope === "relay",',
    ")",
    'export type RelayLab = (typeof relayLabs)[number]["id"]',
    "",
    "export const agentSettings = [",
    ...settingLines,
    "] as const",
    "",
    "export type AgentSetting = (typeof agentSettings)[number]",
    'export type AgentSettingId = AgentSetting["id"]',
    "",
  ].join("\n")
}

export async function protocolTargets(): Promise<ReadonlyArray<TableTarget>> {
  const [protocolRaw, featuresRaw, driverRaw] = await Promise.all([
    readFile(path.join(root, "protocol.json"), "utf8"),
    readFile(path.join(root, "features.json"), "utf8"),
    readFile(path.join(root, "driver-protocol.json"), "utf8"),
  ])
  const protocol = JSON.parse(protocolRaw) as ProtocolSpec
  const features = parseFeatures(JSON.parse(featuresRaw))
  const driver = JSON.parse(driverRaw) as DriverProtocolSpec
  return [
    { rel: "rust/crates/browse-core/src/protocol_gen.rs", source: "protocol.json", content: renderRust(protocol) },
    { rel: "src/shared/protocol.gen.ts", source: "protocol.json", content: renderTs(protocol) },
    { rel: "rust/crates/browse-core/src/driver_protocol_gen.rs", source: "driver-protocol.json", content: renderDriverProtocolRust(driver, protocol) },
    { rel: "rust/crates/browse-core/src/features_gen.rs", source: "features.json", content: renderFeaturesRust(features) },
    { rel: "src/shared/features.gen.ts", source: "features.json", content: renderFeaturesTs(features) },
  ]
}

const normalizeLf = (value: string) => value.replaceAll("\r\n", "\n")

export async function protocolTableProblems(baseDir = root): Promise<string[]> {
  const problems: string[] = []
  for (const target of await protocolTargets()) {
    const actual = await readFile(path.join(baseDir, target.rel), "utf8").catch(() => null)
    if (actual === null || normalizeLf(actual) !== target.content) {
      problems.push(`${target.rel} is out of date with ${target.source} (run \`bun run gen:tables\`)`)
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
