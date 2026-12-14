(() => {
  const dot = document.getElementById("dot");
  const statusLabel = document.getElementById("status-label");
  const statusSub = document.getElementById("status-sub");
  const statusError = document.getElementById("status-error");
  const versionEl = document.getElementById("version");
  const addressInput = document.getElementById("address");
  const codeInput = document.getElementById("code");
  const connectBtn = document.getElementById("connect-btn");
  const reconnectBtn = document.getElementById("reconnect-btn");
  const unpairBtn = document.getElementById("unpair-btn");
  const tabsList = document.getElementById("tabs");
  const tabsEmpty = document.getElementById("tabs-empty");
  const tabCount = document.getElementById("tab-count");
  const form = document.getElementById("pair-form");

  let initialized = false;

  const LABELS = {
    connected: "Connected",
    connecting: "Connecting…",
    unpaired: "Not paired",
    refused: "Pairing required",
    offline: "Relay offline",
  };

  function render(data) {
    if (!data) return;
    versionEl.textContent = data.version ? `v${data.version}` : "";
    dot.className = `dot ${data.status || "offline"}`;
    statusLabel.textContent = LABELS[data.status] || data.status || "Offline";

    const parts = [];
    if (data.browserName) parts.push(data.browserName);
    if (data.browserId) parts.push(`id: ${data.browserId}`);
    if (data.address) parts.push(data.address);
    statusSub.textContent = parts.join(" · ");

    if (data.lastError) {
      statusError.textContent = data.lastError;
      statusError.hidden = false;
    } else {
      statusError.hidden = true;
    }

    if (!initialized && data.address) {
      addressInput.value = data.address;
      initialized = true;
    }
    unpairBtn.hidden = data.pairing !== "token" && data.status !== "connected";

    const tabs = Array.isArray(data.tabs) ? data.tabs : [];
    tabCount.textContent = String(tabs.length);
    tabsEmpty.hidden = tabs.length > 0;
    tabsList.textContent = "";
    for (const tab of tabs) {
      const li = document.createElement("li");
      const title = document.createElement("div");
      title.className = "title";
      title.textContent = tab.title || "(untitled)";
      const url = document.createElement("div");
      url.className = "url";
      url.textContent = tab.url || "";
      li.append(title, url);
      li.addEventListener("click", () => {
        browser.runtime.sendMessage({ bfxUi: "focusTab", tabId: tab.id }).catch(() => {});
      });
      tabsList.appendChild(li);
    }
  }

  async function refresh() {
    try {
      const data = await browser.runtime.sendMessage({ bfxUi: "getStatus" });
      render(data);
    } catch {}
  }

  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    connectBtn.disabled = true;
    statusError.hidden = true;
    try {
      const res = await browser.runtime.sendMessage({
        bfxUi: "connect",
        address: addressInput.value,
        code: codeInput.value,
      });
      if (res && res.ok) {
        codeInput.value = "";
      } else if (res && res.error) {
        statusError.textContent = res.error;
        statusError.hidden = false;
      }
      await refresh();
    } finally {
      connectBtn.disabled = false;
    }
  });

  reconnectBtn.addEventListener("click", async () => {
    await browser.runtime.sendMessage({ bfxUi: "reconnect" }).catch(() => {});
    setTimeout(refresh, 250);
  });

  unpairBtn.addEventListener("click", async () => {
    await browser.runtime.sendMessage({ bfxUi: "unpair" }).catch(() => {});
    setTimeout(refresh, 250);
  });

  void refresh();
  setInterval(refresh, 1500);
})();