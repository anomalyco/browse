//! Derives coherent CDP `Emulation.setUserAgentOverride` parameters (`platform` and `userAgentMetadata`) from a
//! User-Agent string so overriding the UA does not wipe `navigator.userAgentData` or `Sec-CH-UA*` Client Hints.

use serde_json::{Value, json};

const GREASE_CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
const GREASE_VERSIONS: [&str; 3] = ["8", "99", "24"];
const TWO_BRAND_ORDERS: [[usize; 2]; 2] = [[0, 1], [1, 0]];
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
    form_factor: &'static str,
    wow64: bool,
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
            form_factor: "Mobile",
            wow64: false,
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
            form_factor: "Tablet",
            wow64: false,
        };
    }
    if ua.contains("Android") {
        let mobile = ua.contains("Mobile");
        return PlatformInfo {
            navigator_platform: Some("Linux armv8l"),
            ch_platform: "Android",
            platform_version: parse_dotted_version(ua, "Android ").unwrap_or_else(|| "14.0.0".into()),
            architecture: "",
            bitness: "",
            model: parse_android_model(ua),
            mobile,
            form_factor: if mobile { "Mobile" } else { "Desktop" },
            wow64: false,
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
            form_factor: "Desktop",
            wow64: false,
        };
    }
    if ua.contains("Windows") {
        let is_arm = ua.contains("ARM64") || ua.contains("arm64");
        return PlatformInfo {
            navigator_platform: Some("Win32"),
            ch_platform: "Windows",
            platform_version: parse_dotted_version(ua, "Windows NT ").unwrap_or_else(|| "10.0.0".into()),
            architecture: if is_arm { "arm" } else { "x86" },
            bitness: "64",
            model: String::new(),
            mobile: false,
            form_factor: "Desktop",
            wow64: ua.contains("WOW64"),
        };
    }
    if ua.contains("CrOS") {
        let (is_arm, platform_version) = parse_cros(ua);
        return PlatformInfo {
            navigator_platform: Some(if is_arm { "Linux aarch64" } else { "Linux x86_64" }),
            ch_platform: "Chrome OS",
            platform_version: platform_version.unwrap_or_else(|| "14541.0.0".into()),
            architecture: if is_arm { "arm" } else { "x86" },
            bitness: "64",
            model: String::new(),
            mobile: false,
            form_factor: "Desktop",
            wow64: false,
        };
    }
    if ua.contains("Linux") {
        let is_arm = ua.contains("aarch64") || ua.contains("arm");
        return PlatformInfo {
            navigator_platform: Some(if is_arm { "Linux aarch64" } else { "Linux x86_64" }),
            ch_platform: "Linux",
            // Fixed fallback for Chromium < 144; chromium_metadata clears it for M144+.
            platform_version: "6.5.0".into(),
            architecture: if is_arm { "arm" } else { "x86" },
            bitness: "64",
            model: String::new(),
            mobile: false,
            form_factor: "Desktop",
            wow64: false,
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
        form_factor: "Desktop",
        wow64: false,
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
    let (base_major, base_full) = chrome.clone().or(chromium).or_else(|| edge.clone())?;

    let grease_brand = format!(
        "Not{}A{}Brand",
        GREASE_CHARS[(base_major as usize) % GREASE_CHARS.len()],
        GREASE_CHARS[(base_major as usize + 1) % GREASE_CHARS.len()],
    );
    let grease_major = GREASE_VERSIONS[(base_major as usize) % GREASE_VERSIONS.len()].to_string();
    let grease_full = format!("{grease_major}.0.0.0");

    // Edge UAs often reduce the Chrome/ token to `.0.0.0` while keeping the full version in Edg/.
    let chromium_full = match &edge {
        Some((major, full)) if *major == base_major && is_reduced_version(&base_full) && !is_reduced_version(full) => {
            full.clone()
        }
        _ => base_full,
    };

    let secondary = if let Some((major, full)) = edge {
        Some(("Microsoft Edge", major, full))
    } else if let Some((major, full)) = opera {
        Some(("Opera", major, full))
    } else if chrome.is_some() {
        Some(("Google Chrome", base_major, chromium_full.clone()))
    } else {
        None
    };

    let full_version = secondary
        .as_ref()
        .map(|(_, _, full)| full.clone())
        .unwrap_or_else(|| chromium_full.clone());

    let mut entries: Vec<(String, String, String)> = vec![
        (grease_brand, grease_major, grease_full),
        ("Chromium".into(), base_major.to_string(), chromium_full),
    ];
    let order: &[usize] = if let Some((brand, major, full)) = secondary {
        entries.push((brand.into(), major.to_string(), full));
        &BRAND_ORDERS[(base_major as usize) % BRAND_ORDERS.len()]
    } else {
        &TWO_BRAND_ORDERS[(base_major as usize) % TWO_BRAND_ORDERS.len()]
    };
    let entries = scatter_brands(entries, order);

    let brands: Vec<Value> = entries
        .iter()
        .map(|(brand, major, _)| json!({ "brand": brand, "version": major }))
        .collect();

    let full_version_list: Vec<Value> = entries
        .iter()
        .map(|(brand, _, full)| json!({ "brand": brand, "version": full }))
        .collect();

    // Chromium enabled ReduceUserAgentDataLinuxPlatformVersion as stable on Linux in M144 (143 was
    // still experimental); older Linux overrides keep the fixed fallback without probing the host.
    let platform_version = if platform.ch_platform == "Linux" && base_major >= 144 {
        ""
    } else {
        platform.platform_version.as_str()
    };

    // Always send fullVersion and fullVersionList, even for reduced `.0.0.0` UAs: CDP fills
    // omitted fields from the actual browser, which would leak a mismatched target's version or
    // branding (for example Google Chrome on a Chromium or Edge override).
    Some(json!({
        "brands": brands,
        "fullVersionList": full_version_list,
        "fullVersion": full_version,
        "platform": platform.ch_platform,
        "platformVersion": platform_version,
        "architecture": platform.architecture,
        "model": platform.model,
        "mobile": platform.mobile,
        "bitness": platform.bitness,
        "wow64": platform.wow64,
        "formFactors": [platform.form_factor],
    }))
}

/// Applies a Chromium `GenerateBrandVersionList` permutation as a scatter (`out[order[i]] = entries[i]`).
fn scatter_brands<T: Default + Clone>(entries: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut out = vec![T::default(); order.len()];
    for (entry, &slot) in entries.into_iter().zip(order) {
        out[slot] = entry;
    }
    out
}

fn is_reduced_version(full: &str) -> bool {
    let mut parts = full.split('.');
    parts.next().is_some() && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b == b'0'))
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

fn parse_cros(ua: &str) -> (bool, Option<String>) {
    let Some(idx) = ua.find("CrOS ") else { return (false, None) };
    let mut tokens = ua[idx + "CrOS ".len()..].split_whitespace();
    let arch = tokens.next().unwrap_or_default();
    let is_arm = arch.contains("aarch64") || arch.contains("arm");
    let version = tokens.next().and_then(|tok| {
        let raw: String = tok.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        normalize_three_parts(&raw)
    });
    (is_arm, version)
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

    fn brand_pairs<'a>(meta: &'a Value, key: &str) -> Vec<(&'a str, &'a str)> {
        meta[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["brand"].as_str().unwrap(), b["version"].as_str().unwrap()))
            .collect()
    }

    #[test]
    fn reset_produces_empty_user_agent_only() {
        assert_eq!(user_agent_override_params(None), json!({ "userAgent": "" }));
        assert_eq!(user_agent_override_params(Some("")), json!({ "userAgent": "" }));
        assert_eq!(user_agent_override_params(Some("   ")), json!({ "userAgent": "" }));
    }

    #[test]
    fn brand_order_matches_chromium_scatter_for_all_six_permutations() {
        // 120..=125 cover major % 6 == 0..=5; 123/141 (mod 3) and 124/142 (mod 4) are non-self-inverse.
        let cases = [
            (120, [("Not_A Brand", "8"), ("Chromium", "120"), ("Google Chrome", "120")]),
            (121, [("Not A(Brand", "99"), ("Google Chrome", "121"), ("Chromium", "121")]),
            (122, [("Chromium", "122"), ("Not(A:Brand", "24"), ("Google Chrome", "122")]),
            (123, [("Google Chrome", "123"), ("Not:A-Brand", "8"), ("Chromium", "123")]),
            (124, [("Chromium", "124"), ("Google Chrome", "124"), ("Not-A.Brand", "99")]),
            (125, [("Google Chrome", "125"), ("Chromium", "125"), ("Not.A/Brand", "24")]),
            (141, [("Google Chrome", "141"), ("Not?A_Brand", "8"), ("Chromium", "141")]),
            (142, [("Chromium", "142"), ("Google Chrome", "142"), ("Not_A Brand", "99")]),
        ];
        for (major, expected) in cases {
            let ua = format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.6000.1 Safari/537.36"
            );
            let params = user_agent_override_params(Some(&ua));
            let meta = &params["userAgentMetadata"];
            assert_eq!(brand_pairs(meta, "brands"), expected.to_vec(), "major {major}");
            let full_brands: Vec<&str> = brand_pairs(meta, "fullVersionList").into_iter().map(|(b, _)| b).collect();
            let expected_brands: Vec<&str> = expected.iter().map(|(b, _)| *b).collect();
            assert_eq!(full_brands, expected_brands, "fullVersionList order for major {major}");
        }
    }

    #[test]
    fn unbranded_chromium_shuffles_two_brand_list() {
        let even = user_agent_override_params(Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/134.0.6998.35 Safari/537.36",
        ));
        assert_eq!(
            brand_pairs(&even["userAgentMetadata"], "brands"),
            vec![("Not:A-Brand", "24"), ("Chromium", "134")]
        );

        let odd = user_agent_override_params(Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/135.0.7049.52 Safari/537.36",
        ));
        assert_eq!(
            brand_pairs(&odd["userAgentMetadata"], "brands"),
            vec![("Chromium", "135"), ("Not-A.Brand", "8")]
        );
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
        assert_eq!(meta["formFactors"], json!(["Desktop"]));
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
    fn macos_overrides_do_not_depend_on_relay_host() {
        // Frozen or missing macOS UA versions must use a fixed fallback rather than probing the
        // relay host's OS version or CPU architecture, which would leak during --remote sessions.
        let cases = [
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.7103.48 Safari/537.36",
                "15.0.0",
            ),
            (
                "Mozilla/5.0 (Macintosh) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.7103.48 Safari/537.36",
                "15.0.0",
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 13_5) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/145.0.7103.48 Safari/537.36",
                "13.5.0",
            ),
        ];
        for (ua, expected_version) in cases {
            let params = user_agent_override_params(Some(ua));
            let meta = &params["userAgentMetadata"];
            assert_eq!(meta["platform"], "macOS", "ua: {ua}");
            assert_eq!(meta["platformVersion"], expected_version, "ua: {ua}");
            assert_eq!(meta["architecture"], "arm", "ua: {ua}");
            assert_eq!(meta["bitness"], "64", "ua: {ua}");
        }
    }

    #[test]
    fn linux_platform_version_clears_at_chromium_144() {
        // ReduceUserAgentDataLinuxPlatformVersion reached stable on Linux in M144.
        let cases = [
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
                "6.5.0",
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.7499.40 Safari/537.36",
                "6.5.0",
            ),
            (
                "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/143.0.7499.40 Safari/537.36",
                "6.5.0",
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/144.0.7559.59 Safari/537.36",
                "",
            ),
            (
                "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/144.0.7559.59 Safari/537.36",
                "",
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36",
                "",
            ),
        ];
        for (ua, expected_version) in cases {
            let params = user_agent_override_params(Some(ua));
            let meta = &params["userAgentMetadata"];
            assert_eq!(meta["platform"], "Linux", "ua: {ua}");
            assert_eq!(meta["platformVersion"], expected_version, "ua: {ua}");
        }
    }

    #[test]
    fn windows_linux_cros_android_and_edge_derive_expected_metadata() {
        let win = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ));
        assert_eq!(win["platform"], "Win32");
        let win_meta = &win["userAgentMetadata"];
        assert_eq!(win_meta["platform"], "Windows");
        assert_eq!(win_meta["platformVersion"], "10.0.0");
        assert_eq!(win_meta["architecture"], "x86");
        assert_eq!(win_meta["wow64"], false);
        assert_eq!(win_meta["mobile"], false);
        assert_eq!(win_meta["formFactors"], json!(["Desktop"]));
        // Reduced `.0.0.0` UAs still send explicit full-version fields instead of relying on CDP defaults.
        assert_eq!(win_meta["fullVersion"], "134.0.0.0");
        assert_eq!(
            brand_pairs(win_meta, "fullVersionList"),
            vec![("Chromium", "134.0.0.0"), ("Not:A-Brand", "24.0.0.0"), ("Google Chrome", "134.0.0.0")]
        );

        let win_arm = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; ARM64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Safari/537.36",
        ));
        assert_eq!(win_arm["userAgentMetadata"]["architecture"], "arm");

        let win_wow64 = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Safari/537.36",
        ));
        assert_eq!(win_wow64["userAgentMetadata"]["wow64"], true);

        let linux = user_agent_override_params(Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ));
        assert_eq!(linux["platform"], "Linux x86_64");
        assert_eq!(linux["userAgentMetadata"]["platform"], "Linux");
        assert_eq!(linux["userAgentMetadata"]["platformVersion"], "6.5.0");
        assert_eq!(linux["userAgentMetadata"]["mobile"], false);
        assert_eq!(linux["userAgentMetadata"]["formFactors"], json!(["Desktop"]));

        let cros = user_agent_override_params(Some(
            "Mozilla/5.0 (X11; CrOS aarch64 15823.51.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Safari/537.36",
        ));
        assert_eq!(cros["platform"], "Linux aarch64");
        assert_eq!(cros["userAgentMetadata"]["platform"], "Chrome OS");
        assert_eq!(cros["userAgentMetadata"]["platformVersion"], "15823.51.0");
        assert_eq!(cros["userAgentMetadata"]["architecture"], "arm");
        assert_eq!(cros["userAgentMetadata"]["formFactors"], json!(["Desktop"]));

        let android = user_agent_override_params(Some(
            "Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/UQ1A.240205.002) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Mobile Safari/537.36",
        ));
        assert_eq!(android["platform"], "Linux armv8l");
        assert_eq!(android["userAgentMetadata"]["platform"], "Android");
        assert_eq!(android["userAgentMetadata"]["platformVersion"], "14.0.0");
        assert_eq!(android["userAgentMetadata"]["model"], "Pixel 8");
        assert_eq!(android["userAgentMetadata"]["mobile"], true);
        assert_eq!(android["userAgentMetadata"]["formFactors"], json!(["Mobile"]));
        assert_eq!(android["userAgentMetadata"]["fullVersion"], "134.0.6998.35");

        let tablet = user_agent_override_params(Some(
            "Mozilla/5.0 (Linux; Android 14; Pixel Tablet Build/UP1A.231105.003) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.35 Safari/537.36",
        ));
        assert_eq!(tablet["userAgentMetadata"]["mobile"], false);
        assert_eq!(tablet["userAgentMetadata"]["formFactors"], json!(["Desktop"]));

        let edge = user_agent_override_params(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.3124.66",
        ));
        let edge_meta = &edge["userAgentMetadata"];
        let edge_brands = edge_meta["brands"].as_array().unwrap();
        assert!(edge_brands.iter().any(|b| b["brand"] == "Microsoft Edge" && b["version"] == "134"));
        assert!(!edge_brands.iter().any(|b| b["brand"] == "Google Chrome"));
        assert_eq!(edge_meta["fullVersion"], "134.0.3124.66");
        assert!(brand_pairs(edge_meta, "fullVersionList").contains(&("Microsoft Edge", "134.0.3124.66")));
        assert!(brand_pairs(edge_meta, "fullVersionList").contains(&("Chromium", "134.0.3124.66")));
    }

    #[test]
    fn reduced_overrides_do_not_inherit_mismatched_target_full_versions() {
        // CDP fills omitted fullVersion and fullVersionList from the actual browser.
        let target = json!({
            "fullVersion": "145.0.7103.48",
            "fullVersionList": [
                { "brand": "Not:A-Brand", "version": "99.0.0.0" },
                { "brand": "Google Chrome", "version": "145.0.7103.48" },
                { "brand": "Chromium", "version": "145.0.7103.48" }
            ]
        });
        let apply_cdp_defaults = |meta: &Value| {
            let mut effective = meta.clone();
            for key in ["fullVersion", "fullVersionList"] {
                if effective.get(key).is_none() {
                    effective[key] = target[key].clone();
                }
            }
            effective
        };

        let cases = [
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
                vec![("Chromium", "134.0.0.0"), ("Not:A-Brand", "24.0.0.0"), ("Google Chrome", "134.0.0.0")],
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/134.0.0.0 Safari/537.36",
                vec![("Not:A-Brand", "24.0.0.0"), ("Chromium", "134.0.0.0")],
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0",
                vec![("Chromium", "134.0.0.0"), ("Not:A-Brand", "24.0.0.0"), ("Microsoft Edge", "134.0.0.0")],
            ),
        ];
        for (ua, expected_full_list) in cases {
            let params = user_agent_override_params(Some(ua));
            let effective = apply_cdp_defaults(&params["userAgentMetadata"]);
            assert_eq!(effective["fullVersion"], "134.0.0.0", "ua: {ua}");
            assert_eq!(brand_pairs(&effective, "fullVersionList"), expected_full_list, "ua: {ua}");
        }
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