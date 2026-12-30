// Generated from features.json by scripts/gen-tables.ts. Do not edit.

pub const LAB_PDF: &str = "pdf";
pub const LAB_PROFILE_NAMES: &str = "profileNames";
pub const LAB_HOLD: &str = "hold";
pub const LAB_STALE_SNAPSHOT: &str = "staleSnapshot";
pub const LAB_RESTRICT_TABS: &str = "restrictTabs";
pub const LAB_INPUT_FRAME: &str = "inputFrame";
pub const LAB_PAGE_IN_RESULTS: &str = "pageInResults";
pub const LAB_KEY_LAYOUTS: &str = "keyLayouts";
pub const LAB_SHIFT_ENTER: &str = "shiftEnter";
pub const LAB_COPY_PROMPT: &str = "copyPrompt";
pub const LAB_GROUPS_AT_END: &str = "groupsAtEnd";

pub const LABS: [&str; 8] = ["pdf", "hold", "staleSnapshot", "restrictTabs", "inputFrame", "pageInResults", "keyLayouts", "shiftEnter"];
pub const LAB_TOOLS: &[(&str, &str)] = &[("pdf", "pdf")];
pub const LAB_ARGS: [(&str, &str, &str); 8] = [
    ("click", "hold", "hold"),
    ("type", "shiftEnter", "shiftEnter"),
    ("click", "frame", "inputFrame"),
    ("fill", "frame", "inputFrame"),
    ("type", "frame", "inputFrame"),
    ("press", "frame", "inputFrame"),
    ("select", "frame", "inputFrame"),
    ("hover", "frame", "inputFrame"),
];
pub const LAB_ACTIONS: [(&str, &str, &str); 1] = [("tabs", "restrict", "restrictTabs")];

pub const AGENT_KEYS: [&str; 7] = ["window", "grouping", "groupCollapse", "idleMinutes", "humanInput", "muteTabs", "handoffNotifications"];

pub struct SettingSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub values: &'static [&'static str],
    pub default: &'static str,
}

pub const SETTINGS: &[SettingSpec] = &[
    SettingSpec { id: "window", label: "Where agents open their tabs (current: the user's window; separate: an unfocused window of their own)", values: &["current", "separate"], default: "current" },
    SettingSpec { id: "grouping", label: "How agent tabs are grouped (one shared group, one group per agent group label, or none)", values: &["shared", "session", "none"], default: "shared" },
    SettingSpec { id: "groupCollapse", label: "Whether browse collapses agent groups by itself (auto: fold them away unless the user is on one; off: leave each group as the user set it)", values: &["auto", "off"], default: "auto" },
    SettingSpec { id: "idleMinutes", label: "Close agent tabs untouched for this many minutes", values: &["10", "30", "60", "never"], default: "10" },
    SettingSpec { id: "humanInput", label: "Human-like input (off is faster, but easier for sites to flag)", values: &["on", "off"], default: "on" },
    SettingSpec { id: "muteTabs", label: "Mute the tabs agents open (on keeps them quiet)", values: &["on", "off"], default: "off" },
    SettingSpec { id: "handoffNotifications", label: "System notification on a handoff (only while recorded, or every handoff)", values: &["recording", "always"], default: "recording" },
];
