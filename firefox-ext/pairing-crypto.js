// Firefox extension half of browse's pairing protocol (opencode-browser-pairing-v3), bound to
// `127.0.0.1:<port>/firefox-extension` so proofs cannot be replayed across routes or ports.
(() => {
  const CONTEXT = "opencode-browser-pairing-v3";
  const ROUTE = "/firefox-extension";
  const DEFAULT_PORT = 19988;
  const PROTOCOL_VERSION = 3;
  const CODE_RE = /^[0-9A-HJKMNP-TV-Z]{8}$/;
  const encoder = new TextEncoder();

  function base64url(bytes) {
    let binary = "";
    for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i]);
    return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  function fromBase64url(text) {
    const padded = text.replace(/-/g, "+").replace(/_/g, "/");
    return Uint8Array.from(atob(padded), (ch) => ch.charCodeAt(0));
  }

  async function hmac(keyBytes, message) {
    const imported = await crypto.subtle.importKey(
      "raw",
      keyBytes,
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["sign"]
    );
    const data = typeof message === "string" ? encoder.encode(message) : message;
    return new Uint8Array(await crypto.subtle.sign("HMAC", imported, data));
  }

  function normalizePairingCode(input) {
    if (typeof input !== "string") return undefined;
    const code = input.toUpperCase().replace(/[\s-]/g, "").replace(/[IL]/g, "1").replace(/O/g, "0");
    return CODE_RE.test(code) ? code : undefined;
  }

  function formatPairingCode(code) {
    const norm = normalizePairingCode(code);
    return norm ? `${norm.slice(0, 4)}-${norm.slice(4)}` : "";
  }

  function randomNonce() {
    return base64url(crypto.getRandomValues(new Uint8Array(32)));
  }

  function pairingEndpoint(port, route = ROUTE) {
    return `127.0.0.1:${port}${route}`;
  }

  async function pairingProof(token, role, port, ownNonce, peerNonce, route = ROUTE) {
    const msg = `${CONTEXT}|${role}|${pairingEndpoint(port, route)}|${peerNonce}|${ownNonce}`;
    return base64url(await hmac(encoder.encode(token), msg));
  }

  function sameSecret(expected, actual) {
    if (typeof expected !== "string" || typeof actual !== "string" || actual.length !== expected.length) {
      return false;
    }
    let diff = 0;
    for (let i = 0; i < expected.length; i++) diff |= expected.charCodeAt(i) ^ actual.charCodeAt(i);
    return diff === 0;
  }

  async function pairingCodeMaterial(code) {
    const key = await crypto.subtle.importKey("raw", encoder.encode(code), "PBKDF2", false, ["deriveBits"]);
    const bits = await crypto.subtle.deriveBits(
      { name: "PBKDF2", hash: "SHA-256", salt: encoder.encode(`${CONTEXT}|code`), iterations: 100_000 },
      key,
      256
    );
    return Array.from(new Uint8Array(bits), (b) => b.toString(16).padStart(2, "0")).join("");
  }

  async function ecdhKeyPair() {
    const pair = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
    const publicKey = base64url(new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey)));
    return {
      publicKey,
      async secret(peer) {
        if (typeof peer !== "string" || !/^[A-Za-z0-9_-]{87}$/.test(peer)) return undefined;
        try {
          const imported = await crypto.subtle.importKey(
            "raw",
            fromBase64url(peer),
            { name: "ECDH", namedCurve: "P-256" },
            false,
            []
          );
          return new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: imported }, pair.privateKey, 256));
        } catch {
          return undefined;
        }
      },
    };
  }

  async function pairingSessionKey(material, secret, transcript, route = ROUTE) {
    const text = encoder.encode(
      `${CONTEXT}|session|${pairingEndpoint(transcript.port, route)}|${transcript.extensionNonce}|${transcript.relayNonce}|${transcript.extensionKey}|${transcript.relayKey}|`
    );
    const message = new Uint8Array(text.length + secret.length);
    message.set(text);
    message.set(secret, text.length);
    return hmac(encoder.encode(material), message);
  }

  async function sessionProof(sessionKey, role) {
    return base64url(await hmac(sessionKey, `${CONTEXT}|proof|${role}`));
  }

  async function unwrapToken(sessionKey, wrapped) {
    if (typeof wrapped !== "string" || !/^[A-Za-z0-9_-]{43}$/.test(wrapped)) return undefined;
    const mask = await hmac(sessionKey, `${CONTEXT}|wrap`);
    const bytes = fromBase64url(wrapped);
    if (bytes.length !== 32) return undefined;
    const out = new Uint8Array(32);
    for (let i = 0; i < 32; i++) out[i] = bytes[i] ^ mask[i];
    return base64url(out);
  }

  globalThis.BfxCrypto = {
    CONTEXT,
    ROUTE,
    DEFAULT_PORT,
    PROTOCOL_VERSION,
    normalizePairingCode,
    formatPairingCode,
    randomNonce,
    pairingEndpoint,
    pairingProof,
    sameSecret,
    pairingCodeMaterial,
    ecdhKeyPair,
    pairingSessionKey,
    sessionProof,
    unwrapToken,
  };
})();