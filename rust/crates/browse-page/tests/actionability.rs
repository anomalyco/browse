//! Native actionability against Playwright's InjectedScript: for every element of the fixtures, helpers.checkStates
//! answers what the vendored checkElementStates does, the native hit test agrees with expectHitTarget, plain CSS
//! finds what the selector engine finds, and click and fill on a plain page never load the 325 KB script. Skipped
//! when no Chromium is installed (set BROWSE_TEST_CHROME).

mod support;

use std::sync::Arc;
use std::time::Duration;

use browse_page::{Element, TabPage};
use serde_json::{Value, json};
use support::Harness;

macro_rules! harness {
    () => {
        match Harness::start(false).await {
            Some(h) => h,
            None => {
                eprintln!("no Chromium found; skipping");
                return;
            }
        }
    };
}

/// Every state rule Playwright has: native disabled controls, fieldsets and legends, optgroups, aria-disabled chains
/// (through shadow hosts too), readonly controls and ARIA roles, contenteditable, labels, display: contents, hidden
/// details, zero sizes, visibility, links, tables, datalists, SVG and a form whose tagName is shadowed.
const STATES: &str = r##"<!doctype html><html><head><title>States</title><style>
.contents { display: contents } .none { display: none } .hidden { visibility: hidden } .collapse { visibility: collapse }
.zero { width: 0; height: 0; overflow: hidden; display: block } .faded { opacity: 0 } .cv { content-visibility: hidden }
</style></head><body>
<button id="b1">Plain</button><button disabled>Disabled</button><button aria-disabled="true">Aria disabled</button>
<button aria-disabled="false">Aria enabled</button><div role="button" aria-disabled="true">Div button</div>
<div aria-disabled="true"><button>In aria-disabled</button><span>Span in aria-disabled</span><a href="#x">Link in</a><a>Anchor in</a>
  <div aria-disabled="false"><button>Re-enabled</button></div><input value="in aria"><div role="textbox" contenteditable>rt</div></div>
<fieldset disabled><legend><input id="in-legend"><button>Legend button</button></legend><input id="in-fieldset"><select><option>o</option></select>
  <fieldset><input id="nested-fieldset"></fieldset></fieldset>
<fieldset disabled><input id="no-legend"></fieldset>
<select id="opts"><optgroup label="G" disabled><option>Off</option></optgroup><optgroup label="H"><option>On</option></optgroup><option disabled>Lone</option></select>
<select multiple><option>m</option></select><select size="3"><option>s</option></select>
<input id="text"><input readonly value="ro"><input disabled><input type="hidden"><input type="checkbox" id="cb"><input type="radio">
<input type="range"><input type="number"><input type="color"><input type="date"><input type="file"><input type="submit"><input type="image" alt="i">
<input list="dl"><datalist id="dl"><option value="x"></datalist>
<textarea>t</textarea><textarea readonly>r</textarea><textarea disabled>d</textarea>
<div contenteditable id="ce">Editable <b>bold</b> <span contenteditable="false">fixed</span></div>
<div contenteditable role="textbox" aria-readonly="true">Readonly box</div><div role="checkbox" aria-readonly="true" aria-checked="false">c</div>
<div role="slider" aria-readonly="false">s</div><div role="spinbutton" aria-disabled="true">sp</div><span role="switch">sw</span>
<div role="none presentation button">roles</div><div role="bogus">bogus</div><div role="link" aria-disabled="true">role link</div>
<label>Wrapped <input id="wrapped"></label><label for="target-input">For label</label><input id="target-input" readonly>
<label>Wrapped disabled <input disabled></label><label><span>deep</span><input type="checkbox"></label>
<div class="contents"><button>In contents</button></div><div class="contents"></div><span class="contents">text only</span>
<div class="none"><button>In none</button></div><div class="hidden"><button>In hidden</button><button style="visibility: visible">Visible again</button></div>
<div class="collapse">collapse</div><div class="zero"><button>In zero</button></div><button class="faded">Faded</button><div class="cv"><button>cv</button></div>
<details><summary>Summary</summary><button>In closed details</button></details><details open><summary>Open</summary><button>In open details</button></details>
<a href="/x">Link</a><a>Anchor</a><a href="/x" aria-disabled="true">Disabled link</a><area href="/x">
<table><tr><th>H</th><td contenteditable>C</td></tr></table><table role="grid"><tr><th>GH</th><td>GC</td><td contenteditable aria-readonly="true">GR</td></tr></table>
<svg width="20" height="20"><rect width="10" height="10"></rect><text y="10">t</text></svg>
<form><input name="tagName"><button>Form button</button></form><img alt="" src="data:image/gif;base64,R0lGODlhAQABAAAAACw="><img alt="pic">
<custom-el></custom-el><p>Paragraph</p><span></span><br><hr><iframe srcdoc="<p>x</p>"></iframe>
<div id="host"></div>
<script>
const root = document.getElementById("host").attachShadow({ mode: "open" })
root.innerHTML = '<button id="shadow-button">Shadow</button><div aria-disabled="true"><slot></slot><button>Shadow disabled</button></div><input readonly>'
document.getElementById("host").innerHTML = '<button>Slotted</button>'
const outer = document.createElement("div")
outer.setAttribute("aria-disabled", "true")
document.body.append(outer)
outer.attachShadow({ mode: "open" }).innerHTML = '<button>Through host</button><div role="button">Role through host</div>'
</script>
</body></html>"##;

/// The page and its main frame's `<html>` element, to call helpers in its world.
async fn page_of(h: &Harness) -> (Arc<TabPage>, Element) {
    let (page, element, _) = browse_page::resolve_element(&h.ctx, 1, None, Some("html"), Duration::from_secs(5)).await.expect("html");
    (page, element)
}

/// Runs `body` as an async function on the helpers object, with the InjectedScript loaded as `this.inj`.
async fn on_helpers(page: &Arc<TabPage>, frame: &str, body: &str) -> Value {
    page.call_helpers_fn(frame, &format!("async function () {{ {body} }}"), &[], true, true).await.expect("helpers call")
}

/// Compares native checkStates (with the InjectedScript hidden, so its own answers count) against the vendored
/// checkElementStates for every element and state, shadow trees included.
const ORACLE: &str = r##"
const inj = this.inj
const all = []
const walk = (root) => { for (const element of root.querySelectorAll("*")) { all.push(element); if (element.shadowRoot) walk(element.shadowRoot) } }
walk(document)
const answer = async (run) => { try { return await run() } catch (error) { return "throw:" + error.message } }
const expected = async (element, state) => answer(async () => {
  const result = await inj.checkElementStates(element, [state])
  return result === undefined ? "ok" : result === "error:notconnected" ? "notconnected" : result.missingState
})
const mismatches = []
let compared = 0
const fallbacks = []
for (const element of all) {
  for (const state of ["visible", "enabled", "editable"]) {
    const want = await expected(element, state)
    this.inj = undefined
    const native = await answer(() => this.checkStates(element, [state], "native"))
    this.inj = inj
    if (native === "injected") {
      fallbacks.push(state + " " + element.outerHTML.slice(0, 60))
      const inline = await answer(() => this.checkStates(element, [state], "native"))
      if (inline !== want) mismatches.push({ state, element: element.outerHTML.slice(0, 80), native: inline, want, inline: true })
      continue
    }
    compared++
    if (native !== want) mismatches.push({ state, element: element.outerHTML.slice(0, 80), native, want })
  }
}
const detached = document.createElement("button")
const lost = [await answer(() => this.checkStates(detached, ["visible"], "native")), await expected(detached, "visible")]
return { elements: all.length, compared, fallbacks, mismatches, lost }
"##;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_states_match_checkelementstates() {
    let h = harness!();
    for (path, html) in [("/states", STATES), ("/complex", &complex_page()), ("/form", FORM)] {
        h.ok("navigate", json!({ "url": h.server.page(path, html) })).await;
        let (page, html_element) = page_of(&h).await;
        let result = on_helpers(&page, &html_element.frame, ORACLE).await;
        eprintln!("{path}: {} elements, {} answers compared natively, {} via the InjectedScript", result["elements"], result["compared"], result["fallbacks"].as_array().map_or(0, Vec::len));
        assert_eq!(result["mismatches"], json!([]), "{path}: native checkStates differs from checkElementStates:\n{result:#}");
        assert_eq!(result["lost"], json!(["notconnected", "notconnected"]), "{result}");
        // Only ARIA roles under aria-disabled or aria-readonly need the InjectedScript, which the states page is full of.
        if path != "/states" {
            assert_eq!(result["fallbacks"], json!([]), "{path}: answers needed the InjectedScript");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_stable_and_hit_test_match_the_injected_script() {
    let h = harness!();
    let html = format!(
        "{STATES}<div id=\"cover\" style=\"position: fixed; left: 0; top: 0; width: 60px; height: 60px; background: red\"></div>\
         <button id=\"moving\" style=\"position: relative; animation: slide 0.4s linear infinite\">Moving</button>\
         <style>@keyframes slide {{ from {{ left: 0 }} to {{ left: 200px }} }}</style>\
         <label style=\"position: relative\"><input id=\"floating\"><span style=\"position: absolute; left: 4px; top: 2px\">Floating</span></label>"
    );
    h.ok("navigate", json!({ "url": h.server.page("/hits", &html) })).await;
    let (page, html_element) = page_of(&h).await;
    let result = on_helpers(
        &page,
        &html_element.frame,
        r##"
        const inj = this.inj
        const mismatches = []
        let compared = 0
        for (const element of document.querySelectorAll("body *")) {
          const rect = element.getBoundingClientRect()
          if (rect.width < 1 || rect.height < 1) continue
          for (const [fx, fy] of [[0.5, 0.5], [0.1, 0.1]]) {
            const x = rect.left + rect.width * fx, y = rect.top + rect.height * fy
            const want = this.hitTest(element, x, y, "injected")
            this.inj = undefined
            const native = this.hitTest(element, x, y, "native")
            this.inj = inj
            compared++
            if (native === "injected" ? want === "done" : native !== want) mismatches.push({ element: element.outerHTML.slice(0, 80), x, y, native, want })
          }
        }
        const moving = document.getElementById("moving")
        const stable = [await this.checkStates(moving, ["stable"], "native"), await this.checkStates(document.getElementById("b1"), ["stable"], "native")]
        return { compared, mismatches, stable }
        "##,
    )
    .await;
    assert_eq!(result["mismatches"], json!([]), "{result:#}");
    assert!(result["compared"].as_u64().unwrap() > 50, "{result}");
    assert_eq!(result["stable"], json!(["stable", "ok"]), "{result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plain_css_queries_match_the_selector_engine() {
    let h = harness!();
    h.ok("navigate", json!({ "url": h.server.page("/complex", &complex_page()) })).await;
    let (page, html_element) = page_of(&h).await;
    let result = on_helpers(
        &page,
        &html_element.frame,
        r##"
        const inj = this.inj
        const out = []
        for (const selector of ["#row-7 button", "li:nth-child(3) a", "input[name=q]", ".item", "main > h1", "button.missing", "#row-12", "div:has(> #row-3)", "[data-k='v9']", "li:not(.item)"]) {
          this.inj = undefined
          let native
          try { native = this.queryCss(selector, true) } catch (error) { native = "throw" }
          this.inj = inj
          const want = this.query(selector, true)
          const same = native === "injected" ? typeof want === "string" && want.startsWith("multiple:") : native === want
          out.push({ selector, same, native: typeof native === "string" ? native : "element", want: typeof want === "string" ? want.slice(0, 20) : "element" })
        }
        this.inj = undefined
        const invalid = this.queryCss("li[", true)
        document.body.attachShadow ? document.body.appendChild(document.createElement("div")).attachShadow({ mode: "open" }).innerHTML = "<li class=item>shadow</li>" : null
        const shadowed = this.queryCss("#row-7 button", true)
        this.inj = inj
        return { out, invalid, shadowed }
        "##,
    )
    .await;
    for item in result["out"].as_array().unwrap() {
        assert_eq!(item["same"], true, "{item}");
    }
    assert_eq!(result["invalid"], "injected", "{result}");
    assert_eq!(result["shadowed"], "injected", "an open shadow root needs the engine's piercing CSS: {result}");
}

const FORM: &str = r##"<!doctype html><html><head><title>Form</title></head><body><main>
<label>Email <input id="email"></label><label>Age <input id="age" type="number"></label><label>When <input id="when" type="date"></label>
<label><input type="checkbox" id="terms"> I agree</label><textarea id="notes"></textarea><div id="rich" contenteditable></div>
<button id="save" onclick="document.getElementById('out').textContent = 'saved ' + document.getElementById('email').value">Save</button>
<p id="out">nothing yet</p><input id="ro" readonly><input id="file" type="file"></main></body></html>"##;

fn complex_page() -> String {
    let rows: String = (0..400)
        .map(|i| format!("<li id=\"row-{i}\" class=\"{}\" data-k=\"v{i}\"><a href=\"#r{i}\">Row {i}</a> <button>Open {i}</button> <input name=\"f{i}\"></li>", if i % 3 == 0 { "item" } else { "other" }))
        .collect();
    format!("<!doctype html><html><head><title>Complex</title></head><body><main><h1>Complex</h1><form><input name=\"q\"></form><ul>{rows}</ul></main></body></html>")
}

/// Bytes of page script (function declarations and expressions) a run of commands sent, and whether one of them
/// carried the InjectedScript.
fn script_traffic(calls: &[(String, String, Value)]) -> (usize, bool) {
    let mut bytes = 0;
    let mut injected = false;
    for (method, _, params) in calls {
        let source = params["functionDeclaration"].as_str().or_else(|| params["expression"].as_str()).unwrap_or("");
        if method.starts_with("Runtime.") {
            bytes += source.len() + params["arguments"].to_string().len();
        }
        injected |= source.contains("__BrowseInjected");
    }
    (bytes, injected)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn click_and_fill_skip_the_selector_engine() {
    let h = harness!();
    h.ok("navigate", json!({ "url": h.server.page("/form", FORM) })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let email = snapshot.lines().find(|l| l.contains("textbox \"Email\"")).and_then(|l| l.split("ref=").nth(1)).map(|r| r.split([']', ' ']).next().unwrap().to_string()).expect("email ref");
    let rollback = std::env::var("BROWSE_ACTIONS_INJECTED").is_ok_and(|value| value == "always");

    let mut report = Vec::new();
    for (tool, args) in [
        ("fill", json!({ "fields": [{ "ref": email, "value": "a@b.co" }] })),
        ("click", json!({ "selector": "#save" })),
        ("fill", json!({ "fields": [{ "selector": "#age", "value": "42" }, { "selector": "#when", "value": "2026-01-02" }, { "selector": "#notes", "value": "n" }, { "selector": "#rich", "value": "r" }] })),
        ("click", json!({ "selector": "#terms" })),
    ] {
        let before = h.tab.calls().len();
        let started = std::time::Instant::now();
        h.ok(tool, args).await;
        let elapsed = started.elapsed();
        let calls = h.tab.calls()[before..].to_vec();
        let (bytes, injected) = script_traffic(&calls);
        let in_page = calls.iter().filter(|(m, _, _)| m == "Runtime.callFunctionOn").count();
        if std::env::var("BROWSE_TEST_TRACE").is_ok() {
            for (method, _, params) in &calls {
                let source = params["functionDeclaration"].as_str().unwrap_or("");
                let called = source.split("return this.").nth(1).map(|s| s.split('(').next().unwrap_or("")).unwrap_or(if source.len() > 200 { "<script>" } else { source });
                eprintln!("  {tool} {method} {called} {}", params["arguments"].to_string().chars().take(120).collect::<String>());
            }
        }
        report.push(format!("{tool}: {} CDP commands, {in_page} in-page calls, {bytes} B of script, {} ms{}", calls.len(), elapsed.as_millis(), if injected { ", loaded the InjectedScript" } else { "" }));
        if !rollback {
            assert!(!injected, "{tool} loaded the InjectedScript:\n{}", report.join("\n"));
        }
    }
    eprintln!("{}{}", if rollback { "BROWSE_ACTIONS_INJECTED=always\n" } else { "" }, report.join("\n"));
    let out = h.ok("eval", json!({ "expression": "[document.getElementById('out').textContent, document.getElementById('age').value, document.getElementById('when').value, document.getElementById('terms').checked, document.getElementById('rich').textContent]" })).await;
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!(["saved a@b.co", "42", "2026-01-02", true, "r"]));

    // The same errors as the InjectedScript gives.
    assert!(h.err("fill", json!({ "fields": [{ "selector": "#age", "value": "abc" }] })).await.contains("Cannot type text into input[type=number]"));
    let readonly = h.err("fill", json!({ "fields": [{ "selector": "#ro", "value": "x" }], "timeout": 300 })).await;
    assert!(readonly.contains("is read-only; waited"), "{readonly}");
    assert!(h.err("fill", json!({ "fields": [{ "selector": "#out", "value": "x" }], "timeout": 300 })).await.contains("Element is not an <input>, <textarea>, <select> or [contenteditable] and does not have a role allowing [aria-readonly]"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn covered_targets_still_name_the_cover() {
    let h = harness!();
    let html = r##"<!doctype html><title>Cover</title><button id="under" style="position: absolute; left: 10px; top: 10px">Under</button>
<div id="veil" class="veil" style="position: fixed; inset: 0; background: rgba(0,0,0,.3)"></div>"##;
    h.ok("navigate", json!({ "url": h.server.page("/cover", html) })).await;
    let error = h.err("click", json!({ "selector": "#under", "timeout": 500 })).await;
    assert!(error.contains("Can't reach button \"Under\": <div id=\"veil\" class=\"veil\"></div> is on top of it"), "{error}");
}