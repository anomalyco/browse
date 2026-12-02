//! Viewport, media features, user agent, geolocation, touch, and offline emulation.

use anyhow::{Result, anyhow, bail};
use browse_core::{Emulation, Geolocation, MediaFeature, MediaOverride, ToolContext, ToolOutput, ViewportOverride};
use serde_json::{Map, Value, json};

use crate::tools::{json_output, open};

const MEDIA_ENUMS: [(&str, Option<&str>, &[&str]); 5] = [
    ("colorScheme", Some("prefers-color-scheme"), &["light", "dark", "no-preference", "reset"]),
    ("reducedMotion", Some("prefers-reduced-motion"), &["reduce", "no-preference", "reset"]),
    ("forcedColors", Some("forced-colors"), &["active", "none", "reset"]),
    ("contrast", Some("prefers-contrast"), &["more", "less", "no-preference", "custom", "reset"]),
    ("media", None, &["screen", "print", "reset"]),
];

struct ParsedEmulate {
    viewport: Option<Option<ViewportOverride>>,
    media: Vec<(&'static str, Option<&'static str>, String)>,
    user_agent: Option<String>,
    geolocation: Option<Option<Geolocation>>,
    touch: Option<bool>,
    offline: Option<bool>,
}

/// Parses and validates every emulate argument in one pass before anything changes.
fn parse_emulate(args: &Value) -> Result<ParsedEmulate> {
    if args.get("permissions").is_some() {
        bail!("browse can't grant site permissions: that would answer a permission prompt the user never saw. Ask the user to allow it in the browser (handoff).");
    }
    for key in ["timezone", "locale"] {
        if args.get(key).is_some() {
            bail!("emulate can't set {key}: browsers only allow timezone and locale overrides for trusted clients, not the browser extension browse drives them through.");
        }
    }
    let mut media = Vec::new();
    for (key, feature, allowed) in MEDIA_ENUMS {
        if let Some(value) = args.get(key) {
            match value.as_str() {
                Some(v) if allowed.contains(&v) => media.push((key, feature, v.to_string())),
                _ => bail!("{key} must be one of {}; got {value}", allowed.join(", ")),
            }
        }
    }
    let viewport = match args.get("viewport") {
        None => None,
        Some(Value::String(s)) if s == "reset" => Some(None),
        Some(Value::Object(vp)) => {
            let mut dims = [0u64; 2];
            for (i, key) in ["width", "height"].into_iter().enumerate() {
                match vp.get(key).and_then(Value::as_u64) {
                    Some(n) if (1..=10_000).contains(&n) => dims[i] = n,
                    _ => bail!(
                        "viewport {key} must be a whole number of CSS pixels from 1 to 10000; got {}",
                        vp.get(key).map(Value::to_string).unwrap_or_else(|| "nothing".into())
                    ),
                }
            }
            let device_scale_factor = match vp.get("deviceScaleFactor") {
                None => 0.0,
                Some(scale) => match scale.as_f64().filter(|s| (0.0..=10.0).contains(s)) {
                    Some(s) => s,
                    None => bail!("viewport deviceScaleFactor must be a number from 0 (the screen's) to 10; got {scale}"),
                },
            };
            let mobile = match vp.get("mobile") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| anyhow!("viewport mobile must be true or false"))?,
            };
            Some(Some(ViewportOverride { width: dims[0], height: dims[1], device_scale_factor, mobile }))
        }
        Some(other) => bail!("viewport must be {{ width, height }} or \"reset\"; got {other}"),
    };
    let geolocation = match args.get("geolocation") {
        None => None,
        Some(Value::String(s)) if s == "reset" => Some(None),
        Some(Value::Object(geo)) => {
            let latitude = geo.get("latitude").and_then(Value::as_f64).filter(|l| (-90.0..=90.0).contains(l));
            let longitude = geo.get("longitude").and_then(Value::as_f64).filter(|l| (-180.0..=180.0).contains(l));
            let (Some(latitude), Some(longitude)) = (latitude, longitude) else {
                bail!("geolocation needs latitude (-90 to 90) and longitude (-180 to 180)");
            };
            let accuracy = match geo.get("accuracy") {
                None => 50.0,
                Some(acc) => acc
                    .as_f64()
                    .filter(|a| *a >= 0.0)
                    .ok_or_else(|| anyhow!("geolocation accuracy must be a non-negative number of meters"))?,
            };
            Some(Some(Geolocation { latitude, longitude, accuracy }))
        }
        Some(other) => bail!("geolocation must be {{ latitude, longitude }} or \"reset\"; got {other}"),
    };
    let parse_bool = |key: &str| -> Result<Option<bool>> {
        match args.get(key) {
            None => Ok(None),
            Some(v) => v.as_bool().map(Some).ok_or_else(|| anyhow!("{key} must be true or false")),
        }
    };
    let touch = parse_bool("touch")?;
    let offline = parse_bool("offline")?;
    let user_agent = match args.get("userAgent") {
        None => None,
        Some(agent) => match agent.as_str().filter(|a| !a.trim().is_empty()) {
            Some(a) => Some(a.to_string()),
            None => bail!("userAgent must be a non-empty string, or \"reset\""),
        },
    };
    Ok(ParsedEmulate { viewport, media, user_agent, geolocation, touch, offline })
}

pub(crate) async fn emulate(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let page = &c.page;
    let parsed = parse_emulate(&args)?;
    let mut applied = Map::new();
    let mut failed = Map::new();
    let mut record = |key: &str, result: Result<Value>| match result {
        Ok(value) => {
            applied.insert(key.into(), value);
        }
        Err(error) => {
            failed.insert(key.into(), json!(error.to_string()));
        }
    };

    if let Some(viewport) = parsed.viewport {
        let out = match &viewport {
            None => json!("reset"),
            Some(vp) => json!({ "width": vp.width, "height": vp.height, "deviceScaleFactor": vp.device_scale_factor, "mobile": vp.mobile }),
        };
        let result = page.guard_dialog(page.driver().emulate(Emulation::Viewport(viewport))).await.map(|_| out);
        record("viewport", result);
    }

    if !parsed.media.is_empty() {
        let mut state = page.media_emulation();
        for (_, feature, value) in &parsed.media {
            match feature {
                Some(name) if value == "reset" => {
                    state.features.remove(*name);
                }
                Some(name) => {
                    state.features.insert((*name).into(), value.clone());
                }
                None => {
                    state.media = if value == "reset" { String::new() } else { value.clone() };
                }
            }
        }
        let features: Vec<MediaFeature> = state
            .features
            .iter()
            .map(|(name, value)| MediaFeature { name: name.clone(), value: value.clone() })
            .collect();
        match page
            .guard_dialog(page.driver().emulate(Emulation::Media(MediaOverride { media: state.media.clone(), features })))
            .await
        {
            Ok(_) => {
                page.set_media_emulation(state);
                for (key, _, value) in &parsed.media {
                    record(key, Ok(json!(value)));
                }
            }
            Err(error) => {
                for (key, _, _) in &parsed.media {
                    record(key, Err(anyhow!("{error}")));
                }
            }
        }
    }

    if let Some(agent) = parsed.user_agent {
        let value = (agent != "reset").then(|| agent.clone());
        let result = page.guard_dialog(page.driver().emulate(Emulation::UserAgent(value))).await.map(|_| json!(agent));
        record("userAgent", result);
    }

    if let Some(geo) = parsed.geolocation {
        let out = match &geo {
            None => json!("reset"),
            Some(g) => json!({ "latitude": g.latitude, "longitude": g.longitude, "accuracy": g.accuracy, "note": "the site still needs the user's location permission" }),
        };
        let result = page.guard_dialog(page.driver().emulate(Emulation::Geolocation(geo))).await.map(|_| out);
        record("geolocation", result);
    }

    if let Some(touch) = parsed.touch {
        let result = page.guard_dialog(page.driver().emulate(Emulation::Touch(touch.then_some(5)))).await.map(|_| json!(touch));
        record("touch", result);
    }

    if let Some(offline) = parsed.offline {
        let result = page.guard_dialog(page.driver().emulate(Emulation::Offline(offline))).await.map(|_| json!(offline));
        record("offline", result);
    }

    if applied.is_empty() && failed.is_empty() {
        bail!("emulate needs something to change: viewport, colorScheme, reducedMotion, forcedColors, contrast, media, userAgent, geolocation, touch or offline");
    }
    if applied.is_empty() {
        let reasons: Vec<String> = failed.iter().map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or(""))).collect();
        bail!("The browser rejected every setting: {}", reasons.join("; "));
    }
    let mut out = json!({ "applied": applied });
    if !failed.is_empty() {
        out["failed"] = Value::Object(failed);
    }
    Ok(json_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_resets_in_one_pass() {
        let parsed = parse_emulate(&json!({
            "viewport": { "width": 1280, "height": 720 },
            "geolocation": { "latitude": 37.77, "longitude": -122.41 },
            "colorScheme": "dark",
            "media": "reset",
            "userAgent": "Custom/1.0",
            "touch": true,
            "offline": false,
        }))
        .unwrap();
        let vp = parsed.viewport.unwrap().unwrap();
        assert_eq!((vp.width, vp.height, vp.device_scale_factor, vp.mobile), (1280, 720, 0.0, false));
        let geo = parsed.geolocation.unwrap().unwrap();
        assert_eq!((geo.latitude, geo.longitude, geo.accuracy), (37.77, -122.41, 50.0));
        assert_eq!(
            parsed.media,
            vec![
                ("colorScheme", Some("prefers-color-scheme"), "dark".into()),
                ("media", None, "reset".into()),
            ]
        );
        assert_eq!(parsed.user_agent.as_deref(), Some("Custom/1.0"));
        assert_eq!(parsed.touch, Some(true));
        assert_eq!(parsed.offline, Some(false));

        let reset = parse_emulate(&json!({ "viewport": "reset", "geolocation": "reset" })).unwrap();
        assert!(matches!(reset.viewport, Some(None)));
        assert!(matches!(reset.geolocation, Some(None)));
    }

    #[test]
    fn rejects_invalid_and_unsupported_arguments_with_exact_messages() {
        let cases = [
            (json!({ "permissions": ["geolocation"] }), "can't grant site permissions"),
            (json!({ "timezone": "UTC" }), "emulate can't set timezone"),
            (json!({ "locale": "en-US" }), "emulate can't set locale"),
            (json!({ "colorScheme": "sepia" }), "colorScheme must be one of light, dark, no-preference, reset"),
            (json!({ "viewport": { "width": 0, "height": 500 } }), "viewport width must be a whole number"),
            (json!({ "viewport": { "width": 800, "height": 10001 } }), "viewport height must be a whole number"),
            (json!({ "viewport": { "width": 800, "height": 600, "deviceScaleFactor": 11.0 } }), "viewport deviceScaleFactor"),
            (json!({ "viewport": { "width": 800, "height": 600, "deviceScaleFactor": -0.1 } }), "viewport deviceScaleFactor"),
            (json!({ "viewport": { "width": 800, "height": 600, "mobile": "yes" } }), "viewport mobile must be true or false"),
            (json!({ "geolocation": { "latitude": 91.0, "longitude": 0.0 } }), "geolocation needs latitude"),
            (json!({ "geolocation": { "latitude": 0.0, "longitude": 0.0, "accuracy": -1.0 } }), "geolocation accuracy"),
            (json!({ "touch": "yes" }), "touch must be true or false"),
            (json!({ "offline": 1 }), "offline must be true or false"),
            (json!({ "userAgent": "   " }), "userAgent must be a non-empty string"),
        ];
        for (input, needle) in cases {
            let err = parse_emulate(&input).err().unwrap_or_else(|| panic!("expected error for {input}")).to_string();
            assert!(err.contains(needle), "{input}: got {err:?}, expected substring {needle:?}");
        }
    }
}
