/*browse-handoff:install*/(id, message, deadline) => {
  const g = globalThis;
  const all = g.__browseHandoffs || (g.__browseHandoffs = {});
  const results = g.__browseHandoffResults || (g.__browseHandoffResults = {});
  if (results[id]) return true;
  const existing = all[id];
  if (existing && existing.host.isConnected && document.documentElement) { existing.ensure(); return true; }
  if (existing) existing.remove(null);
  if (Date.now() >= deadline || !document.documentElement) return false;
  const imp = (el, props) => { for (const key of Object.keys(props)) el.style.setProperty(key, props[key], 'important'); };
  const hostCss = ':host { all: initial !important; display: block !important; position: fixed !important;'
    + ' right: 16px !important; bottom: 16px !important; left: auto !important; top: auto !important;'
    + ' width: 340px !important; max-width: calc(100vw - 32px) !important; margin: 0 !important;'
    + ' padding: 0 !important; border: 0 !important; z-index: 2147483647 !important; opacity: 1 !important;'
    + ' transform: none !important; filter: none !important; visibility: visible !important;'
    + ' pointer-events: auto !important; clip-path: none !important; mask: none !important;'
    + ' contain: none !important; isolation: isolate !important; zoom: 1 !important; }';
  const host = document.createElement('div');
  const root = host.attachShadow({ mode: 'closed' });
  let sheet = null;
  if (typeof CSSStyleSheet === 'function' && 'adoptedStyleSheets' in root) {
    try {
      const candidate = new CSSStyleSheet();
      candidate.replaceSync(hostCss);
      root.adoptedStyleSheets = [candidate];
      sheet = candidate;
    } catch (e) {}
  }
  if (!sheet) {
    const style = document.createElement('style');
    style.textContent = hostCss;
    root.append(style);
  }
  const card = document.createElement('div');
  imp(card, {
    display: 'block', 'box-sizing': 'border-box', padding: '14px 16px', background: '#ffffff', color: '#111827',
    border: '1px solid #2563eb', 'border-radius': '10px', 'box-shadow': '0 8px 28px rgba(0,0,0,.28)',
    font: '14px/1.4 system-ui, -apple-system, Segoe UI, sans-serif', 'text-align': 'left',
  });
  const title = document.createElement('div');
  title.textContent = 'browse is waiting for you';
  imp(title, { 'font-weight': '600', color: '#2563eb', 'margin-bottom': '6px' });
  const text = document.createElement('div');
  text.textContent = message;
  imp(text, { 'white-space': 'pre-wrap', 'margin-bottom': '12px', 'word-break': 'break-word' });
  const row = document.createElement('div');
  imp(row, { display: 'flex', gap: '8px', 'justify-content': 'flex-end' });
  const button = (label, primary) => {
    const b = document.createElement('button');
    b.type = 'button';
    b.textContent = label;
    imp(b, {
      font: 'inherit', cursor: 'pointer', padding: '6px 14px', 'border-radius': '6px',
      border: primary ? '1px solid #2563eb' : '1px solid #d1d5db',
      background: primary ? '#2563eb' : '#ffffff', color: primary ? '#ffffff' : '#111827',
    });
    return b;
  };
  const cancel = button('Cancel', false);
  const proceed = button('Continue', true);
  row.append(cancel, proceed);
  card.append(title, text, row);
  root.append(card);
  const s = { id, host, armedAt: performance.now(), waiters: [] };
  const observer = new MutationObserver(() => s.ensure(true));
  const watch = () => observer.observe(host, { attributes: true });
  s.restyle = () => {
    observer.disconnect();
    for (const name of host.getAttributeNames()) host.removeAttribute(name);
    observer.takeRecords();
    watch();
  };
  s.ensure = (rearm) => {
    s.restyle();
    const el = document.documentElement;
    if (el && (host.parentNode !== el || host.nextSibling !== null)) { el.appendChild(host); rearm = true; }
    if (sheet && host.ownerDocument === document && !root.adoptedStyleSheets.includes(sheet)) {
      root.adoptedStyleSheets = [sheet];
      rearm = true;
    }
    if (rearm) s.armedAt = performance.now();
  };
  s.remove = (result) => {
    observer.disconnect();
    removeEventListener('pagehide', onHide, true);
    clearTimeout(fallback);
    clearTimeout(timer);
    host.remove();
    if (all[id] === s) delete all[id];
    for (const w of s.waiters.splice(0)) w(result);
  };
  const shown = (node) => {
    const cs = getComputedStyle(node);
    return cs.opacity === '1' && cs.transform === 'none' && cs.filter === 'none';
  };
  const covered = () => {
    const r = host.getBoundingClientRect();
    for (const selector of [':popover-open', ':modal', ':fullscreen']) {
      let list;
      try { list = document.querySelectorAll(selector); } catch (e) { continue; }
      for (const other of list) {
        if (other === host) continue;
        const b = other.getBoundingClientRect();
        if (b.right > r.left && b.left < r.right && b.bottom > r.top && b.top < r.bottom) return true;
      }
    }
    return false;
  };
  const valid = (event, x, y) => {
    const el = document.documentElement;
    return event.isTrusted === true
      && performance.now() - s.armedAt >= 500
      && host.isConnected && host.parentNode === el && host.nextSibling === null
      && document.elementFromPoint(x, y) === host
      && shown(host) && shown(el)
      && !covered();
  };
  const finish = (outcome) => {
    if (all[id] !== s) return;
    results[id] = outcome;
    s.remove(outcome);
  };
  // A capturing listener on the page's window runs before the button's own and can keep the click from it, so two more
  // signs of the user's click count: the button's built-in action (asking to open a popover that is never shown), which
  // only canceling the click stops, and a pointer pressed and released on the button with no click after it.
  let fallback;
  const onPress = (b, outcome) => {
    b.addEventListener('click', (event) => {
      event.stopPropagation();
      clearTimeout(fallback);
      if (valid(event, event.clientX, event.clientY)) { finish(outcome); return; }
      event.preventDefault();
      s.ensure(true);
    });
    const activated = document.createElement('div');
    activated.popover = 'manual';
    root.append(activated);
    b.popoverTargetElement = activated;
    activated.addEventListener('beforetoggle', (event) => {
      event.preventDefault();
      clearTimeout(fallback);
      const r = b.getBoundingClientRect();
      // This event is trusted even after a script's click, so ask for a recent user gesture too.
      const user = navigator.userActivation && navigator.userActivation.isActive;
      if (user && valid(event, (r.left + r.right) / 2, (r.top + r.bottom) / 2)) finish(outcome);
      else s.ensure(true);
    });
    let pressed = false;
    b.addEventListener('pointerdown', (event) => { pressed = event.isTrusted === true && event.button === 0; });
    for (const type of ['pointerleave', 'pointercancel']) b.addEventListener(type, () => { pressed = false; });
    b.addEventListener('pointerup', (event) => {
      if (!pressed) return;
      pressed = false;
      clearTimeout(fallback);
      if (!valid(event, event.clientX, event.clientY)) { s.ensure(true); return; }
      // A touch screen sends the click a moment after the finger lifts.
      fallback = setTimeout(() => finish(outcome), 300);
    });
  };
  onPress(proceed, 'continue');
  onPress(cancel, 'cancel');
  const onHide = () => s.remove(null);
  addEventListener('pagehide', onHide, true);
  const timer = setTimeout(() => s.remove(null), Math.max(0, deadline - Date.now()));
  all[id] = s;
  s.ensure(true);
  return true;
}
