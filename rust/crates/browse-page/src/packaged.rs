//! Fixed scripts that browse's own tools run in the isolated world (tab titles, screenshot labels, the handoff card,
//! the demonstration recorder). Each is a function in `js/packaged/<name>.js`, called with JSON arguments only.
//!
//! Drivers that refuse arbitrary isolated-world code (the Firefox WebExtension's content script) recognize a call
//! with [`parse_call`] and run their own packaged copy of the same file by name: `scripts/package-firefox.ts`
//! bundles every file in `js/packaged/`.

use serde_json::Value;

/// One packaged script: its name (the file stem) and its source, a function expression.
#[derive(Debug)]
pub struct Packaged {
    pub name: &'static str,
    pub source: &'static str,
}

macro_rules! packaged {
    ($ident:ident, $name:literal) => {
        pub const $ident: Packaged =
            Packaged { name: $name, source: include_str!(concat!("../js/packaged/", $name, ".js")).trim_ascii_end() };
    };
}

packaged!(TAB_INFO, "tab-info");
packaged!(LABELS, "labels");
packaged!(HANDOFF_INSTALL, "handoff-install");
packaged!(HANDOFF_WAIT, "handoff-wait");
packaged!(HANDOFF_REMOVE, "handoff-remove");
packaged!(DEMONSTRATE_INSTALL, "demonstrate-install");
packaged!(DEMONSTRATE_TAKE, "demonstrate-take");
packaged!(DEMONSTRATE_REMOVE, "demonstrate-remove");

/// Every packaged script.
pub const ALL: [&Packaged; 8] = [
    &TAB_INFO,
    &LABELS,
    &HANDOFF_INSTALL,
    &HANDOFF_WAIT,
    &HANDOFF_REMOVE,
    &DEMONSTRATE_INSTALL,
    &DEMONSTRATE_TAKE,
    &DEMONSTRATE_REMOVE,
];

impl Packaged {
    /// The expression that calls this script with `args`: `(<source>)(<json>, ...)`.
    pub fn call(&self, args: &[Value]) -> String {
        let args: Vec<String> = args.iter().map(Value::to_string).collect();
        format!("({})({})", self.source, args.join(", "))
    }
}

/// The packaged script and its JSON arguments, when `expression` is exactly a [`Packaged::call`]; None for anything
/// else, so no other code can ride along.
pub fn parse_call(expression: &str) -> Option<(&'static Packaged, Vec<Value>)> {
    ALL.into_iter().find_map(|script| {
        let rest = expression.strip_prefix('(')?.strip_prefix(script.source)?.strip_prefix(")(")?;
        let args = rest.strip_suffix(')')?;
        match serde_json::from_str::<Value>(&format!("[{args}]")).ok()? {
            Value::Array(values) => Some((script, values)),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn calls_round_trip() {
        for script in ALL {
            let args = vec![json!("demo-1"), json!("say \"hi\"\n)"), json!(15000)];
            let (found, parsed) = parse_call(&script.call(&args)).expect(script.name);
            assert_eq!(found.name, script.name);
            assert_eq!(parsed, args);
        }
        let (found, parsed) = parse_call(&TAB_INFO.call(&[])).unwrap();
        assert_eq!(found.name, "tab-info");
        assert!(parsed.is_empty());
    }

    #[test]
    fn rejects_anything_but_json_arguments() {
        let src = HANDOFF_REMOVE.source;
        for expression in [
            format!("({src})(alert(1))"),
            format!("({src})(\"a\"), alert(1)"),
            format!("({src})(\"a\")); alert((1)"),
            format!("({src}; alert(1))(\"a\")"),
            format!("({src})"),
            "[location.href, document.title]".to_string(),
        ] {
            assert!(parse_call(&expression).is_none(), "{expression}");
        }
    }

    #[test]
    fn names_are_unique_file_stems() {
        let mut names: Vec<&str> = ALL.iter().map(|s| s.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
    }
}
