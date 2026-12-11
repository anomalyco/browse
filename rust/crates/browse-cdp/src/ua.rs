//! Derives coherent CDP `Emulation.setUserAgentOverride` parameters (`platform` and `userAgentMetadata`) from a
//! User-Agent string so overriding the UA does not wipe `navigator.userAgentData` or `Sec-CH-UA*` Client Hints.

use serde_json::{Value, json};

const GREASE_CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
const GREASE_VERSIONS: [&str; 3] = ["8", "99", "24"];
const BRAND_ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

struct PlatformInfo {
    navigator_platform: Option<&'static str>,
    ch_platform: &'static str,
    platform_version: String,
    architecture: &'static str,
    bitness: &'static str,
    model: String,
    mobile: bool,
}

/// Builds the parameter object for `Emulation.setUserAgentOverride`.
///
/// Passing `None` or an empty string produces `{ "userAgent": "" }`, clearing any active override.
pub(crate) fn user_agent_override_params(agent: Option<&str>) -> Value {
    let ua = agent.unwrap_or_default().trim();
    if ua.is_empty() {
        return json!({ "userAgent": "" });
    }
    let platform = parse_platform(ua);
    let mut params = json!({ "userAgent": ua });
    if let Some(nav_platform) = platform.navigator_platform {
        params["platform"] = json!(nav_platform);
    }
    if let Some(metadata) = chromium_metadata(ua, &platform) {
        params["userAgentMetadata"] = metadata;
    }
    params
}

fn parse_platform(ua: &str) -> PlatformInfo {
    if ua.contains("iPhone") {
        return PlatformInfo {
            navigator_platform: Some("iPhone"),
            ch_platform: "iOS",
            platform_version: parse_underscored_version(ua, "OS ").unwrap_or_else(|| "18.0.0".into()),
            architecture: "",
            bitness: "",
            model: "iPhone".into(),
            mobile: true,
        };
    }
    if ua.contains("iPad") {
        return PlatformInfo {
            navigator_platform: Some("iPad"),
            ch_platform: "iOS",
            platform_version: parse_underscored_version(ua, "OS ").unwrap_or_else(|| "18.0.0".into()),
            architecture: "",
            bitness: "",
            model: "iPad".into(),
            mobile: false,
        };
    }
    if ua.contains("Android") {
        return PlatformInfo {
            navigator_platform: Some("Linux armv8l"),
            ch_platform: "Android",
            platform_version: parse_dotted_version(ua, "Android ").unwrap_or_else(|| "14.0.0".into()),
            architecture: "",
            bitness: "",
            model: parse_android_model(ua),
            mobile: ua.contains("Mobile"),
        };
    }
    if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        let raw = parse_underscored_version(ua, "Mac OS X ");
        // Chromium freezes the Mac UA token at 10_15_7 on modern macOS releases.
        let platform_version = match raw.as_deref() {
            Some("10.15.7") | None => "15.0.0".into(),
            Some(other) => other.into(),
        };
        return PlatformInfo {
            navigator_platform: Some("MacIntel"),
            ch_platform: "macOS",
            platform_version,
            architecture: "arm",
            bitness: "64",
            model: String::new(),
            mobile: false,
        };
    }
    if ua.contains("Windows") {
        return PlatformInfo {
            navigator_platform: Some("Win32"),
            ch_platform: "Windows",
            platform_version: parse_dotted_version(ua, "Windows NT ").unwrap_or_else(|| "10.0.0".into()),
            architecture: "x86",
            bitness: "64",
            model: String::new(),
            mobile: false,
        };
    }
    if ua.contains("CrOS") {
        return PlatformInfo {
            navigator_platform: Some("Linux x86_64"),
            ch_platform: "Chrome OS",
            platform_version: "14541.0.0".into(),
            architecture: "x86",
            bitness: "64",
            model: String::new(),
            mobile: false,
        };
    }
    if ua.contains("Linux") {
        let is_arm = ua.contains("aarch64") || ua.contains("arm");
        return PlatformInfo {
            navigator_platform: Some(if is_arm { "Linux aarch64" } else { "Linux x86_64" }),
            ch_platform: "Linux",
            platform_version: "6.5.0".into(),
            architecture: if is_arm { "arm" } else { "x86" },
            bitness: "64",
            model: String::new(),
            mobile: false,
        };
    }
    PlatformInfo {
        navigator_platform: None,
        ch_platform: "",
        platform_version: String::new(),
        architecture: "",
        bitness: "",
        model: String::new(),
        mobile: false,
    }
}

fn chromium_metadata(ua: &str, platform: &PlatformInfo) -> Option<Value> {
    if ua.contains("Firefox/") || ua.contains("FxiOS/") {
        return None;
    }
    let edge = extract_token_version(ua, "Edg/").or_else(|| extract_token_version(ua, "EdgA/"));
    let opera = extract_token_version(ua, "OPR/");
    let chrome = extract_token_version(ua, "Chrome/");
    let chromium = extract_token_version(ua, "Chromium/");
    let (base_major, base_full) = chrome.clone().or(chromium.clone()).or(edge.clone())?;

    let grease_brand = format!(
        "Not{}A{}Brand",
        GREASE_CHARS[(base_major as usize) % GREASE_CHARS.len()],
        GREASE_CHARS[(base_major as usize + 1) % GREASE_CHARS.len()],
    );
    let grease_major = GREASE_VERSIONS[(base_major as usize) % GREASE_VERSIONS.len()].to_string();
    let grease_full = format!("{grease_major}.0.0.0");

    let secondary = if let Some((major, full)) = edge {
        Some(("Microsoft Edge", major, full))
    } else if let Some((major, full)) = opera {
        Some(("Opera", major, full))
    } else if chrome.is_some() {
        Some(("Google Chrome", base_major, base_full.clone()))
    } else {
        None
    };

    let mut entries: Vec<(String, String, String)> = vec![
        (grease_brand, grease_major, grease_full),
        ("Chromium".into(), base_major.to_string(), base_full.clone()),
    ];
    if let Some((brand, major, full)) = secondary {
        entries.push((brand.into(), major.to_string(), full));
        let order = BRAND_ORDERS[(base_major as usize) % BRAND_ORDERS.len()];
        entries = order.into_iter().map(|i| entries[i].clone()).collect();
    }

    let brands: Vec<Value> = entries
        .iter()
        .map(|(brand, major, _)| json!({ "brand": brand, "version": major }))
        .collect();
    let full_version_list: Vec<Value> = entries
        .iter()
        .map(|(brand, _, full)| json!({ "brand": brand, "version": full }))
        .collect();

    Some(json!({
        "brands": brands,
        "fullVersionList": full_version_list,
        "fullVersion": base_full,
        "platform": platform.ch_platform,
        "platformVersion": platform.platform_version,
        "architecture": platform.architecture,
        "model": platform.model,
        "mobile": platform.mobile,
        "bitness": platform.bitness,
        "wow64": false,
    }))
}

fn extract_token_version(ua: &str, token: &str) -> Option<(u32, String)> {
    let mut start = 0;
    while let Some(offset) = ua[start..].find(token) {
        let index = start + offset;
        let boundary = index == 0 || ua[..index].ends_with(|c: char| c.is_ascii_whitespace() || c == '(' || c == ';');
        if boundary {
            let rest = &ua[index + token.len()..];
            let raw: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            let mut parts = raw.split('.').filter(|s| !s.is_empty());
            let major = parts.next()?.parse::<u32>().ok()?;
            let mut segments: Vec<&str> = raw.split('.').filter(|s| !s.is_empty()).collect();
            while segments.len() < 4 {
                segments.push("0");
            }
            let full = segments[..4].join(".");
            return Some((major, full));
        }
        start = index + token.len();
    }
    None
}

fn normalize_three_parts(raw: &str) -> Option<String> {
    let mut parts: Vec<&str> = raw.split('.').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() || parts[0].parse::<u32>().is_err() {
        return None;
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    Some(parts[..3].join("."))
}

fn parse_dotted_version(ua: &str, prefix: &str) -> Option<String> {
    let idx = ua.find(prefix)?;
    let rest = &ua[idx + prefix.len()..];
    let raw: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    normalize_three_parts(&raw)
}

fn parse_underscored_version(ua: &str, prefix: &str) -> Option<String> {
    let idx = ua.find(prefix)?;
    let rest = &ua[idx + prefix.len()..];
    let raw: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '_' || *c == '.')
        .map(|c| if c == '_' { '.' } else { c })
        .collect();
    normalize_three_parts(&raw)
}

fn parse_android_model(ua: &str) -> String {
    let Some(build) = ua.find(" Build/") else { return String::new() };
    let before = &ua[..build];
    let Some(semi) = before.rfind(';') else { return String::new() };
    before[semi + 1..].trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_produces_empty_user_agent_only() {
        assert_eq!(user_agent_override_params(None), json!({ "userAgent": "" }));
        assert_eq!(user_agent_override_params(Some("")), json!({ "userAgent": "" }));
        assert_eq!(user_agent_override_params(Some("   ")), json!({ "userAgent": "" }));
    }

    #[test]
    fn macos_chrome_derives_platform_and_coherent_client_hints() {
        let ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.7103.48 Safari/537.36";
        let params = user_agent_override_params(Some(ua));
        assert_eq!(params["userAgent"], ua);
        assert_eq!(params["platform"], "MacIntel");
        let meta = &params["userAgentMetadata"];
        assert_eq!(meta["platform"], "macOS");
        assert_eq!(meta["platformVersion"], "15.0.0");
        assert_eq!(meta["architecture"], "arm");
        assert_eq!(meta["mobile"], false);
        assert_eq!(meta["fullVersion"], "145.0.7103.48");
        let brands = meta["brands"].as_array().unwrap();
        assert_eq!(brands.len(), 3);
        assert!(brands.iter().any(|b| b["brand"] == "Chromium" && b["version"] == "145"));
        assert!(brands.iter().any(|b| b["brand"] == "Google Chrome" && b["version"] == "145"));
        assert!(brands.iter().any(|b| b["brand"].as_str().unwrap().starts_with("Not")));
        let full_list = meta["fullVersionList"].as_array().unwrap();
        assert!(full_list.iter().any(|b| b["brand"] == "Google Chrome" && b["version"] == "145.0.7103.48"));
    }

    #[test]
    fn windows_linux_android_and_edge_derive_expected_metadata() {
        let win = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ));
        assert_eq!(win["platform"], "Win32");
        assert_eq!(win["userAgentMetadata"]["platform"], "Windows");
        assert_eq!(win["userAgentMetadata"]["platformVersion"], "10.0.0");
        assert_eq!(win["userAgentMetadata"]["architecture"], "x86");
        assert_eq!(win["userAgentMetadata"]["mobile"], false);

        let linux = user_agent_override_params(Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ));
        assert_eq!(linux["platform"], "Linux x86_64");
        assert_eq!(linux["userAgentMetadata"]["platform"], "Linux");
        assert_eq!(linux["userAgentMetadata"]["mobile"], false);

        let android = user_agent_override_params(Some(
            "Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/UQ1A.240205.002) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Mobile Safari/537.36",
        ));
        assert_eq!(android["platform"], "Linux armv8l");
        assert_eq!(android["userAgentMetadata"]["platform"], "Android");
        assert_eq!(android["userAgentMetadata"]["platformVersion"], "14.0.0");
        assert_eq!(android["userAgentMetadata"]["model"], "Pixel 8");
        assert_eq!(android["userAgentMetadata"]["mobile"], true);

        let edge = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.3124.66",
        ));
        let edge_brands = edge["userAgentMetadata"]["brands"].as_array().unwrap();
        assert!(edge_brands.iter().any(|b| b["brand"] == "Microsoft Edge" && b["version"] == "134"));
        assert!(!edge_brands.iter().any(|b| b["brand"] == "Google Chrome"));
    }

    #[test]
    fn firefox_and_non_chromium_omit_user_agent_metadata() {
        let ff = user_agent_override_params(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:138.0) Gecko/20100101 Firefox/138.0",
        ));
        assert_eq!(ff["platform"], "MacIntel");
        assert!(ff.get("userAgentMetadata").is_none());

        let custom = user_agent_override_params(Some("BrowseBot/1.0"));
        assert_eq!(custom, json!({ "userAgent": "BrowseBot/1.0" }));
    }
}