// Authenticated WebSocket client for browse-relay's `/firefox-extension` route.
// Mirrors Chromium's mutual pairing handshake: zero RPC commands are executed until the relay proves
// possession of this browser's token or single-use pairing code.
(() => {
  const C = globalThis.BfxCrypto;
  const PROFILE_KEY = "bfxProfile";
  const ADDRESS_KEY = "bfxRelayAddress";
  const TOKENS_KEY = "bfxTokens";
  const PAIRING_KEY = "bfxPairingCode";
  const CODE_PORT_KEY = "bfxCodePort";
  const SPENT_KEY = "bfxSpentCodes";
  const PAIRING_FILE = "relay-pairing.json";
  const HANDSHAKE_TIMEOUT_MS = 10_000;
  const BACKOFF_MIN_MS = 50;
  const BACKOFF_MAX_MS = 5_000;

  let socket = null;
  let trustedSocket = null;
  let reconnectTimer = null;
  let reconnectDelay = BACKOFF_MIN_MS;
  let generation = 0;
  let rpcHandler = null;
  let clearingCode = false;
  let tokenRefusedFor = null;
  let pairingFileCache;

  const state = {
    status: "offline", // offline | unpaired | connecting | connected | refused
    address: `127.0.0.1:${C.DEFAULT_PORT}`,
    port: C.DEFAULT_PORT,
    pairing: "none", // none | code | token
    browserId: null,
    browserName: null,
    lastError: null,
  };

  const waiters = new Set();

  function settleWaiters(attempt) {
    for (const w of waiters) {
      if (attempt > w.after) {
        waiters.delete(w);
        w.resolve({ ...state });
      }
    }
  }

  function parseLocalAddress(raw) {
    const text = typeof raw === "string" ? raw.trim() : "";
    if (!text) return { host: "127.0.0.1", port: C.DEFAULT_PORT, address: `127.0.0.1:${C.DEFAULT_PORT}` };
    const clean = text.replace(/^wss?:\/\//i, "").replace(/^https?:\/\//i, "").replace(/\/.*$/, "");
    let host = clean;
    let port = C.DEFAULT_PORT;
    if (clean.startsWith("[")) {
      const end = clean.indexOf("]");
      if (end < 0) return null;
      host = clean.slice(1, end);
      const rest = clean.slice(end + 1);
      if (rest) {
        if (!rest.startsWith(":")) return null;
        port = Number(rest.slice(1));
      }
    } else if (clean.includes(":")) {
      const parts = clean.split(":");
      if (parts.length !== 2) return null;
      host = parts[0];
      port = Number(parts[1]);
    }
    const lower = host.toLowerCase();
    if (!["127.0.0.1", "localhost", "::1"].includes(lower)) return null;
    if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
    const normalizedHost = lower === "localhost" ? "127.0.0.1" : lower;
    const formatted = normalizedHost === "::1" ? `[::1]:${port}` : `${normalizedHost}:${port}`;
    return { host: normalizedHost, port, address: formatted };
  }

  function updateBadge() {
    if (!browser.browserAction || !browser.browserAction.setBadgeText) return;
    if (state.status === "connected") {
      const count = globalThis.BfxNetwork ? globalThis.BfxNetwork.trackedTabs.size : 0;
      browser.browserAction.setBadgeText({ text: count > 0 ? String(count) : "" }).catch(() => {});
      browser.browserAction.setBadgeBackgroundColor({ color: "#15803d" }).catch(() => {});
    } else if (state.status === "unpaired" || state.status === "refused") {
      browser.browserAction.setBadgeText({ text: "!" }).catch(() => {});
      browser.browserAction.setBadgeBackgroundColor({ color: "#b45309" }).catch(() => {});
    } else {
      browser.browserAction.setBadgeText({ text: "" }).catch(() => {});
    }
  }

  function clearConnectionState() {
    if (globalThis.BfxNetwork && typeof globalThis.BfxNetwork.clearAll === "function") {
      globalThis.BfxNetwork.clearAll();
    }
    updateBadge();
  }

  function setStatus(next, error = null) {
    state.status = next;
    state.lastError = error;
    if (next !== "connected") {
      state.browserId = null;
      state.browserName = null;
    }
    updateBadge();
  }

  async function readPairingFile() {
    if (pairingFileCache !== undefined) return pairingFileCache;
    try {
      const resp = await fetch(browser.runtime.getURL(PAIRING_FILE));
      if (!resp.ok) return undefined;
      const data = await resp.json();
      if (!data || typeof data !== "object") return undefined;
      const code = C.normalizePairingCode(data.code);
      const port = typeof data.port === "number" && Number.isInteger(data.port) && data.port > 0 && data.port <= 65535 ? data.port : undefined;
      if (!code && !port) return undefined;
      pairingFileCache = { code, port };
      return pairingFileCache;
    } catch {
      return undefined;
    }
  }

  async function ensureProfile() {
    const stored = await browser.storage.local.get(PROFILE_KEY);
    if (stored[PROFILE_KEY] && typeof stored[PROFILE_KEY].id === "string") {
      return stored[PROFILE_KEY];
    }
    const profile = { id: crypto.randomUUID(), name: "browse" };
    await browser.storage.local.set({ [PROFILE_KEY]: profile });
    return profile;
  }

  async function selectCredential(target) {
    const stored = await browser.storage.local.get([PAIRING_KEY, CODE_PORT_KEY, TOKENS_KEY, SPENT_KEY]);
    const spent = new Set(Array.isArray(stored[SPENT_KEY]) ? stored[SPENT_KEY] : []);
    const tokens = stored[TOKENS_KEY] && typeof stored[TOKENS_KEY] === "object" ? stored[TOKENS_KEY] : {};
    const token = typeof tokens[target.address] === "string" ? tokens[target.address] : undefined;
    const entered = C.normalizePairingCode(stored[PAIRING_KEY]);
    const enteredPort = typeof stored[CODE_PORT_KEY] === "number" ? stored[CODE_PORT_KEY] : target.port;
    const bundled = await readPairingFile();

    if (entered && !spent.has(entered) && enteredPort === target.port) {
      state.pairing = "code";
      return { kind: "code", code: entered, source: "entered" };
    }
    if (token && tokenRefusedFor !== target.address) {
      state.pairing = "token";
      return { kind: "token", token };
    }
    if (bundled && bundled.code && !spent.has(bundled.code) && (bundled.port === undefined || bundled.port === target.port)) {
      state.pairing = "code";
      return { kind: "code", code: bundled.code, source: "bundled" };
    }
    if (token) {
      state.pairing = "token";
      return { kind: "token", token };
    }
    state.pairing = "none";
    return undefined;
  }

  async function spendCode(code) {
    const stored = await browser.storage.local.get([PAIRING_KEY, SPENT_KEY]);
    const spent = Array.isArray(stored[SPENT_KEY]) ? stored[SPENT_KEY].filter((v) => typeof v === "string") : [];
    const nextSpent = [...spent.filter((v) => v !== code), code].slice(-20);
    await browser.storage.local.set({ [SPENT_KEY]: nextSpent });
    if (C.normalizePairingCode(stored[PAIRING_KEY]) === code) {
      clearingCode = true;
      await browser.storage.local.remove([PAIRING_KEY, CODE_PORT_KEY]);
    }
  }

  async function rememberToken(address, token) {
    const stored = await browser.storage.local.get(TOKENS_KEY);
    const tokens = stored[TOKENS_KEY] && typeof stored[TOKENS_KEY] === "object" ? { ...stored[TOKENS_KEY] } : {};
    tokens[address] = token;
    await browser.storage.local.set({ [TOKENS_KEY]: tokens });
  }

  async function resolveTarget() {
    const stored = await browser.storage.local.get(ADDRESS_KEY);
    const saved = typeof stored[ADDRESS_KEY] === "string" && stored[ADDRESS_KEY].trim() ? parseLocalAddress(stored[ADDRESS_KEY]) : null;
    if (saved) return saved;
    const bundled = await readPairingFile();
    if (bundled && bundled.port) {
      return { host: "127.0.0.1", port: bundled.port, address: `127.0.0.1:${bundled.port}` };
    }
    return { host: "127.0.0.1", port: C.DEFAULT_PORT, address: `127.0.0.1:${C.DEFAULT_PORT}` };
  }

  function scheduleReconnect() {
    if (reconnectTimer !== null) return;
    const delay = reconnectDelay;
    reconnectDelay = Math.min(reconnectDelay * 2, BACKOFF_MAX_MS);
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      void connect();
    }, delay);
  }

  function sendJson(ws, obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      try { ws.send(JSON.stringify(obj)); } catch {}
    }
  }

  function emit(event, params) {
    if (trustedSocket && trustedSocket.readyState === WebSocket.OPEN) {
      sendJson(trustedSocket, { type: "event", event, params });
    }
  }

  async function connect() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    const attempt = ++generation;
    const prev = socket;
    socket = null;
    trustedSocket = null;
    clearConnectionState();
    if (prev) {
      try { prev.close(1000, "Reconnecting"); } catch {}
    }

    const target = await resolveTarget();
    if (attempt !== generation) return;
    state.address = target.address;
    state.port = target.port;

    const cred = await selectCredential(target);
    if (attempt !== generation) return;
    setStatus(cred ? "connecting" : "unpaired", state.lastError);

    let ws;
    try {
      ws = new WebSocket(`ws://${target.address}${C.ROUTE}`);
    } catch (err) {
      setStatus("offline", String(err));
      settleWaiters(attempt);
      scheduleReconnect();
      return;
    }
    socket = ws;

    let handshake = null;
    let timer = null;

    const failHandshake = (reason) => {
      handshake = null;
      if (timer) { clearTimeout(timer); timer = null; }
      setStatus("refused", reason);
      if (socket === ws && ws.readyState === WebSocket.OPEN) {
        try { ws.close(4006, reason); } catch {}
      }
    };

    ws.onopen = async () => {
      if (socket !== ws) return;
      if (!cred) {
        sendJson(ws, { method: "protocol", params: { protocolVersion: C.PROTOCOL_VERSION, unpaired: true } });
        setStatus("unpaired", null);
        settleWaiters(attempt);
        return;
      }

      const profile = await ensureProfile();
      const ecdh = cred.kind === "code" ? await C.ecdhKeyPair() : undefined;
      let browserName = "Firefox";
      let browserVersion = "";
      try {
        if (browser.runtime.getBrowserInfo) {
          const info = await browser.runtime.getBrowserInfo();
          if (info && info.name) browserName = info.name;
          if (info && info.version) browserVersion = info.version;
        }
      } catch {}
      if (socket !== ws || ws.readyState !== WebSocket.OPEN) return;

      const nonce = C.randomNonce();
      handshake = { nonce, port: target.port, address: target.address, cred, ecdh, session: null };
      timer = setTimeout(() => {
        if (socket === ws && trustedSocket !== ws) {
          failHandshake("Relay did not complete pairing in time");
        }
      }, HANDSHAKE_TIMEOUT_MS);

      sendJson(ws, {
        method: "hello",
        params: {
          version: browser.runtime.getManifest().version,
          protocolVersion: C.PROTOCOL_VERSION,
          capabilities: ["tab-release", "tab-windows", "keep-open", "net-quiet"],
          profileId: profile.id,
          profileName: profile.name || "browse",
          browser: browserName,
          browserVersion,
          pairing: {
            nonce,
            mode: cred.kind,
            ...(ecdh ? { ecdh: ecdh.publicKey } : {}),
          },
        },
      });
    };

    ws.onmessage = async (event) => {
      if (socket !== ws) return;
      let msg;
      try { msg = JSON.parse(event.data); } catch { return; }
      if (!msg || typeof msg !== "object") return;

      if (trustedSocket !== ws) {
        if (!handshake) return failHandshake("Unexpected pre-auth message");
        const params = msg.params && typeof msg.params === "object" ? msg.params : {};
        let token;
        let relayNonce;

        if (handshake.session) {
          if (
            msg.method !== "auth.token" ||
            !C.sameSecret(await C.sessionProof(handshake.session.key, "relay"), params.proof)
          ) {
            return failHandshake("Relay failed code proof");
          }
          token = await C.unwrapToken(handshake.session.key, params.wrapped);
          relayNonce = handshake.session.relayNonce;
        } else {
          const nonce =
            typeof params.nonce === "string" && /^[A-Za-z0-9_-]{22,128}$/.test(params.nonce)
              ? params.nonce
              : undefined;
          if (msg.method !== "auth.challenge" || !nonce) {
            return failHandshake("Unexpected handshake message");
          }
          relayNonce = nonce;
          if (handshake.cred.kind === "token") {
            const expected = await C.pairingProof(
              handshake.cred.token,
              "relay",
              handshake.port,
              relayNonce,
              handshake.nonce
            );
            if (!C.sameSecret(expected, params.proof)) {
              return failHandshake("Relay failed token proof");
            }
            token = handshake.cred.token;
          } else {
            const secret = handshake.ecdh ? await handshake.ecdh.secret(params.ecdh) : undefined;
            if (!secret) return failHandshake("Invalid relay ECDH key");
            const material = await C.pairingCodeMaterial(handshake.cred.code);
            const key = await C.pairingSessionKey(material, secret, {
              port: handshake.port,
              extensionNonce: handshake.nonce,
              relayNonce,
              extensionKey: handshake.ecdh.publicKey,
              relayKey: String(params.ecdh),
            });
            if (socket !== ws || ws.readyState !== WebSocket.OPEN) return;
            handshake.session = { key, relayNonce };
            sendJson(ws, { method: "auth.code", params: { proof: await C.sessionProof(key, "extension") } });
            return;
          }
        }

        if (socket !== ws || ws.readyState !== WebSocket.OPEN) return;
        if (!token) return failHandshake("Relay returned invalid token");
        const active = handshake;
        handshake = null;
        if (timer) { clearTimeout(timer); timer = null; }

        await rememberToken(active.address, token);
        if (active.cred.kind === "code") {
          await spendCode(active.cred.code);
        }
        if (socket !== ws || ws.readyState !== WebSocket.OPEN) return;

        const proof = await C.pairingProof(token, "extension", active.port, active.nonce, relayNonce);
        sendJson(ws, { method: "auth.response", params: { proof } });
        trustedSocket = ws;
        tokenRefusedFor = null;
        state.pairing = "token";
        return;
      }

      // Post-auth messages
      if (msg.type === "event" && msg.event === "relay.ready" && msg.params) {
        reconnectDelay = BACKOFF_MIN_MS;
        state.browserId = typeof msg.params.browserId === "string" ? msg.params.browserId : null;
        state.browserName = typeof msg.params.browserName === "string" ? msg.params.browserName : null;
        setStatus("connected", null);
        settleWaiters(attempt);
        return;
      }
      if (typeof msg.id !== "number" || !rpcHandler) return;
      const isCurrent = () => socket === ws && trustedSocket === ws && attempt === generation;
      try {
        const result = await rpcHandler(msg.method, msg.params || {}, isCurrent);
        if (isCurrent()) sendJson(ws, { id: msg.id, result });
      } catch (err) {
        if (!isCurrent()) return;
        const code = err && typeof err === "object" && err.code ? String(err.code) : "protocol";
        const message = err && typeof err === "object" && err.message ? String(err.message) : String(err);
        sendJson(ws, {
          id: msg.id,
          error: {
            code,
            message,
            name: err && err.name ? String(err.name) : null,
            stack: err && err.stack ? String(err.stack) : null,
            isSyntax: Boolean(err && err.isSyntax),
          },
        });
      }
    };

    ws.onclose = async (ev) => {
      if (timer) { clearTimeout(timer); timer = null; }
      const wasTrusted = trustedSocket === ws;
      if (trustedSocket === ws) trustedSocket = null;
      if (socket !== ws) return;
      socket = null;
      clearConnectionState();
      const code = ev && typeof ev.code === "number" ? ev.code : 1006;
      const reason = ev && typeof ev.reason === "string" && ev.reason ? ev.reason : null;

      let shouldReconnect = false;
      if (code === 4006) {
        if (cred && cred.kind === "code" && !wasTrusted) {
          await spendCode(cred.code).catch(() => {});
          setStatus("refused", reason || "Pairing code rejected: run `browse pair` for a new code");
        } else {
          tokenRefusedFor = target.address;
          setStatus("refused", reason || "Not paired: run `browse pair` and enter a pairing code");
        }
      } else if (!cred) {
        setStatus("unpaired", null);
      } else {
        setStatus("offline", reason);
        shouldReconnect = true;
      }
      settleWaiters(attempt);
      if (shouldReconnect) scheduleReconnect();
    };

    ws.onerror = () => {
      try { ws.close(); } catch {}
    };
  }

  function resetAndConnect() {
    reconnectDelay = BACKOFF_MIN_MS;
    pairingFileCache = undefined;
    void connect();
  }

  async function connectTo(addressInput, codeInput) {
    const parsed = parseLocalAddress(addressInput);
    if (!parsed) return { ok: false, error: "Relay address must be local (e.g. 127.0.0.1:19988)" };
    const trimmedCode = typeof codeInput === "string" ? codeInput.trim() : "";
    const code = trimmedCode ? C.normalizePairingCode(trimmedCode) : undefined;
    if (trimmedCode && !code) return { ok: false, error: "Pairing code must be 8 characters (e.g. ABCD-EFGH)" };

    const after = generation;
    const outcome = new Promise((resolve) => {
      const waiter = { after, resolve };
      waiters.add(waiter);
      setTimeout(() => {
        if (waiters.delete(waiter)) resolve({ ...state });
      }, HANDSHAKE_TIMEOUT_MS + 1_500);
    });

    if (code) {
      const stored = await browser.storage.local.get(SPENT_KEY);
      if (Array.isArray(stored[SPENT_KEY])) {
        await browser.storage.local.set({ [SPENT_KEY]: stored[SPENT_KEY].filter((v) => v !== code) });
      }
    }
    const update = { [ADDRESS_KEY]: parsed.address };
    if (code) {
      update[PAIRING_KEY] = code;
      update[CODE_PORT_KEY] = parsed.port;
    }
    tokenRefusedFor = null;
    await browser.storage.local.set(update);
    resetAndConnect();
    const settled = await outcome;
    return { ok: settled.status === "connected", state: settled };
  }

  async function unpair() {
    const target = await resolveTarget();
    const stored = await browser.storage.local.get(TOKENS_KEY);
    const tokens = stored[TOKENS_KEY] && typeof stored[TOKENS_KEY] === "object" ? { ...stored[TOKENS_KEY] } : {};
    delete tokens[target.address];
    await browser.storage.local.set({ [TOKENS_KEY]: tokens });
    clearingCode = true;
    await browser.storage.local.remove([PAIRING_KEY, CODE_PORT_KEY]);
    tokenRefusedFor = null;
    resetAndConnect();
    return { ok: true };
  }

  browser.storage.onChanged.addListener((changes, area) => {
    if (area !== "local") return;
    if (!(PAIRING_KEY in changes || ADDRESS_KEY in changes)) return;
    if (!(ADDRESS_KEY in changes) && clearingCode && changes[PAIRING_KEY] && changes[PAIRING_KEY].newValue === undefined) {
      clearingCode = false;
      return;
    }
    resetAndConnect();
  });

  function start(onRpc) {
    rpcHandler = onRpc;
    void connect();
  }

  globalThis.BfxRelay = {
    start,
    emit,
    updateBadge,
    getStatus: () => ({ ...state }),
    connectTo,
    reconnect: resetAndConnect,
    unpair,
  };
})();