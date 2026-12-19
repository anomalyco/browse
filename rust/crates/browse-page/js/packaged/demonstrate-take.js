(recorderId, waitMs) => {
  const state = globalThis.__browseDemonstration;
  if (!state || state.id !== recorderId) return Promise.resolve(null);
  if (state.steps.length > 0) return Promise.resolve(state.steps.splice(0));
  return new Promise((resolve) => {
    const timer = setTimeout(() => { state.wake = undefined; resolve([]); }, waitMs);
    state.wake = () => { clearTimeout(timer); state.wake = undefined; resolve(state.steps.splice(0)); };
  });
}
