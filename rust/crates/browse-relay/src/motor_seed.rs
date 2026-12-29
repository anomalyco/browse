//! Per-(install, profile, site) HMAC-SHA256 seed for consistent within-site pointer pacing.

use std::io::Read;
use std::path::Path;

use browse_core::rand::random_bytes;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use url::{Host, Url};

use crate::pairing::{acquire_file_lock, pairing_write_lock_for};
use crate::paths::{self, Paths};
use crate::relay::Relay;

const SEED_LEN: usize = 32;
const SEED_FILE: &str = "motor-seed";
const SEED_LOCK_FILE: &str = "motor-seed.lock";

/// Common two-label public suffixes, strictly sorted for `binary_search`, so sibling subdomains
/// on shared hosts or country-code SLDs do not share a single site key.
const TWO_LABEL_SUFFIXES: &[&str] = &[
    "ac.uk",
    "amazonaws.com",
    "azurewebsites.net",
    "cloudfront.net",
    "co.id",
    "co.il",
    "co.in",
    "co.jp",
    "co.kr",
    "co.nz",
    "co.th",
    "co.uk",
    "co.za",
    "com.ar",
    "com.au",
    "com.br",
    "com.cn",
    "com.hk",
    "com.mx",
    "com.my",
    "com.ph",
    "com.pl",
    "com.sg",
    "com.tr",
    "com.tw",
    "com.ua",
    "com.vn",
    "edu.au",
    "github.io",
    "gov.au",
    "gov.uk",
    "herokuapp.com",
    "ne.jp",
    "net.au",
    "net.cn",
    "netlify.app",
    "or.jp",
    "org.au",
    "org.cn",
    "org.uk",
    "pages.dev",
    "vercel.app",
    "workers.dev",
];

/// Extracts a normalized registrable-site key (or IP/single-label host) from `url`.
/// Returns `None` for non-host URLs such as `about:blank`, `data:`, `file:`, or invalid input.
pub(crate) fn site_key(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() == "file" {
        return None;
    }
    match parsed.host()? {
        Host::Ipv4(ip) => Some(ip.to_string()),
        Host::Ipv6(ip) => Some(ip.to_string()),
        Host::Domain(domain) => {
            let lowered = domain.to_ascii_lowercase();
            let trimmed = lowered.trim_end_matches('.');
            if trimmed.is_empty() {
                return None;
            }
            let labels: Vec<&str> = trimmed.split('.').collect();
            if labels.iter().any(|label| label.is_empty()) {
                return None;
            }
            if labels.len() <= 2 {
                return Some(trimmed.to_string());
            }
            let tail = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
            let keep = if TWO_LABEL_SUFFIXES.binary_search(&tail.as_str()).is_ok() { 3 } else { 2 };
            Some(labels[labels.len() - keep..].join("."))
        }
    }
}

/// Derives a domain-separated, length-prefixed 32-byte seed for `(install_seed, profile_id, site_key)`.
pub(crate) fn derive_motor_seed(install_seed: &[u8; SEED_LEN], profile_id: &str, site_key: &str) -> [u8; SEED_LEN] {
    let mut mac = Hmac::<Sha256>::new_from_slice(install_seed).expect("HMAC takes any key length");
    mac.update(b"browse-motor-v1\0");
    mac.update(&(profile_id.len() as u64).to_le_bytes());
    mac.update(profile_id.as_bytes());
    mac.update(&(site_key.len() as u64).to_le_bytes());
    mac.update(site_key.as_bytes());
    mac.finalize().into_bytes().into()
}

fn read_seed(path: &Path) -> Option<[u8; SEED_LEN]> {
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || meta.len() != SEED_LEN as u64 {
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() != SEED_LEN as u64 {
        return None;
    }
    let mut buf = Vec::with_capacity(SEED_LEN + 1);
    file.by_ref().take((SEED_LEN + 1) as u64).read_to_end(&mut buf).ok()?;
    let seed: [u8; SEED_LEN] = buf.try_into().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    Some(seed)
}

/// Loads this install's 32-byte motor seed from `paths.data/motor-seed`, creating or repairing it
/// atomically with `0600` permissions on first use under an in-process mutex and cross-process
/// file lock. If locking or disk I/O fails, returns an ephemeral random seed so input calls still
/// succeed.
pub(crate) fn load_or_create_install_seed(paths: &Paths) -> [u8; SEED_LEN] {
    let file = paths.data.join(SEED_FILE);
    if let Some(existing) = read_seed(&file) {
        return existing;
    }
    let lock = pairing_write_lock_for(&paths.data);
    let _in_proc = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(_file_lock) = acquire_file_lock(&paths.data.join(SEED_LOCK_FILE)) else {
        return read_seed(&file).unwrap_or_else(random_bytes::<SEED_LEN>);
    };
    if let Some(existing) = read_seed(&file) {
        return existing;
    }
    let candidate = random_bytes::<SEED_LEN>();
    if std::fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_dir()) {
        return candidate;
    }
    if paths::write_private(&file, &candidate).is_err() {
        return read_seed(&file).unwrap_or(candidate);
    }
    read_seed(&file).unwrap_or(candidate)
}

impl Relay {
    /// Lazily loads or creates this install's motor seed. Callers must not hold `self.state`.
    pub(crate) fn install_motor_seed(&self) -> [u8; SEED_LEN] {
        *self.motor_seed.get_or_init(|| load_or_create_install_seed(&self.paths))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use browse_core::Browser;
    use browse_core::rand::random_hex;

    use super::*;
    use crate::browser::RelayBrowser;
    use crate::relay::{RelayConfig, TabInit, TabKey};

    #[test]
    fn suffixes_are_strictly_sorted() {
        assert!(TWO_LABEL_SUFFIXES.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn site_key_normalizes_domains_ips_and_rejects_non_hosts() {
        assert_eq!(site_key("https://www.example.com/a").as_deref(), Some("example.com"));
        assert_eq!(site_key("https://shop.example.com:8443/b").as_deref(), Some("example.com"));
        assert_eq!(site_key("https://EXAMPLE.COM./").as_deref(), Some("example.com"));
        assert_eq!(site_key("https://a.co.uk").as_deref(), Some("a.co.uk"));
        assert_eq!(site_key("https://b.co.uk").as_deref(), Some("b.co.uk"));
        assert_ne!(site_key("https://a.co.uk"), site_key("https://b.co.uk"));
        assert_eq!(site_key("https://a.github.io").as_deref(), Some("a.github.io"));
        assert_ne!(site_key("https://a.github.io"), site_key("https://b.github.io"));
        assert_eq!(site_key("http://127.0.0.1:8080").as_deref(), Some("127.0.0.1"));
        assert_eq!(site_key("http://[::1]:8080").as_deref(), Some("::1"));
        assert_eq!(site_key("http://localhost:3000").as_deref(), Some("localhost"));
        assert_eq!(site_key("about:blank"), None);
        assert_eq!(site_key("data:text/html,hi"), None);
        assert_eq!(site_key("file:///etc/hosts"), None);
        assert_eq!(site_key("not a url"), None);
    }

    #[test]
    fn derive_motor_seed_is_deterministic_and_collision_resistant() {
        let install_a = [1u8; 32];
        let install_b = [2u8; 32];
        assert_eq!(
            derive_motor_seed(&install_a, "prof-1", "example.com"),
            derive_motor_seed(&install_a, "prof-1", "example.com")
        );
        assert_ne!(
            derive_motor_seed(&install_a, "prof-1", "example.com"),
            derive_motor_seed(&install_b, "prof-1", "example.com")
        );
        assert_ne!(
            derive_motor_seed(&install_a, "prof-1", "example.com"),
            derive_motor_seed(&install_a, "prof-2", "example.com")
        );
        assert_ne!(
            derive_motor_seed(&install_a, "prof-1", "example.com"),
            derive_motor_seed(&install_a, "prof-1", "other.com")
        );
        assert_ne!(derive_motor_seed(&install_a, "ab", "c"), derive_motor_seed(&install_a, "a", "bc"));
    }

    #[test]
    fn load_or_create_persists_private_seed_and_recovers_from_corruption() {
        let root = std::env::temp_dir().join(format!("browse-motor-seed-{}", random_hex(6)));
        let paths = Paths::rooted(root.clone());
        let file = paths.data.join(SEED_FILE);
        assert!(!file.exists());

        let first = load_or_create_install_seed(&paths);
        assert_eq!(std::fs::read(&file).unwrap().len(), SEED_LEN);
        assert_eq!(load_or_create_install_seed(&paths), first);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Truncated/corrupt seed is replaced cleanly with a fresh 32-byte seed.
        std::fs::write(&file, b"short").unwrap();
        let recovered = load_or_create_install_seed(&paths);
        assert_eq!(std::fs::read(&file).unwrap().len(), SEED_LEN);
        assert_eq!(load_or_create_install_seed(&paths), recovered);

        // Unwritable path (parent is a regular file) falls back to an in-memory seed.
        let blocker = root.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let bad_paths = Paths::rooted(blocker);
        let fallback = load_or_create_install_seed(&bad_paths);
        assert_eq!(fallback.len(), SEED_LEN);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn relay_browser_motor_seed_is_lazy_and_scoped_by_site() {
        let root = std::env::temp_dir().join(format!("browse-relay-motor-{}", random_hex(6)));
        let paths = Paths::rooted(root.clone());
        let relay = Relay::new(RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();

        {
            let mut st = relay.st();
            let mut init = TabInit::test_extension("T1", 1);
            init.url = "https://www.example.com/home".into();
            st.tabs.publish(TabKey { id: 1, link_key: "profile-a".into(), target_id: "T1".into(), chosen: None }, init);
        }

        let seed_file = paths.data.join(SEED_FILE);
        let browser = RelayBrowser(relay);
        assert!(!seed_file.exists(), "motor-seed must not be created on relay startup");

        assert_eq!(browser.motor_seed(1, Some("about:blank")).await, None);
        assert!(!seed_file.exists(), "about:blank must not create motor-seed");

        let from_recorded = browser.motor_seed(1, None).await.expect("seed for recorded example.com");
        assert!(seed_file.exists(), "first real site call should persist motor-seed");
        let same_site = browser.motor_seed(1, Some("https://shop.example.com/cart")).await.unwrap();
        assert_eq!(from_recorded, same_site);

        let other_site = browser.motor_seed(1, Some("https://other.org/")).await.unwrap();
        assert_ne!(from_recorded, other_site);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_load_or_create_converges_on_missing_and_truncated_seed() {
        let root = std::env::temp_dir().join(format!("browse-motor-race-{}", random_hex(6)));
        let paths = Paths::rooted(root.clone());
        let file = paths.data.join(SEED_FILE);
        let race = |paths: &Paths| -> Vec<[u8; SEED_LEN]> {
            let count = 8;
            let barrier = Arc::new(Barrier::new(count));
            let handles: Vec<_> = (0..count)
                .map(|_| {
                    let paths = paths.clone();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        load_or_create_install_seed(&paths)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        };

        let created = race(&paths);
        assert!(created.iter().all(|seed| *seed == created[0]), "missing-file racers diverged");
        assert_eq!(std::fs::read(&file).unwrap().as_slice(), &created[0]);

        std::fs::write(&file, b"trunc").unwrap();
        let repaired = race(&paths);
        assert!(repaired.iter().all(|seed| *seed == repaired[0]), "truncated-file racers diverged");
        assert_eq!(std::fs::read(&file).unwrap().as_slice(), &repaired[0]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_and_load_seed_respects_file_types_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = std::env::temp_dir().join(format!("browse-motor-types-{}", random_hex(6)));
        let paths = Paths::rooted(root.clone());
        std::fs::create_dir_all(&paths.data).unwrap();
        let file = paths.data.join(SEED_FILE);

        // (a) A 0755 directory at motor-seed stays a 0755 directory.
        std::fs::create_dir(&file).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read_seed(&file), None);
        assert_eq!(load_or_create_install_seed(&paths).len(), SEED_LEN);
        let dir_meta = std::fs::symlink_metadata(&file).unwrap();
        assert!(dir_meta.is_dir());
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o755);
        std::fs::remove_dir(&file).unwrap();

        // (b) A symlink to a 0644 file is neither read as the seed nor chmodded through.
        let target = root.join("external-target");
        let target_bytes = [0xAB; SEED_LEN];
        std::fs::write(&target, target_bytes).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, &file).unwrap();
        assert_eq!(read_seed(&file), None);
        let replaced = load_or_create_install_seed(&paths);
        assert_ne!(replaced, target_bytes);
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read(&target).unwrap().as_slice(), &target_bytes);
        let replaced_meta = std::fs::symlink_metadata(&file).unwrap();
        assert!(replaced_meta.file_type().is_file());
        assert_eq!(replaced_meta.permissions().mode() & 0o777, 0o600);

        // (c) A 0644 regular 32-byte file is read and tightened to 0600.
        let known = [0xCD; SEED_LEN];
        std::fs::write(&file, known).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_or_create_install_seed(&paths), known);
        assert_eq!(std::fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

        // (d) An oversized regular file (> 32 bytes) is rejected and repaired.
        std::fs::write(&file, [0xEF; 100]).unwrap();
        assert_eq!(read_seed(&file), None);
        let repaired = load_or_create_install_seed(&paths);
        assert_ne!(repaired, [0xEF; SEED_LEN]);
        assert_eq!(std::fs::read(&file).unwrap().as_slice(), &repaired);
        assert_eq!(std::fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

        let _ = std::fs::remove_dir_all(&root);
    }
}
