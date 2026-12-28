//! execute end to end against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME):
//! the Playwright-style layer, the helpers and real report-watch scripts that were written for the TypeScript execute.

mod support;

use browse_core::Content;
use serde_json::{Value, json};
use support::{Harness, text_of};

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

impl Harness {
    /// Runs code in the tab the last execute ended in (none at first: `page.goto` opens one), as an agent would.
    async fn run(&self, code: &str) -> (String, browse_core::ToolOutput) {
        let tab = *self.current.lock().unwrap();
        let output = self.call("execute", json!({ "code": code, "timeoutMs": 60000, "tab": tab })).await;
        let text = text_of(&output);
        if let Some(tab) = text.strip_prefix("tab: ").and_then(|rest| rest.split([' ', '\n']).next()).and_then(|id| id.parse().ok()) {
            *self.current.lock().unwrap() = Some(tab);
        }
        (text, output)
    }
    /// The result without its leading `tab: <id>` line.
    async fn script(&self, code: &str) -> String {
        let (text, output) = self.run(code).await;
        assert!(!output.is_error, "execute failed:\n{text}\n--- code:\n{code}");
        match text.split_once("\n\n") {
            Some((head, rest)) if head.starts_with("tab: ") => rest.to_string(),
            _ => text,
        }
    }
    async fn value(&self, code: &str) -> Value {
        let text = self.script(code).await;
        let first = text.split("\n\n").next().unwrap();
        serde_json::from_str(first).unwrap_or_else(|_| Value::String(first.to_string()))
    }
}

const FORM: &str = r###"<!doctype html><html><head><title>Form</title></head><body>
<main>
<h1>Sign up</h1>
<label>Email <input id="email" name="email" placeholder="you@example.com"></label>
<label>Password <input id="pw" type="password"></label>
<label><input type="checkbox" id="terms"> I agree</label>
<select id="plan"><option value="free">Free</option><option value="pro">Pro plan</option></select>
<button id="save" data-testid="save" onclick="document.getElementById('out').textContent = 'saved ' + document.getElementById('email').value">Save</button>
<p id="out">nothing yet</p>
<ul><li class="item">One</li><li class="item">Two</li><li class="item" style="display:none">Three</li></ul>
<input id="search" onkeydown="if (event.key === 'Enter') document.getElementById('out').textContent = 'searched ' + this.value">
<a href="/next">Next page</a>
<iframe title="Pay" srcdoc="<button onclick=&quot;this.textContent='paid'&quot;>Pay now</button>"></iframe>
</main>
</body></html>"###;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playwright_layer() {
    let h = harness!();
    let url = h.server.page("/form", FORM);
    h.server.page("/next", "<!doctype html><title>Next</title><h1>Second page</h1>");

    let result = h
        .value(&format!(
            r###"
const response = await page.goto({url:?}, {{ waitUntil: "domcontentloaded" }});
await page.getByLabel("Email").fill("a@b.co");
await page.getByPlaceholder("you@example.com").press("End");
await page.locator("#terms").check();
await page.selectOption("#plan", {{ label: "Pro plan" }});
await page.getByRole("button", {{ name: "Save" }}).click();
const items = page.locator("li.item");
await page.locator("#search").fill("cats");
await page.keyboard.press("Enter");
return {{
  status: response.status(),
  ok: response.ok(),
  title: await page.title(),
  url: page.url(),
  out: await page.textContent("#out"),
  email: await page.getByLabel("Email").inputValue(),
  checked: await page.isChecked("#terms"),
  plan: await page.locator("#plan").inputValue(),
  count: await items.count(),
  texts: await items.allTextContents(),
  second: await items.nth(1).innerText(),
  lastVisible: await items.last().isVisible(),
  firstVisible: await items.first().isVisible(),
  missing: await page.locator("#nope").count(),
  testid: await page.getByTestId("save").textContent(),
  eval: await page.evaluate(([a, b]) => a + b + document.querySelectorAll("li").length, [1, 2]),
  evalString: await page.evaluate("1 + 2"),
  dollar: await page.$$eval("li", (els, suffix) => els.map((e) => e.textContent + suffix), "!"),
  frame: await page.frameLocator("iframe[title=Pay]").getByRole("button").textContent(),
  attribute: await page.getAttribute("a", "href"),
  hasContent: (await page.content()).startsWith("<!DOCTYPE html>"),
}}
"###
        ))
        .await;
    assert_eq!(result["status"], 200, "{result}");
    assert_eq!(result["ok"], true);
    assert_eq!(result["title"], "Form");
    assert_eq!(result["url"], url);
    assert_eq!(result["out"], "searched cats", "{result}");
    assert_eq!(result["email"], "a@b.co");
    assert_eq!(result["checked"], true);
    assert_eq!(result["plan"], "pro");
    assert_eq!(result["count"], 3);
    assert_eq!(result["texts"], json!(["One", "Two", "Three"]));
    assert_eq!(result["second"], "Two");
    assert_eq!(result["lastVisible"], false);
    assert_eq!(result["firstVisible"], true);
    assert_eq!(result["missing"], 0);
    assert_eq!(result["testid"], "Save");
    assert_eq!(result["eval"], 6);
    assert_eq!(result["evalString"], 3);
    assert_eq!(result["dollar"], json!(["One!", "Two!", "Three!"]));
    assert_eq!(result["frame"], "Pay now");
    assert_eq!(result["attribute"], "/next");
    assert_eq!(result["hasContent"], true);

    // Save was clicked before the search replaced #out; check the click happened through the frame too.
    let paid = h.value(r###"await page.frameLocator("iframe[title=Pay]").getByRole("button", { name: "Pay now" }).click(); return await page.frameLocator("iframe").locator("button").textContent()"###).await;
    assert_eq!(paid, "paid");

    // Reads through an iframe that isn't on the page answer at once, as in the main page, instead of waiting and throwing.
    let absent = h
        .value(r###"const b = page.frameLocator("#captcha").locator("button"); const start = Date.now(); const r = [await b.isVisible(), await b.isHidden(), await b.count(), (await b.all()).length, await b.allTextContents(), await b.allInnerTexts()]; return { r, fast: Date.now() - start < 2000 }"###)
        .await;
    assert_eq!(absent, json!({ "r": [false, true, 0, 0, [], []], "fast": true }));
    let inside = h.value(r###"return [await page.frameLocator("iframe[title=Pay]").locator("button").count(), await page.frameLocator("iframe[title=Pay]").locator("#nope").isVisible()]"###).await;
    assert_eq!(inside, json!([1, false]));

    // evaluateAll waits for the iframe and throws when it is missing instead of running the callback in the main frame.
    let missing_eval = h
        .value(r###"page.setDefaultTimeout(300); let error = null; try { await page.frameLocator("#captcha").locator("button").evaluateAll((els) => { document.body.dataset.leaked = "1"; return document.title }) } catch (e) { error = e.name } finally { page.setDefaultTimeout(undefined) } const leaked = await page.evaluate(() => document.body.dataset.leaked ?? null); return { error, leaked }"###)
        .await;
    assert_eq!(missing_eval, json!({ "error": "TimeoutError", "leaked": null }));
    // When the iframe is present and nothing matches, evaluateAll still runs inside that iframe with an empty list.
    let empty_in_frame = h
        .value(r###"return await page.frameLocator("iframe[title=Pay]").locator("#nope").evaluateAll((els) => { const b = document.querySelector("button"); return { n: els.length, btn: b ? b.textContent : null, hasSave: !!document.querySelector("#save"), title: document.title } })"###)
        .await;
    assert_eq!(empty_in_frame, json!({ "n": 0, "btn": "paid", "hasSave": false, "title": "" }));

    // Strictness and clear errors.
    let (text, output) = h.run(r###"await page.locator("li.item").click({ timeout: 2000 })"###).await;
    assert!(output.is_error && text.contains("matches 3 elements"), "{text}");
    let (text, output) = h.run(r###"await page.locator("#nope").click({ timeout: 500 })"###).await;
    assert!(output.is_error && text.contains("TimeoutError") || text.contains("No element"), "{text}");
    let caught = h.value(r###"try { await page.waitForSelector("#never", { timeout: 300 }) } catch (e) { return e.name }"###).await;
    assert_eq!(caught, "TimeoutError");

    // Navigation, history and the aftermath.
    let text = h.script(r###"await page.click("text=Next page"); await page.waitForURL("**/next"); const t = await page.title(); await page.goBack(); return t"###).await;
    assert!(text.starts_with("Next") && text.contains("navigation"), "{text}");
    assert_eq!(h.value("page.url()").await, url);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatch_event_uses_the_class_for_its_type() {
    let h = harness!();
    let url = h.server.page(
        "/dispatch",
        r###"<!doctype html><title>Dispatch</title>
<form onsubmit="event.preventDefault(); log.textContent += 'submitted '"><input type="checkbox" id="terms"><button id="save">Save</button></form>
<input id="q" onkeydown="log.textContent += 'key=' + event.key + ' '">
<pre id="log"></pre>"###,
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?})
await page.locator("#terms").dispatchEvent("click")
await page.locator("#save").dispatchEvent("click")
await page.dispatchEvent("#q", "keydown", {{ key: "Enter" }})
return {{ checked: await page.locator("#terms").isChecked(), log: await page.locator("#log").textContent() }}
"###
        ))
        .await;
    assert_eq!(result, json!({ "checked": true, "log": "submitted key=Enter " }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn helpers_tabs_files_and_images() {
    let h = harness!();
    let url = h.server.page("/form", FORM);
    h.server.page("/other", "<!doctype html><title>Other</title><p>other tab</p>");
    h.script(&format!("await page.goto({url:?})")).await;

    // snapshot + ref, the TS way.
    let result = h
        .value(
            r###"
const outline = await snapshot();
const save = outline.split("\n").find((line) => line.includes('button "Save"')).match(/ref=(e\d+)/)[1];
await ref("e1").count();
await page.getByLabel("Email").fill("ref@b.co");
await ref(save).click();
return { out: await page.locator("#out").textContent(), found: (await snapshot({ find: "Save" })).includes("Save") }
"###,
        )
        .await;
    assert_eq!(result["out"], "saved ref@b.co", "{result}");
    assert_eq!(result["found"], true);

    // A screenshot returned is attached; one written to a file isn't.
    let tab = *h.current.lock().unwrap();
    let output = h.call("execute", json!({ "code": "return await page.screenshot()", "tab": tab })).await;
    assert!(!output.is_error, "{}", text_of(&output));
    assert!(matches!(output.content.get(1), Some(Content::Image { mime_type, .. }) if mime_type == "image/png"), "{}", text_of(&output));
    let saved = h.value(r###"const r = await page.screenshot({ path: "shots/a.png" }); return { path: r.path, exists: (await files.read("shots/a.png", "base64")).length > 100 }"###).await;
    assert_eq!(saved["exists"], true, "{saved}");
    assert!(std::path::Path::new(saved["path"].as_str().unwrap()).ends_with("shots/a.png"), "{saved}");
    let labelled = h.value("const r = await screenshotWithLabels(); return { n: r.labelCount, image: r.image.type }").await;
    assert!(labelled["n"].as_u64().unwrap() > 3, "{labelled}");

    // files and state.
    let read = h.value(r###"const p = await files.write("notes/a.txt", "hello"); state.note = await files.read(p, "utf8"); return { p, dir: files.dir, roots: files.roots.length }"###).await;
    assert!(std::path::Path::new(read["p"].as_str().unwrap()).ends_with("notes/a.txt"), "{read}");
    assert_eq!(h.value("state.note").await, "hello");
    let (text, output) = h.run(r###"await files.write("/etc/x", "no")"###).await;
    assert!(output.is_error && text.contains("outside the file roots"), "{text}");

    // context.newPage() leaves `page` on its tab; pages() lists both (and not the harness's other tab).
    let other = h.server.page("/other", "<!doctype html><title>Other</title><p>other tab</p>");
    let tabs = h
        .value(&format!(
            r###"
const second = await context.newPage();
await second.goto({other:?});
const titles = [];
for (const p of context.pages()) titles.push(await p.title());
const r = {{ first: await page.title(), second: await second.title(), titles }};
await second.close();
r.after = context.pages().length;
return r
"###
        ))
        .await;
    assert_eq!(tabs["first"], "Form", "{tabs}");
    assert_eq!(tabs["second"], "Other");
    assert_eq!(tabs["titles"].as_array().unwrap().len(), 2);
    assert_eq!(tabs["after"], 1);

    // Raw tools, and an unsupported Playwright API naming the alternative.
    let raw = h.value(r###"const r = await browse.eval({ expression: "document.title" }); const w = await browse.waitFor({ text: "Sign up" }); return [r, typeof w]"###).await;
    assert_eq!(raw, json!(["Form", "object"]));
    let (text, output) = h.run("await context.addCookies([])").await;
    assert!(output.is_error && text.contains("not supported") && text.contains("cookies"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_through_a_button_and_filechooser_events() {
    let h = harness!();
    let url = h.server.page(
        "/attach",
        r###"<!doctype html><button id="attach" onclick="document.getElementById('file').click()">Attach</button>
<input id="file" type="file" style="display:none" onchange="document.body.dataset.changes = (Number(document.body.dataset.changes) || 0) + 1">"###,
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?});
const path = await files.write("attach.txt", "attached through a button");
await page.locator("#attach").setInputFiles(path);
return {{
  name: await page.evaluate(() => document.getElementById("file").files[0].name),
  content: await page.evaluate(async () => document.getElementById("file").files[0].text()),
  changes: await page.evaluate(() => Number(document.body.dataset.changes) || 0),
}}
"###
        ))
        .await;
    assert_eq!(result["name"], "attach.txt", "{result}");
    assert_eq!(result["content"], "attached through a button", "{result}");
    assert_eq!(result["changes"], 1, "{result}");

    let (text, output) = h.run(r###"await page.waitForEvent("filechooser")"###).await;
    assert!(output.is_error, "{text}");
    assert!(text.contains("not supported") && text.contains("setInputFiles"), "{text}");
    let (text, output) = h.run(r###"page.on("filechooser", () => {})"###).await;
    assert!(output.is_error && text.contains("setInputFiles"), "{text}");
    let (text, output) = h.run(r###"await context.waitForEvent("filechooser")"###).await;
    assert!(output.is_error && text.contains("setInputFiles"), "{text}");
}

/// Playwright's click delay with the Press and hold lab off (this harness has every lab off): clicks as before, no
/// error, and no long press.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn click_delay_with_the_hold_lab_off_still_clicks() {
    let h = harness!();
    let url = h.server.page(
        "/press",
        r###"<!doctype html><button id="b" style="width:120px;height:40px" onmousedown="document.body.dataset.down = performance.now()"
onmouseup="document.body.dataset.held = Math.max(Number(document.body.dataset.held) || 0, performance.now() - Number(document.body.dataset.down))" onclick="document.body.dataset.clicks = (Number(document.body.dataset.clicks) || 0) + 1">Press</button>"###,
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?});
await page.click("#b", {{ delay: 50 }});
await page.locator("#b").dblclick({{ delay: 50.5 }});
const box = await page.locator("#b").boundingBox();
await page.mouse.click(box.x + 10, box.y + 10, {{ delay: 99999 }});
return {{ clicks: await page.evaluate(() => Number(document.body.dataset.clicks)), held: await page.evaluate(() => Number(document.body.dataset.held)) }}
"###
        ))
        .await;
    assert_eq!(result["clicks"], 4, "{result}");
    let held = result["held"].as_f64().unwrap();
    assert!((0.0..1000.0).contains(&held), "no long press while the lab is off: {result}");
}

/// `boundingBox()` of an element in an iframe is in main-frame viewport pixels, like Playwright's, so `page.mouse`
/// clicks it and not what sits at the same spot on the outer page; a hidden element has no box.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounding_box_in_an_iframe_is_relative_to_the_page() {
    let h = harness!();
    let style = "body{margin:0} button{position:absolute;left:20px;top:200px;width:120px;height:40px}";
    let pay = h.server.page("/pay", &format!(r###"<!doctype html><style>{style}</style><button onclick="this.textContent='Paid'">Pay</button>"###));
    let url = h.server.page(
        "/shop",
        &format!(
            r###"<!doctype html><style>{style}</style><button onclick="log.textContent='Order deleted'">Delete order</button>
<iframe src="{pay}" style="position:absolute;left:300px;top:50px;width:300px;height:300px;border:0"></iframe>
<p id="log">nothing clicked</p><p id="gone" style="display:none">hidden</p>"###
        ),
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?});
const pay = page.frameLocator("iframe").locator("button");
const box = await pay.boundingBox();
await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
return {{ box, frame: await pay.textContent(), page: await page.locator("#log").textContent(), outer: await page.locator("button").boundingBox(), hidden: await page.locator("#gone").boundingBox() }}
"###
        ))
        .await;
    let rect = |v: &Value| ["x", "y", "width", "height"].map(|k| v[k].as_f64().unwrap_or(f64::NAN));
    assert_eq!(rect(&result["box"]), [320.0, 250.0, 120.0, 40.0], "{result}");
    assert_eq!(rect(&result["outer"]), [20.0, 200.0, 120.0, 40.0], "{result}");
    assert_eq!(result["frame"], "Paid", "{result}");
    assert_eq!(result["page"], "nothing clicked", "{result}");
    assert_eq!(result["hidden"], Value::Null, "{result}");
}

/// Controls disabled by an enclosing `<fieldset disabled>` read as disabled, like directly disabled ones; a control
/// in the fieldset's first legend stays enabled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fieldset_disabled_controls_read_as_disabled() {
    let h = harness!();
    let url = h.server.page(
        "/fieldset",
        r###"<!doctype html><fieldset disabled><legend><input id="legend"></legend><input id="inherited"></fieldset>
<input disabled id="direct"><input id="enabled"><div id="aria" role="button" aria-disabled="true">Go</div>"###,
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?});
const result = {{}}
for (const id of ["inherited", "direct", "legend", "enabled", "aria"]) {{
  const el = page.locator("#" + id)
  result[id] = [await el.isDisabled(), await el.isEnabled(), await el.isEditable()]
}}
return result
"###
        ))
        .await;
    assert_eq!(result["inherited"], json!([true, false, false]), "{result}");
    assert_eq!(result["direct"], json!([true, false, false]), "{result}");
    assert_eq!(result["legend"], json!([false, true, true]), "{result}");
    assert_eq!(result["enabled"], json!([false, true, true]), "{result}");
    assert_eq!(result["aria"], json!([true, false, false]), "{result}");
}

/// A timeout of 0 means no limit, as in Playwright: calls wait for an element that appears later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_timeout_waits_without_a_limit() {
    let h = harness!();
    let url = h.server.page(
        "/late",
        r###"<!doctype html><h1>Loading</h1>
<script>setTimeout(() => document.body.insertAdjacentHTML("beforeend", '<button id="late">Continue</button>'), 800)</script>"###,
    );
    let result = h
        .value(&format!(
            r###"
const out = {{}}
const cases = {{
  click: () => page.click("#late", {{ timeout: 0 }}),
  waitForSelector: () => page.waitForSelector("#late", {{ timeout: 0 }}),
  waitForFunction: () => page.waitForFunction(() => !!document.querySelector("#late"), null, {{ timeout: 0 }}),
  setDefaultTimeout: async () => {{ page.setDefaultTimeout(0); await page.click("#late") }},
}}
for (const [name, run] of Object.entries(cases)) {{
  await page.goto({url:?})
  out[name] = await run().then(() => "ok", (error) => error.message)
}}
return out
"###
        ))
        .await;
    assert_eq!(result, json!({ "click": "ok", "waitForSelector": "ok", "waitForFunction": "ok", "setDefaultTimeout": "ok" }));
}

/// State reads on a label follow it to its control, as `check()` does and as in Playwright.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_reads_on_a_label_follow_it_to_its_control() {
    let h = harness!();
    let url = h.server.page(
        "/label",
        r###"<!doctype html><label><input type="checkbox" id="terms"> I accept the terms</label>
<label>Coupon <input id="coupon" value="SAVE10" disabled></label><label for="code">Code</label><input id="code" value="X1">"###,
    );
    let result = h
        .value(&format!(
            r###"
await page.goto({url:?});
const terms = page.getByText("I accept the terms")
const before = await terms.isChecked()
await terms.check()
const coupon = page.getByText("Coupon")
const code = page.getByText("Code")
return {{
  terms: [before, await terms.isChecked()],
  coupon: [await coupon.isDisabled(), await coupon.isEditable(), await coupon.inputValue()],
  code: [await code.isDisabled(), await code.isEditable(), await code.inputValue()],
}}
"###
        ))
        .await;
    assert_eq!(result["terms"], json!([false, true]), "{result}");
    assert_eq!(result["coupon"], json!([true, false, "SAVE10"]), "{result}");
    assert_eq!(result["code"], json!([false, true, "X1"]), "{result}");
}

const COUNTER: &str = r###"<!doctype html><html><body><svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="315" height="100">
<defs><image id="0" href="data:,"/><image id="2" href="data:,"/><image id="6" href="data:,"/></defs>
<use x="270" xlink:href="#6"/><use x="0" xlink:href="#0"/><use x="45" xlink:href="#0"/><use x="90" xlink:href="#0"/><use x="135" xlink:href="#0"/><use x="180" xlink:href="#2"/><use x="225" xlink:href="#2"/>
</svg></body></html>"###;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn report_watch_scripts_run_unchanged() {
    let h = harness!();
    // counter.js, verbatim except for the URL.
    let counter = h.server.page("/get/counter", COUNTER);
    let script = include_str!("scripts/counter.js").replace("https://count.example.com/get/@counter?padding=7", &counter);
    let value = h.value(&script).await;
    assert_eq!(value["digits"], "0000226", "{value}");
    assert_eq!(value["value"], 226);

    // altsearch.js against a lookalike of the site: the URLs point at the test server and waits are shortened.
    h.server.page("/suspended_one", "<!doctype html><body><main>Account suspended</main></body>");
    h.server.page("/missing_one", "<!doctype html><body><main>This account doesn’t exist</main></body>");
    h.server.page("/protected_one", "<!doctype html><body><main>These posts are protected</main></body>");
    h.server.page("/broken_one", "<!doctype html><body><main>Something went wrong. Try reloading.</main></body>");
    h.server.page("/acme_dev", "<!doctype html><body><main>Posts</main></body>");
    h.server.page("/acme_team", "<!doctype html><body><main>Posts</main></body>");
    h.server.page(
        "/search",
        r###"<!doctype html><body><div data-testid="UserCell"><a href="/acme_dev">Acme</a> builds things</div><div data-testid="UserCell"><a href="/acmecat">acme cat</a></div><div style="height:3000px"></div></body>"###,
    );
    let base = format!("http://127.0.0.1:{}", h.server.port);
    let script = format!(
        "page.waitForTimeout = (ms) => new Promise((r) => setTimeout(r, Math.min(ms, 20)));\n{}",
        include_str!("scripts/altsearch.js").replace("https://x.com", &base)
    );
    let value = h.value(&script).await;
    assert_eq!(value["status"], json!({ "suspended_one": "suspended", "missing_one": "missing", "protected_one": "protected", "broken_one": "error", "acme_dev": "visible", "acme_team": "visible" }), "{value}");
    assert_eq!(value["errors"], json!([]), "{value}");
    assert_eq!(value["users"].as_array().unwrap().len(), 16, "{value}");
    assert_eq!(value["users"][0]["handle"], "acme_dev");
    assert_eq!(value["users"][1]["handle"], "acmecat");

    // pages.js, with its targets inlined (it read them from process.env, which execute has never had).
    let one = h.server.page("/p1", "<!doctype html><body>first   page\ntext</body>");
    let script = include_str!("scripts/pages.js").replace(r###"JSON.parse(process.env.OC_TARGETS || "[]")"###, &format!("[{one:?}]")).replace("3000", "10");
    let value = h.value(&script).await;
    assert_eq!(value["pages"][0]["text"], "first page text", "{value}");
}
