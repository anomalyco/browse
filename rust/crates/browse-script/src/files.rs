//! `files` in execute code: paths, reads and writes inside the file roots, using `browse_core::files`.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use base64::Engine;
use browse_core::files as rules;
use serde_json::{Value, json};

const MAX_READ: usize = 25 * 1024 * 1024;
const DEFAULT_MAX_COPY: u64 = 512 * 1024 * 1024;

fn max_copy_bytes() -> u64 {
    std::env::var("OPENCODE_BROWSER_MAX_DOWNLOAD_BYTES")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(DEFAULT_MAX_COPY)
}

/// `{ op: "info" | "path" | "write" | "read" | "copy", target?, source?, text?, base64?, encoding? }`.
pub fn run(roots: &[PathBuf], payload: &Value) -> Result<Value> {
    let target = payload["target"].as_str().unwrap_or_default();
    match payload["op"].as_str().unwrap_or_default() {
        "info" => {
            let dir = rules::output_path(roots, "file", "files.dir").ok().and_then(|p| p.parent().map(|d| d.display().to_string()));
            Ok(json!({ "dir": dir, "roots": roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>() }))
        }
        "path" => Ok(Value::String(rules::output_path(roots, target, "files.path")?.display().to_string())),
        "write" => {
            let path = rules::output_path(roots, target, "files.write")?;
            let bytes = match (payload["text"].as_str(), payload["base64"].as_str()) {
                (Some(text), _) => text.as_bytes().to_vec(),
                (None, Some(data)) => base64::engine::general_purpose::STANDARD.decode(data).context("files.write: bad bytes")?,
                _ => bail!("files.write needs a string or bytes"),
            };
            rules::write(roots, &path, &bytes, "files.write")?;
            Ok(Value::String(path.display().to_string()))
        }
        "read" => {
            let bytes = rules::read(roots, target, "files.read", MAX_READ)?;
            Ok(match payload["encoding"].as_str() {
                Some("base64") => json!({ "base64": base64::engine::general_purpose::STANDARD.encode(&bytes) }),
                Some(_) => json!({ "text": String::from_utf8_lossy(&bytes) }),
                None => json!({ "base64": base64::engine::general_purpose::STANDARD.encode(&bytes) }),
            })
        }
        "copy" => {
            let source = payload["source"].as_str().unwrap_or_default();
            if source.is_empty() {
                bail!("files.copy needs a source path");
            }
            let real_source = rules::check_upload(source, roots).context("files.copy: invalid source path")?;
            let dest = rules::output_path(roots, target, "files.copy")?;
            rules::copy_verified(roots, &real_source, &dest, None, max_copy_bytes(), "files.copy")?;
            Ok(Value::String(dest.display().to_string()))
        }
        other => bail!("unknown files operation {other}"),
    }
}
