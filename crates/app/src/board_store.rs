//! Local or remote activity store used by the board. A remote store points at
//! the SQLite database hosted by another harn's authenticated HTTPS service.

use activity_store::{
    BoardQuery, BoardQueryRequest, LogRequest, SessionsRequest, SourceStateRequest,
    SourceStateResponse, SyncRequest,
};
use harnesser_core::settings::LogLimits;
use harnesser_core::{util, Core, Error, Result};
use harnesser_opencode::{activity, usage};
use harnesser_store as activity_store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const STORE_FILE: &str = "store.json";
const SYNC_BUDGET: usize = 2 * 1024 * 1024;
const MAX_SYNC_ROUNDS: usize = 128;
const MAX_RESPONSE: usize = 64 * 1024 * 1024;
static REMOTE_SYNC: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RemoteSyncMemo {
    local: u64,
    remote: u64,
    recorded_at: u64,
    database: String,
    url: String,
}

fn remote_memo_path(state_dir: &Path, source: &str) -> PathBuf {
    state_dir
        .join("activity")
        .join(format!("remote-sync-{source}.json"))
}

fn remote_memo_lookup(
    state_dir: &Path,
    source: &str,
    database: &Path,
    url: &str,
) -> Option<RemoteSyncMemo> {
    let bytes = fs::read(remote_memo_path(state_dir, source)).ok()?;
    let memo: RemoteSyncMemo = serde_json::from_slice(&bytes).ok()?;
    if memo.database != database.to_string_lossy() || memo.url != url {
        return None;
    }
    Some(memo)
}

fn remote_memo_store(
    state_dir: &Path,
    source: &str,
    database: &Path,
    url: &str,
    local: u64,
    remote: u64,
    now: u64,
) {
    let memo = RemoteSyncMemo {
        local,
        remote,
        recorded_at: now,
        database: database.to_string_lossy().into_owned(),
        url: url.to_string(),
    };
    let Ok(mut bytes) = serde_json::to_vec_pretty(&memo) else {
        return;
    };
    bytes.push(b'\n');
    let _ = util::atomic_write(&remote_memo_path(state_dir, source), &bytes, 0o600);
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn hash_u64(hash: &mut u64, value: u64) {
    hash_bytes(hash, &value.to_le_bytes());
}

fn state_hash_response(state: &SourceStateResponse) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, entry) in &state.harnesses {
        hash_bytes(&mut hash, name.as_bytes());
        hash_bytes(&mut hash, &[0]);
        hash_u64(&mut hash, entry.state.cursor as u64);
        hash_u64(&mut hash, entry.state.tags_hash);
        hash_u64(&mut hash, entry.state.sessions_hash);
        hash_u64(&mut hash, entry.state.last_reconcile_at);
        hash_u64(&mut hash, entry.state.last_synced_at);
        if let Some(error) = &entry.state.last_error {
            hash_bytes(&mut hash, error.as_bytes());
        }
        hash_u64(&mut hash, entry.running_rows.len() as u64);
        for rowid in &entry.running_rows {
            hash_u64(&mut hash, *rowid as u64);
        }
        for (rowid, value) in &entry.running_hashes {
            hash_u64(&mut hash, *rowid as u64);
            hash_u64(&mut hash, *value);
        }
        if let Some(cached) = &entry.cached_rowids {
            hash_u64(&mut hash, cached.len() as u64);
            for rowid in cached {
                hash_u64(&mut hash, *rowid as u64);
            }
        }
    }
    for (session, value) in &state.logs {
        hash_bytes(&mut hash, session.as_bytes());
        hash_bytes(&mut hash, &[0]);
        hash_u64(&mut hash, *value);
    }
    if let Some(limits) = &state.log_limits {
        hash_u64(&mut hash, limits.max_messages as u64);
        hash_u64(&mut hash, limits.max_sessions as u64);
    }
    hash
}

#[derive(Clone, Debug)]
pub struct StoreLink {
    pub url: String,
    pub token: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct StoreConfig {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

pub fn file(core: &Core) -> PathBuf {
    core.roots().config_dir.join(STORE_FILE)
}

fn read_config(path: &Path) -> Result<StoreConfig> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(StoreConfig::default()),
        Err(err) => return Err(Error::io(format!("read {}", path.display()), err)),
    };
    serde_json::from_slice(&bytes)
        .map_err(|err| Error::json(format!("parse {}", path.display()), err))
}

pub fn default_source() -> String {
    let raw = env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            ["/proc/sys/kernel/hostname", "/etc/hostname"]
                .iter()
                .find_map(|path| fs::read_to_string(path).ok())
        })
        .unwrap_or_else(|| "client".to_string());
    let mut source = String::new();
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_' | '.') {
            source.push(lower);
        } else {
            source.push('-');
        }
    }
    let source = source.trim_matches('-').to_string();
    let source: String = source.chars().take(64).collect();
    if source.is_empty() || source == activity_store::LOCAL_SOURCE {
        "client".to_string()
    } else {
        source
    }
}

pub fn validate_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/').to_string();
    let uri: ureq::http::Uri = url
        .parse()
        .map_err(|_| Error::InvalidInput("store URL is not valid".into()))?;
    let scheme = uri.scheme_str().unwrap_or("");
    if scheme != "http" && scheme != "https" {
        return Err(Error::InvalidInput(
            "store URL must start with https://".into(),
        ));
    }
    let authority = uri.authority().map(|value| value.as_str()).unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('%') {
        return Err(Error::InvalidInput(
            "store URL must not contain userinfo".into(),
        ));
    }
    if scheme == "http" {
        let host = uri.host().unwrap_or("").to_ascii_lowercase();
        if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
            return Err(Error::InvalidInput(
                "store URL must use https:// (plain http is only allowed for loopback)".into(),
            ));
        }
    }
    Ok(url)
}

struct SyncLock {
    path: PathBuf,
    pid: u32,
}

impl SyncLock {
    fn acquire(state_dir: &Path, source: &str) -> Result<Self> {
        let dir = state_dir.join("locks");
        fs::create_dir_all(&dir).map_err(|err| Error::io("create store sync lock folder", err))?;
        let path = dir.join(format!("activity-remote-{source}.lock"));
        let pid = std::process::id();
        for _ in 0..4_000 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = write!(file, "{pid}");
                    return Ok(Self { path, pid });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u32>().ok());
                    match holder {
                        Some(holder) if util::pid_alive(holder) => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                Err(err) => return Err(Error::io("create store sync lock", err)),
            }
        }
        Err(Error::Locked("store sync".into()))
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        if let Ok(text) = fs::read_to_string(&self.path) {
            if text.trim() == self.pid.to_string() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn effective_link(config: StoreConfig, path: &Path) -> Result<Option<StoreLink>> {
    let env_url = env::var("HARNESSER_STORE_URL")
        .ok()
        .filter(|value| !value.is_empty());
    let env_token = env::var("HARNESSER_STORE_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let env_source = env::var("HARNESSER_STORE_SOURCE")
        .ok()
        .filter(|value| !value.is_empty());
    let url = env_url
        .or(config.url)
        .filter(|value| !value.trim().is_empty());
    let Some(url) = url else {
        return Ok(None);
    };
    let url = validate_url(&url)?;
    let token = env_token
        .or(config.token)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "remote store {} has no token; run `harn store link ... --token-file FILE`",
                path.display()
            ))
        })?;
    let source = env_source
        .or(config.source)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(default_source);
    activity_store::validate_source(&source)?;
    Ok(Some(StoreLink { url, token, source }))
}

pub fn load_link(core: &Core) -> Result<Option<StoreLink>> {
    let path = file(core);
    let config = read_config(&path)?;
    effective_link(config, &path)
}

pub fn save_link(core: &Core, link: &StoreLink) -> Result<()> {
    let url = validate_url(&link.url)?;
    activity_store::validate_source(&link.source)?;
    if link.token.trim().is_empty() {
        return Err(Error::InvalidInput("store token cannot be empty".into()));
    }
    let config = StoreConfig {
        url: Some(url),
        token: Some(link.token.clone()),
        source: Some(link.source.clone()),
    };
    let mut bytes = serde_json::to_vec_pretty(&config)?;
    bytes.push(b'\n');
    util::atomic_write(&file(core), &bytes, 0o600)
}

pub fn remove_link(core: &Core) -> Result<bool> {
    match fs::remove_file(file(core)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(Error::io(format!("remove {}", file(core).display()), err)),
    }
}

pub struct RemoteStore {
    pub link: StoreLink,
    agent: ureq::Agent,
}

impl RemoteStore {
    pub fn new(link: StoreLink) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections(0)
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        Self {
            link,
            agent: ureq::Agent::new_with_config(config),
        }
    }

    fn post(&self, path: &str, body: &impl Serialize) -> Result<Value> {
        let endpoint = format!("{}{}", self.link.url.trim_end_matches('/'), path);
        let bytes = serde_json::to_vec(body)?;
        let request = ureq::http::Request::builder()
            .method("POST")
            .uri(&endpoint)
            .header("authorization", format!("Bearer {}", self.link.token))
            .header("content-type", "application/json")
            .body(bytes)
            .map_err(|err| Error::InvalidInput(format!("build store request: {err}")))?;
        let mut response = self
            .agent
            .run(request)
            .map_err(|err| Error::InvalidInput(format!("store request failed: {err}")))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE as u64)
            .read_to_string()
            .map_err(|err| Error::InvalidInput(format!("read store response: {err}")))?;
        let value: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| json!({"ok": false, "raw": text.trim()}));
        if !(200..300).contains(&status) {
            let message = value["message"]
                .as_str()
                .or_else(|| value["error"].as_str())
                .unwrap_or("store request failed");
            return Err(Error::InvalidInput(format!(
                "store rejected request (HTTP {status}): {message}"
            )));
        }
        Ok(value)
    }

    pub fn state(
        &self,
        harnesses: Vec<String>,
        include_cached: bool,
    ) -> Result<SourceStateResponse> {
        let value = self.post(
            "/v1/store/state",
            &SourceStateRequest {
                source: self.link.source.clone(),
                harnesses,
                include_cached,
            },
        )?;
        serde_json::from_value(value)
            .map_err(|err| Error::InvalidInput(format!("invalid store state response: {err}")))
    }

    fn send_sync(&self, request: &SyncRequest) -> Result<()> {
        self.post("/v1/store/sync", request)?;
        Ok(())
    }

    pub fn sync_local(&self, core: &Core, now: u64) -> Result<usize> {
        let state_dir = &core.roots().state_dir;
        let database = usage::database(&core.roots().home);
        if !database.is_file() {
            return Ok(0);
        }
        let _process = REMOTE_SYNC
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _lock = SyncLock::acquire(state_dir, &self.link.source)?;
        let local_limits = LogLimits::load(&core.roots().config_dir)?;
        if let Some(entry) =
            remote_memo_lookup(state_dir, &self.link.source, &database, &self.link.url)
        {
            if now.saturating_sub(entry.recorded_at) < 6 {
                return Ok(0);
            }
        }
        let _ = local_limits;
        let mut rounds = 0usize;
        let mut first = true;
        loop {
            let harnesses = activity::remote_harnesses(state_dir);
            let mut state = self.state(harnesses.clone(), false)?;
            let reconcile_due = activity::remote_reconcile_due(&state, now);
            if reconcile_due {
                state = self.state(harnesses, true)?;
            }
            let limits = state.log_limits.unwrap_or(local_limits);
            let local_fingerprint = activity::source_fingerprint(state_dir, &database, limits);
            let remote_fingerprint = state_hash_response(&state);
            if first && !reconcile_due {
                if let Some(local) = local_fingerprint {
                    if let Some(entry) =
                        remote_memo_lookup(state_dir, &self.link.source, &database, &self.link.url)
                    {
                        if entry.local == local
                            && entry.remote == remote_fingerprint
                            && now.saturating_sub(entry.recorded_at) < 60
                        {
                            return Ok(rounds);
                        }
                    }
                }
            }
            first = false;
            let Some(request) = activity::prepare_remote_sync_with_limits(
                state_dir,
                &database,
                &self.link.source,
                &state,
                now,
                SYNC_BUDGET,
                limits,
            )?
            else {
                if let Some(local) = local_fingerprint {
                    remote_memo_store(
                        state_dir,
                        &self.link.source,
                        &database,
                        &self.link.url,
                        local,
                        remote_fingerprint,
                        now,
                    );
                }
                return Ok(rounds);
            };
            self.send_sync(&request)?;
            rounds += 1;
            if rounds >= MAX_SYNC_ROUNDS {
                return Err(Error::InvalidInput(
                    "store sync did not make progress after many rounds".into(),
                ));
            }
        }
    }

    pub fn query(&self, request: &BoardQueryRequest) -> Result<BoardQuery> {
        let value = self.post("/v1/store/query", request)?;
        serde_json::from_value(value)
            .map_err(|err| Error::InvalidInput(format!("invalid store query response: {err}")))
    }

    pub fn sessions(&self, request: &SessionsRequest) -> Result<Value> {
        self.post("/v1/store/sessions", request)
    }

    pub fn log(&self, request: &LogRequest) -> Result<Value> {
        self.post("/v1/store/log", request)
    }
}

pub fn query(core: &Core, request: BoardQueryRequest) -> Result<BoardQuery> {
    if let Some(link) = load_link(core)? {
        let remote = RemoteStore::new(link);
        remote.sync_local(core, request.now)?;
        return remote.query(&request);
    }
    let state_dir = &core.roots().state_dir;
    let mut store = activity_store::Store::open(&activity_store::path(state_dir))?;
    let database = usage::database(&core.roots().home);
    let limits = LogLimits::load(&core.roots().config_dir)?;
    activity::sync_to_store_with_limits(state_dir, &database, &mut store, request.now, limits)?;
    store.board_query(&request)
}

pub fn sessions(core: &Core, profile: &str, limit: usize) -> Result<Value> {
    let now = util::now_unix();
    if let Some(link) = load_link(core)? {
        let remote = RemoteStore::new(link);
        remote.sync_local(core, now)?;
        return remote.sessions(&SessionsRequest {
            harness: activity::HARNESS.to_string(),
            profile: profile.to_string(),
            limit: Some(limit),
        });
    }
    let state_dir = &core.roots().state_dir;
    let mut store = activity_store::Store::open(&activity_store::path(state_dir))?;
    let database = usage::database(&core.roots().home);
    let limits = LogLimits::load(&core.roots().config_dir)?;
    activity::sync_to_store_with_limits(state_dir, &database, &mut store, now, limits)?;
    store.sessions_json(activity::HARNESS, profile, limit)
}

pub fn session_log(core: &Core, profile: &str, id: &str) -> Result<Value> {
    let now = util::now_unix();
    if let Some(link) = load_link(core)? {
        let remote = RemoteStore::new(link);
        remote.sync_local(core, now)?;
        return remote.log(&LogRequest {
            harness: activity::HARNESS.to_string(),
            profile: profile.to_string(),
            id: id.to_string(),
        });
    }
    let state_dir = &core.roots().state_dir;
    let mut store = activity_store::Store::open(&activity_store::path(state_dir))?;
    let database = usage::database(&core.roots().home);
    let limits = LogLimits::load(&core.roots().config_dir)?;
    activity::sync_to_store_with_limits(state_dir, &database, &mut store, now, limits)?;
    store.session_log_json(activity::HARNESS, profile, id)
}

pub fn sync_linked(core: &Core, now: u64) -> Result<Option<(String, usize)>> {
    let Some(link) = load_link(core)? else {
        return Ok(None);
    };
    let source = link.source.clone();
    let remote = RemoteStore::new(link);
    let rounds = remote.sync_local(core, now)?;
    Ok(Some((source, rounds)))
}

pub fn sync_now(core: &Core, now: u64) -> Result<(String, usize)> {
    sync_linked(core, now)?.ok_or_else(|| {
        Error::InvalidInput("no remote store linked; run `harn store link ...` first".into())
    })
}

pub fn show(core: &Core, show_token: bool) -> Result<Value> {
    let Some(link) = load_link(core)? else {
        return Ok(json!({"linked": false, "file": file(core)}));
    };
    let mut value = json!({
        "linked": true,
        "url": link.url,
        "source": link.source,
        "has_token": !link.token.is_empty(),
        "file": file(core),
    });
    if show_token {
        value["token"] = json!(link.token);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harnesser_core::Roots;
    use harnesser_opencode::OpenCodeHarness;

    fn temp_core(name: &str) -> (Core, std::path::PathBuf) {
        let home = std::env::temp_dir().join(format!(
            "harn-board-store-{name}-{}-{}",
            std::process::id(),
            util::now_unix()
        ));
        let _ = fs::remove_dir_all(&home);
        let core = Core::new(Roots::for_home(&home), Box::new(OpenCodeHarness));
        (core, home)
    }

    #[test]
    fn link_config_is_private_and_roundtrips() {
        let (core, home) = temp_core("config");
        assert!(load_link(&core).unwrap().is_none());
        let link = StoreLink {
            url: "https://homelab.example:8505/".into(),
            token: "secret".into(),
            source: "laptop".into(),
        };
        save_link(&core, &link).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(file(&core)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let loaded = load_link(&core).unwrap().unwrap();
        assert_eq!(loaded.url, "https://homelab.example:8505");
        assert_eq!(loaded.source, "laptop");
        let shown = show(&core, false).unwrap();
        assert_eq!(shown["linked"], json!(true));
        assert!(shown.get("token").is_none());
        assert_eq!(show(&core, true).unwrap()["token"], json!("secret"));
        assert!(remove_link(&core).unwrap());
        assert!(!remove_link(&core).unwrap());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn invalid_urls_sources_and_default_source_are_rejected_or_sanitized() {
        let (core, home) = temp_core("validate");
        assert!(validate_url("ftp://example.test").is_err());
        assert!(validate_url("http://example.test:8505").is_err());
        assert!(validate_url("http://localhost:80@evil.example").is_err());
        assert!(validate_url("http://127.0.0.1@evil.example").is_err());
        assert!(validate_url("http://localhost%40evil.example").is_err());
        assert_eq!(
            validate_url("http://127.0.0.1:8505/").unwrap(),
            "http://127.0.0.1:8505"
        );
        assert_eq!(
            validate_url("http://localhost:8505").unwrap(),
            "http://localhost:8505"
        );
        assert_eq!(
            validate_url("https://example.test:8505/").unwrap(),
            "https://example.test:8505"
        );
        assert!(save_link(
            &core,
            &StoreLink {
                url: "https://example.test".into(),
                token: "t".into(),
                source: "local".into(),
            }
        )
        .is_err());
        let source = default_source();
        assert!(activity_store::validate_source(&source).is_ok());
        let _ = fs::remove_dir_all(&home);
    }
}
