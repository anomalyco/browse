// Shared extension half of browse's pairing protocol (opencode-browser-pairing-v3), used by both Chrome
// (`/extension`) and Firefox (`/firefox-extension`). A short single-use code from `pair` is exchanged once, over
// ephemeral ECDH, for a per-browser token; every later connection proves the token with an HMAC over fresh nonces and
// the relay link's endpoint (host:port + route), so proofs cannot be replayed across ports or routes.

import { pairingScheme } from "./protocol.gen"
import { extensionRoute } from "./wire"

export const PAIRING_CONTEXT = pairingScheme
const CROCKFORD = "[0-9A-HJKMNP-TV-Z]"
/** `pair` prints 8 characters (shown as XXXX-XXXX); earlier Chrome versions shared one of 32. */
const CODE = new RegExp(`^${CROCKFORD}{8}$`)
const LEGACY_CODE = new RegExp(`^${CROCKFORD}{32}$`)
const encoder = new TextEncoder()

export type PairingCode = { readonly code: string; readonly legacy: boolean }

/** A typed or bundled code in canonical form, or undefined when it can't be a pairing code. */
export function normalizePairingCode(input: unknown, options: { allowLegacy?: boolean } = {}): PairingCode | undefined {
  if (typeof input !== "string") return undefined
  const code = input.toUpperCase().replace(/[\s-]/g, "").replace(/[IL]/g, "1").replace(/O/g, "0")
  if (CODE.test(code)) return { code, legacy: false }
  if (options.allowLegacy !== false && LEGACY_CODE.test(code)) return { code, legacy: true }
  return undefined
}

/** Formats an 8-character pairing code as `XXXX-XXXX` (empty string if invalid). */
export function formatPairingCode(input: unknown): string {
  const norm = normalizePairingCode(input, { allowLegacy: false })
  return norm ? `${norm.code.slice(0, 4)}-${norm.code.slice(4)}` : ""
}

export function randomNonce(): string {
  return base64url(crypto.getRandomValues(new Uint8Array(32)))
}

/** The relay link the proofs are bound to (`127.0.0.1:<port><route>`). */
export function pairingEndpoint(port: number, route = extensionRoute): string {
  return `127.0.0.1:${port}${route}`
}

/** The token proof `role` sends: HMAC(token, context | role | endpoint | peer's nonce | own nonce). */
export async function pairingProof(
  token: string,
  role: "relay" | "extension",
  port: number,
  ownNonce: string,
  peerNonce: string,
  route = extensionRoute,
): Promise<string> {
  return base64url(await hmac(encoder.encode(token), `${PAIRING_CONTEXT}|${role}|${pairingEndpoint(port, route)}|${peerNonce}|${ownNonce}`))
}

/** Compares a proof without returning early on the first difference. */
export function sameSecret(expected: string, actual: unknown): boolean {
  if (typeof actual !== "string" || actual.length !== expected.length) return false
  let difference = 0
  for (let index = 0; index < expected.length; index++) difference |= expected.charCodeAt(index) ^ actual.charCodeAt(index)
  return difference === 0
}

/** The key material a code stands for: a short code's PBKDF2 (hex, as the relay stores it), or the old code itself. */
export async function pairingCodeMaterial(code: PairingCode): Promise<string> {
  if (code.legacy) return code.code
  const key = await crypto.subtle.importKey("raw", encoder.encode(code.code), "PBKDF2", false, ["deriveBits"])
  const bits = await crypto.subtle.deriveBits({ name: "PBKDF2", hash: "SHA-256", salt: encoder.encode(`${PAIRING_CONTEXT}|code`), iterations: 100_000 }, key, 256)
  return Array.from(new Uint8Array(bits), (byte) => byte.toString(16).padStart(2, "0")).join("")
}

/** This side of an ephemeral ECDH exchange (P-256): the public key to send, and how to derive the shared secret. */
export async function ecdhKeyPair() {
  const pair = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"])
  const publicKey = base64url(new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey)))
  return {
    publicKey,
    /** The shared secret with the relay's public key, or undefined when it isn't one. */
    async secret(peer: unknown): Promise<Uint8Array | undefined> {
      if (typeof peer !== "string" || !/^[A-Za-z0-9_-]{87}$/.test(peer)) return undefined
      try {
        const key = await crypto.subtle.importKey("raw", fromBase64url(peer) as BufferSource, { name: "ECDH", namedCurve: "P-256" }, false, [])
        return new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: key }, pair.privateKey, 256))
      } catch {
        return undefined
      }
    },
  }
}

export type HandshakeTranscript = {
  readonly port: number
  readonly extensionNonce: string
  readonly relayNonce: string
  readonly extensionKey: string
  readonly relayKey: string
}

/** The key a code exchange runs under (bound to `route`). */
export async function pairingSessionKey(
  material: string,
  secret: Uint8Array,
  transcript: HandshakeTranscript,
  route = extensionRoute,
): Promise<Uint8Array> {
  const text = encoder.encode(
    `${PAIRING_CONTEXT}|session|${pairingEndpoint(transcript.port, route)}|${transcript.extensionNonce}|${transcript.relayNonce}|${transcript.extensionKey}|${transcript.relayKey}|`,
  )
  const message = new Uint8Array(text.length + secret.length)
  message.set(text)
  message.set(secret, text.length)
  return hmac(encoder.encode(material), message)
}

export async function sessionProof(sessionKey: Uint8Array, role: "relay" | "extension"): Promise<string> {
  return base64url(await hmac(sessionKey, `${PAIRING_CONTEXT}|proof|${role}`))
}

/** The token the relay masked under the session key, or undefined. */
export async function unwrapToken(sessionKey: Uint8Array, wrapped: unknown): Promise<string | undefined> {
  if (typeof wrapped !== "string" || !/^[A-Za-z0-9_-]{43}$/.test(wrapped)) return undefined
  const bytes = fromBase64url(wrapped)
  if (bytes.length !== 32) return undefined
  const mask = await hmac(sessionKey, `${PAIRING_CONTEXT}|wrap`)
  return base64url(bytes.map((byte, index) => byte ^ mask[index]!))
}

async function hmac(key: Uint8Array, message: string | Uint8Array): Promise<Uint8Array> {
  const imported = await crypto.subtle.importKey("raw", key as BufferSource, { name: "HMAC", hash: "SHA-256" }, false, ["sign"])
  return new Uint8Array(await crypto.subtle.sign("HMAC", imported, (typeof message === "string" ? encoder.encode(message) : message) as BufferSource))
}

function fromBase64url(text: string): Uint8Array {
  return Uint8Array.from(atob(text.replace(/-/g, "+").replace(/_/g, "/")), (char) => char.charCodeAt(0))
}

function base64url(bytes: Uint8Array): string {
  let binary = ""
  for (const byte of bytes) binary += String.fromCharCode(byte)
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "")
}