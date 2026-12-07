//! Aria snapshots across frames. Each frame renders its own YAML with Playwright's renderer in the page, and the
//! relay splices a child frame's YAML under its iframe line: byte for byte what rendering the merged tree once
//! gives, without sending the tree to the relay and back. `BROWSE_ARIA_RENDER=relay` keeps the old path for one
//! release: frames return their JSON trees, the relay merges them and the page renders the whole tree.

use std::collections::HashMap;

use serde_json::Value;

/// Installed on the InjectedScript as `__renderFrame`: a frame's YAML, the line each iframe node renders on (left out
/// when the node reads as text, where a merged tree never showed the frame's content), and whether the tree is empty.
pub const RENDER_FRAME: &str = r#"function (json) {
  const lineToNode = new Map()
  const yaml = renderAriaSnapshotAsYaml(json, { lineToNode })
  const iframeLines = {}
  for (const [line, node] of lineToNode) {
    if (node.role === "iframe" && node.ref && node.text === undefined) iframeLines[node.ref] = line
  }
  return { yaml, iframeLines, empty: json.length === 0 }
}"#;

/// True when `BROWSE_ARIA_RENDER=relay` asks for the old path (frames send their trees, the page renders them merged).
pub fn relay_render() -> bool {
    std::env::var("BROWSE_ARIA_RENDER").is_ok_and(|mode| mode.trim() == "relay")
}

/// One frame's aria snapshot with its child frames already merged in.
pub enum FrameTree {
    /// The relay path: Playwright's JSON tree, rendered later by the page.
    Json(Value),
    /// This frame's YAML; `empty` when its tree has no nodes, so its iframe line stays as it was.
    Yaml { yaml: String, empty: bool },
}

impl FrameTree {
    /// Merges captured child frames (by iframe ref) into a frame's `ariaSnapshot` result.
    pub fn merge(mut snapshot: Value, children: HashMap<String, FrameTree>) -> FrameTree {
        if let Some(json) = snapshot.get_mut("json") {
            let mut json = json.take();
            let children: HashMap<String, Value> = children.into_iter().filter_map(|(r, c)| if let FrameTree::Json(v) = c { Some((r, v)) } else { None }).collect();
            merge_iframes(&mut json, &children);
            return FrameTree::Json(json);
        }
        let yaml = snapshot["yaml"].as_str().unwrap_or_default();
        let lines = snapshot["iframeLines"].as_object();
        let at: HashMap<usize, &str> = children
            .iter()
            .filter_map(|(reference, child)| match child {
                FrameTree::Yaml { yaml, empty: false } => Some((lines?.get(reference)?.as_u64()? as usize, yaml.as_str())),
                _ => None,
            })
            .collect();
        FrameTree::Yaml { yaml: splice(yaml, &at), empty: snapshot["empty"].as_bool().unwrap_or(false) }
    }
}

/// Puts child frames' YAML under their iframe lines (by line index), as the renderer draws an iframe node given the
/// child tree as its children: the line gains a colon, any children it had are replaced, and the child's lines are
/// indented one level deeper. Every rendered line is one node, so an iframe's old children are the lines after it
/// that are indented deeper.
pub fn splice(yaml: &str, at: &HashMap<usize, &str>) -> String {
    if at.is_empty() {
        return yaml.to_string();
    }
    let extra: usize = at.values().map(|child| child.len() + 64).sum();
    let mut out = String::with_capacity(yaml.len() + extra);
    let mut push = |line: &str, pad: usize, colon: bool| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.extend(std::iter::repeat_n(' ', pad));
        out.push_str(line);
        if colon {
            out.push(':');
        }
    };
    let lines: Vec<&str> = yaml.split('\n').collect();
    let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        let Some(child) = at.get(&(index - 1)) else {
            push(line, 0, false);
            continue;
        };
        let own = indent(line);
        push(line, 0, !line.ends_with(':'));
        while index < lines.len() && indent(lines[index]) > own {
            index += 1;
        }
        if !child.is_empty() {
            child.split('\n').for_each(|child_line| push(child_line, own + 2, false));
        }
    }
    out
}

/// The relay path: sets each captured child tree as its iframe node's children.
pub fn merge_iframes(node: &mut Value, children: &HashMap<String, Value>) {
    match node {
        Value::Array(items) => items.iter_mut().for_each(|item| merge_iframes(item, children)),
        Value::Object(object) => {
            if object.get("role").and_then(Value::as_str) == Some("iframe") {
                if let Some(reference) = object.get("ref").and_then(Value::as_str)
                    && let Some(child) = children.get(reference)
                    && child.as_array().map(|a| !a.is_empty()).unwrap_or(false)
                {
                    object.insert("children".into(), child.clone());
                }
                return;
            }
            if let Some(items) = object.get_mut("children") {
                merge_iframes(items, children);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Playwright's renderer, from the vendored InjectedScript, and `RENDER_FRAME` in QuickJS.
    struct Renderer {
        _runtime: rquickjs::Runtime,
        context: rquickjs::Context,
    }

    impl Renderer {
        fn new() -> Renderer {
            let source = crate::scripts::INJECTED;
            let start = source.find("// packages/isomorphic/yaml.ts").unwrap();
            let end = source.find("// packages/isomorphic/cssTokenizer.ts").unwrap();
            let runtime = rquickjs::Runtime::new().unwrap();
            let context = rquickjs::Context::full(&runtime).unwrap();
            context.with(|ctx| ctx.eval::<(), _>(format!("{}\nvar renderFrame = ({RENDER_FRAME});", &source[start..end])).unwrap());
            Renderer { _runtime: runtime, context }
        }

        fn eval(&self, code: String) -> Value {
            self.context.with(|ctx| {
                let text: String = ctx.eval(format!("JSON.stringify({code})")).unwrap_or_else(|_| panic!("{:?}", ctx.catch()));
                serde_json::from_str(&text).unwrap()
            })
        }

        /// The relay path: child trees merged into the JSON, then one render.
        fn legacy(&self, frame: &Frame) -> String {
            self.eval(format!("renderAriaSnapshotAsYaml({})", merged(frame))).as_str().unwrap().to_string()
        }

        /// Each frame renders itself, and the relay splices.
        fn per_frame(&self, frame: &Frame) -> String {
            match self.tree(frame) {
                FrameTree::Yaml { yaml, .. } => yaml,
                FrameTree::Json(_) => unreachable!(),
            }
        }

        fn tree(&self, frame: &Frame) -> FrameTree {
            let snapshot = self.eval(format!("renderFrame({})", frame.json));
            FrameTree::merge(snapshot, frame.children.iter().map(|(r, child)| (r.to_string(), self.tree(child))).collect())
        }
    }

    struct Frame {
        json: Value,
        children: Vec<(&'static str, Frame)>,
    }

    fn frame(json: Value, children: Vec<(&'static str, Frame)>) -> Frame {
        Frame { json, children }
    }

    fn merged(frame: &Frame) -> Value {
        let children = frame.children.iter().map(|(r, child)| (r.to_string(), merged(child))).collect();
        let mut json = frame.json.clone();
        merge_iframes(&mut json, &children);
        json
    }

    fn same(renderer: &Renderer, frame: &Frame) -> String {
        let legacy = renderer.legacy(frame);
        let per_frame = renderer.per_frame(frame);
        assert_eq!(per_frame, legacy);
        // The relay fallback merges the same way.
        let relay = FrameTree::merge(json!({ "json": frame.json }), frame.children.iter().map(|(r, c)| (r.to_string(), FrameTree::Json(merged(c)))).collect());
        assert!(matches!(relay, FrameTree::Json(json) if json == merged(frame)));
        per_frame
    }

    #[test]
    fn single_frame_matches_the_merged_render() {
        let renderer = Renderer::new();
        let page = json!([
            { "role": "banner", "children": [{ "role": "link", "name": "Home: start", "ref": "e1", "cursor": "pointer", "url": "/" }] },
            { "role": "main", "children": [
                { "role": "heading", "name": "Title", "level": 1, "ref": "e2", "text": "Title" },
                "Plain text",
                { "role": "textbox", "name": "Search", "ref": "e3", "placeholder": "Find - things" },
                { "role": "checkbox", "name": "yes", "checked": true, "ref": "e4" },
                { "role": "text", "text": "" }
            ] }
        ]);
        let yaml = same(&renderer, &frame(page.clone(), vec![]));
        assert!(yaml.starts_with("- banner:\n  - 'link \"Home: start\" [ref=e1] [cursor=pointer]':\n    - /url: /"), "{yaml}");
        assert_eq!(same(&renderer, &frame(json!([]), vec![])), "");
    }

    #[test]
    fn nested_iframes_match_the_merged_render() {
        let renderer = Renderer::new();
        let deep = frame(json!([{ "role": "link", "name": "Deep", "ref": "f2e1", "url": "/deep" }, { "role": "text", "text": "deep text" }]), vec![]);
        let child = frame(
            json!([
                { "role": "button", "name": "Pay", "ref": "f1e2" },
                { "role": "list", "children": [{ "role": "listitem", "children": [{ "role": "iframe", "ref": "f1e3" }] }] },
                { "role": "iframe", "ref": "f1e4" }
            ]),
            vec![("f1e3", deep), ("f1e4", frame(json!([]), vec![]))],
        );
        let page = json!([
            { "role": "main", "children": [
                { "role": "list", "children": [{ "role": "listitem", "children": [{ "role": "iframe", "ref": "e5", "active": true }] }] },
                { "role": "iframe", "ref": "e6", "children": ["fallback", { "role": "button", "name": "Old", "ref": "e7" }] },
                { "role": "iframe", "ref": "e8", "text": "fallback only" },
                { "role": "iframe", "ref": "e9", "cursor": "pointer" },
                { "role": "iframe", "ref": "e10" },
                { "role": "button", "name": "After", "ref": "e11" }
            ] },
            { "role": "iframe", "ref": "e12" }
        ]);
        let same_child = || frame(json!([{ "role": "button", "name": "Same", "ref": "f3e1" }]), vec![]);
        let blank = frame(json!([{ "role": "text", "text": "" }]), vec![]);
        let page = frame(page, vec![("e5", child), ("e6", same_child()), ("e8", same_child()), ("e9", blank), ("e12", same_child())]);
        let yaml = same(&renderer, &page);
        assert!(yaml.contains("\n      - iframe [active] [ref=e5]:\n        - button \"Pay\" [ref=f1e2]\n"), "{yaml}");
        assert!(yaml.contains("            - iframe [ref=f1e3]:\n              - link \"Deep\" [ref=f2e1]:\n"), "{yaml}");
        assert!(!yaml.contains("Old") && yaml.contains("- iframe [ref=e8]: fallback only") && yaml.contains("- iframe [ref=e9] [cursor=pointer]:\n"), "{yaml}");
        assert!(yaml.ends_with("\n- iframe [ref=e12]:\n  - button \"Same\" [ref=f3e1]"), "{yaml}");
    }

    #[test]
    fn child_refs_keep_their_frame_prefix() {
        let renderer = Renderer::new();
        let grandchild = frame(json!([{ "role": "button", "name": "Inner", "ref": "f2e1" }]), vec![]);
        let child = frame(json!([{ "role": "iframe", "ref": "f1e1" }, { "role": "link", "name": "x", "ref": "f1e2" }]), vec![("f1e1", grandchild)]);
        let page = frame(json!([{ "role": "iframe", "ref": "e1" }]), vec![("e1", child)]);
        let yaml = same(&renderer, &page);
        assert_eq!(yaml, "- iframe [ref=e1]:\n  - iframe [ref=f1e1]:\n    - button \"Inner\" [ref=f2e1]\n  - link \"x\" [ref=f1e2]");
        assert_eq!(crate::snapshot::rewrite_aria_refs(&yaml), "- iframe [ref=a1]:\n  - iframe [ref=f1a1]:\n    - button \"Inner\" [ref=f2a1]\n  - link \"x\" [ref=f1a2]");
    }

    #[test]
    fn labeled_iframes_match_after_labels_and_ref_rewrites() {
        let renderer = Renderer::new();
        let child = frame(json!([{ "role": "button", "name": "Pay", "ref": "f1e1" }]), vec![]);
        let page = frame(json!([{ "role": "main", "children": [{ "role": "iframe", "ref": "e2" }, { "role": "iframe", "ref": "e3" }] }]), vec![("e2", child)]);
        let mut labels = HashMap::new();
        labels.insert("e2".to_string(), ("Checkout".to_string(), "pay.example".to_string(), None));
        labels.insert("e3".to_string(), ("frame".to_string(), String::new(), Some("content not captured (snapshot deadline reached)".to_string())));
        let finish = |yaml: &str| crate::snapshot::rewrite_aria_refs(&crate::snapshot::label_iframes(yaml, &labels));
        let yaml = same(&renderer, &page);
        assert_eq!(finish(&yaml), finish(&renderer.legacy(&page)));
        assert_eq!(
            finish(&yaml),
            "- main:\n  - iframe \"Checkout\" [src=pay.example] [ref=a2]:\n    - button \"Pay\" [ref=f1a1]\n  - iframe \"frame\" [ref=a3]:\n    - ... content not captured (snapshot deadline reached)"
        );
    }
}
