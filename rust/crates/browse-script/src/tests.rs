//! The engine and the host against fake tools (no browser).

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use browse_core::{Browser, Content, HandoffResult, TabDriver, TabId, TabInfo, TabOptions, TabState, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};

/// The tabs the fake was asked to bring to the front, and the refusal it should answer with.
#[derive(Default)]
struct Front {
    tabs: std::sync::Mutex<Vec<TabId>>,
    refusal: std::sync::Mutex<Option<String>>,
}

/// Tab 7 shows example.com; every tab id has its own state.
#[derive(Default)]
struct FakeBrowser {
    states: std::sync::Mutex<std::collections::HashMap<TabId, Arc<TabState>>>,
    /// Some for a test that needs the front; the plain context refuses it as before.
    front: Option<Arc<Front>>,
}

#[async_trait]
impl Browser for FakeBrowser {
    async fn open_tab(&self, _: Option<&str>, _: &TabOptions) -> anyhow::Result<TabInfo> {
        anyhow::bail!("no tabs here")
    }
    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
        Ok(vec![TabInfo { tab: 7, url: "https://example.com/".into(), title: "Example".into(), lent: false, opener: None, chosen: None, last_used: None, busy: false, handoff: None, options: TabOptions::default() }])
    }
    async fn close_tab(&self, _: TabId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn tab_driver(&self, _: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
        anyhow::bail!("no driver here")
    }
    async fn bring_to_front(&self, tab: TabId) -> anyhow::Result<()> {
        let Some(front) = &self.front else { anyhow::bail!("no front here") };
        front.tabs.lock().unwrap().push(tab);
        match front.refusal.lock().unwrap().clone() {
            Some(refusal) => anyhow::bail!(refusal),
            None => Ok(()),
        }
    }
    async fn state(&self, tab: TabId) -> anyhow::Result<Arc<TabState>> {
        Ok(self.states.lock().unwrap().entry(tab).or_default().clone())
    }
    async fn handoff(&self, _: TabId, _: &str) -> anyhow::Result<HandoffResult> {
        anyhow::bail!("no handoff here")
    }
    async fn read_only(&self, _: TabId) -> bool {
        false
    }
}

/// `echo` returns its arguments, `fail` fails with `message`, `picture` returns an image, `handoff` waits `ms`, `cut`
/// returns a result cut to fit like an oversized eval's.
struct Fake(&'static str);

#[async_trait]
impl Tool for Fake {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.0.into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        Ok(match self.0 {
            "echo" => ToolOutput::text(args.to_string()),
            "fail" => ToolOutput::error(args["message"].as_str().unwrap_or("failed").to_string()),
            "picture" => ToolOutput { content: vec![Content::Image { data: "iVBORw0KGgo=".into(), mime_type: "image/png".into() }], is_error: false, structured_content: None },
            // Without a tab, navigate opens tab 7. A url with "hang" times out: still pending, no status, the tab on about:blank.
            "navigate" if args["url"].as_str().is_some_and(|u| u.contains("hang")) => ToolOutput::text(json!({ "tab": args.get("tab").cloned().unwrap_or(json!(7)), "url": "about:blank", "title": "", "navigated": false, "pending": true, "warning": "did not finish" }).to_string()),
            "navigate" => ToolOutput::text(json!({ "tab": args.get("tab").cloned().unwrap_or(json!(7)), "url": args["url"], "title": "T", "status": 200, "navigated": true }).to_string()),
            // Echo the upload args so a test can see what setInputFiles hands the tool.
            "upload" | "pdf" | "click" => ToolOutput::text(args.to_string()),
            "cut" => ToolOutput { structured_content: Some(json!({ "value": null, "truncated": "the result is 300002 characters" })), ..ToolOutput::text("\"xxxx\n… [truncated: the result is 300002 characters]") },
            "handoff" => {
                tokio::time::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0))).await;
                ToolOutput::text(json!({ "outcome": "continued" }).to_string())
            }
            "tabs" => {
                if let Some(ms) = args["ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                ToolOutput::text(json!({ "tabs": [] }).to_string())
            }
            _ => ToolOutput::text(""),
        })
    }
}

fn context() -> ToolContext {
    ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![] }
}

fn front_context() -> (ToolContext, Arc<Front>) {
    let front = Arc::new(Front::default());
    let browser = FakeBrowser { front: Some(front.clone()), ..Default::default() };
    (ToolContext { browser: Arc::new(browser), file_roots: vec![] }, front)
}

fn execute() -> Arc<dyn Tool> {
    let fakes: Vec<Arc<dyn Tool>> = ["echo", "fail", "picture", "navigate", "handoff", "upload", "cut", "pdf", "click"].into_iter().map(|n| Arc::new(Fake(n)) as Arc<dyn Tool>).collect();
    crate::tools(&fakes).remove(0)
}

async fn run_in(ctx: &ToolContext, args: Value) -> (String, ToolOutput) {
    let output = execute().call(ctx.clone(), args).await.unwrap();
    let text = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None }).collect::<Vec<_>>().join("\n");
    (text, output)
}

async fn ok(code: &str) -> String {
    let (text, output) = run_in(&context(), json!({ "code": code })).await;
    assert!(!output.is_error, "{code} failed: {text}");
    text
}

async fn err(code: &str) -> String {
    let (text, output) = run_in(&context(), json!({ "code": code })).await;
    assert!(output.is_error, "{code} should fail: {text}");
    text
}

#[tokio::test]
async fn values_and_logs() {
    assert_eq!(ok("1 + 1").await, "2");
    assert_eq!(ok("'plain text'").await, "plain text");
    assert_eq!(ok("const a = { x: [1, 2], when: new Date(0) }; return a").await, r#"{"x":[1,2],"when":"1970-01-01T00:00:00.000Z"}"#);
    assert_eq!(ok("async (page) => typeof page.goto").await, "function");
    assert_eq!(ok("(page) => 5").await, "5");
    // A method returned by mistake isn't called.
    assert!(ok("page.url").await.starts_with("url()"));
    let logged = ok("console.log('hello', { a: 1 }); console.error('bad'); return 3").await;
    assert!(logged.starts_with("3\n") && logged.contains("Console:\nhello {\"a\":1}\n[error] bad"), "{logged}");
    let classy = ok("return page").await;
    assert!(classy.contains("could not be represented as JSON"), "{classy}");
}

#[tokio::test]
async fn typed_arrays_come_back_whole() {
    // #800: a typed array was cut to its first 1000 elements without a word.
    let bytes: Vec<u64> = serde_json::from_str(&ok("return new Uint8Array(1500).fill(7)").await).unwrap();
    assert_eq!((bytes.len(), bytes[1499]), (1500, 7));
    assert_eq!(ok("return new BigInt64Array([1n, 2n])").await, r#"["1","2"]"#);
    assert_eq!(ok("return new DataView(new Uint8Array([1, 2, 3]).buffer, 1)").await, "[2,3]");
    let huge = ok("return new Uint8Array(200000)").await;
    assert!(huge.contains("more than the 100000"), "{}", &huge[huge.len().saturating_sub(400)..]);
}

#[tokio::test]
async fn tools_and_errors() {
    assert_eq!(ok("const r = await browse.echo({ a: 1, skip: undefined }); return r").await, r#"{"a":1}"#);
    let caught = ok("try { await browse.fail({ message: 'Nope: timed out after 5 ms' }) } catch (e) { return e.name + ' ' + e.message }").await;
    assert_eq!(caught, "TimeoutError Nope: timed out after 5 ms");
    let thrown = err("\nawait browse.fail({ message: 'broken' })").await;
    assert!(thrown.starts_with("Error: broken") && thrown.contains("execute.js:2"), "{thrown}");
    let syntax = err("return (").await;
    assert!(syntax.contains("SyntaxError"), "{syntax}");
    let missing = err("await page.route('**', () => {})").await;
    assert!(missing.contains("not supported") && missing.contains("network.start"), "{missing}");
    let tabless = err("await page.click('a')").await;
    assert!(tabless.contains("page has no tab yet") && tabless.contains("page.goto"), "{tabless}");
    assert_eq!(ok("page.url()").await, "about:blank", "a page without a tab is blank");
    let fetched = err("await fetch('https://example.com')").await;
    assert!(fetched.contains("page.evaluate"), "{fetched}");
    let required = err("require('fs')").await;
    assert!(required.contains("no Node modules"), "{required}");
    assert_eq!(ok("typeof __browseHost + ',' + typeof __browsePrelude").await, "undefined,undefined");
    // A result cut to fit (eval over its cap) fails the call instead of handing the script the cut JSON text.
    let cut = err("const r = await browse.cut({}); return r.length").await;
    assert!(cut.contains("cut: the result is 300002 characters") && cut.contains("call once per part"), "{cut}");
}

#[tokio::test]
async fn handled_rejections_do_not_warn() {
    // page.title() rejects before the await attaches (the page has no tab), and the catch still handles it.
    let caught = ok(r#"try { await page.title() } catch (e) { return "caught: " + e.message.slice(0, 24) }"#).await;
    assert!(caught.starts_with("caught: page has no tab yet"), "{caught}");
    assert!(!caught.contains("Warnings:"), "a caught rejection is not a warning: {caught}");
    let chained = ok(r#"return await page.title().catch((e) => "caught: " + e.message.slice(0, 8))"#).await;
    assert!(chained.starts_with("caught: page has"), "{chained}");
    assert!(!chained.contains("Warnings:"), "{chained}");

    // A rejection nothing ever awaits is still reported.
    let dropped = ok("page.title(); return 'done'").await;
    assert!(dropped.contains("Unhandled promise rejection: page has no tab yet"), "{dropped}");
    let rejected = ok("Promise.reject(new Error('boom')); return 'done'").await;
    assert!(rejected.contains("Unhandled promise rejection: boom"), "{rejected}");
}

#[tokio::test]
async fn navigation_and_images() {
    let (text, output) = run_in(&context(), json!({ "code": "const r = await page.goto('https://example.com/a'); return { status: r.status(), ok: r.ok(), shot: await browse.picture() }" })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.starts_with("tab: 7\n"), "the result names the tab page.goto opened: {text}");
    assert!(text.contains(r#""status":200"#) && text.contains(r#""shot":{"type":"image","mimeType":"image/png""#), "{text}");
    assert!(text.contains("1 navigation"), "{text}");
    assert_eq!(output.content.len(), 2);
    // A goto that timed out before the server answered has no status and isn't ok.
    let pending = ok("const r = await page.goto('http://127.0.0.1:8001/hang', { timeout: 1000 }); return { status: r.status(), ok: r.ok() }").await;
    assert!(pending.contains(r#"{"status":null,"ok":false}"#), "{pending}");
    // Images not returned aren't attached.
    let (_, output) = run_in(&context(), json!({ "code": "await browse.picture(); return 1" })).await;
    assert_eq!(output.content.len(), 1);
    assert_eq!(ok("(await browse.picture()).toString('base64')").await, "iVBORw0KGgo=");

    // Producing more than 32 images evicts the oldest so memory stays bounded while newest images stay valid.
    let (evicted, output) = run_in(
        &context(),
        json!({ "code": "const shots = []; for (let i = 0; i < 40; i++) shots.push(await browse.picture()); let oldErr = ''; try { shots[0].toString('base64') } catch (e) { oldErr = e.message } return { oldErr, latest: shots[39].toString('base64') }" }),
    )
    .await;
    assert!(!output.is_error, "{evicted}");
    assert!(evicted.contains("evicted") && evicted.contains("iVBORw0KGgo="), "{evicted}");
}

#[tokio::test]
async fn sync_host_ops_respect_overall_timeout() {
    struct SlowTabs;
    #[async_trait]
    impl Tool for SlowTabs {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "tabs".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
        }
        async fn call(&self, _ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(ToolOutput::text(json!({ "tabs": [] }).to_string()))
        }
    }
    let others: Vec<Arc<dyn Tool>> = vec![Arc::new(SlowTabs)];
    let tool = crate::tools(&others).pop().unwrap();
    let started = Instant::now();
    // context.pages() invokes hostSync("tool", { name: "tabs", ... }).
    let output = tool.call(context(), json!({ "code": "return context.pages().length", "timeoutMs": 150 })).await.unwrap();
    let elapsed = started.elapsed();
    assert!(output.is_error, "expected timeout error");
    assert!(elapsed < Duration::from_secs(2), "sync op bypassed execute timeout: took {elapsed:?}");
}

#[tokio::test]
async fn set_input_files_sends_paths_and_inline_bytes() {
    let code = r##"
      const strip = (result) => result.files.map((file) => {
        if (typeof file === "string") return file
        const { lastModified, ...rest } = file
        return rest
      })
      const one = await page.setInputFiles("#file", { name: "a.txt", mimeType: "text/plain", buffer: new Uint8Array([104, 105]) })
      const two = await page.setInputFiles("#file", [
        { name: "b.bin", buffer: new Uint8Array([0, 1, 2]).buffer },
        { name: "c.txt", data: "aGVsbG8=" },
        { name: "d.txt", buffer: new Uint8Array([9, 104, 105]).subarray(1) },
        "local.txt",
      ])
      const three = await page.locator("#file").setInputFiles({ name: "e.txt", data: "IQ==" })
      return { one: strip(one), two: strip(two), three: strip(three) }
    "##;
    let (text, output) = run_in(&context(), json!({ "code": code, "tab": 7 })).await;
    assert!(!output.is_error, "{text}");
    let expected = r#"{"one":[{"name":"a.txt","data":"aGk=","mimeType":"text/plain"}],"two":[{"name":"b.bin","data":"AAEC"},{"name":"c.txt","data":"aGVsbG8="},{"name":"d.txt","data":"aGk="},"local.txt"],"three":[{"name":"e.txt","data":"IQ=="}]}"#;
    assert!(text.contains(expected), "{text}");

    // A buffer without lastModified gets now, like Playwright's in-memory files.
    let (last_modified, output) = run_in(
        &context(),
        json!({ "code": "const r = await page.setInputFiles('#file', { name: 'stamp.txt', buffer: new Uint8Array([1]) }); return r.files[0].lastModified", "tab": 7 }),
    )
    .await;
    assert!(!output.is_error, "{last_modified}");
    let last_modified: u64 = last_modified.lines().last().unwrap().parse().unwrap();
    assert!(last_modified > 1_704_067_200_000, "{last_modified}");

    let (message, output) = run_in(&context(), json!({ "code": "try { await page.setInputFiles('#file', { name: 'x.txt' }) } catch (e) { return e.message }", "tab": 7 })).await;
    assert!(!output.is_error, "{message}");
    assert!(message.contains("Uint8Array") && message.contains("base64"), "{message}");
    // A string buffer is mistake-prone text, not the bytes base64 decoding would produce.
    let (message, output) = run_in(&context(), json!({ "code": "try { await page.setInputFiles('#file', { name: 'x.bin', buffer: 'AAEC' }) } catch (e) { return e.message }", "tab": 7 })).await;
    assert!(!output.is_error, "{message}");
    assert!(message.contains("pass base64 as data"), "{message}");
}

#[tokio::test]
async fn timers_state_and_limits() {
    assert_eq!(ok("let n = 0; const t = setInterval(() => n++, 10); await new Promise((r) => setTimeout(r, 120)); clearInterval(t); return n > 3").await, "true");
    let never = err("await new Promise(() => {})").await;
    assert!(never.contains("nothing will ever settle"), "{never}");

    // state is the tab's: kept between executes in tab 7, and not seen in another tab or without one.
    let ctx = context();
    let (first, _) = run_in(&ctx, json!({ "code": "state.count = (state.count || 0) + 1; return state.count", "tab": 7 })).await;
    let (second, _) = run_in(&ctx, json!({ "code": "state.count += 1; return state.count", "tab": 7 })).await;
    assert_eq!((first.as_str(), second.as_str()), ("tab: 7\n\n1", "tab: 7\n\n2"));
    let (other, _) = run_in(&ctx, json!({ "code": "state.count ?? 'none'", "tab": 8 })).await;
    assert_eq!(other, "tab: 8\n\nnone");
    let (none, _) = run_in(&ctx, json!({ "code": "state.count ?? 'none'" })).await;
    assert_eq!(none, "none");
    // A page that opens its tab during the run leaves its state with that tab.
    let fresh = context();
    let (opened, _) = run_in(&fresh, json!({ "code": "await page.goto('https://example.com/'); state.seen = page._tab; return 'ok'" })).await;
    assert!(opened.starts_with("tab: 7\n\nok"), "{opened}");
    let (seen, _) = run_in(&fresh, json!({ "code": "state.seen", "tab": 7 })).await;
    assert_eq!(seen, "tab: 7\n\n7");

    let started = Instant::now();
    let busy = err("while (true) {}").await;
    assert!(busy.contains("Synchronous JavaScript ran for more than 2 seconds"), "{busy}");
    assert!(started.elapsed() < Duration::from_secs(5));
    // The loop's state change before it was stopped is kept.
    let (_, _) = run_in(&ctx, json!({ "code": "state.mark = 'x'; while (true) {}", "tab": 7 })).await;
    let (kept, _) = run_in(&ctx, json!({ "code": "state.mark", "tab": 7 })).await;
    assert_eq!(kept, "tab: 7\n\nx");

    // Mutations after the last host call also survive unsettled-promise termination, including nested objects and arrays.
    let (_, _) = run_in(
        &ctx,
        json!({ "code": "state.nested = { a: 1 }; state.nested.b = 2; state.list = [1]; state.list.push(2); await new Promise(() => {})", "tab": 7 }),
    )
    .await;
    let (nested, _) = run_in(&ctx, json!({ "code": "return { nested: state.nested, list: state.list, keys: Object.keys(state).sort() }", "tab": 7 })).await;
    assert!(
        nested.contains(r#""nested":{"a":1,"b":2}"#) && nested.contains(r#""list":[1,2]"#) && nested.contains(r#""mark""#),
        "{nested}"
    );

    let (slow, output) = run_in(&ctx, json!({ "code": "state.slow = 1; await new Promise((r) => setTimeout(r, 5000))", "timeoutMs": 200, "tab": 7 })).await;
    assert!(output.is_error && slow.contains("timed out after 200 ms"), "{slow}");
    let (kept, _) = run_in(&ctx, json!({ "code": "state.slow", "tab": 7 })).await;
    assert_eq!(kept, "tab: 7\n\n1");

    let memory = err("const a = [], chunk = 'x'.repeat(65536); for (let i = 0; i < 1e6; i++) a.push(chunk + i); return a.length").await;
    assert!(memory.contains("out of memory"), "{memory}");
    let deep = err("const f = (n) => f(n + 1); f(0)").await;
    assert!(deep.contains("stack") || deep.contains("RangeError") || deep.contains("InternalError"), "{deep}");
}

#[tokio::test]
async fn bring_to_front_calls_the_browser_and_reports_refusal_as_a_warning() {
    let (ctx, front) = front_context();
    let (text, output) = run_in(&ctx, json!({ "code": "await page.bringToFront(); return 'raised'", "tab": 7 })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.contains("raised"), "{text}");
    assert_eq!(*front.tabs.lock().unwrap(), vec![7], "the page's tab is used");

    *front.refusal.lock().unwrap() = Some(
        "browse blocked Page.bringToFront: it raises the user's browser window over their work; set OPENCODE_BROWSER_ALLOW_FOREGROUND=1 on the relay to allow it.".into(),
    );
    let (text, output) = run_in(&ctx, json!({ "code": "await page.bringToFront(); return 'completed'", "tab": 7 })).await;
    assert!(!output.is_error, "a refusal is a warning, not a script error: {text}");
    assert!(text.contains("completed"), "{text}");
    assert!(
        text.contains("Warnings:") && text.contains("page.bringToFront(): browse blocked Page.bringToFront") && text.contains("OPENCODE_BROWSER_ALLOW_FOREGROUND=1"),
        "{text}"
    );
    assert_eq!(front.tabs.lock().unwrap().len(), 2, "the refused call was still attempted");

    let (ctx, front) = front_context();
    let (text, output) = run_in(&ctx, json!({ "code": "await page.bringToFront(); return 'no tab'", "tab": null })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.contains("no tab") && !text.contains("Warnings:"), "{text}");
    assert!(front.tabs.lock().unwrap().is_empty(), "a page with no tab asks for nothing");
}

#[tokio::test]
async fn handoff_pauses_the_timeout() {
    let (text, output) = run_in(&context(), json!({ "code": "await browse.handoff({ ms: 600 }); return 'after'", "timeoutMs": 300 })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.starts_with("after") && text.contains("1 handoff"), "{text}");
}

#[tokio::test]
async fn page_pdf_passes_playwright_lengths_in_inches() {
    let (text, output) = run_in(
        &context(),
        json!({ "tab": 7, "code": "return await page.pdf({ path: 'a.pdf', width: '210mm', height: 960, margin: { top: '1in', left: '2.54cm' }, landscape: true })" }),
    )
    .await;
    assert!(!output.is_error, "{text}");
    let args: Value = serde_json::from_str(text.lines().find(|line| line.starts_with('{')).unwrap()).unwrap();
    assert_eq!(args["path"], "a.pdf");
    assert_eq!(args["tab"], 7);
    assert!((args["width"].as_f64().unwrap() - 210.0 / 25.4).abs() < 1e-9, "{args}");
    assert_eq!(args["height"].as_f64(), Some(10.0));
    assert_eq!((args["margin"]["top"].as_f64(), args["margin"]["left"].as_f64(), args["margin"].get("right")), (Some(1.0), Some(1.0), None));
    assert_eq!(args["landscape"], true);
    assert!(err("await page.pdf({})").await.contains("pass path"));
    assert!(err("await page.pdf({ path: 'a.pdf', width: 'wide' })").await.contains("width must be"));
}

#[tokio::test]
async fn click_delay_goes_to_click_as_delay_not_hold() {
    // click decides what a delay does (a hold only with the lab on); the script layer never sends a strict hold.
    let code = r##"
      const sent = (result) => [result.delay ?? null, result.hold ?? null]
      return [
        sent(await page.mouse.click(5, 6, { delay: 3100 })),
        sent(await page.locator("#b").click({ delay: 50.5 })),
        sent(await page.click("#b", { delay: 250 })),
        sent(await page.locator("#b").click()),
      ]
    "##;
    let (text, output) = run_in(&context(), json!({ "code": code, "tab": 7 })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.contains("[[3100,null],[50.5,null],[250,null],[null,null]]"), "{text}");
}

/// Records the args of every `wait_for` call.
struct WaitFor(Arc<std::sync::Mutex<Vec<Value>>>);

#[async_trait]
impl Tool for WaitFor {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "wait_for".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        self.0.lock().unwrap().push(args);
        Ok(ToolOutput::text("{}"))
    }
}

#[tokio::test]
async fn wait_for_url_matches_a_plain_string_whole_like_playwright() {
    // wait_for matches a plain url as a substring; a script's page.waitForURL makes a string without wildcards match
    // the whole URL, and leaves globs to wait_for.
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(WaitFor(calls.clone()))];
    let execute = crate::tools(&tools).remove(0);
    let code = r#"await page.waitForURL("https://app.example.com/a?b=(c)"); await page.waitForURL("**/next")"#;
    let output = execute.call(context(), json!({ "code": code, "tab": 7 })).await.unwrap();
    assert!(!output.is_error, "{:?}", output.content);
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0]["urlRegex"], r"^https://app\.example\.com/a\?b=\(c\)$", "{calls:?}");
    assert_eq!(calls[0].get("url"), None);
    assert_eq!((calls[1]["url"].as_str(), calls[1].get("urlRegex")), (Some("**/next"), None), "{calls:?}");
}

/// `tabs` lists tab 7 (an allowlist and a group), tab 9 (read-only) and tab 11 (no options) until they are closed;
/// `tabs` new and `navigate` record what they were asked for.
#[derive(Default)]
struct FakeTabs {
    calls: std::sync::Mutex<Vec<Value>>,
    closed: std::sync::Mutex<Vec<i64>>,
}

struct RestrictedTabs(&'static str, Arc<FakeTabs>);

#[async_trait]
impl Tool for RestrictedTabs {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.0.into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        if self.0 == "navigate" {
            self.1.calls.lock().unwrap().push(json!({ "navigate": args.clone() }));
            return Ok(ToolOutput::text(json!({ "tab": 10, "url": args["url"], "title": "T", "navigated": true }).to_string()));
        }
        if args["action"] == "new" {
            self.1.calls.lock().unwrap().push(args.clone());
            return Ok(ToolOutput::text(json!({ "tab": 8, "url": "about:blank", "title": "" }).to_string()));
        }
        if args["action"] == "close" {
            self.1.closed.lock().unwrap().extend(args["tab"].as_i64());
            return Ok(ToolOutput::text(json!({ "closed": [args["tab"]] }).to_string()));
        }
        let all = [
            json!({ "tab": 7, "url": "https://example.com/", "title": "Example", "lent": false, "busy": false, "group": "task", "allowedOrigins": ["example.com"], "keepOpen": true, "browser": "chrome-mac", "id": "work" }),
            json!({ "tab": 9, "url": "https://example.com/", "title": "Example", "lent": false, "busy": false, "readOnly": true, "allowedOrigins": ["example.com"] }),
            json!({ "tab": 11, "url": "https://example.com/", "title": "Example", "lent": false, "busy": false }),
        ];
        let closed = self.1.closed.lock().unwrap().clone();
        let tabs: Vec<Value> = all.into_iter().filter(|t| !closed.contains(&t["tab"].as_i64().unwrap())).collect();
        Ok(ToolOutput::text(json!({ "tabs": tabs }).to_string()))
    }
}

#[tokio::test]
async fn new_page_keeps_the_options_of_its_tab() {
    let run = |args: Value| async move {
        let fake = Arc::new(FakeTabs::default());
        let others: Vec<Arc<dyn Tool>> = vec![Arc::new(RestrictedTabs("tabs", fake.clone())), Arc::new(RestrictedTabs("navigate", fake.clone()))];
        let output = crate::tools(&others).pop().unwrap().call(context(), args).await.unwrap();
        let text = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None }).collect::<Vec<_>>().join("\n");
        let calls = std::mem::take(&mut *fake.calls.lock().unwrap());
        (text, output.is_error, calls)
    };
    let task = json!({ "action": "new", "group": "task", "allowedOrigins": ["example.com"], "keepOpen": true, "browser": "chrome-mac" });

    let (text, failed, calls) = run(json!({ "code": "const p = await context.newPage(); return String(p)", "tab": 7 })).await;
    assert!(!failed && text.contains("Page(tab 8)"), "{text}");
    assert_eq!(calls, vec![task.clone()], "the new page keeps its tab's options, not its id");

    let (text, failed, calls) = run(json!({ "code": "await browser.newPage({ group: 'other', keepOpen: false })", "tab": 7 })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![json!({ "action": "new", "group": "other", "allowedOrigins": ["example.com"], "keepOpen": false, "browser": "chrome-mac" })], "options given replace the inherited ones");

    let (text, failed, calls) = run(json!({ "code": "await context.newPage()" })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![json!({ "action": "new" })], "a run without a tab has nothing to inherit");

    // A read-only tab can't navigate, so a read-only new page opens on its first goto, at that URL.
    let (text, failed, calls) = run(json!({ "code": "const p = await context.newPage(); const before = String(p); await p.goto('https://example.com/b'); return before + ' ' + String(p)", "tab": 9 })).await;
    assert!(!failed && text.contains("Page(no tab yet) Page(tab 10)"), "{text}");
    assert_eq!(calls.len(), 1, "{calls:?}");
    let navigate = &calls[0]["navigate"];
    assert_eq!((navigate["url"].as_str(), navigate["readOnly"].as_bool(), navigate["allowedOrigins"].clone()), (Some("https://example.com/b"), Some(true), json!(["example.com"])), "{navigate}");
    assert!(navigate.get("tab").is_none(), "{navigate}");

    // After page.close() (the tab leaves the list) a new page still keeps the closed tab's options.
    let (text, failed, calls) = run(json!({ "code": "await page.close(); await context.newPage()", "tab": 7 })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![task.clone()]);
    let (text, failed, calls) = run(json!({ "code": "await page.close(); await context.newPage()", "tab": 11 })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![json!({ "action": "new" })], "a closed tab without options gives a plain page");

    // The run's tab is gone: newPage refuses rather than open a tab without its options, unless options are given.
    let (text, failed, _) = run(json!({ "code": "await context.newPage()", "tab": 5 })).await;
    assert!(failed && text.contains("tab is gone") && text.contains("{}"), "{text}");
    let (text, failed, calls) = run(json!({ "code": "await context.newPage({})", "tab": 5 })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![json!({ "action": "new" })]);
    let (text, failed, calls) = run(json!({ "code": "await context.newPage({ allowedOrigins: ['example.org'] })", "tab": 5 })).await;
    assert!(!failed, "{text}");
    assert_eq!(calls, vec![json!({ "action": "new", "allowedOrigins": ["example.org"] })]);
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "browse-script-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn missing_method_and_non_function_calls_are_named() {
    let dir = TempDir::new("issue558");
    std::fs::write(dir.0.join("a.txt"), "  hello  ").unwrap();
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![dir.0.clone()] };

    // #558 primary repro: files.read() without encoding returns Uint8Array, which has no .trim().
    let (read_trim, out) = run_in(&ctx, json!({ "code": "(await files.read('a.txt')).trim()" })).await;
    assert!(out.is_error, "{read_trim}");
    assert!(
        read_trim.contains("TypeError: (await files.read('a.txt')).trim is not a function"),
        "expected named callee error, got: {read_trim}"
    );

    let obj_lit = err("({}).foo()").await;
    assert!(obj_lit.contains("TypeError: ({}).foo is not a function"), "{obj_lit}");

    let num_call = err("const n = 5; n()").await;
    assert!(num_call.contains("TypeError: n is not a function"), "{num_call}");

    let member = err("const obj = {}; obj.missing()").await;
    assert!(member.contains("TypeError: obj.missing is not a function"), "{member}");

    let indexed = err("const arr = [1]; arr[0]()").await;
    assert!(indexed.contains("TypeError: arr[0] is not a function"), "{indexed}");

    let optional = err("({ foo: 5 }).foo?.()").await;
    assert!(optional.contains("TypeError: ({ foo: 5 }).foo is not a function"), "{optional}");

    let multiline = err("const x = 1;\nconst y = 2;\n({}).bar()").await;
    assert!(
        multiline.contains("TypeError: ({}).bar is not a function") && multiline.contains("execute.js:3"),
        "{multiline}"
    );

    // Chained calls followed by computed members must name the failing expression, not the leading call.
    let chained = err("const f = () => [1]; f()[0]()").await;
    assert!(
        chained.contains("TypeError: f()[0] is not a function"),
        "expected f()[0], got: {chained}"
    );

    let deep_chain = err("const a = () => ({ b: () => [1] }); a().b()[0]()").await;
    assert!(
        deep_chain.contains("TypeError: a().b()[0] is not a function"),
        "expected a().b()[0], got: {deep_chain}"
    );

    let iife_chain = err("(() => [1])()[0]()").await;
    assert!(
        iife_chain.contains("TypeError: (() => [1])()[0] is not a function"),
        "expected (() => [1])()[0], got: {iife_chain}"
    );
}

#[tokio::test]
async fn files_read_and_write_bytes_utf8_and_base64() {
    let dir = TempDir::new("files");
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![dir.0.clone()] };

    let code = r#"
      const p = await files.write("hello.txt", "hi 世界")
      const asUtf8 = await files.read("hello.txt", "utf8")
      const asBytes = await files.read("hello.txt")
      const asB64 = await files.read("hello.txt", "base64")
      await files.write("bin.dat", new Uint8Array([0, 1, 2, 255]))
      const binBytes = await files.read("bin.dat")
      const binB64 = await files.read("bin.dat", "base64")
      const shot = await browse.picture()
      await files.write("shot.png", shot)
      const shotB64 = await files.read("shot.png", "base64")
      return {
        hasPath: p === files.path("hello.txt"),
        hasDir: typeof files.dir === "string" && files.roots.length === 1,
        asUtf8,
        isUint8: asBytes instanceof Uint8Array,
        utf8Len: asBytes.length,
        asB64,
        binIsUint8: binBytes instanceof Uint8Array,
        binVals: Array.from(binBytes),
        binB64,
        shotB64,
      }
    "#;
    let (text, out) = run_in(&ctx, json!({ "code": code })).await;
    assert!(!out.is_error, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["hasPath"], true);
    assert_eq!(v["hasDir"], true);
    assert_eq!(v["asUtf8"], "hi 世界");
    assert_eq!(v["isUint8"], true);
    assert_eq!(v["utf8Len"], 9); // "hi " (3) + "世界" (6)
    assert_eq!(v["asB64"], "aGkg5LiW55WM");
    assert_eq!(v["binIsUint8"], true);
    assert_eq!(v["binVals"], json!([0, 1, 2, 255]));
    assert_eq!(v["binB64"], "AAEC/w==");
    assert_eq!(v["shotB64"], "iVBORw0KGgo=");
}

#[tokio::test]
async fn cancellation_and_abort_stops_running_script_promptly() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PendingTool {
        entered: Arc<tokio::sync::Notify>,
        dropped: Arc<AtomicUsize>,
    }
    struct DropFlag(Arc<AtomicUsize>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    #[async_trait]
    impl Tool for PendingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "hang".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
        }
        async fn call(&self, _ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
            let _flag = DropFlag(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let pending = PendingTool { entered: entered.clone(), dropped: dropped.clone() };
    let pending_exec = crate::tools(&[Arc::new(pending) as Arc<dyn Tool>]).pop().unwrap();
    // Drop the script future only once the pending tool owns its drop guard.
    tokio::select! {
        _ = pending_exec.call(context(), json!({ "code": "await browse.hang({})", "timeoutMs": 0 })) => panic!("script returned before cancellation"),
        result = tokio::time::timeout(Duration::from_secs(5), entered.notified()) => result.expect("pending tool never started"),
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while dropped.load(Ordering::SeqCst) != 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 1, "pending tool future must be dropped on cancellation");

    // Aborting a spawned task running a tight CPU loop must cancel promptly without blocking Tokio.
    let started = Instant::now();
    let handle = tokio::spawn({
        let tool = execute();
        async move {
            let _ = tool.call(context(), json!({ "code": "while (true) {}", "timeoutMs": 0 })).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    handle.abort();
    let err_res = handle.await.unwrap_err();
    assert!(err_res.is_cancelled(), "expected JoinError::is_cancelled");
    assert!(started.elapsed() < Duration::from_secs(1), "CPU loop abort took {:?}", started.elapsed());

    // Catastrophic regex backtracking must not stall overall timeoutMs or outer future cancellation.
    let tool = execute();
    let started = Instant::now();
    let regex_out = tool
        .call(context(), json!({ "code": r#"/(a+)+b/.test("a".repeat(23))"#, "timeoutMs": 80 }))
        .await
        .unwrap();
    assert!(regex_out.is_error, "expected timeout error");
    assert!(started.elapsed() < Duration::from_millis(600), "regex timeout stalled: {:?}", started.elapsed());

    let started = Instant::now();
    let regex_outer = tokio::time::timeout(
        Duration::from_millis(80),
        tool.call(context(), json!({ "code": r#"/(a+)+b/.test("a".repeat(23))"#, "timeoutMs": 0 })),
    )
    .await;
    assert!(regex_outer.is_err(), "outer timeout should return promptly during regex backtracking");
    assert!(started.elapsed() < Duration::from_millis(600), "outer regex cancel stalled: {:?}", started.elapsed());

    // clearTimeout cancels the underlying sleep so an otherwise unsettled promise is detected immediately.
    let started = Instant::now();
    let never = err("const t = setTimeout(() => {}, 60000); clearTimeout(t); await new Promise(() => {})").await;
    assert!(never.contains("nothing will ever settle"), "{never}");
    assert!(started.elapsed() < Duration::from_secs(1), "cancelled timer kept run alive: {:?}", started.elapsed());
}

#[tokio::test]
async fn cross_tab_promise_all_runs_concurrently_without_deadlock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SlowEcho {
        active: AtomicUsize,
        peak: AtomicUsize,
    }
    #[async_trait]
    impl Tool for SlowEcho {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "slow".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
        }
        async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolOutput::text(args.to_string()))
        }
    }

    let slow = Arc::new(SlowEcho { active: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
    let exec = crate::tools(&[slow.clone() as Arc<dyn Tool>]).pop().unwrap();
    let ctx = context();

    // 20 concurrent calls in Promise.all across two tabs: must run in parallel and respect MAX_INFLIGHT_TOOLS (16).
    let code = r#"
      const jobs = Array.from({ length: 20 }, (_, i) => browse.slow({ tab: i % 2 === 0 ? 7 : 8, idx: i }))
      const results = await Promise.all(jobs)
      return results.map((r) => r.idx)
    "#;
    let started = Instant::now();
    let out = exec.call(ctx.clone(), json!({ "code": code, "tab": 7 })).await.unwrap();
    let elapsed = started.elapsed();
    assert!(!out.is_error, "{out:?}");
    let peak = slow.peak.load(Ordering::SeqCst);
    assert!((4..=16).contains(&peak), "expected bounded parallel fan-out 4..=16, got peak={peak}");
    assert!(elapsed < Duration::from_millis(900), "Promise.all ran serially ({elapsed:?})");

    // Two concurrent execute calls on different tabs complete in parallel without deadlocking.
    let started = Instant::now();
    let (a, b) = tokio::join!(
        exec.call(ctx.clone(), json!({ "code": "const r = await browse.slow({ n: 1 }); state.a = r.n; return state.a", "tab": 7 })),
        exec.call(ctx.clone(), json!({ "code": "const r = await browse.slow({ n: 2 }); state.b = r.n; return state.b", "tab": 8 })),
    );
    assert!(!a.unwrap().is_error && !b.unwrap().is_error);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn console_logs_levels_and_caps() {
    let code = r#"
      console.log("one", 2, 3n)
      console.warn("careful")
      console.error(new TypeError("bad"))
      console.assert(false, "nope")
      return "ok"
    "#;
    let out = ok(code).await;
    assert!(out.contains("Console:\none 2 \"3\"\n[warn] careful\n[error] TypeError: bad\n[error] Assertion failed nope"), "{out}");

    let capped = ok("for (let i = 0; i < 205; i++) console.log(i); return 'ok'").await;
    assert!(capped.contains("… 5 more lines not shown"), "{capped}");
}

#[tokio::test]
async fn syntax_error_preserves_tab_and_state_without_claiming_closure() {
    let ctx = context();
    let (seeded, out) = run_in(&ctx, json!({ "code": "state.keep = 'yes'; return 1", "tab": 7 })).await;
    assert!(!out.is_error, "{seeded}");

    let (syntax, out) = run_in(&ctx, json!({ "code": "return (", "tab": 7 })).await;
    assert!(out.is_error, "{syntax}");
    assert!(syntax.starts_with("tab: 7\n"), "syntax error lost continuation tab: {syntax}");
    assert!(syntax.contains("SyntaxError"), "{syntax}");
    assert!(!syntax.contains("the page closed"), "syntax error falsely reported page closure: {syntax}");

    let (kept, out) = run_in(&ctx, json!({ "code": "state.keep", "tab": 7 })).await;
    assert!(!out.is_error, "{kept}");
    assert_eq!(kept, "tab: 7\n\nyes");
}

#[tokio::test]
async fn ordinary_async_function_wrapper_and_global_this_facade() {
    let expected = crate::engine::GLOBALS.len().to_string();
    assert_eq!(ok("arguments.length").await, expected);

    let globals_ok = ok(r#"
      const timerValue = await new Promise((resolve) => globalThis.setTimeout(() => resolve(42), 5))
      const t = globalThis.setTimeout(() => {}, 60000)
      globalThis.clearTimeout(t)
      return {
        sameSetTimeout: globalThis.setTimeout === setTimeout,
        sameClearTimeout: globalThis.clearTimeout === clearTimeout,
        sameSelf: globalThis.globalThis === globalThis,
        hasPage: globalThis.page === page,
        timerValue,
      }
    "#).await;
    let v: Value = serde_json::from_str(&globals_ok).unwrap();
    assert_eq!(v["sameSetTimeout"], true);
    assert_eq!(v["sameClearTimeout"], true);
    assert_eq!(v["sameSelf"], true);
    assert_eq!(v["hasPage"], true);
    assert_eq!(v["timerValue"], 42);

    let gfetch = err("await globalThis.fetch('https://example.com')").await;
    assert!(gfetch.contains("page.evaluate"), "{gfetch}");
}

#[tokio::test]
async fn pending_host_payload_quota_rejects_unbounded_queuing() {
    struct SlowTool;
    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "slow".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
        }
        async fn call(&self, _ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(ToolOutput::text("ok"))
        }
    }
    let exec = crate::tools(&[Arc::new(SlowTool) as Arc<dyn Tool>]).pop().unwrap();
    // Queue 20 concurrent calls each carrying ~512 KiB (> 8 MiB aggregate cap) without awaiting individually.
    let code = r#"
      const big = "x".repeat(512 * 1024)
      const jobs = Array.from({ length: 20 }, () => browse.slow({ data: big }))
      await Promise.all(jobs)
    "#;
    let out = exec.call(context(), json!({ "code": code, "timeoutMs": 5000 })).await.unwrap();
    let text = out.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
    assert!(out.is_error, "expected quota error, got: {text}");
    assert!(text.contains("exceed 8 MB limit"), "{text}");
}

#[tokio::test]
async fn script_tool_calls_see_the_callers_task_locals() {
    // The relay's own tools (tabs behind page.close() and context.newPage()) read the relay from a task-local the
    // relay sets around the execute call; a script's calls must run where it is set, sync and async alike.
    tokio::task_local! {
        static CALLER: u64;
    }
    struct ScopedTabs;
    #[async_trait]
    impl Tool for ScopedTabs {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "tabs".into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
        }
        async fn call(&self, _ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
            let caller = CALLER.try_with(|id| *id).map_err(|_| anyhow::anyhow!("called outside the caller's scope"))?;
            Ok(ToolOutput::text(json!({ "tabs": [], "caller": caller }).to_string()))
        }
    }
    let others: Vec<Arc<dyn Tool>> = vec![Arc::new(ScopedTabs)];
    let tool = crate::tools(&others).remove(0);
    let code = "const listed = await browse.tabs(); return { caller: listed.caller, pages: context.pages().length }";
    let output = CALLER.scope(42, tool.call(context(), json!({ "code": code }))).await.unwrap();
    let text = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None }).collect::<Vec<_>>().join("\n");
    assert!(!output.is_error, "{text}");
    assert!(text.contains(r#"{"caller":42,"pages":1}"#), "{text}");
}

#[tokio::test]
async fn a_target_error_keeps_the_page_outline_whole_and_last() {
    // The outline a target error ends with (Labs) is cut to its own size: the script's 3,000-character cap on errors
    // applies to the message and its stack frames, and the outline comes after them.
    let outline = (0..60).map(|i| format!("- button \"Item {i}\" [ref=e{i}]")).collect::<Vec<_>>().join("\n");
    let message = format!("No element matches selector \"#go\"{}{outline}", browse_page::MISS_HEADING);
    let code = format!("await browse.fail({{ message: {} }})", serde_json::to_string(&message).unwrap());
    let text = err(&code).await;
    assert!(text.contains("No element matches selector"), "{text}");
    assert!(text.ends_with("[ref=e59]"), "{text}");
    let (head, _) = text.split_once("The page now").unwrap();
    assert!(head.contains("execute.js:"), "{text}");
}

#[tokio::test]
async fn regex_quotes_and_double_angles_are_escaped_in_selectors() {
    // An unescaped quote opened a string for the selector parser and swallowed the chained ` >> nth=0`.
    let code = r##"
      return [
        String(page.getByRole("button", { name: /don't show/i }).first()),
        String(page.getByText(/a"b`c''d/).first()),
        String(page.locator("button").filter({ hasText: /x\'y>>z/ })),
        String(page.getByText(/don't/u)),
      ].join("\n")
    "##;
    let (text, output) = run_in(&context(), json!({ "code": code, "tab": 7 })).await;
    assert!(!output.is_error, "{text}");
    assert!(text.contains(r#"locator(internal:role=button[name=/don\'t show/i] >> nth=0)"#), "{text}");
    assert!(text.contains(r#"locator(internal:text=/a\"b\`c\'\'d/ >> nth=0)"#), "{text}");
    assert!(text.contains(r#"locator(button >> internal:has-text=/x\'y\>\>z/)"#), "{text}");
    assert!(text.contains(r#"locator(internal:text=/don't/u)"#), "{text}");
}
