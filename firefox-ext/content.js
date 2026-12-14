// Isolated-world content script RPC receiver for OpenCode Browse (Firefox MV2 WebExtension).
// Only accepts messages from this extension's own background page (sender.id === browser.runtime.id).
(() => {
  const GUARD = Symbol.for("__browse_ffext_content_v1");
  if (globalThis[GUARD]) return;
  globalThis[GUARD] = true;

  const input = globalThis.__browseFfextInput;
  const docToken =
    typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
      ? crypto.randomUUID()
      : "d" + Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 10);
  const tokenPrefix = docToken + ":";
  const handles = new Map();
  let nextHandleId = 1;

  function safeGetFrameId(el) {
    if (!el || !browser.runtime || typeof browser.runtime.getFrameId !== "function") return null;
    try {
      const id = browser.runtime.getFrameId(el);
      return typeof id === "number" && id >= 0 ? id : null;
    } catch {
      return null;
    }
  }

  function toJsonSafe(value) {
    if (value === undefined || value === null) return null;
    const t = typeof value;
    if (t === "boolean" || t === "string") return value;
    if (t === "number") return Number.isFinite(value) ? value : null;
    if (t === "bigint") return value.toString();
    if (t === "function" || t === "symbol") return null;
    try {
      const s = JSON.stringify(value);
      return s === undefined ? null : JSON.parse(s);
    } catch {
      return null;
    }
  }

  function isDomNode(value) {
    if (!value || typeof value !== "object") return false;
    try { if (value instanceof Node) return true; } catch {}
    return typeof value.nodeType === "number" && typeof value.nodeName === "string";
  }

  function encodeResult(value, returnsRef) {
    if (!returnsRef) return { kind: "json", value: toJsonSafe(value) };
    if (value === null || value === undefined) return { kind: "json", value: null };
    const t = typeof value;
    if (t !== "object" && t !== "function") return { kind: "json", value: toJsonSafe(value) };
    const token = tokenPrefix + "h" + nextHandleId++;
    handles.set(token, value);
    return { kind: isDomNode(value) ? "node" : "object", token };
  }

  function resolveArg(arg) {
    if (!arg || arg.kind === "undefined") return undefined;
    if (arg.kind === "json") return arg.value;
    if (arg.kind === "ref") {
      if (!handles.has(arg.token)) {
        const err = new Error("stale handle: " + arg.token);
        err.__bfxStale = true;
        throw err;
      }
      return handles.get(arg.token);
    }
    return undefined;
  }

  function formatJsError(err) {
    if (err && err.__bfxStale) return { code: "stale", message: err.message };
    const isObj = err && typeof err === "object";
    return {
      code: "js_error",
      name: isObj && typeof err.name === "string" ? err.name : null,
      message: isObj && typeof err.message === "string" ? err.message : String(err),
      stack: isObj && typeof err.stack === "string" ? err.stack : null,
      isSyntax: err instanceof SyntaxError,
    };
  }

  function handleViewport() {
    const vv = window.visualViewport;
    const de = document.documentElement;
    const body = document.body;
    const se = document.scrollingElement || de;
    return [
      vv ? vv.pageLeft : scrollX,
      vv ? vv.pageTop : scrollY,
      vv ? vv.width : innerWidth,
      vv ? vv.height : innerHeight,
      de ? de.clientWidth : innerWidth,
      de ? de.clientHeight : innerHeight,
      Math.max(se ? se.scrollWidth : 0, de ? de.scrollWidth : 0, body ? body.scrollWidth : 0),
      Math.max(se ? se.scrollHeight : 0, de ? de.scrollHeight : 0, body ? body.scrollHeight : 0),
      devicePixelRatio,
    ];
  }

  function handleIframeHit(x, y) {
    const el = document.elementFromPoint(x, y);
    if (el && (el.tagName === "IFRAME" || el.tagName === "FRAME")) {
      const r = el.getBoundingClientRect();
      const cs = typeof getComputedStyle === "function" ? getComputedStyle(el) : null;
      const borderLeft = cs ? (parseFloat(cs.borderLeftWidth) || 0) : (el.clientLeft || 0);
      const borderTop = cs ? (parseFloat(cs.borderTopWidth) || 0) : (el.clientTop || 0);
      const padLeft = cs ? (parseFloat(cs.paddingLeft) || 0) : 0;
      const padTop = cs ? (parseFloat(cs.paddingTop) || 0) : 0;
      return {
        isIframe: true,
        frameId: safeGetFrameId(el),
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
        left: r.left + borderLeft + padLeft,
        top: r.top + borderTop + padTop,
      };
    }
    return { isIframe: false };
  }

  function handleActiveIframe() {
    const el = document.activeElement;
    if (el && (el.tagName === "IFRAME" || el.tagName === "FRAME")) {
      return {
        isIframe: true,
        frameId: safeGetFrameId(el),
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
      };
    }
    return { isIframe: false };
  }

  function handleFindFrameElement(targetFrameId, frameUrl, frameName) {
    const frames = Array.from(document.querySelectorAll("iframe, frame"));
    let matched = null;
    if (typeof targetFrameId === "number" && targetFrameId >= 0) {
      for (const f of frames) {
        if (safeGetFrameId(f) === targetFrameId) {
          matched = f;
          break;
        }
      }
      if (!matched && typeof browser.runtime.getFrameId === "function") {
        const err = new Error("iframe element not found for frameId " + targetFrameId);
        err.__bfxStale = true;
        throw err;
      }
    }
    if (!matched && frameName) {
      const byName = frames.filter((f) => (f.name || f.getAttribute("name") || "") === frameName);
      if (byName.length === 1) matched = byName[0];
    }
    if (!matched && frameUrl) {
      const byUrl = frames.filter((f) => f.src === frameUrl || f.getAttribute("src") === frameUrl);
      if (byUrl.length === 1) matched = byUrl[0];
    }
    if (!matched && frames.length === 1) matched = frames[0];
    if (!matched) {
      const err = new Error("iframe element not found");
      err.__bfxStale = true;
      throw err;
    }
    return encodeResult(matched, true);
  }

  function handleIframeInfo(token) {
    if (!handles.has(token)) {
      const err = new Error("stale handle: " + token);
      err.__bfxStale = true;
      throw err;
    }
    const el = handles.get(token);
    if (!el || (el.tagName !== "IFRAME" && el.tagName !== "FRAME")) return { isIframe: false };
    return {
      isIframe: true,
      frameId: safeGetFrameId(el),
      src: el.src || el.getAttribute("src") || "",
      name: el.name || el.getAttribute("name") || "",
    };
  }

  async function dispatch(action, payload) {
    switch (action) {
      case "ping":
        return { ok: true, href: location.href, name: window.name || "", docToken };
      case "installHelpers": {
        if (typeof globalThis.__browseFfextCreateHelpers !== "function") {
          throw new Error("bundled helpers-bundle.js is not loaded in this frame");
        }
        const helpersObj = globalThis.__browseFfextCreateHelpers();
        return encodeResult(helpersObj, true);
      }
      case "evaluate": {
        let val = (0, eval)(payload.expression);
        if (payload.awaitPromise && val && typeof val.then === "function") val = await val;
        return encodeResult(val, Boolean(payload.returnsRef));
      }
      case "call": {
        let thisObj = globalThis;
        if (payload.receiverToken) {
          if (!handles.has(payload.receiverToken)) {
            const err = new Error("stale receiver: " + payload.receiverToken);
            err.__bfxStale = true;
            throw err;
          }
          thisObj = handles.get(payload.receiverToken);
        }
        const resolvedArgs = (payload.args || []).map(resolveArg);
        const fn = (0, eval)("(" + payload.functionDecl + ")");
        let val = fn.apply(thisObj, resolvedArgs);
        if (payload.awaitPromise && val && typeof val.then === "function") val = await val;
        return encodeResult(val, Boolean(payload.returnsRef));
      }
      case "release": {
        for (const t of payload.tokens || []) {
          if (typeof t === "string" && t.startsWith(tokenPrefix)) {
            handles.delete(t);
          }
        }
        return { ok: true };
      }
      case "viewport":
        return handleViewport();
      case "pointer":
        return input.handlePointer(payload);
      case "key":
        return input.handleKey(payload);
      case "insertText": {
        const target = document.activeElement || document.body || document.documentElement;
        if (target) input.insertIntoEditable(target, payload.text || "");
        return { ok: true };
      }
      case "drag":
        return input.handleDrag(payload);
      case "iframeHit":
        return handleIframeHit(payload.x, payload.y);
      case "activeIframe":
        return handleActiveIframe();
      case "findFrameElement":
        return handleFindFrameElement(payload.frameId, payload.url, payload.name);
      case "iframeInfo":
        return handleIframeInfo(payload.token);
      case "historyGo": {
        const before = history.length;
        history.go(payload.delta);
        return { ok: before > 1 };
      }
      default:
        throw new Error("unknown content action: " + action);
    }
  }

  browser.runtime.onMessage.addListener((msg, sender) => {
    if (!sender || sender.id !== browser.runtime.id) return;
    if (!msg || msg.__bfx !== true) return;
    return dispatch(msg.action, msg.payload || {})
      .then((result) => ({ ok: true, result }))
      .catch((err) => ({ ok: false, error: formatJsError(err) }));
  });
})();