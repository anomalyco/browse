// Isolated-world content script RPC receiver for OpenCode Browse (Firefox MV2 WebExtension).
// Only accepts messages from this extension's own background page (sender.id === browser.runtime.id).
(() => {
  const GUARD = Symbol.for("__browse_ffext_content_v1");
  if (globalThis[GUARD]) return;
  globalThis[GUARD] = true;

  const input = globalThis.__browseFfextInput;
  const handles = new Map();
  let nextHandleId = 1;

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
    const token = "h" + nextHandleId++;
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
      return {
        isIframe: true,
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
        left: r.left,
        top: r.top,
      };
    }
    return { isIframe: false };
  }

  function handleActiveIframe() {
    const el = document.activeElement;
    if (el && (el.tagName === "IFRAME" || el.tagName === "FRAME")) {
      return {
        isIframe: true,
        src: el.src || el.getAttribute("src") || "",
        name: el.name || el.getAttribute("name") || "",
      };
    }
    return { isIframe: false };
  }

  function handleFindFrameElement(frameUrl, frameName) {
    const frames = document.querySelectorAll("iframe, frame");
    let matched = null;
    for (const f of frames) {
      if (frameName && f.name === frameName) { matched = f; break; }
      if (frameUrl && (f.src === frameUrl || f.getAttribute("src") === frameUrl)) { matched = f; break; }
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
      src: el.src || el.getAttribute("src") || "",
      name: el.name || el.getAttribute("name") || "",
    };
  }

  async function dispatch(action, payload) {
    switch (action) {
      case "ping":
        return { ok: true, href: location.href, name: window.name || "" };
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
        for (const t of payload.tokens || []) handles.delete(t);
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
        return handleFindFrameElement(payload.url, payload.name);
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