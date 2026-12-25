// Minimal relay-side pairing stub for extension handshake tests, matching rust/crates/browse-relay/src/pairing.rs.
import crypto from "node:crypto"
import fs from "node:fs"
import path from "node:path"
// Defined independently of src/shared/pairing.ts so an incompatible extension change fails the exchange test.
// Keep aligned with rust/crates/browse-relay/src/pairing.rs (CONTEXT, endpoint) and protocol.rs (EXTENSION_ROUTE).
export const PAIRING_CONTEXT = "opencode-browser-pairing-v3"
export const EXTENSION_ROUTE = "/extension"

export type HandshakeTranscript = {
  readonly port: number
  readonly extensionNonce: string
  readonly relayNonce: string
  readonly extensionKey: string
  readonly relayKey: string
}

function pairingEndpoint(port: number): string {
  return `127.0.0.1:${port}${EXTENSION_ROUTE}`
}

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
const CODE_LENGTH = 8
const CODE_KEY_ITERATIONS = 100_000
const PAIRING_CODE_TTL_MS = 10 * 60_000
const MAX_PENDING_CODES = 5

type PendingEntry = { key: string; expiresAt: number }
type PendingCodes = { codes: PendingEntry[]; failures: number }
type BrowserPairing = { token: string; pairedAt: number }

const pairingCodesPath = (root: string) => path.join(root, "pairing-codes.json")
const browserTokensPath = (root: string) => path.join(root, "browser-tokens.json")
export const legacyPairingCodePath = (root: string) => path.join(root, "extension-pairing")

function pairingCodeKey(code: string): string {
  return crypto.pbkdf2Sync(code, `${PAIRING_CONTEXT}|code`, CODE_KEY_ITERATIONS, 32, "sha256").toString("hex")
}

function readPending(root: string, now: number): PendingCodes {
  try {
    const value = JSON.parse(fs.readFileSync(pairingCodesPath(root), "utf8")) as Partial<PendingCodes>
    const codes = Array.isArray(value.codes)
      ? value.codes.filter((entry) => typeof entry?.key === "string" && /^[0-9a-f]{64}$/.test(entry.key) && typeof entry.expiresAt === "number" && entry.expiresAt >= now)
      : []
    return { codes, failures: typeof value.failures === "number" ? value.failures : 0 }
  } catch {
    return { codes: [], failures: 0 }
  }
}

function writePending(root: string, pending: PendingCodes): void {
  if (pending.codes.length === 0 && pending.failures === 0) {
    fs.rmSync(pairingCodesPath(root), { force: true })
    return
  }
  fs.writeFileSync(pairingCodesPath(root), JSON.stringify(pending))
}

export function mintPairingCode(root: string, now = Date.now()): string {
  const code = Array.from(crypto.randomBytes(CODE_LENGTH), (byte) => CROCKFORD[byte & 31]).join("")
  const pending = readPending(root, now)
  pending.codes.push({ key: pairingCodeKey(code), expiresAt: now + PAIRING_CODE_TTL_MS })
  writePending(root, { codes: pending.codes.slice(-MAX_PENDING_CODES), failures: 0 })
  return code
}

export function pendingPairingCodeKeys(root: string, now = Date.now()): string[] {
  return readPending(root, now).codes.map((entry) => entry.key)
}

export function consumePairingCode(key: string, root: string, now = Date.now()): void {
  const pending = readPending(root, now)
  writePending(root, { codes: pending.codes.filter((entry) => entry.key !== key), failures: 0 })
}

function readPairings(root: string): Record<string, BrowserPairing> {
  try {
    return JSON.parse(fs.readFileSync(browserTokensPath(root), "utf8")) as Record<string, BrowserPairing>
  } catch {
    return {}
  }
}

export function browserToken(key: string, root: string): string | undefined {
  return readPairings(root)[key]?.token
}

export function issueBrowserToken(
  key: string,
  root: string,
  now = Date.now(),
  token = crypto.randomBytes(32).toString("base64url"),
): string {
  const pairings = readPairings(root)
  fs.writeFileSync(browserTokensPath(root), JSON.stringify({ ...pairings, [key]: { token, pairedAt: now } }))
  return token
}

export function pairingProof(token: string, role: "relay" | "extension", port: number, ownNonce: string, peerNonce: string): string {
  return crypto.createHmac("sha256", token).update(`${PAIRING_CONTEXT}|${role}|${pairingEndpoint(port)}|${peerNonce}|${ownNonce}`).digest("base64url")
}

export function ecdhExchange(peerPublicKey: string): { readonly publicKey: string; readonly secret: Buffer } | undefined {
  const peer = Buffer.from(peerPublicKey, "base64url")
  if (peer.length !== 65 || peer[0] !== 4) return undefined
  const ecdh = crypto.createECDH("prime256v1")
  const publicKey = ecdh.generateKeys().toString("base64url")
  try {
    return { publicKey, secret: ecdh.computeSecret(peer) }
  } catch {
    return undefined
  }
}

export function pairingSessionKey(material: string, secret: Buffer, transcript: HandshakeTranscript): Buffer {
  return crypto
    .createHmac("sha256", material)
    .update(`${PAIRING_CONTEXT}|session|${pairingEndpoint(transcript.port)}|${transcript.extensionNonce}|${transcript.relayNonce}|${transcript.extensionKey}|${transcript.relayKey}|`)
    .update(secret)
    .digest()
}

export function sessionProof(sessionKey: Buffer, role: "relay" | "extension"): string {
  return crypto.createHmac("sha256", sessionKey).update(`${PAIRING_CONTEXT}|proof|${role}`).digest("base64url")
}

export function wrapToken(sessionKey: Buffer, token: string): string {
  const mask = crypto.createHmac("sha256", sessionKey).update(`${PAIRING_CONTEXT}|wrap`).digest()
  return Buffer.from(Buffer.from(token, "base64url").map((byte, index) => byte ^ mask[index]!)).toString("base64url")
}
