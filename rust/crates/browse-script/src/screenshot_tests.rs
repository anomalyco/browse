//! Regression tests for `screenshot` results in `files.write` and `toString("base64")` (#801).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use browse_core::{Content, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};

use super::{FakeBrowser, TempDir};

struct FakeCapture(&'static str);

#[async_trait]
impl Tool for FakeCapture {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.0.into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let img = |data: &str, mime: &str| Content::Image { data: data.into(), mime_type: mime.into() };
        Ok(match self.0 {
            "screenshot" if args.get("path").is_some() => ToolOutput::text(
                json!({ "width": 120, "height": 80, "format": "png", "path": args["path"], "bytes": 8 }).to_string(),
            ),
            "screenshot" if args["empty"] == true => {
                ToolOutput::text(json!({ "width": 120, "height": 80, "format": "png" }).to_string())
            }
            "screenshot" if args["bare"] == true => {
                ToolOutput { content: vec![img("iVBORw0KGgo=", "image/png")], is_error: false, structured_content: None }
            }
            "screenshot" if args["textOnly"] == true => ToolOutput {
                content: vec![img("iVBORw0KGgo=", "image/png"), Content::Text { text: "\"ok\"".into() }],
                is_error: false,
                structured_content: None,
            },
            "screenshot" => {
                let (data, mime, fmt) = if args["selector"].is_string() {
                    ("AQIDBA==", "image/png", "png")
                } else if args["format"] == "jpeg" {
                    ("/9j/2w==", "image/jpeg", "jpeg")
                } else {
                    ("iVBORw0KGgo=", "image/png", "png")
                };
                let mut meta = json!({ "width": 120, "height": 80, "format": fmt });
                if args["labels"] == true {
                    meta["labels"] = json!([{ "label": 1, "role": "button", "text": "Go" }]);
                }
                ToolOutput {
                    content: vec![img(data, mime), Content::Text { text: meta.to_string() }],
                    is_error: false,
                    structured_content: None,
                }
            }
            "screenshot_diff" => ToolOutput {
                content: vec![
                    Content::Text {
                        text: json!({ "matches": false, "changedPixels": 3, "width": 120, "height": 80 }).to_string(),
                    },
                    img("AQIDBA==", "image/png"),
                ],
                is_error: false,
                structured_content: None,
            },
            _ => unreachable!(),
        })
    }
}

fn script_tool() -> Arc<dyn Tool> {
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(FakeCapture("screenshot")), Arc::new(FakeCapture("screenshot_diff"))];
    crate::tools(&tools).remove(0)
}

async fn run(ctx: &ToolContext, code: &str) -> (String, ToolOutput) {
    let output = script_tool().call(ctx.clone(), json!({ "code": code, "tab": 7 })).await.unwrap();
    let text = output
        .content
        .iter()
        .filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None })
        .collect::<Vec<_>>()
        .join("\n");
    (text, output)
}

#[tokio::test]
async fn screenshot_writes_bytes_and_supports_base64() {
    let dir = TempDir::new("shot-write");
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![dir.0.clone()] };

    let code = r##"
      const shot = await page.screenshot()
      await files.write("page.png", shot)
      await files.write("ctrl.png", shot.image)

      const loc = await page.locator("#box").screenshot()
      await files.write("loc.png", loc)

      const jpg = await browse.screenshot({ format: "jpeg" })
      await files.write("shot.jpg", jpg)

      const bare = await browse.screenshot({ bare: true })
      await files.write("bare.png", bare)

      const textWrapped = await browse.screenshot({ textOnly: true })
      await files.write("wrapped.png", textWrapped)

      const rawLabeled = await browse.screenshot({ labels: true })
      await files.write("raw-labeled.png", rawLabeled)

      const labeled = await screenshotWithLabels()
      await files.write("labeled.json", labeled)

      // Patching toString does not redirect bytes written or base64 read from the private image slot.
      const patched = await page.screenshot()
      patched.image.toString = () => "bad"
      const patchedB64 = patched.toString("base64")
      patched.toString = () => "bad"
      await files.write("patched.png", patched)

      state.shot = shot
      return {
        pageB64: await files.read("page.png", "base64"),
        ctrlB64: await files.read("ctrl.png", "base64"),
        toB64: shot.toString("base64"),
        toStr: shot.toString(),
        tag: Object.prototype.toString.call(shot),
        keys: Object.keys(shot),
        json: JSON.stringify(shot),
        meta: { w: shot.width, h: shot.height, f: shot.format, mime: shot.image.mimeType },
        locB64: await files.read("loc.png", "base64"),
        locToB64: loc.toString("base64"),
        jpgB64: await files.read("shot.jpg", "base64"),
        jpgToB64: jpg.toString("base64"),
        jpgMeta: { f: jpg.format, mime: jpg.image.mimeType },
        bareB64: await files.read("bare.png", "base64"),
        wrappedB64: await files.read("wrapped.png", "base64"),
        rawLabeledB64: await files.read("raw-labeled.png", "base64"),
        rawLabelCount: rawLabeled.labels.length,
        labeledJson: JSON.parse(await files.read("labeled.json", "utf8")),
        patchedB64,
        patchedFileB64: await files.read("patched.png", "base64"),
      }
    "##;
    let (text, out) = run(&ctx, code).await;
    assert!(!out.is_error, "{text}");
    let v: Value = serde_json::from_str(text.strip_prefix("tab: 7\n\n").unwrap()).unwrap();
    assert_eq!(v["pageB64"], "iVBORw0KGgo=");
    assert_eq!(v["ctrlB64"], "iVBORw0KGgo=");
    assert_eq!(v["toB64"], "iVBORw0KGgo=");
    assert_eq!(v["toStr"], "[image image/png, 9 bytes]");
    assert_eq!(v["tag"], "[object Object]");
    assert_eq!(v["keys"], json!(["width", "height", "format", "image"]));
    assert_eq!(
        v["json"],
        r#"{"width":120,"height":80,"format":"png","image":{"type":"image","mimeType":"image/png","size":9}}"#
    );
    assert_eq!(v["meta"], json!({ "w": 120, "h": 80, "f": "png", "mime": "image/png" }));
    assert_eq!(v["locB64"], "AQIDBA==");
    assert_eq!(v["locToB64"], "AQIDBA==");
    assert_eq!(v["jpgB64"], "/9j/2w==");
    assert_eq!(v["jpgToB64"], "/9j/2w==");
    assert_eq!(v["jpgMeta"], json!({ "f": "jpeg", "mime": "image/jpeg" }));
    assert_eq!(v["bareB64"], "iVBORw0KGgo=");
    assert_eq!(v["wrappedB64"], "iVBORw0KGgo=");
    assert_eq!(v["rawLabeledB64"], "iVBORw0KGgo=");
    assert_eq!(v["rawLabelCount"], 1);
    assert_eq!(v["labeledJson"]["labelCount"], 1);
    assert_eq!(v["labeledJson"]["size"], 9);
    assert_eq!(v["patchedB64"], "iVBORw0KGgo=");
    assert_eq!(v["patchedFileB64"], "iVBORw0KGgo=");
}

#[tokio::test]
async fn screenshot_diff_and_plain_objects_stay_json() {
    let dir = TempDir::new("shot-plain");
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![dir.0.clone()] };

    let code = r#"
      const shot = await page.screenshot()
      const diff = await screenshotDiff({ baseline: "base.png" })
      await files.write("diff.json", diff)
      await files.write("diff.png", diff.image)
      await files.write("diff-raw.json", await browse.screenshot_diff({ baseline: "base.png" }))
      await files.write("diff-camel.json", await browse.screenshotDiff({ baseline: "base.png" }))

      const wrapped = { width: 120, height: 80, image: shot.image }
      await files.write("wrapped.json", wrapped)

      const fake = { image: { type: "image", mimeType: "image/png", size: 9 } }
      await files.write("fake.json", fake)

      const spread = { ...shot }
      await files.write("spread.json", spread)

      const child = Object.create(shot)
      await files.write("child.json", child)
      let childB64Err = ""
      try { child.toString("base64") } catch (e) { childB64Err = e.name + ": " + e.message }

      await files.write("num.json", 42)
      await files.write("bool.json", false)
      let nullErr = ""
      try { await files.write("null.json", null) } catch (e) { nullErr = e.name + ": " + e.message }

      return {
        diffJson: JSON.parse(await files.read("diff.json", "utf8")),
        diffToStr: diff.toString("base64"),
        diffPngB64: await files.read("diff.png", "base64"),
        diffRawJson: JSON.parse(await files.read("diff-raw.json", "utf8")),
        diffCamelJson: JSON.parse(await files.read("diff-camel.json", "utf8")),
        wrappedJson: JSON.parse(await files.read("wrapped.json", "utf8")),
        fakeJson: JSON.parse(await files.read("fake.json", "utf8")),
        spreadJson: JSON.parse(await files.read("spread.json", "utf8")),
        spreadHasToString: Object.prototype.hasOwnProperty.call(spread, "toString"),
        childJson: await files.read("child.json", "utf8"),
        childToStr: child.toString(),
        childB64Err,
        num: await files.read("num.json", "utf8"),
        bool: await files.read("bool.json", "utf8"),
        nullErr,
      }
    "#;
    let (text, out) = run(&ctx, code).await;
    assert!(!out.is_error, "{text}");
    let v: Value = serde_json::from_str(text.strip_prefix("tab: 7\n\n").unwrap()).unwrap();
    assert_eq!(v["diffJson"]["matches"], false);
    assert_eq!(v["diffJson"]["image"]["type"], "image");
    assert_eq!(v["diffToStr"], "[object Object]");
    assert_eq!(v["diffPngB64"], "AQIDBA==");
    assert_eq!(v["diffRawJson"]["matches"], false);
    assert_eq!(v["diffCamelJson"]["changedPixels"], 3);
    assert_eq!(v["wrappedJson"]["image"]["size"], 9);
    assert_eq!(v["fakeJson"]["image"]["size"], 9);
    assert_eq!(v["spreadJson"]["width"], 120);
    assert_eq!(v["spreadHasToString"], false);
    assert_eq!(v["childJson"], "{}");
    assert_eq!(v["childToStr"], "[object Object]");
    assert!(v["childB64Err"].as_str().unwrap().contains("TypeError"), "{v}");
    assert_eq!(v["num"], "42");
    assert_eq!(v["bool"], "false");
    assert!(v["nullErr"].as_str().unwrap().contains("files.write needs a string, bytes or an image"), "{v}");
}

#[tokio::test]
async fn screenshot_without_image_or_evicted_fails_without_writing() {
    let dir = TempDir::new("shot-err");
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![dir.0.clone()] };

    let code = r##"
      async function catchErr(fn) {
        try { await fn(); return null } catch (e) { return e.name + ": " + e.message }
      }
      await files.write("keep.png", "orig")

      const saved = await page.screenshot({ path: "saved.png" })
      const savedWrite = await catchErr(() => files.write("keep.png", saved))
      const savedB64 = await catchErr(() => saved.toString("base64"))
      await files.write("saved-meta.json", JSON.stringify(saved))
      const savedInjected = await page.screenshot({ path: "saved.png" })
      savedInjected.image = (await page.screenshot()).image
      const savedInjectedWrite = await catchErr(() => files.write("injected.png", savedInjected))
      const savedInjectedB64 = await catchErr(() => savedInjected.toString("base64"))

      const empty = await browse.screenshot({ empty: true })
      const emptyWrite = await catchErr(() => files.write("empty.png", empty))
      const emptyB64 = await catchErr(() => empty.toString("base64"))

      const deleted = await page.screenshot()
      delete deleted.image
      const delWrite = await catchErr(() => files.write("del.png", deleted))
      const delB64 = await catchErr(() => deleted.toString("base64"))

      const nulled = await page.screenshot()
      nulled.image = null
      const nullWrite = await catchErr(() => files.write("nulled.png", nulled))

      const swapped = await page.screenshot()
      swapped.image = (await page.locator("#box").screenshot()).image
      const swapWrite = await catchErr(() => files.write("swap.png", swapped))
      const swapB64 = await catchErr(() => swapped.toString("base64"))

      const detached = (await page.screenshot()).toString
      const detachedErr = await catchErr(() => detached("base64"))

      const first = await page.screenshot()
      for (let i = 0; i < 35; i++) await page.screenshot()
      const evictedWrite = await catchErr(() => files.write("old.png", first))
      const evictedB64 = await catchErr(() => first.toString("base64"))

      return {
        keep: await files.read("keep.png", "utf8"),
        savedWrite,
        savedB64,
        savedStr: saved.toString(),
        savedMeta: JSON.parse(await files.read("saved-meta.json", "utf8")),
        savedInjectedWrite,
        savedInjectedB64,
        emptyWrite,
        emptyB64,
        delWrite,
        delB64,
        nullWrite,
        swapWrite,
        swapB64,
        detachedErr,
        evictedWrite,
        evictedB64,
        absent: ["empty.png", "del.png", "nulled.png", "swap.png", "old.png", "injected.png"].map((n) => files.path(n)),
      }
    "##;
    let (text, out) = run(&ctx, code).await;
    assert!(!out.is_error, "{text}");
    let v: Value = serde_json::from_str(text.strip_prefix("tab: 7\n\n").unwrap()).unwrap();
    assert_eq!(v["keep"], "orig");
    let saved_write = v["savedWrite"].as_str().unwrap();
    assert!(saved_write.contains("saved.png") && saved_write.contains("omit path") && saved_write.contains("JSON.stringify"), "{saved_write}");
    assert!(v["savedB64"].as_str().unwrap().contains("saved.png"), "{v}");
    assert_eq!(v["savedStr"], "[object Object]");
    assert_eq!(v["savedMeta"]["path"], "saved.png");
    assert!(v["emptyWrite"].as_str().unwrap().contains("no image") && v["emptyWrite"].as_str().unwrap().contains("JSON.stringify"), "{v}");
    assert!(v["emptyB64"].as_str().unwrap().contains("no image"), "{v}");
    assert!(v["delWrite"].as_str().unwrap().contains("no image"), "{v}");
    assert!(v["savedInjectedWrite"].as_str().unwrap().contains("saved.png"), "{v}");
    assert!(v["savedInjectedB64"].as_str().unwrap().contains("saved.png"), "{v}");
    assert!(v["delB64"].as_str().unwrap().contains("no image"), "{v}");
    assert!(v["nullWrite"].as_str().unwrap().contains("no image"), "{v}");
    assert!(v["swapWrite"].as_str().unwrap().contains("replaced") && v["swapWrite"].as_str().unwrap().contains("JSON.stringify"), "{v}");
    assert!(v["swapB64"].as_str().unwrap().contains("replaced"), "{v}");
    assert!(v["detachedErr"].as_str().unwrap().contains("TypeError"), "{v}");
    assert!(v["evictedWrite"].as_str().unwrap().contains("evicted"), "{v}");
    assert!(v["evictedB64"].as_str().unwrap().contains("evicted"), "{v}");
    for path in v["absent"].as_array().unwrap() {
        assert!(!Path::new(path.as_str().unwrap()).exists(), "should not have written {path}");
    }
}

#[tokio::test]
async fn returning_screenshot_still_attaches_image() {
    let ctx = ToolContext { browser: Arc::new(FakeBrowser::default()), file_roots: vec![] };
    for (code, expected_b64) in [
        ("return await page.screenshot()", "iVBORw0KGgo="),
        (r##"return await page.locator("#box").screenshot()"##, "AQIDBA=="),
        ("return await browse.screenshot()", "iVBORw0KGgo="),
        (r#"return await screenshotDiff({ baseline: "base.png" })"#, "AQIDBA=="),
    ] {
        let (text, out) = run(&ctx, code).await;
        assert!(!out.is_error, "{code}: {text}");
        assert!(!text.contains("Warnings:"), "{code}: {text}");
        assert_eq!(out.content.len(), 2, "{code}: {text}");
        let body: Value = serde_json::from_str(text.strip_prefix("tab: 7\n\n").unwrap()).unwrap();
        assert_eq!(body["width"], 120, "{code}: {body}");
        assert_eq!(body["height"], 80, "{code}: {body}");
        assert_eq!(body["image"]["type"], "image", "{code}: {body}");
        assert!(
            matches!(out.content.get(1), Some(Content::Image { data, mime_type }) if data == expected_b64 && mime_type == "image/png"),
            "{code}: {:?}",
            out.content
        );
    }
}