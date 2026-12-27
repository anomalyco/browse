(recorderId) => {
  const world = globalThis;
  if (world.__browseDemonstration?.id === recorderId) return false;
  world.__browseDemonstration?.cleanup();
  const steps = [];
  const send = (step) => { steps.push(step); world.__browseDemonstration?.wake?.(); };
  const cssPath = (element) => {
    const id = element.getAttribute("id");
    if (id) return `#${CSS.escape(id)}`;
    for (const attribute of ["data-testid", "data-test", "name", "aria-label"]) {
      const value = element.getAttribute(attribute);
      if (!value) continue;
      const candidate = `[${attribute}="${CSS.escape(value)}"]`;
      if (document.querySelectorAll(candidate).length === 1) return candidate;
    }
    const parent = element.parentElement;
    const tag = element.tagName.toLowerCase();
    if (!parent) return tag;
    const siblings = Array.from(parent.children).filter((c) => c.tagName === element.tagName);
    return `${cssPath(parent)} > ${tag}:nth-of-type(${siblings.indexOf(element) + 1})`;
  };
  const nameFor = (element) => {
    const label = element.getAttribute("aria-label")?.trim();
    if (label) return label;
    const labelledBy = element.getAttribute("aria-labelledby");
    if (labelledBy) {
      const text = labelledBy.split(/\s+/).map((id) => document.getElementById(id)?.textContent ?? "").join(" ").replace(/\s+/g, " ").trim();
      if (text) return text;
    }
    const text = element.textContent?.replace(/\s+/g, " ").trim();
    return text ? text.slice(0, 120) : undefined;
  };
  const roleFor = (element) => {
    const explicit = element.getAttribute("role");
    if (explicit) return explicit;
    if (element instanceof HTMLButtonElement) return "button";
    if (element instanceof HTMLAnchorElement) return "link";
    if (element instanceof HTMLInputElement) return element.type === "checkbox" ? "checkbox" : element.type === "radio" ? "radio" : "textbox";
    if (element instanceof HTMLSelectElement) return "combobox";
    if (element instanceof HTMLTextAreaElement || (element instanceof HTMLElement && element.isContentEditable)) return "textbox";
    return undefined;
  };
  const onClick = (event) => {
    const target = event.composedPath().find((c) => c instanceof Element);
    const actionable = target?.closest("button, a[href], summary, [role='button'], [role='link'], [role='tab'], [role='menuitem']");
    if (!actionable) return;
    const role = roleFor(actionable);
    const name = nameFor(actionable);
    send({ kind: "click", selector: cssPath(actionable), ...(role === undefined ? {} : { role }), ...(name === undefined ? {} : { name }) });
  };
  const onInput = (event) => {
    const element = event.target;
    if (element instanceof HTMLInputElement) {
      if (["checkbox", "radio", "file", "button", "submit", "reset"].includes(element.type)) return;
      const secret = element.type === "password";
      send({ kind: "fill", selector: cssPath(element), value: secret ? "" : element.value, ...(secret ? { redacted: true } : {}) });
    } else if (element instanceof HTMLTextAreaElement) {
      send({ kind: "fill", selector: cssPath(element), value: element.value });
    } else if (element instanceof HTMLElement && element.isContentEditable) {
      send({ kind: "fill", selector: cssPath(element), value: element.innerText });
    }
  };
  const onChange = (event) => {
    const element = event.target;
    if (element instanceof HTMLInputElement && (element.type === "checkbox" || element.type === "radio")) {
      send({ kind: "check", selector: cssPath(element), checked: element.checked });
    } else if (element instanceof HTMLSelectElement) {
      send({ kind: "select", selector: cssPath(element), value: element.value });
    } else onInput(event);
  };
  document.addEventListener("click", onClick, true);
  document.addEventListener("input", onInput, true);
  document.addEventListener("change", onChange, true);
  const cleanup = () => {
    document.removeEventListener("click", onClick, true);
    document.removeEventListener("input", onInput, true);
    document.removeEventListener("change", onChange, true);
    const current = world.__browseDemonstration;
    if (current?.id === recorderId) { delete world.__browseDemonstration; current.wake?.(); }
  };
  world.__browseDemonstration = { id: recorderId, steps, cleanup };
  return true;
}
