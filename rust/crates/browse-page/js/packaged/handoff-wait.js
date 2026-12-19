/*browse-handoff:wait*/(id, ms) => {
  const results = globalThis.__browseHandoffResults || {};
  if (results[id]) return results[id];
  const s = (globalThis.__browseHandoffs || {})[id];
  if (!s || !s.host.isConnected) return null;
  s.ensure(false);
  return new Promise((resolve) => {
    const waiter = (result) => { clearTimeout(timer); resolve(result); };
    const timer = setTimeout(() => {
      const i = s.waiters.indexOf(waiter);
      if (i >= 0) s.waiters.splice(i, 1);
      resolve('pending');
    }, ms);
    s.waiters.push(waiter);
  });
}
