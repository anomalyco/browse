//! Keyboard layout tables and valid-by-construction key chord parsing.
//!
//! Raw `press()` strings are parsed once into a [`KeyChord`] whose [`KeySpec`] pairs `(key, code, text,
//! shift_held)` from a single US-layout table (plus optional Cyrillic and Greek layouts under
//! `LAYOUTS_LAB`), so a chord can never emit a shifted US glyph without `Shift` or an unshifted US glyph with it.

use anyhow::{Result, anyhow, bail};
use browse_core::Modifiers;

/// The Labs feature that types Cyrillic and Greek letters as keys instead of inserting them.
pub(crate) const LAYOUTS_LAB: &str = browse_core::features_gen::LAB_KEY_LAYOUTS;

/// Pure DOM key, physical code, and typed text for a single key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDef {
    pub key: String,
    pub code: String,
    pub text: String,
}

fn def(key: &str, code: &str, text: &str) -> KeyDef {
    KeyDef { key: key.into(), code: code.into(), text: text.into() }
}

/// A canonical modifier key supported in chords.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    Alt,
    Control,
    Meta,
    Shift,
}

impl Modifier {
    /// Parses a modifier name or alias, resolving `ControlOrMeta` and `CmdOrCtrl` for `mac`.
    pub fn parse(name: &str, mac: bool) -> Option<Self> {
        match name {
            "Alt" | "Option" => Some(Self::Alt),
            "Control" | "Ctrl" => Some(Self::Control),
            "Meta" | "Cmd" | "Command" | "Super" => Some(Self::Meta),
            "Shift" => Some(Self::Shift),
            "ControlOrMeta" | "CmdOrCtrl" => Some(if mac { Self::Meta } else { Self::Control }),
            _ => None,
        }
    }

    /// Canonical DOM `KeyboardEvent.key` name for this modifier.
    pub fn name(self) -> &'static str {
        match self {
            Self::Alt => "Alt",
            Self::Control => "Control",
            Self::Meta => "Meta",
            Self::Shift => "Shift",
        }
    }

    /// Default (left-hand) DOM `KeyboardEvent.code` for this modifier.
    pub fn code(self) -> &'static str {
        match self {
            Self::Alt => "AltLeft",
            Self::Control => "ControlLeft",
            Self::Meta => "MetaLeft",
            Self::Shift => "ShiftLeft",
        }
    }

    /// Bitmask flag corresponding to this modifier.
    pub fn flag(self) -> Modifiers {
        match self {
            Self::Alt => Modifiers::ALT,
            Self::Control => Modifiers::CONTROL,
            Self::Meta => Modifiers::META,
            Self::Shift => Modifiers::SHIFT,
        }
    }

    /// Default (left-hand) [`KeyDef`] for this modifier.
    pub fn key_def(self) -> KeyDef {
        def(self.name(), self.code(), "")
    }
}

/// A resolved primary key whose `(key, code, text, shift_held)` invariant holds by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySpec {
    def: KeyDef,
    shift_held: bool,
}

impl KeySpec {
    pub fn def(&self) -> &KeyDef {
        &self.def
    }

    pub fn key(&self) -> &str {
        &self.def.key
    }

    pub fn code(&self) -> &str {
        &self.def.code
    }

    pub fn text(&self) -> &str {
        &self.def.text
    }

    pub fn shift_held(&self) -> bool {
        self.shift_held
    }
}

/// A parsed key chord ready to dispatch: deduplicated modifiers to hold around a resolved [`KeySpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChord {
    held: Vec<Modifier>,
    modifiers: Modifiers,
    auto_shift: bool,
    key: KeySpec,
}

impl KeyChord {
    /// Parses a key or shortcut combo (such as `"!"`, `"Control+A"`, `"Shift+1"`, or `"Shift+Tab"`) on the US layout.
    pub fn parse(combo: &str, mac: bool) -> Result<Self> {
        Self::parse_in(combo, mac, false)
    }

    /// [`KeyChord::parse`], accepting Cyrillic and Greek letters when `layouts` is on (Labs).
    pub fn parse_in(combo: &str, mac: bool, layouts: bool) -> Result<Self> {
        Self::parse_with_held(combo, mac, layouts, Modifiers::NONE)
    }

    /// [`KeyChord::parse_in`], accounting for modifiers already held on the tab so none is pressed twice.
    pub(crate) fn parse_with_held(combo: &str, mac: bool, layouts: bool, already_held: Modifiers) -> Result<Self> {
        let (raw_modifiers, raw_key) = split_combo(combo, mac)?;
        let parsed = parse_key_token(&raw_key, layouts).ok_or_else(|| {
            anyhow!("Unknown key {raw_key:?}. Use a character, or a name such as Enter, Tab, Escape, Backspace, ArrowDown, PageDown, F5")
        })?;

        let mut held = Vec::with_capacity(raw_modifiers.len() + 1);
        let mut modifiers = already_held;
        for modifier in raw_modifiers {
            if !modifiers.contains(modifier.flag()) {
                modifiers.insert(modifier.flag());
                held.push(modifier);
            }
        }

        let explicit_shift = modifiers.contains(Modifiers::SHIFT);
        let has_shortcut_mod = modifiers.contains(Modifiers::CONTROL)
            || modifiers.contains(Modifiers::ALT)
            || modifiers.contains(Modifiers::META);

        let (key, auto_shift) = match parsed {
            ParsedKey::Us { plain, shifted, code, requested_shift } => {
                // Non-Shift shortcut combos like "Control+A" name the letter key, not an uppercase glyph.
                let shift_held =
                    explicit_shift || (requested_shift && !(plain.is_ascii_lowercase() && has_shortcut_mod));
                let glyph = if shift_held { shifted } else { plain };
                let s = glyph.to_string();
                let spec = KeySpec { def: def(&s, code, &s), shift_held };
                (spec, shift_held && !explicit_shift)
            }
            ParsedKey::Layout { plain, shifted, code, requested_shift } => {
                let shift_held = explicit_shift || (requested_shift && !has_shortcut_mod);
                let glyph = if shift_held { shifted.unwrap_or(plain) } else { plain };
                let s = glyph.to_string();
                let spec = KeySpec { def: def(&s, code, &s), shift_held };
                (spec, shift_held && !explicit_shift)
            }
            ParsedKey::Named { key, code, text } => {
                let spec = KeySpec { def: def(key, code, text), shift_held: explicit_shift };
                (spec, false)
            }
            ParsedKey::Modifier(modifier) => {
                if already_held.contains(modifier.flag()) {
                    bail!("Modifier {:?} is already held; release it before pressing {combo:?}", modifier.name());
                }
                held.retain(|&m| m != modifier);
                modifiers.insert(modifier.flag());
                let spec = KeySpec { def: modifier.key_def(), shift_held: modifiers.contains(Modifiers::SHIFT) };
                (spec, false)
            }
        };

        if auto_shift {
            modifiers.insert(Modifiers::SHIFT);
            held.push(Modifier::Shift);
        }

        Ok(Self { held, modifiers, auto_shift, key })
    }

    /// Deduplicated modifiers to press before (and release in reverse after) the primary key.
    pub fn held(&self) -> &[Modifier] {
        &self.held
    }

    /// Modifier bitmask active when the primary key's `keydown` event fires.
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Whether [`Modifier::Shift`] was added automatically because the requested glyph requires Shift.
    pub fn auto_shift(&self) -> bool {
        self.auto_shift
    }

    /// The resolved primary key.
    pub fn key(&self) -> &KeySpec {
        &self.key
    }
}

/// A physical key token parsed from a key name or character, before resolving against chord modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedKey {
    Us { plain: char, shifted: char, code: &'static str, requested_shift: bool },
    Layout { plain: char, shifted: Option<char>, code: &'static str, requested_shift: bool },
    Named { key: &'static str, code: &'static str, text: &'static str },
    Modifier(Modifier),
}

impl ParsedKey {
    /// The key's DOM definition as named, and whether that glyph requires Shift.
    fn raw_def(self) -> (KeyDef, bool) {
        match self {
            Self::Us { plain, shifted, code, requested_shift } => {
                let s = (if requested_shift { shifted } else { plain }).to_string();
                (def(&s, code, &s), requested_shift)
            }
            Self::Layout { plain, shifted, code, requested_shift } => {
                let s = (if requested_shift { shifted.unwrap_or(plain) } else { plain }).to_string();
                (def(&s, code, &s), requested_shift)
            }
            Self::Named { key, code, text } => (def(key, code, text), false),
            Self::Modifier(modifier) => (modifier.key_def(), false),
        }
    }
}

const FUNCTION_KEYS: [&str; 12] = ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"];

/// Single source of truth for US-layout keys with distinct unshifted and shifted glyphs: `(plain, shifted, code)`.
const US_KEYS: &[(char, char, &str)] = &[
    ('a', 'A', "KeyA"),
    ('b', 'B', "KeyB"),
    ('c', 'C', "KeyC"),
    ('d', 'D', "KeyD"),
    ('e', 'E', "KeyE"),
    ('f', 'F', "KeyF"),
    ('g', 'G', "KeyG"),
    ('h', 'H', "KeyH"),
    ('i', 'I', "KeyI"),
    ('j', 'J', "KeyJ"),
    ('k', 'K', "KeyK"),
    ('l', 'L', "KeyL"),
    ('m', 'M', "KeyM"),
    ('n', 'N', "KeyN"),
    ('o', 'O', "KeyO"),
    ('p', 'P', "KeyP"),
    ('q', 'Q', "KeyQ"),
    ('r', 'R', "KeyR"),
    ('s', 'S', "KeyS"),
    ('t', 'T', "KeyT"),
    ('u', 'U', "KeyU"),
    ('v', 'V', "KeyV"),
    ('w', 'W', "KeyW"),
    ('x', 'X', "KeyX"),
    ('y', 'Y', "KeyY"),
    ('z', 'Z', "KeyZ"),
    ('0', ')', "Digit0"),
    ('1', '!', "Digit1"),
    ('2', '@', "Digit2"),
    ('3', '#', "Digit3"),
    ('4', '$', "Digit4"),
    ('5', '%', "Digit5"),
    ('6', '^', "Digit6"),
    ('7', '&', "Digit7"),
    ('8', '*', "Digit8"),
    ('9', '(', "Digit9"),
    ('`', '~', "Backquote"),
    ('-', '_', "Minus"),
    ('=', '+', "Equal"),
    ('[', '{', "BracketLeft"),
    (']', '}', "BracketRight"),
    ('\\', '|', "Backslash"),
    (';', ':', "Semicolon"),
    ('\'', '"', "Quote"),
    (',', '<', "Comma"),
    ('.', '>', "Period"),
    ('/', '?', "Slash"),
];

/// Lowercase letters of layouts that give each letter its own key: Cyrillic JCUKEN (Russian, with the Ukrainian,
/// Belarusian and Kazakh letters) and monotonic Greek. Uppercase is the same key with Shift. Accented letters need
/// dead keys or AltGr, which differ between layouts, so they stay inserted text.
const LAYOUT_LETTERS: &[(char, &str)] = &[
    ('ё', "Backquote"),
    ('й', "KeyQ"),
    ('ц', "KeyW"),
    ('у', "KeyE"),
    ('к', "KeyR"),
    ('е', "KeyT"),
    ('н', "KeyY"),
    ('г', "KeyU"),
    ('ш', "KeyI"),
    ('щ', "KeyO"),
    ('з', "KeyP"),
    ('х', "BracketLeft"),
    ('ъ', "BracketRight"),
    ('ф', "KeyA"),
    ('ы', "KeyS"),
    ('в', "KeyD"),
    ('а', "KeyF"),
    ('п', "KeyG"),
    ('р', "KeyH"),
    ('о', "KeyJ"),
    ('л', "KeyK"),
    ('д', "KeyL"),
    ('ж', "Semicolon"),
    ('э', "Quote"),
    ('я', "KeyZ"),
    ('ч', "KeyX"),
    ('с', "KeyC"),
    ('м', "KeyV"),
    ('и', "KeyB"),
    ('т', "KeyN"),
    ('ь', "KeyM"),
    ('б', "Comma"),
    ('ю', "Period"),
    // Ukrainian and Belarusian.
    ('і', "KeyS"),
    ('ї', "BracketRight"),
    ('є', "Quote"),
    ('ґ', "IntlBackslash"),
    ('ў', "KeyO"),
    // Kazakh, on the digit row.
    ('ә', "Digit2"),
    ('ң', "Digit4"),
    ('ғ', "Digit5"),
    ('ү', "Digit8"),
    ('ұ', "Digit9"),
    ('қ', "Digit0"),
    ('ө', "Minus"),
    ('һ', "Equal"),
    // Greek; final sigma has its own key, and its uppercase is Σ on σ's key.
    ('ς', "KeyW"),
    ('ε', "KeyE"),
    ('ρ', "KeyR"),
    ('τ', "KeyT"),
    ('υ', "KeyY"),
    ('θ', "KeyU"),
    ('ι', "KeyI"),
    ('ο', "KeyO"),
    ('π', "KeyP"),
    ('α', "KeyA"),
    ('σ', "KeyS"),
    ('δ', "KeyD"),
    ('φ', "KeyF"),
    ('γ', "KeyG"),
    ('η', "KeyH"),
    ('ξ', "KeyJ"),
    ('κ', "KeyK"),
    ('λ', "KeyL"),
    ('ζ', "KeyZ"),
    ('χ', "KeyX"),
    ('ψ', "KeyC"),
    ('ω', "KeyV"),
    ('β', "KeyB"),
    ('ν', "KeyN"),
    ('μ', "KeyM"),
];

fn find_layout_code(c: char) -> Option<&'static str> {
    LAYOUT_LETTERS.iter().copied().find(|&(letter, _)| letter == c).map(|(_, code)| code)
}

/// The physical key of a Cyrillic or Greek letter, with its same-key uppercase glyph when one exists
/// (excluding `ς`, whose `Σ` sits on `σ`'s key).
fn layout_key(c: char) -> Option<ParsedKey> {
    if let Some(code) = find_layout_code(c) {
        let mut upper = c.to_uppercase();
        let shifted = match (upper.next(), upper.next()) {
            (Some(u), None) if u != c => {
                let mut back = u.to_lowercase();
                match (back.next(), back.next()) {
                    (Some(l), None) if find_layout_code(l) == Some(code) => Some(u),
                    _ => None,
                }
            }
            _ => None,
        };
        return Some(ParsedKey::Layout { plain: c, shifted, code, requested_shift: false });
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(plain), None) if plain != c => {
            let code = find_layout_code(plain)?;
            Some(ParsedKey::Layout { plain, shifted: Some(c), code, requested_shift: true })
        }
        _ => None,
    }
}

fn parse_char_token(c: char, layouts: bool) -> Option<ParsedKey> {
    if layouts
        && !c.is_ascii()
        && let Some(key) = layout_key(c)
    {
        return Some(key);
    }
    for &(plain, shifted, code) in US_KEYS {
        if c == plain {
            return Some(ParsedKey::Us { plain, shifted, code, requested_shift: false });
        }
        if c == shifted {
            return Some(ParsedKey::Us { plain, shifted, code, requested_shift: true });
        }
    }
    match c {
        ' ' => Some(ParsedKey::Named { key: " ", code: "Space", text: " " }),
        '\n' | '\r' => Some(ParsedKey::Named { key: "Enter", code: "Enter", text: "\r" }),
        '\t' => Some(ParsedKey::Named { key: "Tab", code: "Tab", text: "" }),
        _ => None,
    }
}

fn parse_key_token(name: &str, layouts: bool) -> Option<ParsedKey> {
    let named = match name {
        "Enter" | "Return" => Some(("Enter", "Enter", "\r")),
        "Tab" => Some(("Tab", "Tab", "")),
        "Backspace" => Some(("Backspace", "Backspace", "")),
        "Escape" | "Esc" => Some(("Escape", "Escape", "")),
        "Delete" => Some(("Delete", "Delete", "")),
        "Insert" => Some(("Insert", "Insert", "")),
        "Home" => Some(("Home", "Home", "")),
        "End" => Some(("End", "End", "")),
        "PageUp" => Some(("PageUp", "PageUp", "")),
        "PageDown" => Some(("PageDown", "PageDown", "")),
        "ArrowLeft" => Some(("ArrowLeft", "ArrowLeft", "")),
        "ArrowUp" => Some(("ArrowUp", "ArrowUp", "")),
        "ArrowRight" => Some(("ArrowRight", "ArrowRight", "")),
        "ArrowDown" => Some(("ArrowDown", "ArrowDown", "")),
        "Space" | " " => Some((" ", "Space", " ")),
        "CapsLock" => Some(("CapsLock", "CapsLock", "")),
        "ContextMenu" => Some(("ContextMenu", "ContextMenu", "")),
        _ => None,
    };
    if let Some((key, code, text)) = named {
        return Some(ParsedKey::Named { key, code, text });
    }
    let modifier = match name {
        "Shift" => Some(Modifier::Shift),
        "Control" => Some(Modifier::Control),
        "Alt" => Some(Modifier::Alt),
        "Meta" => Some(Modifier::Meta),
        _ => None,
    };
    if let Some(modifier) = modifier {
        return Some(ParsedKey::Modifier(modifier));
    }
    if let Some(fkey) = FUNCTION_KEYS.into_iter().find(|&f| f == name) {
        return Some(ParsedKey::Named { key: fkey, code: fkey, text: "" });
    }
    if (name.starts_with("Key") || name.starts_with("Digit"))
        && let Some((plain, shifted, code)) = US_KEYS.iter().copied().find(|&(_, _, code)| code == name)
    {
        return Some(ParsedKey::Us { plain, shifted, code, requested_shift: false });
    }
    let mut chars = name.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    parse_char_token(c, layouts)
}

fn split_combo(combo: &str, mac: bool) -> Result<(Vec<Modifier>, String)> {
    if combo == " " {
        return Ok((Vec::new(), " ".to_string()));
    }
    let combo = combo.trim();
    if combo.is_empty() {
        bail!("Empty key");
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for c in combo.chars() {
        if c == '+' && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    let key = parts.pop().ok_or_else(|| anyhow!("Empty key"))?;
    let mut modifiers = Vec::with_capacity(parts.len());
    for part in parts {
        let Some(modifier) = Modifier::parse(&part, mac) else {
            bail!("Unknown modifier {part:?} in {combo:?}; use Shift, Control, Alt, Meta or ControlOrMeta");
        };
        modifiers.push(modifier);
    }
    let key = match key.as_str() {
        "ControlOrMeta" => if mac { "Meta".into() } else { "Control".into() },
        _ => key,
    };
    Ok((modifiers, key))
}

/// A US keyboard layout key (pure DOM key/code/text).
pub fn key_definition(name: &str) -> Option<KeyDef> {
    key_definition_in(name, false)
}

/// [key_definition], with Cyrillic and Greek letters on their physical keys when `layouts` is on (Labs).
pub fn key_definition_in(name: &str, layouts: bool) -> Option<KeyDef> {
    parse_key_token(name, layouts).map(|key| key.raw_def().0)
}

/// The key for a typed character and whether it needs Shift.
pub fn char_definition(c: char) -> Option<(KeyDef, bool)> {
    char_definition_in(c, false)
}

/// [char_definition], with Cyrillic and Greek letters on their physical keys when `layouts` is on (Labs).
pub fn char_definition_in(c: char, layouts: bool) -> Option<(KeyDef, bool)> {
    parse_char_token(c, layouts).map(ParsedKey::raw_def)
}

/// Returns the [`Modifiers`] bit for a canonical modifier key name, or [`Modifiers::NONE`].
pub fn modifier_flag(key: &str) -> Modifiers {
    match key {
        "Alt" => Modifiers::ALT,
        "Control" => Modifiers::CONTROL,
        "Meta" => Modifiers::META,
        "Shift" => Modifiers::SHIFT,
        _ => Modifiers::NONE,
    }
}

/// Splits "Control+Shift+K" into modifiers and the key; "ControlOrMeta" is Meta on macOS.
pub fn parse_combo(combo: &str, mac: bool) -> Result<(Vec<String>, String)> {
    parse_combo_in(combo, mac, false)
}

/// [parse_combo], taking Cyrillic and Greek letters as keys when `layouts` is on (Labs).
pub fn parse_combo_in(combo: &str, mac: bool, layouts: bool) -> Result<(Vec<String>, String)> {
    let (modifiers, key) = split_combo(combo, mac)?;
    if parse_key_token(&key, layouts).is_none() {
        bail!("Unknown key {key:?}. Use a character, or a name such as Enter, Tab, Escape, Backspace, ArrowDown, PageDown, F5");
    }
    Ok((modifiers.into_iter().map(|m| m.name().to_string()).collect(), key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mods(flags: &[Modifiers]) -> Modifiers {
        let mut out = Modifiers::NONE;
        for &flag in flags {
            out.insert(flag);
        }
        out
    }

    #[test]
    fn us_table_covers_all_non_space_ascii_printables_uniquely() {
        let mut glyphs = HashSet::new();
        let mut codes = HashSet::new();
        for &(plain, shifted, code) in US_KEYS {
            assert_ne!(plain, shifted, "{code}");
            assert!(plain.is_ascii_graphic() && shifted.is_ascii_graphic(), "{code}");
            assert!(glyphs.insert(plain), "duplicate glyph {plain:?}");
            assert!(glyphs.insert(shifted), "duplicate glyph {shifted:?}");
            assert!(codes.insert(code), "duplicate code {code}");
        }
        assert_eq!(US_KEYS.len(), 47);
        for byte in 0x21u8..=0x7Eu8 {
            let c = byte as char;
            assert!(glyphs.contains(&c), "missing printable ASCII {c:?}");
        }
    }

    #[test]
    fn combos_parse() {
        let (mods, key) = parse_combo("Control+Shift+K", false).unwrap();
        assert_eq!(mods, vec!["Control", "Shift"]);
        assert_eq!(key, "K");
        let (mods, key) = parse_combo("ControlOrMeta+a", true).unwrap();
        assert_eq!(mods, vec!["Meta"]);
        assert_eq!(key, "a");
        let (mods, key) = parse_combo("Shift++", false).unwrap();
        assert_eq!(mods, vec!["Shift"]);
        assert_eq!(key, "+");
        assert!(parse_combo("Hyper+a", false).is_err());
        assert!(parse_combo("NotAKey", false).is_err());
    }

    #[test]
    fn characters_map_to_us_keys() {
        assert_eq!(char_definition('A').unwrap().0.code, "KeyA");
        assert!(char_definition('A').unwrap().1);
        assert_eq!(char_definition('?').unwrap().0.code, "Slash");
        assert_eq!(char_definition('é'), None);
        assert_eq!(key_definition("F5").unwrap().code, "F5");
        assert_eq!(key_definition("Enter").unwrap().text, "\r");
    }

    #[test]
    fn cyrillic_and_greek_letters_map_to_their_keys_only_with_the_lab_on() {
        for c in ['а', 'Ж', 'ς', 'ґ'] {
            assert_eq!(char_definition(c), None, "{c} stays inserted text with the lab off");
        }
        let key = |c: char| char_definition_in(c, true).map(|(def, shift)| (def.code, def.key, def.text, shift));
        assert_eq!(key('а'), Some(("KeyF".into(), "а".into(), "а".into(), false)));
        assert_eq!(key('А'), Some(("KeyF".into(), "А".into(), "А".into(), true)));
        assert_eq!(key('ж'), Some(("Semicolon".into(), "ж".into(), "ж".into(), false)));
        assert_eq!(key('ґ').unwrap().0, "IntlBackslash");
        assert_eq!(key('Ў').unwrap().0, "KeyO");
        assert_eq!(key('Ә'), Some(("Digit2".into(), "Ә".into(), "Ә".into(), true)));
        assert_eq!(key('ς'), Some(("KeyW".into(), "ς".into(), "ς".into(), false)));
        assert_eq!(key('Σ'), Some(("KeyS".into(), "Σ".into(), "Σ".into(), true)));
        assert_eq!(key('é'), None);
        assert_eq!(key('ά'), None);
        assert_eq!(key('a').unwrap().0, "KeyA");
        assert!(parse_combo("Shift+а", false).is_err());
        assert_eq!(parse_combo_in("Shift+а", false, true).unwrap().1, "а");
    }

    #[test]
    fn shortcut_letters_normalize_to_lowercase_without_shift() {
        let cases = [
            ("Control+A", false, Modifier::Control, "a", "KeyA"),
            ("Control+a", false, Modifier::Control, "a", "KeyA"),
            ("ControlOrMeta+K", false, Modifier::Control, "k", "KeyK"),
            ("ControlOrMeta+K", true, Modifier::Meta, "k", "KeyK"),
            ("Meta+C", true, Modifier::Meta, "c", "KeyC"),
            ("Alt+F", false, Modifier::Alt, "f", "KeyF"),
            ("Ctrl+Z", false, Modifier::Control, "z", "KeyZ"),
            ("Cmd+V", true, Modifier::Meta, "v", "KeyV"),
            ("Option+B", true, Modifier::Alt, "b", "KeyB"),
        ];
        for (raw, mac, expected_mod, expected_key, expected_code) in cases {
            let chord = KeyChord::parse(raw, mac).unwrap();
            assert_eq!(chord.held(), [expected_mod].as_slice(), "{raw}");
            assert_eq!(chord.modifiers(), expected_mod.flag(), "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), expected_key, "{raw}");
            assert_eq!(chord.key().code(), expected_code, "{raw}");
            assert!(!chord.key().shift_held(), "{raw}");
        }

        for raw in ["Control+Shift+A", "Control+Shift+a"] {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), [Modifier::Control, Modifier::Shift].as_slice(), "{raw}");
            assert_eq!(chord.modifiers(), mods(&[Modifiers::CONTROL, Modifiers::SHIFT]), "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), "A", "{raw}");
            assert_eq!(chord.key().code(), "KeyA", "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }
    }

    #[test]
    fn shifted_printables_auto_hold_shift_without_duplicating() {
        for (raw, code) in [("!", "Digit1"), ("A", "KeyA"), ("?", "Slash"), ("@", "Digit2"), ("+", "Equal")] {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), [Modifier::Shift].as_slice(), "{raw}");
            assert_eq!(chord.modifiers(), Modifiers::SHIFT, "{raw}");
            assert!(chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), raw, "{raw}");
            assert_eq!(chord.key().code(), code, "{raw}");
            assert_eq!(chord.key().text(), raw, "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }

        for (raw, leading, key, code) in [
            ("Control+!", Modifier::Control, "!", "Digit1"),
            ("Alt+!", Modifier::Alt, "!", "Digit1"),
            ("Meta+?", Modifier::Meta, "?", "Slash"),
            ("Control++", Modifier::Control, "+", "Equal"),
        ] {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), [leading, Modifier::Shift].as_slice(), "{raw}");
            assert_eq!(chord.modifiers(), mods(&[leading.flag(), Modifiers::SHIFT]), "{raw}");
            assert!(chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), key, "{raw}");
            assert_eq!(chord.key().code(), code, "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }

        for (raw, expected_key) in [("Shift+!", "!"), ("Shift+A", "A"), ("Shift++", "+"), ("Shift+Shift+a", "A")] {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), [Modifier::Shift].as_slice(), "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), expected_key, "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }

        for raw in ["!", "1"] {
            let chord = KeyChord::parse_with_held(raw, false, false, Modifiers::SHIFT).unwrap();
            assert!(chord.held().is_empty(), "{raw}");
            assert_eq!(chord.modifiers(), Modifiers::SHIFT, "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), "!", "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }

        for raw in ["Shift", "Control+Shift", "Shift+Shift"] {
            assert!(KeyChord::parse_with_held(raw, false, false, Modifiers::SHIFT).is_err(), "{raw}");
        }
        for raw in ["Control", "Shift+Control"] {
            let chord = KeyChord::parse_with_held(raw, false, false, Modifiers::SHIFT).unwrap();
            assert!(chord.held().is_empty(), "{raw}");
            assert_eq!(chord.key().key(), "Control", "{raw}");
        }
    }

    #[test]
    fn explicit_shift_maps_unshifted_us_keys_to_shifted_glyphs() {
        let cases = [
            ("Shift+1", "!", "Digit1"),
            ("Shift+Digit1", "!", "Digit1"),
            ("Shift+/", "?", "Slash"),
            ("Shift+a", "A", "KeyA"),
            ("Shift+KeyA", "A", "KeyA"),
            ("Shift+;", ":", "Semicolon"),
            ("Shift+-", "_", "Minus"),
            ("Shift+=", "+", "Equal"),
            ("Shift+[", "{", "BracketLeft"),
            ("Shift+]", "}", "BracketRight"),
            ("Shift+\\", "|", "Backslash"),
            ("Shift+'", "\"", "Quote"),
            ("Shift+,", "<", "Comma"),
            ("Shift+.", ">", "Period"),
            ("Shift+`", "~", "Backquote"),
        ];
        for (raw, expected_key, expected_code) in cases {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), [Modifier::Shift].as_slice(), "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), expected_key, "{raw}");
            assert_eq!(chord.key().code(), expected_code, "{raw}");
            assert_eq!(chord.key().text(), expected_key, "{raw}");
            assert!(chord.key().shift_held(), "{raw}");
        }

        let ctrl_shift_1 = KeyChord::parse("Control+Shift+1", false).unwrap();
        assert_eq!(ctrl_shift_1.held(), [Modifier::Control, Modifier::Shift].as_slice());
        assert_eq!(ctrl_shift_1.key().key(), "!");
        assert_eq!(ctrl_shift_1.key().code(), "Digit1");
        assert!(ctrl_shift_1.key().shift_held());
        assert!(!ctrl_shift_1.auto_shift());
    }

    #[test]
    fn named_and_modifier_only_chords_stay_valid() {
        const NONE: &[Modifier] = &[];
        for (raw, expected_held, key, code, text, shift_held) in [
            ("Enter", NONE, "Enter", "Enter", "\r", false),
            ("ArrowDown", NONE, "ArrowDown", "ArrowDown", "", false),
            ("Space", NONE, " ", "Space", " ", false),
            (" ", NONE, " ", "Space", " ", false),
            ("Shift+Tab", &[Modifier::Shift][..], "Tab", "Tab", "", true),
            ("Shift+Enter", &[Modifier::Shift][..], "Enter", "Enter", "\r", true),
            ("Shift+ArrowLeft", &[Modifier::Shift][..], "ArrowLeft", "ArrowLeft", "", true),
            ("Control+Shift+Tab", &[Modifier::Control, Modifier::Shift][..], "Tab", "Tab", "", true),
            ("Shift", NONE, "Shift", "ShiftLeft", "", true),
            ("Shift+Shift", NONE, "Shift", "ShiftLeft", "", true),
            ("Control", NONE, "Control", "ControlLeft", "", false),
            ("Control+Shift", &[Modifier::Control][..], "Shift", "ShiftLeft", "", true),
        ] {
            let chord = KeyChord::parse(raw, false).unwrap();
            assert_eq!(chord.held(), expected_held, "{raw}");
            assert!(!chord.auto_shift(), "{raw}");
            assert_eq!(chord.key().key(), key, "{raw}");
            assert_eq!(chord.key().code(), code, "{raw}");
            assert_eq!(chord.key().text(), text, "{raw}");
            assert_eq!(chord.key().shift_held(), shift_held, "{raw}");
            assert_eq!(chord.modifiers().contains(Modifiers::SHIFT), shift_held, "{raw}");
        }

        assert_eq!(KeyChord::parse("ControlOrMeta", true).unwrap().key().key(), "Meta");
        assert_eq!(KeyChord::parse("ControlOrMeta", false).unwrap().key().key(), "Control");

        for invalid in ["", "   ", "F0", "F01", "F13", "Hyper+a", "NotAKey"] {
            assert!(KeyChord::parse(invalid, false).is_err(), "{invalid:?} should fail");
        }
    }

    #[test]
    fn layout_chords_respect_same_key_shift() {
        let shift_a = KeyChord::parse_in("Shift+а", false, true).unwrap();
        assert_eq!((shift_a.key().key(), shift_a.key().code()), ("А", "KeyF"));
        assert!(shift_a.key().shift_held() && !shift_a.auto_shift());

        let upper_a = KeyChord::parse_in("А", false, true).unwrap();
        assert_eq!((upper_a.key().key(), upper_a.key().code()), ("А", "KeyF"));
        assert!(upper_a.key().shift_held() && upper_a.auto_shift());

        let ctrl_a = KeyChord::parse_in("Control+А", false, true).unwrap();
        assert_eq!((ctrl_a.key().key(), ctrl_a.key().code()), ("а", "KeyF"));
        assert!(!ctrl_a.key().shift_held() && !ctrl_a.auto_shift());

        let shift_sigma = KeyChord::parse_in("Shift+σ", false, true).unwrap();
        assert_eq!((shift_sigma.key().key(), shift_sigma.key().code()), ("Σ", "KeyS"));
        assert!(shift_sigma.key().shift_held());

        // Final sigma stays ς with Shift because Σ is on σ's key (KeyS).
        let shift_final_sigma = KeyChord::parse_in("Shift+ς", false, true).unwrap();
        assert_eq!((shift_final_sigma.key().key(), shift_final_sigma.key().code()), ("ς", "KeyW"));
        assert!(shift_final_sigma.key().shift_held());

        let upper_sigma = KeyChord::parse_in("Σ", false, true).unwrap();
        assert_eq!((upper_sigma.key().key(), upper_sigma.key().code()), ("Σ", "KeyS"));
        assert!(upper_sigma.key().shift_held() && upper_sigma.auto_shift());
    }

    #[test]
    fn shift_invariant_holds_across_all_us_keys_and_modifier_combinations() {
        let mut tokens: Vec<String> = (0x21u8..=0x7Eu8).map(|b| (b as char).to_string()).collect();
        tokens.push("Space".into());
        for d in '0'..='9' {
            tokens.push(format!("Digit{d}"));
        }
        for c in 'A'..='Z' {
            tokens.push(format!("Key{c}"));
        }

        let all_mods = [Modifier::Control, Modifier::Alt, Modifier::Meta, Modifier::Shift];
        for mac in [false, true] {
            for already_held in [Modifiers::NONE, Modifiers::SHIFT] {
                for mask in 0usize..(1 << all_mods.len()) {
                    let chosen: Vec<Modifier> =
                        all_mods.iter().copied().enumerate().filter(|&(i, _)| (mask & (1 << i)) != 0).map(|(_, m)| m).collect();
                    let explicit_shift = chosen.contains(&Modifier::Shift) || already_held.contains(Modifiers::SHIFT);
                    for token in &tokens {
                        let mut raw = String::new();
                        for m in &chosen {
                            raw.push_str(m.name());
                            raw.push('+');
                        }
                        raw.push_str(token);

                        let chord = KeyChord::parse_with_held(&raw, mac, false, already_held)
                            .unwrap_or_else(|err| panic!("failed to parse {raw:?}: {err}"));

                        assert_eq!(chord.modifiers().contains(Modifiers::SHIFT), chord.key().shift_held(), "{raw:?}");

                        let mut seen = HashSet::new();
                        let mut expected_mods = already_held;
                        for &m in chord.held() {
                            assert!(seen.insert(m), "duplicate held modifier {m:?} in {raw:?}");
                            assert!(!already_held.contains(m.flag()), "re-pressed already held {m:?} in {raw:?}");
                            expected_mods.insert(m.flag());
                        }
                        assert_eq!(chord.modifiers(), expected_mods, "{raw:?}");

                        if chord.auto_shift() {
                            assert!(!explicit_shift, "auto_shift set despite explicit Shift in {raw:?}");
                            assert!(chord.held().contains(&Modifier::Shift), "auto_shift missing Shift in {raw:?}");
                        }

                        if token == "Space" {
                            assert_eq!(chord.key().key(), " ", "{raw:?}");
                            assert_eq!(chord.key().code(), "Space", "{raw:?}");
                            assert!(!chord.auto_shift(), "{raw:?}");
                            continue;
                        }

                        let mut chars = chord.key().key().chars();
                        let glyph = chars.next().expect("non-empty key");
                        assert!(chars.next().is_none(), "expected single-char US glyph for {raw:?}");
                        let (_, shifted, code) = US_KEYS
                            .iter()
                            .copied()
                            .find(|&(p, s, _)| p == glyph || s == glyph)
                            .unwrap_or_else(|| panic!("glyph {glyph:?} missing from US_KEYS for {raw:?}"));
                        if glyph == shifted {
                            assert!(chord.key().shift_held(), "shifted glyph {glyph:?} emitted with shiftKey=false for {raw:?}");
                        } else {
                            assert!(!chord.key().shift_held(), "unshifted glyph {glyph:?} emitted with shiftKey=true for {raw:?}");
                        }
                        assert_eq!(chord.key().code(), code, "{raw:?}");
                        assert_eq!(chord.key().text(), chord.key().key(), "{raw:?}");
                    }
                }
            }
        }
    }
}
