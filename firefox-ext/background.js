// RPC dispatcher and popup/options message handler for OpenCode Browse (Firefox MV2 WebExtension).
(() => {
  const net = globalThis.BfxNetwork;
  const relay = globalThis.BfxRelay;
  const CONTENT_SCRIPTS = ["helpers-bundle.js", "content-input.js", "content.js"];

  function isClosedTabError(err) {
    const m = String(err && err.message ? err.message : err).toLowerCase();
    return m.includes("invalid tab id") || m.includes("no tab with id");
  }

  async function ensureContentAndSend(tabId, frameId, action, payload) {
    const msg = { __bfx: true, action, payload };
    try {
      return await browser.tabs.sendMessage(tabId, msg, { frameId });
    } catch (err) {
      const m = String(err && err.message ? err.message : err);
      if (isClosedTabError(err)) {
        throw { code: "closed", message: m };
      }
      if (
        m.includes("Could not establish connection") ||
        m.includes("Receiving end does not exist") ||
        m.includes("No matching message handler")
      ) {
        try {
          for (const file of CONTENT_SCRIPTS) {
            await browser.tabs.executeScript(tabId, {
              file,
              frameId,
              runAt: "document_start",
              matchAboutBlank: true,
            });
          }
        } catch (injErr) {
          if (isClosedTabError(injErr)) {
            throw { code: "closed", message: String(injErr && injErr.message ? injErr.message : injErr) };
          }
          throw {
            code: "stale",
            message: "content script unavailable in frame: " + String(injErr && injErr.message ? injErr.message : injErr),
          };
        }
        return await browser.tabs.sendMessage(tabId, msg, { frameId });
      }
      throw { code: "stale", message: m };
    }
  }

  async function isTabActiveInWindow(tabId, windowId) {
    try {
      const activeTabs = await browser.tabs.query({ windowId, active: true });
      return Array.isArray(activeTabs) && activeTabs.length > 0 && activeTabs[0].id === tabId;
    } catch {
      return false;
    }
  }

  async function captureTabScreenshot(tab, opts) {
    let captureTabErr = null;
    if (typeof browser.tabs.captureTab === "function") {
      try {
        return await browser.tabs.captureTab(tab.id, opts);
      } catch (err) {
        if (isClosedTabError(err)) {
          throw { code: "closed", message: String(err && err.message ? err.message : err) };
        }
        captureTabErr = err;
      }
    }
    if (await isTabActiveInWindow(tab.id, tab.windowId)) {
      const dataUrl = await browser.tabs.captureVisibleTab(tab.windowId, opts);
      if (await isTabActiveInWindow(tab.id, tab.windowId)) {
        return dataUrl;
      }
      throw {
        code: "unsupported",
        message: "background tab screenshot (active tab changed during captureVisibleTab fallback)",
      };
    }
    const detail = captureTabErr ? ": " + String(captureTabErr.message || captureTabErr) : "";
    throw {
      code: "unsupported",
      message: "background tab screenshot (browser.tabs.captureTab unavailable and tab is not active" + detail + ")",
    };
  }

  async function traverseStep(tabId, direction) {
    const fn = direction < 0 ? browser.tabs.goBack : browser.tabs.goForward;
    if (typeof fn !== "function") return null;
    const before = (await browser.tabs.get(tabId)).url || "";
    let navigated = false;
    let resolveNav;
    const navSeen = new Promise((resolve) => { resolveNav = resolve; });
    const onNav = (d) => {
      if (d && d.tabId === tabId && d.frameId === 0) {
        navigated = true;
        resolveNav(true);
      }
    };
    const sources = [
      browser.webNavigation && browser.webNavigation.onBeforeNavigate,
      browser.webNavigation && browser.webNavigation.onCommitted,
      browser.webNavigation && browser.webNavigation.onHistoryStateUpdated,
      browser.webNavigation && browser.webNavigation.onReferenceFragmentUpdated,
    ].filter(Boolean);
    for (const s of sources) s.addListener(onNav);
    try {
      await fn.call(browser.tabs, tabId);
      if (!navigated) {
        await Promise.race([navSeen, new Promise((r) => setTimeout(r, 150))]);
      }
      if (!navigated) {
        const after = (await browser.tabs.get(tabId)).url || "";
        navigated = after !== before;
      }
      return { ok: navigated, before };
    } catch {
      return { ok: false, before };
    } finally {
      for (const s of sources) s.removeListener(onNav);
    }
  }

  async function handleRpc(method, params, isCurrent) {
    switch (method) {
      case "tabs.list": {
        const tabs = await browser.tabs.query({});
        return tabs.map((t) => ({
          id: t.id,
          windowId: t.windowId,
          url: t.url || "",
          title: t.title || "",
          active: Boolean(t.active),
          openerTabId: typeof t.openerTabId === "number" ? t.openerTabId : null,
        }));
      }

      case "tabs.create": {
        const url = params.url && params.url !== "about:blank" ? params.url : undefined;
        const active = Boolean(params.active);
        if (params.newWindow) {
          const winOpts = { focused: active };
          if (url) winOpts.url = url;
          const win = await browser.windows.create(winOpts);
          const tab = win.tabs && win.tabs[0];
          if (!tab) throw { code: "protocol", message: "windows.create returned no tab" };
          return { tabId: tab.id, windowId: win.id };
        }
        let windowId;
        if (typeof params.besideTabId === "number") {
          let refTab;
          try {
            refTab = await browser.tabs.get(params.besideTabId);
          } catch (err) {
            throw { code: "stale", message: "reference tab gone: " + String(err && err.message ? err.message : err) };
          }
          windowId = refTab.windowId;
        }
        const createOpts = { active };
        if (url) createOpts.url = url;
        if (typeof windowId === "number") createOpts.windowId = windowId;
        const tab = await browser.tabs.create(createOpts);
        if (active) {
          try { await browser.windows.update(tab.windowId, { focused: true }); } catch {}
          try { await browser.tabs.update(tab.id, { active: true }); } catch {}
        }
        return { tabId: tab.id, windowId: tab.windowId, active: tab.active };
      }

      case "tabs.close": {
        const tabs = await browser.tabs.query({});
        if (tabs.length <= 1) {
          await browser.tabs.update(params.tabId, { url: "about:blank" });
          return { ok: true, navigatedBlank: true };
        }
        await browser.tabs.remove(params.tabId);
        return { ok: true };
      }

      case "tabs.windows": {
        const tabs = await browser.tabs.query({});
        const filter = Array.isArray(params.tabIds) && params.tabIds.length > 0 ? new Set(params.tabIds) : null;
        const out = {};
        for (const t of tabs) {
          if (!filter || filter.has(t.id)) out[String(t.id)] = String(t.windowId);
        }
        return out;
      }

      case "tabs.attach": {
        const tab = await browser.tabs.get(params.tabId);
        if (isCurrent && !isCurrent()) {
          throw { code: "disconnected", message: "connection closed during attach" };
        }
        net.trackedTabs.add(tab.id);
        relay.updateBadge();
        return { tabId: tab.id, windowId: tab.windowId, url: tab.url || "about:blank" };
      }

      case "tabs.detach": {
        net.trackedTabs.delete(params.tabId);
        net.networkCaptureTabs.delete(params.tabId);
        relay.updateBadge();
        return { ok: true };
      }

      case "tabs.captureNetwork": {
        if (isCurrent && !isCurrent()) {
          throw { code: "disconnected", message: "connection closed during captureNetwork" };
        }
        if (params.enabled) net.networkCaptureTabs.add(params.tabId);
        else net.networkCaptureTabs.delete(params.tabId);
        return { ok: true };
      }

      case "tabs.frames": {
        const tab = await browser.tabs.get(params.tabId);
        let frames = null;
        try {
          frames = await browser.webNavigation.getAllFrames({ tabId: params.tabId });
        } catch {
          frames = null;
        }
        const list =
          Array.isArray(frames) && frames.length > 0
            ? frames.map((f) => ({ frameId: f.frameId, parentFrameId: f.parentFrameId, url: f.url || "", name: "" }))
            : [{ frameId: 0, parentFrameId: -1, url: tab.url || "about:blank", name: "" }];
        await Promise.all(
          list.map(async (f) => {
            try {
              const ping = await browser.tabs.sendMessage(
                params.tabId,
                { __bfx: true, action: "ping", payload: {} },
                { frameId: f.frameId },
              );
              if (ping && ping.ok && ping.result && typeof ping.result.name === "string") {
                f.name = ping.result.name;
              }
            } catch {}
          }),
        );
        return list;
      }

      case "tabs.navigate": {
        await browser.tabs.update(params.tabId, { url: params.url });
        return { ok: true };
      }

      case "tabs.reload": {
        await browser.tabs.reload(params.tabId, { bypassCache: Boolean(params.bypassCache) });
        return { ok: true };
      }

      case "tabs.traverseHistory": {
        const delta = Number(params.delta || 0);
        if (delta === 0) return { ok: true };
        if (delta === -1 || delta === 1) {
          const step = await traverseStep(params.tabId, delta);
          if (step !== null) return step;
        }
        const res = await ensureContentAndSend(params.tabId, 0, "historyGo", { delta });
        return { ok: Boolean(res && res.ok && res.result && res.result.ok) };
      }

      case "tabs.screenshot": {
        const tab = await browser.tabs.get(params.tabId);
        const format = params.format === "jpeg" ? "jpeg" : "png";
        const opts = { format };
        if (format === "jpeg" && typeof params.quality === "number") {
          opts.quality = Math.max(0, Math.min(100, Math.round(params.quality)));
        }
        if (params.rect && typeof params.rect === "object") {
          const { x, y, width, height } = params.rect;
          if ([x, y, width, height].every((v) => typeof v === "number" && Number.isFinite(v)) && width > 0 && height > 0) {
            opts.rect = { x, y, width, height };
          }
        }
        if (typeof params.scale === "number" && Number.isFinite(params.scale) && params.scale > 0) {
          opts.scale = params.scale;
        }
        const dataUrl = await captureTabScreenshot(tab, opts);
        const comma = dataUrl.indexOf(",");
        return { base64: comma >= 0 ? dataUrl.slice(comma + 1) : dataUrl, format };
      }

      case "frame.rpc": {
        const res = await ensureContentAndSend(params.tabId, params.frameId, params.action, params.payload);
        if (!res) throw { code: "stale", message: "empty response from content script" };
        if (!res.ok) throw res.error || { code: "protocol", message: "content script error" };
        return res.result;
      }

      case "frame.evalMain": {
        if (!browser.scripting || typeof browser.scripting.executeScript !== "function") {
          throw { code: "unsupported", message: "MAIN world execution (browser.scripting unavailable)" };
        }
        const results = await browser.scripting.executeScript({
          target: { tabId: params.tabId, frameIds: [params.frameId] },
          world: "MAIN",
          func: async (isCall, code, args, awaitPromise) => {
            try {
              let val;
              if (isCall) {
                const fn = (0, eval)("(" + code + ")");
                val = fn.apply(globalThis, args || []);
              } else {
                val = (0, eval)(code);
              }
              if (awaitPromise && val && typeof val.then === "function") val = await val;
              if (val === undefined) return { ok: true, value: null };
              const s = JSON.stringify(val);
              return { ok: true, value: s === undefined ? null : JSON.parse(s) };
            } catch (err) {
              const isObj = err && typeof err === "object";
              return {
                ok: false,
                error: {
                  code: "js_error",
                  name: isObj && typeof err.name === "string" ? err.name : null,
                  message: isObj && typeof err.message === "string" ? err.message : String(err),
                  stack: isObj && typeof err.stack === "string" ? err.stack : null,
                  isSyntax: err instanceof SyntaxError,
                },
              };
            }
          },
          args: [Boolean(params.isCall), String(params.code || ""), params.args || [], Boolean(params.awaitPromise)],
        });
        const first = Array.isArray(results) && results[0] ? results[0].result : null;
        if (!first) throw { code: "stale", message: "MAIN world script returned no result" };
        if (!first.ok) throw first.error || { code: "js_error", message: "MAIN world error" };
        return { kind: "json", value: first.value };
      }

      default:
        throw { code: "unsupported", message: "unknown method: " + method };
    }
  }

  async function listTrackedTabs() {
    const tabs = [];
    for (const tabId of net.trackedTabs) {
      try {
        const t = await browser.tabs.get(tabId);
        tabs.push({ id: t.id, title: t.title || "(untitled)", url: t.url || "", active: Boolean(t.active) });
      } catch {
        net.trackedTabs.delete(tabId);
      }
    }
    return tabs;
  }

  const extOrigin = typeof browser.runtime.getURL === "function" ? browser.runtime.getURL("") : "";

  browser.runtime.onMessage.addListener((msg, sender) => {
    // Only accept UI messages from this extension's own moz-extension:// UI pages (popup.html / options.html),
    // never from content scripts injected into web pages.
    if (
      !sender ||
      sender.id !== browser.runtime.id ||
      !extOrigin ||
      typeof sender.url !== "string" ||
      !sender.url.startsWith(extOrigin)
    ) {
      return;
    }
    if (!msg || typeof msg !== "object" || typeof msg.bfxUi !== "string") return;
    switch (msg.bfxUi) {
      case "getStatus":
        return listTrackedTabs().then((tabs) => ({
          ...relay.getStatus(),
          version: browser.runtime.getManifest().version,
          tabs,
        }));
      case "connect":
        return relay.connectTo(msg.address, msg.code);
      case "reconnect":
        relay.reconnect();
        return Promise.resolve({ ok: true });
      case "unpair":
        return relay.unpair();
      case "focusTab":
        return browser.tabs
          .update(msg.tabId, { active: true })
          .then((tab) => (tab && typeof tab.windowId === "number" ? browser.windows.update(tab.windowId, { focused: true }) : undefined))
          .then(() => ({ ok: true }))
          .catch(() => ({ ok: false }));
      default:
        return undefined;
    }
  });

  globalThis.BfxBackground = { handleRpc, captureTabScreenshot };

  net.attachListeners(relay.emit);
  relay.start(handleRpc);
})();