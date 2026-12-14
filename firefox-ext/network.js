// Tab, navigation, and observe-only webRequest listeners (no webRequestBlocking) gated on tracked tabs.
(() => {
  const trackedTabs = new Set();
  const networkCaptureTabs = new Set();
  const requestHops = new Map();
  const MAX_HOPS = 2000;

  function normalizeHeaders(list) {
    if (!Array.isArray(list)) return [];
    return list.map((h) => [String(h.name || ""), String(h.value || "")]);
  }

  function decodeBody(rb) {
    if (!rb) return null;
    if (rb.formData) {
      try { return JSON.stringify(rb.formData); } catch { return null; }
    }
    if (Array.isArray(rb.raw) && rb.raw.length > 0 && rb.raw[0].bytes) {
      try {
        return new TextDecoder("utf-8", { fatal: false }).decode(new Uint8Array(rb.raw[0].bytes));
      } catch {
        return null;
      }
    }
    return null;
  }

  function currentHopId(rawId) {
    const state = requestHops.get(rawId);
    return state ? `${rawId}:r${state.hop}` : rawId;
  }

  function clearAll() {
    trackedTabs.clear();
    networkCaptureTabs.clear();
    requestHops.clear();
  }

  function attachListeners(emit) {
    browser.tabs.onCreated.addListener((tab) => {
      // Only forward popups opened by an already-tracked agent tab; never forward unrelated user tabs.
      if (typeof tab.openerTabId !== "number" || !trackedTabs.has(tab.openerTabId)) return;
      emit("tab.created", {
        tabId: tab.id,
        openerTabId: tab.openerTabId,
        windowId: tab.windowId,
        url: tab.url || tab.pendingUrl || "about:blank",
      });
    });

    browser.tabs.onRemoved.addListener((tabId) => {
      const wasTracked = trackedTabs.delete(tabId);
      networkCaptureTabs.delete(tabId);
      if (!wasTracked) return;
      if (globalThis.BfxRelay && typeof globalThis.BfxRelay.updateBadge === "function") {
        globalThis.BfxRelay.updateBadge();
      }
      emit("tab.removed", { tabId });
    });

    browser.webNavigation.onBeforeNavigate.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.started", { tabId: d.tabId, frameId: d.frameId, parentFrameId: d.parentFrameId, url: d.url || "" });
    });

    browser.webNavigation.onCommitted.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.committed", { tabId: d.tabId, frameId: d.frameId, parentFrameId: d.parentFrameId, url: d.url || "" });
    });

    browser.webNavigation.onDOMContentLoaded.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.domContentLoaded", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" });
    });

    browser.webNavigation.onCompleted.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.completed", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" });
    });

    browser.webNavigation.onReferenceFragmentUpdated.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.urlChanged", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" });
    });

    browser.webNavigation.onHistoryStateUpdated.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.urlChanged", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" });
    });

    browser.webNavigation.onErrorOccurred.addListener((d) => {
      if (!trackedTabs.has(d.tabId)) return;
      emit("nav.aborted", { tabId: d.tabId, frameId: d.frameId, url: d.url || "", error: d.error || "navigation error" });
    });

    const reqFilter = { urls: ["<all_urls>"] };

    browser.webRequest.onBeforeRequest.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      const rawId = String(d.requestId);
      const prev = requestHops.get(rawId);
      const reqId = prev ? `${rawId}:r${prev.hop}` : rawId;
      const redirectOf = prev ? prev.previousUrl : null;
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.request", {
          tabId: d.tabId,
          frameId: d.frameId,
          requestId: reqId,
          redirectOf,
          url: d.url,
          method: d.method || "GET",
          resourceType: d.type || "other",
          postData: decodeBody(d.requestBody),
        });
      } else {
        emit("net.started", {
          tabId: d.tabId,
          requestId: reqId,
          resourceType: d.type || "other",
        });
      }
    }, reqFilter, ["requestBody"]);

    browser.webRequest.onSendHeaders.addListener((d) => {
      if (d.tabId < 0 || !networkCaptureTabs.has(d.tabId)) return;
      emit("net.sendHeaders", {
        tabId: d.tabId,
        requestId: currentHopId(String(d.requestId)),
        headers: normalizeHeaders(d.requestHeaders),
      });
    }, reqFilter, ["requestHeaders"]);

    browser.webRequest.onBeforeRedirect.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      const rawId = String(d.requestId);
      const prev = requestHops.get(rawId);
      const reqId = prev ? `${rawId}:r${prev.hop}` : rawId;
      if (networkCaptureTabs.has(d.tabId)) {
        const headers = normalizeHeaders(d.responseHeaders);
        emit("net.response", {
          tabId: d.tabId,
          requestId: reqId,
          status: d.statusCode || 0,
          statusText: d.statusLine || "",
          headers,
        });
        emit("net.finished", {
          tabId: d.tabId,
          requestId: reqId,
          status: d.statusCode || 0,
          headers,
        });
      } else {
        emit("net.done", { tabId: d.tabId, requestId: reqId });
      }
      if (requestHops.size >= MAX_HOPS) {
        const oldest = requestHops.keys().next().value;
        if (oldest !== undefined) requestHops.delete(oldest);
      }
      requestHops.set(rawId, { hop: (prev ? prev.hop : 0) + 1, previousUrl: d.url || "" });
    }, reqFilter, ["responseHeaders"]);

    browser.webRequest.onResponseStarted.addListener((d) => {
      if (d.tabId < 0 || !networkCaptureTabs.has(d.tabId)) return;
      emit("net.response", {
        tabId: d.tabId,
        requestId: currentHopId(String(d.requestId)),
        status: d.statusCode || 0,
        statusText: d.statusLine || "",
        headers: normalizeHeaders(d.responseHeaders),
      });
    }, reqFilter, ["responseHeaders"]);

    browser.webRequest.onCompleted.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      const rawId = String(d.requestId);
      const reqId = currentHopId(rawId);
      requestHops.delete(rawId);
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.finished", {
          tabId: d.tabId,
          requestId: reqId,
          status: d.statusCode || 0,
          headers: normalizeHeaders(d.responseHeaders),
        });
      } else {
        emit("net.done", { tabId: d.tabId, requestId: reqId });
      }
    }, reqFilter, ["responseHeaders"]);

    browser.webRequest.onErrorOccurred.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      const rawId = String(d.requestId);
      const reqId = currentHopId(rawId);
      requestHops.delete(rawId);
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.failed", {
          tabId: d.tabId,
          requestId: reqId,
          error: d.error || "request failed",
        });
      } else {
        emit("net.done", { tabId: d.tabId, requestId: reqId });
      }
    }, reqFilter);
  }

  globalThis.BfxNetwork = { trackedTabs, networkCaptureTabs, clearAll, attachListeners };
})();