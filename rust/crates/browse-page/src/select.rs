//! `<select>` tool and keyboard/DOM option-selection helpers.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use browse_core::{Arg as DriverArg, ToolContext, ToolOutput};
use serde_json::{Value, json};

use crate::aftermath::AfterOptions;
use crate::input::Input;
use crate::page::{Element, v};
use crate::target::{self, ResolveOptions, Spec};
use crate::tools::{ACTION_TIMEOUT_MS, Ctx, open_input, run_action, str_arg, target_label, timeout_arg};

/// Maximum characters typed for native `<select>` prefix type-ahead.
const MAX_TYPEAHEAD_PREFIX: usize = 8;

pub(crate) async fn select_options(c: &Ctx, element: &Element, options: &[Value], timeout: Duration) -> Result<Value> {
    // Options that load late get a short wait; a select whose options are all there fails fast with them listed.
    let deadline = Instant::now() + timeout.min(Duration::from_millis(500));
    loop {
        // Check enabled via checkStates (in ffext-helpers-v1) before mutating, so older Firefox add-ons whose
        // selectOptions lacks the :disabled guard never change or clear a disabled select (e.g. values: []).
        match c.page.call_element(element, "checkStates", vec![v(["enabled"])], true).await?.as_str() {
            Some("ok") => {}
            Some("enabled") if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            Some("enabled") => bail!("The select is disabled"),
            Some("notconnected") => bail!("The select was removed from the page"),
            other => bail!("Could not verify whether the select is enabled ({other:?})"),
        }
        let result = c.page.call_element(element, "selectOptions", vec![v(options)], true).await?;
        match result.as_str() {
            Some("error:optionsnotfound") if Instant::now() < deadline => {}
            Some("error:optionsnotfound") => {
                let available = c.page.call_element(element, "optionLabels", vec![], true).await.unwrap_or(Value::Null);
                let listed: Vec<String> = available
                    .as_array()
                    .map(|a| a.iter().map(|o| {
                        let (value, label) = (o["value"].as_str().unwrap_or(""), o["label"].as_str().unwrap_or(""));
                        let disabled = if o["disabled"] == true { " (disabled)" } else { "" };
                        if value == label { format!("{label:?}{disabled}") } else { format!("{label:?} (value {value:?}){disabled}") }
                    }).collect())
                    .unwrap_or_default();
                let wanted: Vec<String> = options.iter().map(|o| o.as_object().and_then(|m| m.values().next()).map(Value::to_string).unwrap_or_default()).collect();
                if listed.is_empty() {
                    bail!("No option matches {}; the select has no options", wanted.join(", "));
                }
                bail!("No option matches {}. Options: {}", wanted.join(", "), listed.join(", "));
            }
            Some("error:optionnotenabled") => bail!("The option is disabled"),
            Some("error:notconnected") => bail!("The select was removed from the page"),
            _ => return Ok(result),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Reads a `<select>`: whether it is a single select, its current index, and each option's value and state. None
/// when the element is not a select or cannot be read, so the caller sets the option directly instead.
///
/// Kept verbatim to match `browse-ffext`'s `is_select_state_declaration` allowlist.
async fn select_state(c: &Ctx, element: &Element) -> Option<Value> {
    const DECLARATION: &str = r#"function (element) {
        if (!(element instanceof HTMLSelectElement)) return null;
        return {
            multiple: element.multiple,
            disabled: element.matches(":disabled"),
            selectedIndex: element.selectedIndex,
            options: Array.from(element.options).map((option, index) => ({
                index,
                value: option.value,
                label: option.label,
                disabled: option.disabled || !!(option.parentElement && option.parentElement.nodeName === "OPTGROUP" && option.parentElement.disabled),
                hidden: !!option.hidden,
            })),
        };
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    c.page.call_helpers_fn(&element.frame, DECLARATION, &args, true, false).await.ok().filter(Value::is_object)
}

/// The index of the first option `wanted` names, matching as selectOptions does (value, label, index).
fn option_index(state: &Value, wanted: &Value) -> Option<usize> {
    let entries = state["options"].as_array()?;
    let normalize = |text: &str| {
        let stripped: String = text.chars().filter(|&c| c != '\u{200b}' && c != '\u{00ad}').collect();
        stripped
            .split(|c: char| c.is_whitespace() || c == '\u{feff}')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let index = wanted.get("index").and_then(Value::as_u64);
    let value = wanted.get("value").and_then(Value::as_str);
    let label = wanted.get("label").and_then(Value::as_str);
    let value_or_label = wanted.get("valueOrLabel").and_then(Value::as_str);
    entries.iter().position(|option| {
        let has_label = option["label"].as_str().unwrap_or("");
        let matches_label = |text: &str| has_label == text || normalize(has_label) == normalize(text);
        if index.is_some_and(|index| option["index"].as_u64() != Some(index)) {
            return false;
        }
        if let Some(value) = value
            && option["value"].as_str() != Some(value)
        {
            return false;
        }
        if let Some(label) = label
            && !matches_label(label)
        {
            return false;
        }
        if let Some(text) = value_or_label
            && option["value"].as_str() != Some(text)
            && !matches_label(text)
        {
            return false;
        }
        true
    })
}

/// Whether `element` is a single-select drop-down (`size <= 1`, not a listbox) and the browser supports `:open`
/// (Chromium 133+; earlier versions throw `SyntaxError`). Called only on native-keyboard drivers so `select_state`
/// stays verbatim for `browse-ffext`'s allowlist.
async fn is_dropdown_select(c: &Ctx, element: &Element) -> bool {
    const DECLARATION: &str = r#"function (element) {
        if (!(element instanceof HTMLSelectElement) || element.multiple || element.size > 1) return false;
        try {
            element.matches(":open");
            return true;
        } catch {
            return false;
        }
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    c.page
        .call_helpers_fn(&element.frame, DECLARATION, &args, false, false)
        .await
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Whether `element`'s frame is still on the document that produced `element`.
fn same_document(c: &Ctx, element: &Element) -> bool {
    c.page
        .frame(&element.frame)
        .is_some_and(|frame| frame.generation == element.handle.document.0)
}

/// Whether `element` is still connected in its original document with its `<select>` picker open (`select:open`,
/// Chromium 133+). Returns `false` when closed, detached, unsupported, or on a different document. Called only on
/// native-keyboard drivers so `select_state` stays verbatim for `browse-ffext`'s allowlist.
async fn is_select_open(c: &Ctx, element: &Element) -> bool {
    if !same_document(c, element) {
        return false;
    }
    const DECLARATION: &str = r#"function (element) {
        try {
            return element instanceof HTMLSelectElement && element.isConnected && element.ownerDocument === document && element.matches(":open");
        } catch {
            return false;
        }
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    let open = c
        .page
        .call_helpers_fn(&element.frame, DECLARATION, &args, false, false)
        .await
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    open && same_document(c, element)
}

/// Dismisses an open `<select>` picker with `Escape` when no blocking dialog is showing and the picker is still open
/// on the same document.
async fn close_if_open(c: &Ctx, input: &mut Input<'_>, element: &Element) {
    if c.page.blocking_dialog().is_none() && is_select_open(c, element).await {
        let _ = input.press("Escape").await;
    }
}

/// Whether `navigator.platform` positively identifies a non-macOS platform. Unknown (`None`) or blank values return
/// `false` so a failed or timed-out probe never opens a native macOS `<select>` popup via arrow keys.
fn is_known_non_mac_platform(platform: Option<&str>) -> bool {
    platform.is_some_and(|p| {
        let trimmed = p.trim();
        !trimmed.is_empty() && !trimmed.to_ascii_lowercase().contains("mac")
    })
}

/// Focuses the select and says whether it now has focus; None when it cannot be focused (removed, disabled, hidden).
async fn focus_select(c: &Ctx, element: &Element) -> Option<bool> {
    c.page.call_element(element, "focus", vec![], true).await.ok()?;
    c.page.call_element(element, "isFocused", vec![], false).await.ok()?.as_bool()
}

/// Normalizes an `<option>` label the way browser type-ahead compares it: trimmed, whitespace runs collapsed to a
/// single space, and ASCII-lowercased.
fn normalize_typeahead_label(option: &Value) -> Option<String> {
    let label = option["label"].as_str()?;
    let normalized = label.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

/// Conservatively reports whether normalized `other` could match ASCII `prefix` under case- and accent-folding
/// type-ahead (such as Blink's `StartsWithIgnoringCaseAndAccents`). Any non-ASCII character in `other` reached before
/// a strictly-different ASCII character counts as a potential collision (covering accents, combining marks, `ß`, `Æ`).
fn may_match_typeahead_prefix(other: &str, prefix: &str) -> bool {
    let mut other_chars = other.chars();
    for p in prefix.chars() {
        match other_chars.next() {
            None => return false,
            Some(o) if !o.is_ascii() => return true,
            Some(o) if o != p => return false,
            Some(_) => {}
        }
    }
    true
}

/// Returns the shortest unique ASCII prefix (up to [`MAX_TYPEAHEAD_PREFIX`] chars, alphanumeric plus single interior
/// spaces) of the target option's label among enabled, visible options. A single-character prefix selects it without
/// opening a native popup or firing intermediate change events; longer prefixes resolve colliding first letters via
/// the browser's native type-ahead. All-identical multi-character prefixes (such as `"aa"`) are skipped because
/// browsers treat repeated identical keys as cycling through matches rather than prefix matching.
fn unique_typeahead_prefix(entries: &[Value], target_index: usize) -> Option<String> {
    let target = normalize_typeahead_label(entries.get(target_index)?)?;
    let others: Vec<String> = entries
        .iter()
        .enumerate()
        .filter(|(i, option)| {
            *i != target_index
                && option["disabled"].as_bool() != Some(true)
                && option["hidden"].as_bool() != Some(true)
        })
        .filter_map(|(_, option)| normalize_typeahead_label(option))
        .collect();
    let mut prefix = String::new();
    for ch in target.chars().take(MAX_TYPEAHEAD_PREFIX) {
        if !(ch.is_ascii_alphanumeric() || (ch == ' ' && !prefix.is_empty() && !prefix.ends_with(' '))) {
            return None;
        }
        prefix.push(ch);
        if prefix.len() > 1 && prefix.bytes().all(|b| b == prefix.as_bytes()[0]) {
            continue;
        }
        if !others.iter().any(|other| may_match_typeahead_prefix(other, &prefix)) {
            return Some(prefix);
        }
    }
    None
}

/// Selects a single option with trusted key presses without firing intermediate `change` events: unique first-letter
/// type-ahead on all platforms, then a single arrow press on Linux/Windows, then (for non-macOS native-keyboard
/// drop-downs with `size <= 1`) opening the popup with `Alt+ArrowDown`, typing the shortest unique ASCII prefix, and
/// committing once with `Enter`. Returns `None` when `selectOptions` should set the option directly instead.
pub(crate) async fn select_by_key(c: &Ctx, input: &mut Input<'_>, element: &Element, options: &[Value]) -> Result<Option<Value>> {
    if !input.human() || options.len() != 1 {
        return Ok(None);
    }
    let Some(state) = select_state(c, element).await else { return Ok(None) };
    if state["multiple"].as_bool() != Some(false) || state["disabled"].as_bool() == Some(true) {
        return Ok(None);
    }
    let Some(target_index) = option_index(&state, &options[0]) else { return Ok(None) };
    let Some(entries) = state["options"].as_array() else { return Ok(None) };
    let Some(target) = entries.get(target_index) else { return Ok(None) };
    // A disabled or hidden option is not reachable with the keyboard (selectOptions reports the disabled one).
    if target["disabled"].as_bool() == Some(true) || target["hidden"].as_bool() == Some(true) {
        return Ok(None);
    }
    let current_index = state["selectedIndex"].as_i64().unwrap_or(-1);
    let delta = target_index as i64 - current_index;
    if delta == 0 {
        // Older Firefox add-ons report element.disabled in selectState, missing a disabled ancestor fieldset.
        if c.page.call_element(element, "checkStates", vec![v(["enabled"])], true).await?.as_str() != Some("ok") {
            return Ok(None);
        }
        return Ok(Some(json!([target["value"].clone()])));
    }
    let prefix = unique_typeahead_prefix(entries, target_index);
    if let Some(single) = prefix.as_deref()
        && single.len() == 1
    {
        if focus_select(c, element).await != Some(true) {
            return Ok(None);
        }
        input.type_text(single, 0.0).await?;
        return Ok(key_landed(c, element, target_index).await.then(|| json!([target["value"].clone()])));
    }
    // On macOS, ArrowDown/Up on a closed `<select>` opens the native popup menu instead of moving `selectedIndex`.
    // Require a positively identified non-macOS platform because `!input.mac()` is also true when probing failed.
    // Arrow keys skip options that are disabled or hidden; take the arrow path when one press lands directly on the
    // target so pages with onchange handlers never see intermediate values.
    let non_mac = !input.mac() && is_known_non_mac_platform(c.page.platform().as_deref());
    if non_mac {
        let (first, last, key) = if delta > 0 {
            (current_index + 1, target_index as i64, "ArrowDown")
        } else {
            (target_index as i64, current_index - 1, "ArrowUp")
        };
        let steps = (first..=last)
            .filter(|index| {
                entries
                    .get(*index as usize)
                    .is_some_and(|option| option["disabled"].as_bool() != Some(true) && option["hidden"].as_bool() != Some(true))
            })
            .count();
        if steps == 1 {
            if focus_select(c, element).await != Some(true) {
                return Ok(None);
            }
            input.press(key).await?;
            return Ok(key_landed(c, element, target_index).await.then(|| json!([target["value"].clone()])));
        }
    }
    // Open the drop-down before typing a multi-character prefix so intermediate letters move the highlight without
    // firing `change` (which could navigate an `onchange` jump menu to an earlier colliding option). Never open a
    // popup on macOS/unknown platforms, `firefox-ext` (`!native_keyboard()`), or `size > 1` listboxes.
    if let Some(prefix) = prefix
        && non_mac
        && c.page.driver().native_keyboard()
        && is_dropdown_select(c, element).await
    {
        if focus_select(c, element).await != Some(true) {
            return Ok(None);
        }
        if let Err(err) = input.press("Alt+ArrowDown").await {
            close_if_open(c, input, element).await;
            return Err(err);
        }
        // Background tabs and `preventDefault()` handlers leave the `<select>` closed; confirm `:open` on the same
        // document before each character (and before `Enter`) so intermediate letters never fire `change` or leak into
        // a closed control or a newly navigated document.
        for ch in prefix.chars() {
            if !is_select_open(c, element).await {
                return Ok(None);
            }
            let mut buf = [0u8; 4];
            let single = ch.encode_utf8(&mut buf);
            if let Err(err) = input.type_text(single, 0.0).await {
                close_if_open(c, input, element).await;
                return Err(err);
            }
        }
        if !is_select_open(c, element).await {
            return Ok(None);
        }
        if let Err(err) = input.press("Enter").await {
            close_if_open(c, input, element).await;
            return Err(err);
        }
        return match select_state(c, element).await {
            Some(state) if state["selectedIndex"].as_i64() == Some(target_index as i64) => {
                Ok(Some(json!([target["value"].clone()])))
            }
            Some(_) => {
                close_if_open(c, input, element).await;
                Ok(None)
            }
            None => Ok(c
                .page
                .document_changed(element, Duration::from_millis(500))
                .await
                .then(|| json!([target["value"].clone()]))),
        };
    }
    Ok(None)
}

/// Whether the key press left the select on `target_index`. A select that can no longer be read because its frame
/// went on to another document (a jump menu navigating on change) counts as landed: setting it again would fail.
async fn key_landed(c: &Ctx, element: &Element, target_index: usize) -> bool {
    match select_state(c, element).await {
        Some(state) => state["selectedIndex"].as_i64() == Some(target_index as i64),
        None => c.page.document_changed(element, Duration::from_millis(500)).await,
    }
}

pub(crate) async fn select(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "select").await?;
    let spec = Spec::from_args(&args).ok_or_else(|| anyhow!("select needs a ref or a selector"))?;
    let values: Vec<Value> = match args.get("values").or_else(|| args.get("value")) {
        Some(Value::String(value)) => vec![json!(value)],
        Some(Value::Number(value)) => vec![json!(value.to_string())],
        Some(Value::Array(values)) => values.clone(),
        _ => bail!("select needs values: the option values or labels to select"),
    };
    let by = str_arg(&args, "by").unwrap_or("valueOrLabel").to_string();
    let options: Vec<Value> = values
        .iter()
        .map(|value| match by.as_str() {
            "index" => Ok(json!({ "index": value.as_u64().or_else(|| value.as_str().and_then(|s| s.parse().ok())).ok_or_else(|| anyhow!("index values must be numbers"))? })),
            "value" => Ok(json!({ "value": value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()) })),
            "label" => Ok(json!({ "label": value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()) })),
            _ => Ok(json!({ "valueOrLabel": value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()) })),
        })
        .collect::<Result<_>>()?;
    let timeout = timeout_arg(&args, ACTION_TIMEOUT_MS);
    run_action(&c, AfterOptions::default(), move |c, input, out| {
        Box::pin(async move {
            let resolved = target::resolve(&c.page, &c.tab_state, &spec, ResolveOptions { timeout, act: true }).await?;
            // A person chooses with the keyboard, so the page sees trusted key and change events; anything the keys
            // can't reach is set directly.
            let selected = match select_by_key(c, input, &resolved.element, &options).await? {
                Some(selected) => selected,
                None => select_options(c, &resolved.element, &options, timeout).await?,
            };
            out.insert("target".into(), target_label(&spec, &resolved.label));
            out.insert("selected".into(), selected);
            Ok(())
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keyboard path finds the same option selectOptions would, and only when it names exactly one.
    #[test]
    fn option_index_matches_like_select_options() {
        let state = json!({ "options": [
            { "index": 0, "value": "us", "label": "United States" },
            { "index": 1, "value": "ca", "label": "Canada" },
        ]});
        assert_eq!(option_index(&state, &json!({ "valueOrLabel": "us" })), Some(0));
        assert_eq!(option_index(&state, &json!({ "valueOrLabel": "Canada" })), Some(1));
        assert_eq!(option_index(&state, &json!({ "valueOrLabel": "Canada \n" })), Some(1));
        assert_eq!(option_index(&state, &json!({ "value": "ca" })), Some(1));
        assert_eq!(option_index(&state, &json!({ "label": "United  States" })), Some(0));
        assert_eq!(option_index(&state, &json!({ "index": 1 })), Some(1));
        assert_eq!(option_index(&state, &json!({ "valueOrLabel": "Atlantis" })), None);

        // Zero-width spaces and soft hyphens are stripped before collapsing whitespace (including BOM), matching
        // injected-script.js's normalizeWhiteSpace.
        let zwsp = json!({
            "selectedIndex": 1,
            "options": [
                { "index": 0, "value": "ny", "label": "New\u{200b}York" },
                { "index": 1, "value": "NewYork", "label": "Other" },
                { "index": 2, "value": "co", "label": "Co\u{00ad}op\u{feff}  City" },
            ],
        });
        assert_eq!(option_index(&zwsp, &json!({ "valueOrLabel": "NewYork" })), Some(0));
        assert_eq!(option_index(&zwsp, &json!({ "label": "NewYork" })), Some(0));
        assert_eq!(option_index(&zwsp, &json!({ "valueOrLabel": "Coop City" })), Some(2));
        assert_eq!(option_index(&zwsp, &json!({ "label": "Co\u{00ad}op City" })), Some(2));
    }

    #[test]
    fn unique_typeahead_prefix_finds_shortest_safe_ascii_prefix() {
        let countries = vec![
            json!({ "label": "United States" }),
            json!({ "label": "United Kingdom" }),
            json!({ "label": "Ukraine" }),
            json!({ "label": "Canada" }),
        ];
        assert_eq!(unique_typeahead_prefix(&countries, 3).as_deref(), Some("c"));
        assert_eq!(unique_typeahead_prefix(&countries, 2).as_deref(), Some("uk"));
        assert_eq!(unique_typeahead_prefix(&countries, 0).as_deref(), Some("united s"));
        assert_eq!(unique_typeahead_prefix(&countries, 1).as_deref(), Some("united k"));

        // Leading and duplicate whitespace are collapsed; disabled and hidden options do not collide.
        let spaced = vec![
            json!({ "label": "  United   States " }),
            json!({ "label": "United Kingdom" }),
            json!({ "label": "United South", "disabled": true }),
            json!({ "label": "United Sea", "hidden": true }),
        ];
        assert_eq!(unique_typeahead_prefix(&spaced, 0).as_deref(), Some("united s"));

        // Repeated identical characters cycle in browser type-ahead instead of matching a prefix.
        let repeated = vec![json!({ "label": "Apple" }), json!({ "label": "Aardvark" })];
        assert_eq!(unique_typeahead_prefix(&repeated, 1).as_deref(), Some("aar"));
        let only_repeated = vec![json!({ "label": "AB" }), json!({ "label": "AA" })];
        assert_eq!(unique_typeahead_prefix(&only_repeated, 1), None);

        // Strict prefix of another option, >8-char collision, and non-ASCII/punctuation before uniqueness return None.
        let strict = vec![json!({ "label": "United" }), json!({ "label": "United States" })];
        assert_eq!(unique_typeahead_prefix(&strict, 0), None);
        let too_long = vec![json!({ "label": "12345678A" }), json!({ "label": "12345678B" })];
        assert_eq!(unique_typeahead_prefix(&too_long, 1), None);
        let punct = vec![json!({ "label": "C++" }), json!({ "label": "C#" })];
        assert_eq!(unique_typeahead_prefix(&punct, 0), None);
        let non_ascii = vec![json!({ "label": "Éclair" }), json!({ "label": "Tart" })];
        assert_eq!(unique_typeahead_prefix(&non_ascii, 0), None);

        // Non-ASCII / accent-folding collisions are rejected conservatively, while earlier ASCII mismatches still pass.
        let cafe = vec![json!({ "label": "Start" }), json!({ "label": "Café" }), json!({ "label": "Cafeteria" })];
        assert_eq!(unique_typeahead_prefix(&cafe, 0).as_deref(), Some("s"));
        assert_eq!(unique_typeahead_prefix(&cafe, 2), None);
        let combining = vec![json!({ "label": "Start" }), json!({ "label": "Cafe\u{0301}" }), json!({ "label": "Cafeteria" })];
        assert_eq!(unique_typeahead_prefix(&combining, 2), None);
        let eclair = vec![json!({ "label": "Éclair" }), json!({ "label": "Echo" })];
        assert_eq!(unique_typeahead_prefix(&eclair, 1), None);
        let eszett = vec![json!({ "label": "Straße" }), json!({ "label": "Strasse" })];
        assert_eq!(unique_typeahead_prefix(&eszett, 1), None);
        let ligature = vec![json!({ "label": "Æon" }), json!({ "label": "Aeon" })];
        assert_eq!(unique_typeahead_prefix(&ligature, 1), None);
        let pure_ascii = vec![
            json!({ "label": "United States" }),
            json!({ "label": "United Kingdom" }),
            json!({ "label": "Ukraine" }),
        ];
        assert_eq!(unique_typeahead_prefix(&pure_ascii, 2).as_deref(), Some("uk"));
    }

    #[test]
    fn is_known_non_mac_platform_requires_positive_non_mac_value() {
        assert!(!is_known_non_mac_platform(None));
        assert!(!is_known_non_mac_platform(Some("")));
        assert!(!is_known_non_mac_platform(Some("   ")));
        assert!(!is_known_non_mac_platform(Some("MacIntel")));
        assert!(!is_known_non_mac_platform(Some("macOS")));
        assert!(is_known_non_mac_platform(Some("Linux x86_64")));
        assert!(is_known_non_mac_platform(Some("Win32")));
    }
}
