//! Named services and their sync state.
//!
//! A service is a server-hosted Harn hub that owns the catalog, all profiles
//! and their portable overlays and serves the board plus sync API. A
//! `services.json` under the config directory holds both sides of the link: a
//! bind (listen address, public URL and token) on the server, and a client
//! (URL and token) on machines that pull bundles. Tokens are secrets, so the
//! file is private (0600) and never printed by `harn service list`.

use crate::error::{Error, Result};
use crate::roots::Roots;
use crate::util::atomic_write;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub const SERVICES_FILE: &str = "services.json";
pub const BUNDLE_VERSION: u32 = 1;
pub const ALL_PROFILES_MODE: &str = "all-profiles";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Service {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl Service {
    pub fn is_all_profiles(&self) -> bool {
        self.mode.as_deref() == Some(ALL_PROFILES_MODE)
    }
}

pub fn file(config_dir: &Path) -> PathBuf {
    config_dir.join(SERVICES_FILE)
}

pub fn all(config_dir: &Path) -> Result<BTreeMap<String, Service>> {
    let path = file(config_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(Error::io(format!("read {}", path.display()), err)),
    };
    serde_json::from_slice(&bytes)
        .map_err(|err| Error::json(format!("parse {}", path.display()), err))
}

pub fn save(config_dir: &Path, services: &BTreeMap<String, Service>) -> Result<()> {
    fs::create_dir_all(config_dir)
        .map_err(|err| Error::io(format!("create {}", config_dir.display()), err))?;
    let mut bytes = serde_json::to_vec_pretty(services)?;
    bytes.push(b'\n');
    atomic_write(&file(config_dir), &bytes, 0o600)?;
    let path = file(config_dir);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|err| Error::io(format!("chmod {}", path.display()), err))
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(Error::InvalidInput(format!(
            "invalid service name {name:?}: use lowercase letters, digits and hyphens"
        )));
    }
    Ok(())
}

pub fn get(config_dir: &Path, name: &str) -> Result<Option<Service>> {
    validate_name(name)?;
    Ok(all(config_dir)?.remove(name))
}

pub fn set(config_dir: &Path, name: &str, service: Service) -> Result<()> {
    validate_name(name)?;
    let mut services = all(config_dir)?;
    services.insert(name.to_string(), service);
    save(config_dir, &services)
}

pub fn remove(config_dir: &Path, name: &str) -> Result<bool> {
    validate_name(name)?;
    let mut services = all(config_dir)?;
    let removed = services.remove(name).is_some();
    if removed {
        save(config_dir, &services)?;
    }
    Ok(removed)
}

pub fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|err| Error::io("read /dev/urandom", err))?;
    let mut token = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut token, "{byte:02x}");
    }
    Ok(token)
}

pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// A canonical copy of the catalog, all profiles, and their portable overlays.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProfileBundle {
    pub json: String,
    #[serde(default)]
    pub overlay: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Bundle {
    pub version: u32,
    #[serde(default)]
    pub catalog: BTreeMap<String, String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileBundle>,
}

#[derive(Clone, Debug, Default)]
pub struct BundleReport {
    pub files_changed: usize,
    pub profiles_changed: Vec<String>,
}

impl Bundle {
    pub fn collect(roots: &Roots) -> Result<Self> {
        let mut catalog = BTreeMap::new();
        if roots.catalog_dir.is_dir() {
            collect_dir(&roots.catalog_dir, Path::new(""), &mut catalog)?;
        } else if roots.catalog_dir.exists() {
            return Err(Error::InvalidInput(format!(
                "{} is not a directory",
                roots.catalog_dir.display()
            )));
        }
        let mut profiles = BTreeMap::new();
        let entries = match fs::read_dir(&roots.profiles_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: BUNDLE_VERSION,
                    catalog,
                    profiles,
                })
            }
            Err(err) => {
                return Err(Error::io(
                    format!("read {}", roots.profiles_dir.display()),
                    err,
                ))
            }
        };
        let mut ids = BTreeSet::new();
        for entry in entries {
            let entry = entry
                .map_err(|err| Error::io(format!("read {}", roots.profiles_dir.display()), err))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if crate::validate_id(id).is_err() {
                continue;
            }
            ids.insert(id.to_string());
        }
        for id in ids {
            let path = roots.profiles_dir.join(format!("{id}.json"));
            let bytes = fs::read(&path)
                .map_err(|err| Error::io(format!("read {}", path.display()), err))?;
            let mut overlay = BTreeMap::new();
            let overlay_dir = roots.overlay_dir(&id);
            if overlay_dir.is_dir() {
                collect_dir(&overlay_dir, Path::new(""), &mut overlay)?;
            }
            profiles.insert(
                id,
                ProfileBundle {
                    json: hex_encode(&bytes),
                    overlay,
                },
            );
        }
        Ok(Self {
            version: BUNDLE_VERSION,
            catalog,
            profiles,
        })
    }

    pub fn file_count(&self) -> usize {
        self.catalog.len()
            + self
                .profiles
                .values()
                .map(|profile| 1 + profile.overlay.len())
                .sum::<usize>()
    }

    pub fn content_hash(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        for byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// Mirror the catalog, all profiles, and portable overlays from this
    /// bundle. Everything is validated before any local file is changed.
    pub fn apply(&self, roots: &Roots) -> Result<BundleReport> {
        if self.version != BUNDLE_VERSION {
            return Err(Error::InvalidInput(format!(
                "unsupported bundle version {}",
                self.version
            )));
        }
        let mut total = 0usize;
        let catalog = decode_tree_with_limit(&self.catalog, &mut total)?;
        let mut profiles = BTreeMap::new();
        for (id, bundle) in &self.profiles {
            crate::validate_id(id)?;
            let json = decode_hex_entry(&format!("{id}.json"), &bundle.json, &mut total)?;
            if json.len() > 4 * 1024 * 1024 {
                return Err(Error::InvalidInput(format!(
                    "profile {id} is larger than 4 MiB"
                )));
            }
            let parsed: crate::domain::Profile =
                serde_json::from_slice(&json).map_err(|err| Error::InvalidProfile {
                    profile: id.clone(),
                    message: err.to_string(),
                })?;
            crate::service::profiles::validate_profile(id, &parsed)?;
            let overlay = decode_tree_with_limit(&bundle.overlay, &mut total)?;
            profiles.insert(id.clone(), (json, overlay));
        }
        let mut report = BundleReport::default();
        report.files_changed += apply_tree(&roots.catalog_dir, &catalog)?;
        fs::create_dir_all(&roots.profiles_dir)
            .map_err(|err| Error::io(format!("create {}", roots.profiles_dir.display()), err))?;
        let desired: BTreeSet<String> = profiles.keys().cloned().collect();
        for (id, (json, overlay)) in &profiles {
            let path = roots.profiles_dir.join(format!("{id}.json"));
            if fs::read(&path).ok().as_deref() != Some(json.as_slice()) {
                atomic_write(&path, json, 0o644)?;
                report.files_changed += 1;
                report.profiles_changed.push(id.clone());
            }
            let overlay_dir = roots.overlay_dir(id);
            if !overlay.is_empty() || overlay_dir.exists() {
                let changed = apply_tree(&overlay_dir, overlay)?;
                if changed > 0 {
                    report.files_changed += changed;
                    if !report.profiles_changed.contains(id) {
                        report.profiles_changed.push(id.clone());
                    }
                }
            }
        }
        // Remove profile JSON and overlay files that are no longer on the server.
        let profile_entries: Vec<_> = fs::read_dir(&roots.profiles_dir)
            .map_err(|err| Error::io(format!("read {}", roots.profiles_dir.display()), err))?
            .flatten()
            .map(|entry| entry.path())
            .collect();
        for path in profile_entries {
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if crate::validate_id(id).is_err() || desired.contains(id) {
                continue;
            }
            let meta = fs::symlink_metadata(&path)
                .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
            if meta.is_file() || meta.file_type().is_symlink() {
                fs::remove_file(&path)
                    .map_err(|err| Error::io(format!("remove {}", path.display()), err))?;
                report.files_changed += 1;
            }
            let overlay_dir = roots.overlay_dir(id);
            if overlay_dir.exists() {
                remove_path(&overlay_dir)?;
                report.files_changed += 1;
            }
        }
        let overlay_root = roots.overlay_root();
        if let Ok(entries) = fs::read_dir(&overlay_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(id) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if crate::validate_id(id).is_err() || desired.contains(id) {
                    continue;
                }
                if path.exists() {
                    remove_path(&path)?;
                    report.files_changed += 1;
                }
            }
        }
        report.profiles_changed.sort();
        Ok(report)
    }
}

fn remove_path(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path).map_err(|err| Error::io(format!("remove {}", path.display()), err))
    } else {
        fs::remove_file(path).map_err(|err| Error::io(format!("remove {}", path.display()), err))
    }
}

fn decode_hex_entry(key: &str, value: &str, total: &mut usize) -> Result<Vec<u8>> {
    let bytes =
        hex_decode(value).map_err(|message| Error::InvalidInput(format!("{key}: {message}")))?;
    *total = total.saturating_add(bytes.len());
    if *total > 64 * 1024 * 1024 {
        return Err(Error::InvalidInput("bundle is larger than 64 MiB".into()));
    }
    Ok(bytes)
}

fn decode_tree_with_limit(
    files: &BTreeMap<String, String>,
    total: &mut usize,
) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut out = BTreeMap::new();
    for (key, value) in files {
        let rel = safe_relative(key)?;
        let bytes = decode_hex_entry(key, value, total)?;
        out.insert(rel, bytes);
    }
    Ok(out)
}

fn collect_dir(root: &Path, relative: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    if !root.is_dir() {
        return Err(Error::InvalidInput(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let mut entries: Vec<_> = fs::read_dir(root)
        .map_err(|err| Error::io(format!("read {}", root.display()), err))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|err| Error::io(format!("read {}", root.display()), err))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let rel = relative.join(&name);
        let kind = entry
            .file_type()
            .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
        if kind.is_dir() {
            collect_dir(&path, &rel, out)?;
        } else if kind.is_file() {
            let bytes = fs::read(&path)
                .map_err(|err| Error::io(format!("read {}", path.display()), err))?;
            let key = rel
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.insert(key, hex_encode(&bytes));
        }
        // Symlinks and special files are not part of the portable copy.
    }
    Ok(())
}

fn safe_relative(key: &str) -> Result<PathBuf> {
    if key.is_empty() || key.contains('\\') {
        return Err(Error::UnsafePath(format!("{key:?}")));
    }
    let path = Path::new(key);
    if path.is_absolute() {
        return Err(Error::UnsafePath(format!("{key:?}")));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return Err(Error::UnsafePath(format!("{key:?}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Error::UnsafePath(format!("{key:?}")));
    }
    Ok(out)
}

fn apply_file(dest: &Path, rel: &Path, bytes: &[u8]) -> Result<usize> {
    fs::create_dir_all(dest).map_err(|err| Error::io(format!("create {}", dest.display()), err))?;
    ensure_no_symlink_parents(dest, rel)?;
    let path = dest.join(rel);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_file() && fs::read(&path).ok().as_deref() == Some(bytes) {
            return Ok(0);
        }
    }
    atomic_write(&path, bytes, 0o644)?;
    Ok(1)
}

fn apply_tree(dest: &Path, files: &BTreeMap<PathBuf, Vec<u8>>) -> Result<usize> {
    fs::create_dir_all(dest).map_err(|err| Error::io(format!("create {}", dest.display()), err))?;
    let mut changed = 0;
    for (rel, bytes) in files {
        changed += apply_file(dest, rel, bytes)?;
    }
    let desired: BTreeSet<&Path> = files.keys().map(PathBuf::as_path).collect();
    let mut stale = Vec::new();
    collect_relative_files(dest, Path::new(""), &mut stale)?;
    for rel in stale {
        if !desired.contains(rel.as_path()) {
            let path = dest.join(&rel);
            let meta = fs::symlink_metadata(&path)
                .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
            if meta.file_type().is_symlink() || meta.is_file() {
                fs::remove_file(&path)
                    .map_err(|err| Error::io(format!("remove {}", path.display()), err))?;
                changed += 1;
            }
        }
    }
    remove_empty_dirs(dest)?;
    Ok(changed)
}

fn ensure_no_symlink_parents(dest: &Path, rel: &Path) -> Result<()> {
    let mut current = dest.to_path_buf();
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    for component in parent.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            if let Ok(meta) = fs::symlink_metadata(&current) {
                if meta.file_type().is_symlink() {
                    return Err(Error::UnsafePath(format!(
                        "{} is a symlink",
                        current.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn collect_relative_files(root: &Path, relative: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Error::io(format!("read {}", root.display()), err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| Error::io(format!("read {}", root.display()), err))?;
        let rel = relative.join(entry.file_name());
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
        if kind.is_dir() {
            collect_relative_files(&path, &rel, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

fn remove_empty_dirs(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Error::io(format!("read {}", root.display()), err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| Error::io(format!("read {}", root.display()), err))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| Error::io(format!("stat {}", path.display()), err))?;
        if kind.is_dir() {
            remove_empty_dirs(&path)?;
            if fs::read_dir(&path)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
            {
                let _ = fs::remove_dir(&path);
            }
        }
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn hex_decode(value: &str) -> std::result::Result<Vec<u8>, String> {
    if value.len() % 2 != 0 {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    let bytes = value.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let high = hex_digit(pair[0]).ok_or_else(|| "invalid hex digit".to_string())?;
        let low = hex_digit(pair[1]).ok_or_else(|| "invalid hex digit".to_string())?;
        out.push((high << 4) | low);
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(prefix: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "harn-services-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn profile_file() -> Vec<u8> {
        b"{\"harness\":\"opencode\"}\n".to_vec()
    }

    #[test]
    fn services_file_is_private_and_round_trips() {
        let config = temp("config");
        let service = Service {
            mode: Some(ALL_PROFILES_MODE.into()),
            listen: Some("0.0.0.0:8095".into()),
            public_url: Some("https://homelab.example:8505".into()),
            token: Some(new_token().unwrap()),
            ..Service::default()
        };
        set(&config, "hub", service).unwrap();
        let mode = fs::metadata(file(&config)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = get(&config, "hub").unwrap().unwrap();
        assert!(loaded.is_all_profiles());
        assert_eq!(
            loaded.public_url.as_deref(),
            Some("https://homelab.example:8505")
        );
        assert_eq!(loaded.token.as_ref().unwrap().len(), 64);
        assert!(remove(&config, "hub").unwrap());
        assert!(get(&config, "hub").unwrap().is_none());
        let _ = fs::remove_dir_all(&config);
    }

    #[test]
    fn tokens_are_random_and_compare_constant_time() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_ne!(a, b);
        assert!(constant_time_eq(&a, &a));
        assert!(!constant_time_eq(&a, &b));
        assert!(!constant_time_eq(&a, &a[..a.len() - 1]));
    }

    #[test]
    fn bundle_collect_treats_a_missing_catalog_as_empty() {
        let root = temp("bundle-empty");
        let roots = Roots::for_home(&root);
        let bundle = Bundle::collect(&roots).unwrap();
        assert_eq!(bundle.version, BUNDLE_VERSION);
        assert!(bundle.catalog.is_empty());
        assert!(bundle.profiles.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bundle_round_trips_all_profiles_and_overlays_and_mirrors_stale_files() {
        let source = temp("bundle-source");
        let target = temp("bundle-target");
        let sroots = Roots::for_home(&source);
        let troots = Roots::for_home(&target);
        fs::create_dir_all(sroots.catalog_dir.join("plugins/p")).unwrap();
        fs::create_dir_all(&sroots.profiles_dir).unwrap();
        fs::create_dir_all(sroots.overlay_dir("server").join("agents")).unwrap();
        fs::write(sroots.catalog_dir.join("opencode.json"), b"{}").unwrap();
        fs::write(sroots.catalog_dir.join("plugins/p/a.txt"), b"hello").unwrap();
        fs::write(sroots.profiles_dir.join("server.json"), profile_file()).unwrap();
        fs::write(sroots.profiles_dir.join("minimal.json"), profile_file()).unwrap();
        fs::write(
            sroots.overlay_dir("server").join("AGENTS.md"),
            b"server rules",
        )
        .unwrap();
        fs::write(
            sroots.overlay_dir("server").join("agents/coder.md"),
            b"agent",
        )
        .unwrap();

        // Local-only state and generated configs must survive a bundle apply.
        fs::create_dir_all(troots.generated_dir("opencode", "server")).unwrap();
        fs::write(
            troots
                .generated_dir("opencode", "server")
                .join("config.json"),
            b"generated",
        )
        .unwrap();
        fs::create_dir_all(troots.state_dir.join("profile-extras")).unwrap();
        fs::write(troots.state_dir.join("profile-extras/server.json"), b"pins").unwrap();
        // Stale managed files and an obsolete local profile are mirrored away.
        fs::create_dir_all(troots.catalog_dir.join("old")).unwrap();
        fs::write(troots.catalog_dir.join("old/keep.txt"), b"old").unwrap();
        fs::create_dir_all(&troots.profiles_dir).unwrap();
        fs::write(troots.profiles_dir.join("old.json"), profile_file()).unwrap();
        fs::create_dir_all(troots.overlay_dir("old")).unwrap();
        fs::write(troots.overlay_dir("old").join("AGENTS.md"), b"old").unwrap();

        let bundle = Bundle::collect(&sroots).unwrap();
        assert_eq!(bundle.version, BUNDLE_VERSION);
        assert_eq!(bundle.profiles.len(), 2);
        assert_eq!(
            bundle.profiles["server"].overlay.len(),
            2,
            "overlay files derived from manifest"
        );
        let report = bundle.apply(&troots).unwrap();
        assert!(report.files_changed >= 6, "{report:?}");
        assert_eq!(report.profiles_changed, vec!["minimal", "server"]);
        assert_eq!(
            fs::read(troots.catalog_dir.join("plugins/p/a.txt")).unwrap(),
            b"hello"
        );
        assert!(!troots.catalog_dir.join("old/keep.txt").exists());
        assert_eq!(
            fs::read(troots.profiles_dir.join("minimal.json")).unwrap(),
            profile_file()
        );
        assert!(!troots.profiles_dir.join("old.json").exists());
        assert!(!troots.overlay_dir("old").exists());
        assert_eq!(
            fs::read(troots.overlay_dir("server").join("AGENTS.md")).unwrap(),
            b"server rules"
        );
        assert_eq!(
            fs::read(troots.overlay_dir("server").join("agents/coder.md")).unwrap(),
            b"agent"
        );
        assert_eq!(
            fs::read(
                troots
                    .generated_dir("opencode", "server")
                    .join("config.json")
            )
            .unwrap(),
            b"generated"
        );
        assert_eq!(
            fs::read(troots.state_dir.join("profile-extras/server.json")).unwrap(),
            b"pins"
        );
        assert_eq!(bundle.apply(&troots).unwrap().files_changed, 0);

        fs::remove_file(sroots.profiles_dir.join("minimal.json")).unwrap();
        fs::write(
            sroots.profiles_dir.join("server.json"),
            b"{\"harness\":\"opencode\", \"description\":\"new\"}\n",
        )
        .unwrap();
        fs::write(sroots.overlay_dir("server").join("AGENTS.md"), b"new rules").unwrap();
        let changed = Bundle::collect(&sroots).unwrap();
        let report = changed.apply(&troots).unwrap();
        assert_eq!(report.profiles_changed, vec!["server"]);
        assert!(!troots.profiles_dir.join("minimal.json").exists());
        assert_eq!(
            fs::read(troots.overlay_dir("server").join("AGENTS.md")).unwrap(),
            b"new rules"
        );
        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn bundle_refuses_unsafe_paths_bad_hex_invalid_profiles_and_wrong_versions() {
        let target = temp("bundle-unsafe");
        let roots = Roots::for_home(&target);
        let profile = ProfileBundle {
            json: hex_encode(&profile_file()),
            overlay: BTreeMap::new(),
        };
        let mut bundle = Bundle {
            version: BUNDLE_VERSION,
            catalog: BTreeMap::new(),
            profiles: BTreeMap::from([("server".into(), profile)]),
        };
        bundle
            .catalog
            .insert("good.txt".into(), hex_encode(b"good"));
        bundle.catalog.insert("../escape".into(), "00".into());
        assert!(matches!(bundle.apply(&roots), Err(Error::UnsafePath(_))));
        assert!(!roots.catalog_dir.join("good.txt").exists());
        assert!(!roots.profiles_dir.join("server.json").exists());
        bundle.catalog.clear();
        bundle.catalog.insert("/abs".into(), "00".into());
        assert!(matches!(bundle.apply(&roots), Err(Error::UnsafePath(_))));
        bundle.catalog.clear();
        bundle.catalog.insert("ok".into(), "zz".into());
        assert!(matches!(bundle.apply(&roots), Err(Error::InvalidInput(_))));
        bundle.catalog.clear();
        bundle
            .profiles
            .get_mut("server")
            .unwrap()
            .overlay
            .insert("../escape".into(), "00".into());
        assert!(matches!(bundle.apply(&roots), Err(Error::UnsafePath(_))));
        bundle.profiles.get_mut("server").unwrap().overlay.clear();
        bundle.profiles.insert(
            "../escape".into(),
            ProfileBundle {
                json: hex_encode(&profile_file()),
                overlay: BTreeMap::new(),
            },
        );
        assert!(matches!(
            bundle.apply(&roots),
            Err(Error::InvalidProfileId(_))
        ));
        bundle.profiles.remove("../escape");
        bundle
            .profiles
            .get_mut("server")
            .unwrap()
            .json
            .replace_range(0..2, "ff");
        assert!(matches!(
            bundle.apply(&roots),
            Err(Error::InvalidProfile { .. })
        ));
        bundle.profiles.get_mut("server").unwrap().json = hex_encode(&profile_file());
        bundle.version = BUNDLE_VERSION + 1;
        assert!(matches!(bundle.apply(&roots), Err(Error::InvalidInput(_))));
        let _ = fs::remove_dir_all(&target);
    }

    #[cfg(unix)]
    #[test]
    fn bundle_apply_replaces_a_symlink_at_a_managed_file() {
        use std::os::unix::fs::symlink;
        let source = temp("symlink-source");
        let target = temp("symlink-target");
        let sroots = Roots::for_home(&source);
        let troots = Roots::for_home(&target);
        fs::create_dir_all(sroots.catalog_dir.join("plugins")).unwrap();
        fs::write(sroots.catalog_dir.join("plugins/x.txt"), b"safe").unwrap();
        let outside = target.join("outside.txt");
        fs::write(&outside, b"safe").unwrap();
        fs::create_dir_all(troots.catalog_dir.join("plugins")).unwrap();
        symlink(&outside, troots.catalog_dir.join("plugins/x.txt")).unwrap();
        let bundle = Bundle::collect(&sroots).unwrap();
        bundle.apply(&troots).unwrap();
        let meta = fs::symlink_metadata(troots.catalog_dir.join("plugins/x.txt")).unwrap();
        assert!(meta.file_type().is_file());
        assert!(!meta.file_type().is_symlink());
        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&target);
    }
}
