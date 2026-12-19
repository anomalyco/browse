/*browse-handoff:remove*/(id) => {
  const s = (globalThis.__browseHandoffs || {})[id];
  if (s) s.remove(null);
  if (globalThis.__browseHandoffResults) delete globalThis.__browseHandoffResults[id];
  return true;
}
