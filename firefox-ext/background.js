// RPC dispatcher and popup/options message handler for OpenCode Browse (Firefox MV2 WebExtension).
(() => {
  const net = globalThis.BfxNetwork;
  const relay = globalThis.BfxRelay;
  const CONTENT_SCRIPTS = ["helpers-bundle.js", "content-input.js", "content.js"];

  async function ensureContentAndSend(tabId, frameId, action, payload) {
    const msg = { __bfx: true, action, payload };
    try {
      return await browser.tabs.sendMessage(tabId, msg, { frameId });
    } catch (err) {
      const m = String(err && err.message ? err.message : err);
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

  async function captureTabScreenshot(tab, opts) {
    if (typeof browser.tabs.captureTab === "function") {
      try {
        return await browser.tabs.captureTab(tab.id, opts);
      } catch (err) {
        if (!tab.active) throw err;
      }
    }
    if (tab.active) {
      return await browser.tabs.captureVisibleTab(tab.windowId, opts);
    }
    throw {
      code: "unsupported",
      message: "background tab screenshot (browser.tabs.captureTab unavailable and tab is not active)",
    };
  }

  async function handleRpc(method, params) {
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
          const win = await browser.windows.create(url ? { url } : {});
          const tab = win.tabs && win.tabs[0];
          if (!tab) throw { code: "protocol", message: "windows.create returned no tab" };
          return { tabId: tab.id, windowId: win.id };
        }
        let windowId;
        if (typeof params.besideTabId === "number") {
          const refTab = await browser.tabs.get(params.besideTabId);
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
        if (!Array.isArray(frames) || frames.length === 0) {
          return [{ frameId: 0, parentFrameId: -1, url: tab.url || "about:blank" }];
        }
        return frames.map((f) => ({ frameId: f.frameId, parentFrameId: f.parentFrameId, url: f.url || "" }));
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
        const before = (await browser.tabs.get(params.tabId)).url || "";
        if (delta === -1 && typeof browser.tabs.goBack === "function") {
          try { await browser.tabs.goBack(params.tabId); return { ok: true, before }; } catch { return { ok: false, before }; }
        }
        if (delta === 1 && typeof browser.tabs.goForward === "function") {
          try { await browser.tabs.goForward(params.tabId); return { ok: true, before }; } catch { return { ok: false, before }; }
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

  browser.runtime.onMessage.addListener((msg, sender) => {
    if (!sender || sender.id !== browser.runtime.id) return;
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
        return browser.tabs.update(msg.tabId, { active: true }).then(() => ({ ok: true })).catch(() => ({ ok: false }));
      default:
        return undefined;
    }
  });

  net.attachListeners(relay.emit);
  relay.start(handleRpc);
})();