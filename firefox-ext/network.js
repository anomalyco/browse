// Tab, navigation, and observe-only webRequest listeners (no webRequestBlocking) gated on tracked tabs.
(() => {
  const trackedTabs = new Set();
  const networkCaptureTabs = new Set();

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

  function attachListeners(emit) {
    browser.tabs.onCreated.addListener((tab) => {
      emit("tab.created", {
        tabId: tab.id,
        openerTabId: typeof tab.openerTabId === "number" ? tab.openerTabId : null,
        windowId: tab.windowId,
        url: tab.url || tab.pendingUrl || "about:blank",
      });
    });

    browser.tabs.onRemoved.addListener((tabId) => {
      trackedTabs.delete(tabId);
      networkCaptureTabs.delete(tabId);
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
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.request", {
          tabId: d.tabId,
          frameId: d.frameId,
          requestId: String(d.requestId),
          url: d.url,
          method: d.method || "GET",
          resourceType: d.type || "other",
          postData: decodeBody(d.requestBody),
        });
      } else {
        emit("net.started", {
          tabId: d.tabId,
          requestId: String(d.requestId),
          resourceType: d.type || "other",
        });
      }
    }, reqFilter, ["requestBody"]);

    browser.webRequest.onSendHeaders.addListener((d) => {
      if (d.tabId < 0 || !networkCaptureTabs.has(d.tabId)) return;
      emit("net.sendHeaders", {
        tabId: d.tabId,
        requestId: String(d.requestId),
        headers: normalizeHeaders(d.requestHeaders),
      });
    }, reqFilter, ["requestHeaders"]);

    browser.webRequest.onResponseStarted.addListener((d) => {
      if (d.tabId < 0 || !networkCaptureTabs.has(d.tabId)) return;
      emit("net.response", {
        tabId: d.tabId,
        requestId: String(d.requestId),
        status: d.statusCode || 0,
        statusText: d.statusLine || "",
        headers: normalizeHeaders(d.responseHeaders),
      });
    }, reqFilter, ["responseHeaders"]);

    browser.webRequest.onCompleted.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.finished", {
          tabId: d.tabId,
          requestId: String(d.requestId),
          status: d.statusCode || 0,
          headers: normalizeHeaders(d.responseHeaders),
        });
      } else {
        emit("net.done", { tabId: d.tabId, requestId: String(d.requestId) });
      }
    }, reqFilter, ["responseHeaders"]);

    browser.webRequest.onErrorOccurred.addListener((d) => {
      if (d.tabId < 0 || !trackedTabs.has(d.tabId)) return;
      if (networkCaptureTabs.has(d.tabId)) {
        emit("net.failed", {
          tabId: d.tabId,
          requestId: String(d.requestId),
          error: d.error || "request failed",
        });
      } else {
        emit("net.done", { tabId: d.tabId, requestId: String(d.requestId) });
      }
    }, reqFilter);
  }

  globalThis.BfxNetwork = { trackedTabs, networkCaptureTabs, attachListeners };
})();