//! Copies OpenCode's recorded tool calls into harn's own activity store.
//!
//! OpenCode remains the source of truth. The sync is incremental by
//! `session_part.rowid`, refreshes sessions with running calls so status and
//! duration updates are picked up, and re-evaluates profile ownership when
//! the tag files change. Calls from boxes come from harn's own copy of them.

use crate::box_usage;
use crate::tags::{self, Tags};
use crate::usage::{self, DAY};
use harnesser_core::settings::LogLimits;
use harnesser_core::{redact, util, Error, Result};
use harnesser_store::{
    call_rows_hash, CallRow, HarnessDelta, HarnessSourceState, HarnessState, LogDelta, LogRow,
    SessionBatch, SessionRow, SourceStateResponse, Store, SyncRequest, TagBatch, TagRow,
    LOCAL_SOURCE, STORE_SYNC_VERSION,
};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const HARNESS: &str = "opencode";
/// Calls older than this are not kept in the cache.
pub const RETENTION_DAYS: u64 = 366;
const BATCH: usize = 1_000;
/// How often cached rows are checked against the source for deletions.
const RECONCILE_SECS: u64 = 300;
const SYNC_SKIP_SECS: u64 = 60;
static SYNC: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct SyncMemo {
    fingerprint: u64,
    recorded_at: u64,
}

static SYNC_MEMO: Mutex<Option<HashMap<(PathBuf, PathBuf), SyncMemo>>> = Mutex::new(None);

fn memo_lookup(key: &(PathBuf, PathBuf)) -> Option<SyncMemo> {
    let guard = SYNC_MEMO
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_ref().and_then(|map| map.get(key).copied())
}

fn memo_store(key: (PathBuf, PathBuf), fingerprint: u64, now: u64) {
    let mut guard = SYNC_MEMO
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get_or_insert_with(HashMap::new).insert(
        key,
        SyncMemo {
            fingerprint,
            recorded_at: now,
        },
    );
}

fn memo_remove(key: &(PathBuf, PathBuf)) {
    let mut guard = SYNC_MEMO
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(key);
    }
}

fn feed_hash(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn feed_u64(hash: &mut u64, value: u64) {
    feed_hash(hash, &value.to_le_bytes());
}

fn feed_file(hash: &mut u64, path: &Path, required: bool) -> bool {
    match fs::metadata(path) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|age| age.as_nanos() as u64)
                .unwrap_or(0);
            feed_u64(hash, modified);
            feed_u64(hash, meta.len());
            true
        }
        Err(_) if !required => {
            feed_u64(hash, 0);
            feed_u64(hash, 0);
            true
        }
        Err(_) => false,
    }
}

/// Cheap fingerprint of the source database, its WAL/journal, tag files and
/// box activity. When nothing changed, repeated page requests can reuse the
/// activity store without rescanning OpenCode's tables.
pub fn source_fingerprint(state_dir: &Path, database: &Path, limits: LogLimits) -> Option<u64> {
    sync_fingerprint(state_dir, database, limits)
}

fn sync_fingerprint(state_dir: &Path, database: &Path, limits: LogLimits) -> Option<u64> {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    if !feed_file(&mut hash, database, true) {
        return None;
    }
    let wal = database.with_file_name(format!(
        "{}-wal",
        database
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("opencode.db")
    ));
    let journal = database.with_file_name(format!(
        "{}-journal",
        database
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("opencode.db")
    ));
    feed_file(&mut hash, &wal, false);
    feed_file(&mut hash, &journal, false);
    feed_u64(&mut hash, limits.max_messages as u64);
    feed_u64(&mut hash, limits.max_sessions as u64);
    let boxes = box_usage::file(state_dir);
    if boxes.is_file() {
        feed_file(&mut hash, &boxes, false);
    } else {
        feed_u64(&mut hash, 0);
        feed_u64(&mut hash, 0);
    }
    let tags_dir = state_dir.join("sessions");
    let mut tag_files: Vec<(String, PathBuf)> = fs::read_dir(&tags_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                })
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().into_owned(),
                        entry.path(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    tag_files.sort_by(|left, right| left.0.cmp(&right.0));
    feed_u64(&mut hash, tag_files.len() as u64);
    for (name, path) in tag_files {
        feed_hash(&mut hash, name.as_bytes());
        feed_hash(&mut hash, &[0]);
        feed_file(&mut hash, &path, false);
    }
    Some(hash)
}

fn unavailable() -> harnesser_core::Error {
    harnesser_core::Error::InvalidInput("OpenCode sessions are unavailable".into())
}

struct SyncLock {
    path: PathBuf,
    pid: u32,
}

impl SyncLock {
    fn acquire(state_dir: &Path) -> Result<Self> {
        let dir = state_dir.join("locks");
        fs::create_dir_all(&dir).map_err(|err| Error::io("create activity lock folder", err))?;
        let path = dir.join("activity-opencode.lock");
        let pid = std::process::id();
        for _ in 0..400 {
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
                        Some(holder) if holder != pid && util::pid_alive(holder) => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                Err(err) => return Err(Error::io("create activity sync lock", err)),
            }
        }
        Err(Error::Locked("activity sync".into()))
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

pub fn sync_to_store(state_dir: &Path, database: &Path, store: &mut Store, now: u64) -> Result<()> {
    sync_to_store_with_limits(state_dir, database, store, now, LogLimits::default())
}

pub fn sync_to_store_with_limits(
    state_dir: &Path,
    database: &Path,
    store: &mut Store,
    now: u64,
    limits: LogLimits,
) -> Result<()> {
    let _serial = SYNC.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (state_dir.to_path_buf(), database.to_path_buf());
    let outcome = (|| -> Result<Option<u64>> {
        let _lock = SyncLock::acquire(state_dir)?;
        let fingerprint = sync_fingerprint(state_dir, database, limits);
        if let Some(fingerprint) = fingerprint {
            if let Some(entry) = memo_lookup(&key) {
                if entry.fingerprint == fingerprint
                    && now.saturating_sub(entry.recorded_at) < SYNC_SKIP_SECS
                {
                    let state = store.state(HARNESS)?;
                    if state.last_synced_at > 0
                        && now.saturating_sub(state.last_reconcile_at) < RECONCILE_SECS
                    {
                        let cutoff = now.saturating_sub(RETENTION_DAYS * DAY);
                        store.prune_before(HARNESS, cutoff)?;
                        store.prune_logs_before(HARNESS, LOCAL_SOURCE, cutoff)?;
                        return Ok(None);
                    }
                }
            }
        }
        let tags = tags::load(state_dir);
        let boxes = box_usage::file(state_dir);
        if boxes.is_file() {
            sync_inner(
                &harnesser_store::boxes(HARNESS),
                &tags,
                &boxes,
                store,
                now,
                limits,
            )?;
        }
        sync_inner(HARNESS, &tags, database, store, now, limits)?;
        Ok(fingerprint)
    })();
    match outcome {
        Ok(Some(fingerprint)) => {
            memo_store(key, fingerprint, now);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(err) => {
            memo_remove(&key);
            let _ = store.record_error(HARNESS, "OpenCode sessions are unavailable", now);
            Err(err)
        }
    }
}

fn source_max_rowid(open: &Connection) -> Result<i64> {
    open.query_row(
        "SELECT COALESCE(max(rowid), 0) FROM session_part",
        [],
        |row| row.get(0),
    )
    .map_err(|_| unavailable())
}

fn sync_inner(
    harness: &str,
    tags: &Tags,
    database: &Path,
    store: &mut Store,
    now: u64,
    limits: LogLimits,
) -> Result<()> {
    let open = usage::open(database)?;
    let (sessions, parents) = load_sessions(&open)?;
    let source_max = source_max_rowid(&open)?;
    let mut state = store.state(harness)?;
    if state.cursor > source_max {
        // The source database was recreated or restored with lower row ids.
        store.reset_harness(harness)?;
        state = store.state(harness)?;
    }
    let sessions_hash = sessions_hash(&sessions);
    let sessions_changed = state.sessions_hash != sessions_hash;
    if sessions_changed {
        store.replace_sessions(harness, &sessions)?;
        store.set_sessions_hash(harness, sessions_hash)?;
    }

    let hash = tags_hash(tags);
    if state.tags_hash != hash || sessions_changed {
        let rows = tag_rows(tags);
        store.replace_tags_local(harness, &rows, hash)?;
    }

    let cutoff = now.saturating_sub(RETENTION_DAYS * DAY);
    let mut cursor = store.state(harness)?.cursor;
    let mut active: BTreeSet<i64> = store.running_rows(harness)?.into_iter().collect();
    let mut touched: BTreeSet<String> = BTreeSet::new();
    loop {
        let batch = read_after(&open, cursor, BATCH, tags, &parents, cutoff)?;
        active.extend(batch.running_rows);
        for row in &batch.rows {
            touched.insert(row.session_id.clone());
        }
        if batch.max_rowid.is_some() || !batch.rows.is_empty() {
            store.replace_calls(harness, &batch.rows, batch.max_rowid, now)?;
        }
        if let Some(max) = batch.max_rowid {
            cursor = max;
        }
        if batch.scanned < BATCH {
            break;
        }
    }

    let mut missing = Vec::new();
    if !active.is_empty() {
        let mut updated = Vec::new();
        for rowid in &active {
            match read_rowid(&open, *rowid, tags, &parents, cutoff)? {
                Some(rows) => {
                    for row in &rows {
                        touched.insert(row.session_id.clone());
                    }
                    updated.extend(rows);
                }
                None => missing.push(*rowid),
            }
        }
        if !missing.is_empty() {
            store.delete_source_rows(harness, &missing)?;
        }
        if !updated.is_empty() {
            store.replace_calls(harness, &updated, None, now)?;
        }
    }
    if !touched.is_empty() {
        let rows: Vec<SessionRow> = sessions
            .iter()
            .filter(|session| touched.contains(&session.session_id))
            .cloned()
            .collect();
        store.upsert_sessions(harness, &rows)?;
    }

    if now.saturating_sub(store.state(harness)?.last_reconcile_at) >= RECONCILE_SECS {
        reconcile_source(harness, &open, store)?;
        store.set_last_reconcile(harness, now)?;
    }
    store.prune_before(harness, cutoff)?;
    store.prune_sessions(harness)?;
    store.replace_calls(harness, &[], None, now)?;
    if harness == HARNESS {
        sync_logs_local(harness, &open, tags, &parents, store, cutoff, limits)?;
    }
    Ok(())
}

fn tag_rows(tags: &Tags) -> Vec<TagRow> {
    let mut sessions: Vec<(&String, &Vec<(u64, String)>)> = tags.0.iter().collect();
    sessions.sort_by(|left, right| left.0.cmp(right.0));
    let mut rows = Vec::new();
    for (session, list) in sessions {
        for (at, profile) in list {
            rows.push(TagRow {
                session_id: session.clone(),
                at: *at,
                profile: profile.clone(),
            });
        }
    }
    rows
}

/// The latest `max_sessions` sessions per profile owner, by update time, so
/// logs pruned by the session limit are not re-extracted on every sync.
fn eligible_logs(
    current: &BTreeMap<String, crate::logs::LogVersion>,
    tags: &Tags,
    parents: &HashMap<String, String>,
    max_sessions: usize,
) -> BTreeSet<String> {
    let mut by_owner: HashMap<Option<String>, Vec<(u64, String)>> = HashMap::new();
    for (session_id, version) in current {
        let owner = usage::owner_of(session_id, version.updated_at, tags, parents);
        by_owner
            .entry(owner)
            .or_default()
            .push((version.updated_at, session_id.clone()));
    }
    let mut keep = BTreeSet::new();
    for (_, mut list) in by_owner {
        list.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        for (_, session_id) in list.into_iter().take(max_sessions.max(1)) {
            keep.insert(session_id);
        }
    }
    keep
}

fn sync_logs_local(
    harness: &str,
    open: &Connection,
    tags: &Tags,
    parents: &HashMap<String, String>,
    store: &mut Store,
    cutoff: u64,
    limits: LogLimits,
) -> Result<()> {
    if !crate::logs::logs_available(open) {
        return Ok(());
    }
    let current = crate::logs::log_versions(open, cutoff)?;
    let eligible = eligible_logs(&current, tags, parents, limits.max_sessions);
    let previous = store.log_hashes_source(harness, LOCAL_SOURCE)?;
    let mut rows = Vec::new();
    for (session_id, version) in &current {
        if !eligible.contains(session_id) {
            continue;
        }
        let hash = crate::logs::hash_for_limits(version.hash, limits.max_messages);
        if previous.get(session_id) != Some(&hash) {
            if let Some(log) = crate::logs::extract_log(
                open,
                tags,
                parents,
                session_id,
                hash,
                limits.max_messages,
            )? {
                rows.push(log.into_row()?);
            }
        }
    }
    let deleted: Vec<String> = previous
        .keys()
        .filter(|session| !eligible.contains(*session))
        .cloned()
        .collect();
    store.upsert_logs(harness, LOCAL_SOURCE, &rows)?;
    store.delete_logs(harness, LOCAL_SOURCE, &deleted)?;
    store.prune_logs_before(harness, LOCAL_SOURCE, cutoff)?;
    Ok(())
}

fn reconcile_source(harness: &str, open: &Connection, store: &mut Store) -> Result<()> {
    let mut missing: HashSet<i64> = store.cached_source_rowids(harness)?.into_iter().collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut query = open
        .prepare("SELECT rowid FROM session_part")
        .map_err(|_| unavailable())?;
    let mut rows = query.query([]).map_err(|_| unavailable())?;
    while let Some(row) = rows.next().map_err(|_| unavailable())? {
        let rowid: i64 = row.get(0).map_err(|_| unavailable())?;
        missing.remove(&rowid);
    }
    if !missing.is_empty() {
        let ids: Vec<i64> = missing.into_iter().collect();
        store.delete_source_rows(harness, &ids)?;
    }
    Ok(())
}

fn table_columns(open: &Connection, table: &str) -> HashSet<String> {
    let Ok(mut query) = open.prepare(&format!("PRAGMA table_info({table})")) else {
        return HashSet::new();
    };
    let Ok(rows) = query.query_map([], |row| row.get::<_, String>(1)) else {
        return HashSet::new();
    };
    rows.flatten().collect()
}

#[derive(Clone, Default)]
struct PromptRollup {
    prompts: u64,
    time_ms: u64,
    tokens: u64,
    months: BTreeMap<String, u64>,
}

fn token_total(tokens: &Value) -> u64 {
    let number = |value: Option<&Value>| {
        value
            .and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_f64().filter(|n| *n > 0.0).map(|n| n as u64))
            })
            .unwrap_or(0)
    };
    // Match OpenCode's own session token total: input, output, reasoning and
    // both cache read and cache write tokens.
    let cache = tokens.get("cache");
    number(tokens.get("input"))
        .saturating_add(number(tokens.get("output")))
        .saturating_add(number(tokens.get("reasoning")))
        .saturating_add(number(cache.and_then(|cache| cache.get("read"))))
        .saturating_add(number(cache.and_then(|cache| cache.get("write"))))
}

fn add_rollup(out: &mut HashMap<String, PromptRollup>, session: &str, prompt: (String, u64, u64)) {
    let (month, time_ms, tokens) = prompt;
    let entry = out.entry(session.to_string()).or_default();
    entry.prompts = entry.prompts.saturating_add(1);
    entry.time_ms = entry.time_ms.saturating_add(time_ms);
    entry.tokens = entry.tokens.saturating_add(tokens);
    let bucket = entry.months.entry(month).or_default();
    *bucket = bucket.saturating_add(tokens);
}

/// Per-session rollups of tasks: each user message starts a task and the
/// following assistant messages contribute its end time and token spend.
fn prompt_rollups(open: &Connection) -> HashMap<String, PromptRollup> {
    let mut out = HashMap::new();
    let columns = table_columns(open, "session_message");
    let ready = [
        "id",
        "session_id",
        "type",
        "seq",
        "time_created",
        "time_updated",
        "data",
    ]
    .iter()
    .all(|name| columns.contains(*name));
    if !ready {
        return out;
    }
    let Ok(mut query) = open.prepare(
        "SELECT session_id, type, time_created, time_updated, data
         FROM session_message
         WHERE type IN ('user', 'assistant')
         ORDER BY session_id ASC, seq ASC, time_created ASC, id ASC",
    ) else {
        return out;
    };
    let Ok(mut rows) = query.query([]) else {
        return out;
    };
    let mut current_session = String::new();
    let mut prompt: Option<(String, u64, u64)> = None;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) => return out,
        };
        let session_id: String = match row.get(0) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if session_id != current_session {
            if let Some(prompt) = prompt.take() {
                add_rollup(&mut out, &current_session, prompt);
            }
            current_session = session_id.clone();
        }
        let kind: String = match row.get(1) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let created: i64 = row.get(2).unwrap_or(0);
        if kind == "user" {
            if let Some(prompt) = prompt.take() {
                add_rollup(&mut out, &current_session, prompt);
            }
            let (year, month) = harnesser_store::year_month(created.max(0) as u64 / 1000);
            prompt = Some((format!("{year:04}-{month:02}"), 0, 0));
        } else if let Some((_, time_ms, tokens)) = prompt.as_mut() {
            let data = row
                .get::<_, String>(4)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or(Value::Null);
            let failed = data.get("finish").and_then(Value::as_str) == Some("error");
            if let Some(completed) = data
                .pointer("/time/completed")
                .and_then(Value::as_i64)
                .filter(|_| !failed)
            {
                let started = data
                    .pointer("/time/created")
                    .and_then(Value::as_i64)
                    .unwrap_or(created);
                let active = completed.saturating_sub(started).max(0) as u64;
                *time_ms = time_ms.saturating_add(active);
            }
            let spent = data.get("tokens").map(token_total).unwrap_or(0);
            *tokens = tokens.saturating_add(spent);
        }
    }
    if let Some(prompt) = prompt {
        add_rollup(&mut out, &current_session, prompt);
    }
    out
}

fn load_sessions(open: &Connection) -> Result<(Vec<SessionRow>, HashMap<String, String>)> {
    let columns = table_columns(open, "session_v2");
    let rollups = prompt_rollups(open);
    let with_metrics = [
        "tokens_input",
        "tokens_output",
        "tokens_reasoning",
        "tokens_cache_read",
        "tokens_cache_write",
        "time_created",
        "time_updated",
    ]
    .iter()
    .all(|name| columns.contains(*name));
    let sql = if with_metrics {
        "SELECT id, COALESCE(title, ''), parent_id,
            CAST(CASE WHEN time_updated > time_created
                THEN time_updated - time_created ELSE 0 END AS INTEGER),
            CAST(COALESCE(tokens_input, 0) + COALESCE(tokens_output, 0)
                + COALESCE(tokens_reasoning, 0) + COALESCE(tokens_cache_read, 0)
                + COALESCE(tokens_cache_write, 0) AS INTEGER)
         FROM session_v2 ORDER BY id"
    } else {
        "SELECT id, COALESCE(title, ''), parent_id, 0, 0 FROM session_v2 ORDER BY id"
    };
    let mut query = open.prepare(sql).map_err(|_| unavailable())?;
    let mut rows = query.query([]).map_err(|_| unavailable())?;
    let mut sessions = Vec::new();
    let mut parents = HashMap::new();
    while let Some(row) = rows.next().map_err(|_| unavailable())? {
        let id: String = row.get(0).map_err(|_| unavailable())?;
        let title: String = row.get(1).map_err(|_| unavailable())?;
        let parent: Option<String> = row.get(2).map_err(|_| unavailable())?;
        let duration_ms = row
            .get::<_, Option<i64>>(3)
            .map_err(|_| unavailable())?
            .unwrap_or(0);
        let tokens = row
            .get::<_, Option<i64>>(4)
            .map_err(|_| unavailable())?
            .unwrap_or(0);
        if let Some(parent) = parent.as_deref().filter(|parent| !parent.is_empty()) {
            parents.insert(id.clone(), parent.to_string());
        }
        let rollup = rollups.get(&id).cloned().unwrap_or_default();
        sessions.push(SessionRow {
            session_id: id,
            title: redact::line(&title),
            parent_id: parent.filter(|parent| !parent.is_empty()),
            duration_ms: duration_ms.max(0) as u64,
            tokens: tokens.max(0) as u64,
            prompt_count: rollup.prompts,
            prompt_time_ms: rollup.time_ms,
            prompt_tokens: rollup.tokens,
            month_tokens: rollup.months,
        });
    }
    Ok((sessions, parents))
}

fn sessions_hash(sessions: &[SessionRow]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for session in sessions {
        feed(session.session_id.as_bytes());
        feed(&[0]);
        feed(session.title.as_bytes());
        feed(&[0]);
        if let Some(parent) = &session.parent_id {
            feed(parent.as_bytes());
        }
        feed(&[1]);
        feed(&session.duration_ms.to_le_bytes());
        feed(&session.tokens.to_le_bytes());
        feed(&session.prompt_count.to_le_bytes());
        feed(&session.prompt_time_ms.to_le_bytes());
        feed(&session.prompt_tokens.to_le_bytes());
        for (month, tokens) in &session.month_tokens {
            feed(month.as_bytes());
            feed(&[0]);
            feed(&tokens.to_le_bytes());
        }
        feed(&[2]);
    }
    hash
}

fn tags_hash(tags: &Tags) -> u64 {
    let mut sessions: Vec<(&String, &Vec<(u64, String)>)> = tags.0.iter().collect();
    sessions.sort_by(|left, right| left.0.cmp(right.0));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (session, list) in sessions {
        feed(session.as_bytes());
        feed(&[0]);
        for (at, profile) in list {
            feed(&at.to_le_bytes());
            feed(profile.as_bytes());
            feed(&[0]);
        }
    }
    hash
}

struct RawTool {
    source_rowid: i64,
    session_id: String,
    created: f64,
    name: String,
    status: String,
    input: Option<String>,
    ran: Option<f64>,
    completed: Option<f64>,
    tool_calls: Option<String>,
    error: Option<String>,
}

struct Batch {
    rows: Vec<CallRow>,
    max_rowid: Option<i64>,
    scanned: usize,
    running_rows: Vec<i64>,
}

fn parse(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

fn clean_error(text: &str) -> String {
    redact::line(text).chars().take(1_000).collect()
}

fn error_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => clean_error(text),
        Value::Object(map) => {
            let name = map
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| map.get("_tag").and_then(Value::as_str));
            let message = map
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| map.get("error").and_then(Value::as_str))
                .or_else(|| {
                    map.get("data")
                        .and_then(|data| data.get("message"))
                        .and_then(Value::as_str)
                });
            match (name, message) {
                (Some(name), Some(message)) => clean_error(&format!("{name}: {message}")),
                (None, Some(message)) => clean_error(message),
                (Some(name), None) => clean_error(name),
                (None, None) => clean_error(&value.to_string()),
            }
        }
        other => clean_error(&other.to_string()),
    }
}

fn parse_error(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return String::new();
    };
    let value =
        serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
    error_text(&value)
}

fn build_rows(
    raw: RawTool,
    tags: &Tags,
    parents: &HashMap<String, String>,
) -> (Vec<CallRow>, bool) {
    let at = (raw.created.max(0.0) as u64) / 1000;
    let status = raw.status;
    let ms = raw
        .ran
        .filter(|value| *value > 0.0)
        .zip(raw.completed.filter(|value| *value > 0.0))
        .map(|(ran, done)| (done as u64).saturating_sub(ran as u64));
    let input = parse(raw.input.as_deref());
    let input_text = usage::summary(&input);
    let owner = usage::owner_of(&raw.session_id, at, tags, parents);
    let running = status == "running";
    let failed = status == "error";
    let error = parse_error(raw.error.as_deref());
    let base = |sub_index: i64, kind: &str, name: String, tool: Option<String>| CallRow {
        source_rowid: raw.source_rowid,
        sub_index,
        session_id: raw.session_id.clone(),
        at,
        kind: kind.to_string(),
        name,
        tool,
        skill_id: None,
        agent_id: None,
        status: status.clone(),
        duration_ms: ms,
        input: input_text.clone(),
        owner: owner.clone(),
        hidden: false,
        error: error.clone(),
    };
    let mut rows = Vec::new();
    match raw.name.as_str() {
        "skill" => {
            let id = input.get("id").and_then(Value::as_str).map(str::to_string);
            let display = id.clone().unwrap_or_else(|| "skill".to_string());
            let mut row = base(0, "skill", display, Some("skill".to_string()));
            row.skill_id = id;
            rows.push(row);
        }
        "subagent" => {
            let id = input
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string);
            let display = id.clone().unwrap_or_else(|| "subagent".to_string());
            let mut row = base(0, "subagent", display, Some("subagent".to_string()));
            row.agent_id = id;
            rows.push(row);
        }
        "execute" => {
            let inner = parse(raw.tool_calls.as_deref());
            let list: Vec<Value> = inner
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|call| call.get("tool").and_then(Value::as_str).is_some())
                .collect();
            let mut call = base(
                0,
                "tool",
                "execute".to_string(),
                Some("execute".to_string()),
            );
            call.hidden = !list.is_empty();
            rows.push(call);
            for (index, entry) in list.iter().enumerate() {
                let Some(tool) = entry.get("tool").and_then(Value::as_str) else {
                    continue;
                };
                let inner_status = entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let inner_input = entry.get("input").unwrap_or(&Value::Null);
                let own_error = entry.get("error").map(error_text).unwrap_or_default();
                let inner_error = if inner_status == "error" {
                    if own_error.is_empty() && failed {
                        error.clone()
                    } else {
                        own_error
                    }
                } else {
                    String::new()
                };
                rows.push(CallRow {
                    source_rowid: raw.source_rowid,
                    sub_index: index as i64 + 1,
                    session_id: raw.session_id.clone(),
                    at,
                    kind: "code".to_string(),
                    name: tool.to_string(),
                    tool: None,
                    skill_id: None,
                    agent_id: None,
                    status: inner_status.to_string(),
                    duration_ms: None,
                    input: usage::summary(inner_input),
                    owner: owner.clone(),
                    hidden: false,
                    error: inner_error,
                });
            }
        }
        name => {
            rows.push(base(0, "tool", name.to_string(), Some(name.to_string())));
        }
    }
    (rows, running)
}

fn read_after(
    open: &Connection,
    cursor: i64,
    limit: usize,
    tags: &Tags,
    parents: &HashMap<String, String>,
    cutoff: u64,
) -> Result<Batch> {
    let mut query = open
        .prepare(
            "SELECT rowid, session_id, type, time_created,
                CASE WHEN type = 'tool' THEN data ->> '$.name' END,
                CASE WHEN type = 'tool' THEN data ->> '$.state.status' END,
                CASE WHEN type = 'tool' THEN data -> '$.state.input' END,
                CASE WHEN type = 'tool' THEN data ->> '$.time.ran' END,
                CASE WHEN type = 'tool' THEN data ->> '$.time.completed' END,
                CASE WHEN type = 'tool' THEN data -> '$.state.metadata.toolCalls' END,
                CASE WHEN type = 'tool' THEN data -> '$.state.error' END
             FROM session_part
             WHERE rowid > ?1
             ORDER BY rowid ASC
             LIMIT ?2",
        )
        .map_err(|_| unavailable())?;
    let mut rows = query
        .query(rusqlite::params![cursor, limit as i64])
        .map_err(|_| unavailable())?;
    let mut out = Batch {
        rows: Vec::new(),
        max_rowid: None,
        scanned: 0,
        running_rows: Vec::new(),
    };
    while let Some(row) = rows.next().map_err(|_| unavailable())? {
        let rowid: i64 = row.get(0).map_err(|_| unavailable())?;
        out.scanned += 1;
        out.max_rowid = Some(rowid);
        let kind: Option<String> = row.get(2).map_err(|_| unavailable())?;
        if kind.as_deref() != Some("tool") {
            continue;
        }
        let Some(created) = row.get::<_, Option<f64>>(3).map_err(|_| unavailable())? else {
            continue;
        };
        let Some(session_id) = row.get::<_, Option<String>>(1).map_err(|_| unavailable())? else {
            continue;
        };
        let Some(name) = row.get::<_, Option<String>>(4).map_err(|_| unavailable())? else {
            continue;
        };
        let raw = RawTool {
            source_rowid: rowid,
            session_id,
            created,
            name,
            status: row
                .get::<_, Option<String>>(5)
                .map_err(|_| unavailable())?
                .unwrap_or_default(),
            input: row.get(6).map_err(|_| unavailable())?,
            ran: row.get(7).map_err(|_| unavailable())?,
            completed: row.get(8).map_err(|_| unavailable())?,
            tool_calls: row.get(9).map_err(|_| unavailable())?,
            error: row.get(10).map_err(|_| unavailable())?,
        };
        if (raw.created.max(0.0) as u64) / 1000 < cutoff {
            continue;
        }
        let running = raw.status == "running";
        let rowid = raw.source_rowid;
        let (built, _) = build_rows(raw, tags, parents);
        out.rows.extend(built);
        if running {
            out.running_rows.push(rowid);
        }
    }
    Ok(out)
}

fn read_rowid(
    open: &Connection,
    rowid: i64,
    tags: &Tags,
    parents: &HashMap<String, String>,
    cutoff: u64,
) -> Result<Option<Vec<CallRow>>> {
    let mut query = open
        .prepare(
            "SELECT rowid, session_id, time_created, data ->> '$.name',
                data ->> '$.state.status', data -> '$.state.input',
                data ->> '$.time.ran', data ->> '$.time.completed',
                data -> '$.state.metadata.toolCalls', data -> '$.state.error'
             FROM session_part
             WHERE rowid = ?1 AND type = 'tool'",
        )
        .map_err(|_| unavailable())?;
    let mut rows = query.query([rowid]).map_err(|_| unavailable())?;
    let Some(row) = rows.next().map_err(|_| unavailable())? else {
        return Ok(None);
    };
    let source_rowid: i64 = row.get(0).map_err(|_| unavailable())?;
    let session_id: Option<String> = row.get(1).map_err(|_| unavailable())?;
    let Some(created) = row.get::<_, Option<f64>>(2).map_err(|_| unavailable())? else {
        return Ok(None);
    };
    let Some(name) = row.get::<_, Option<String>>(3).map_err(|_| unavailable())? else {
        return Ok(None);
    };
    let Some(session_id) = session_id else {
        return Ok(None);
    };
    let raw = RawTool {
        source_rowid,
        session_id,
        created,
        name,
        status: row
            .get::<_, Option<String>>(4)
            .map_err(|_| unavailable())?
            .unwrap_or_default(),
        input: row.get(5).map_err(|_| unavailable())?,
        ran: row.get(6).map_err(|_| unavailable())?,
        completed: row.get(7).map_err(|_| unavailable())?,
        tool_calls: row.get(8).map_err(|_| unavailable())?,
        error: row.get(9).map_err(|_| unavailable())?,
    };
    if (raw.created.max(0.0) as u64) / 1000 < cutoff {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(build_rows(raw, tags, parents).0))
}

/// Harnesses a remote client needs source state for.
pub fn remote_harnesses(state_dir: &Path) -> Vec<String> {
    let mut harnesses = vec![HARNESS.to_string()];
    if box_usage::file(state_dir).is_file() {
        harnesses.push(harnesser_store::boxes(HARNESS));
    }
    harnesses
}

/// Whether any remote source is due for the periodic source-row reconcile.
pub fn remote_reconcile_due(server: &SourceStateResponse, now: u64) -> bool {
    server.harnesses.values().any(|entry| {
        entry.cached_rowids.is_none()
            && now.saturating_sub(entry.state.last_reconcile_at) >= RECONCILE_SECS
    })
}

fn call_row_bytes(row: &CallRow) -> usize {
    row.name.len() + row.input.len() + row.error.len() + 128
}

#[allow(clippy::too_many_arguments)]
fn build_remote_delta(
    harness: &str,
    database: &Path,
    tags: &Tags,
    tag_rows: &[TagRow],
    tags_hash_value: u64,
    server_state: Option<&HarnessSourceState>,
    now: u64,
    cutoff: u64,
    budget: &mut usize,
) -> Result<Option<HarnessDelta>> {
    let open = usage::open(database)?;
    let (sessions, parents) = load_sessions(&open)?;
    let source_max = source_max_rowid(&open)?;
    let server = server_state.cloned();
    let previous_state = server
        .as_ref()
        .map(|entry| entry.state.clone())
        .unwrap_or_default();
    let reset = previous_state.cursor > source_max;
    let base = if reset {
        HarnessState::default()
    } else {
        previous_state
    };
    let sessions_hash_value = sessions_hash(&sessions);
    let sessions_changed = base.sessions_hash != sessions_hash_value;
    let tags_changed = base.tags_hash != tags_hash_value;
    let mut delta = HarnessDelta {
        harness: harness.to_string(),
        reset,
        ..Default::default()
    };
    let mut changed = reset;
    if sessions_changed {
        delta.sessions = Some(SessionBatch {
            rows: sessions.clone(),
            hash: sessions_hash_value,
        });
        changed = true;
    }
    if tags_changed || sessions_changed {
        delta.tags = Some(TagBatch {
            rows: tag_rows.to_vec(),
            hash: tags_hash_value,
        });
        changed = true;
    }

    let start_cursor = base.cursor;
    let mut cursor = start_cursor;
    let mut rows: Vec<CallRow> = Vec::new();
    let mut approx = 0usize;
    loop {
        let batch = read_after(&open, cursor, BATCH, tags, &parents, cutoff)?;
        let batch_bytes: usize = batch.rows.iter().map(call_row_bytes).sum();
        let next_count = rows.len() + batch.rows.len();
        if !rows.is_empty() && (approx.saturating_add(batch_bytes) > *budget || next_count > 5_000)
        {
            break;
        }
        if batch.max_rowid.is_none() && batch.rows.is_empty() {
            break;
        }
        let scanned = batch.scanned;
        let max_rowid = batch.max_rowid;
        rows.extend(batch.rows);
        approx = approx.saturating_add(batch_bytes);
        if let Some(max) = max_rowid {
            cursor = max;
        }
        if scanned < BATCH {
            break;
        }
        if rows.len() >= 5_000 || approx >= *budget {
            break;
        }
    }
    if cursor != start_cursor {
        changed = true;
    }

    let mut deleted_rowids = Vec::new();
    let active: BTreeSet<i64> = if reset {
        BTreeSet::new()
    } else {
        server
            .as_ref()
            .map(|entry| entry.running_rows.iter().copied().collect())
            .unwrap_or_default()
    };
    if !active.is_empty() {
        let running_hashes = server.as_ref().map(|entry| &entry.running_hashes);
        for rowid in &active {
            match read_rowid(&open, *rowid, tags, &parents, cutoff)? {
                Some(updated) => {
                    let unchanged = running_hashes
                        .and_then(|hashes| hashes.get(rowid))
                        .is_some_and(|known| *known == call_rows_hash(&updated));
                    if unchanged {
                        continue;
                    }
                    approx =
                        approx.saturating_add(updated.iter().map(call_row_bytes).sum::<usize>());
                    rows.extend(updated);
                    changed = true;
                }
                None => {
                    deleted_rowids.push(*rowid);
                    changed = true;
                }
            }
        }
    }

    if let Some(cached) = server
        .as_ref()
        .and_then(|entry| entry.cached_rowids.as_ref())
    {
        let mut missing: HashSet<i64> = cached.iter().copied().collect();
        if !missing.is_empty() {
            let mut query = open
                .prepare("SELECT rowid FROM session_part")
                .map_err(|_| unavailable())?;
            let mut found = query.query([]).map_err(|_| unavailable())?;
            while let Some(row) = found.next().map_err(|_| unavailable())? {
                let rowid: i64 = row.get(0).map_err(|_| unavailable())?;
                missing.remove(&rowid);
            }
        }
        if !missing.is_empty() {
            deleted_rowids.extend(missing);
        }
        delta.last_reconcile_at = Some(now);
        changed = true;
    }

    if !rows.is_empty() || cursor != start_cursor {
        delta.calls = Some(harnesser_store::CallBatch {
            rows,
            cursor: Some(cursor),
        });
        changed = true;
    }
    delta.deleted_rowids = deleted_rowids;
    *budget = budget.saturating_sub(approx);
    if changed {
        Ok(Some(delta))
    } else {
        Ok(None)
    }
}

fn build_remote_logs(
    database: &Path,
    tags: &Tags,
    previous: &BTreeMap<String, u64>,
    budget_bytes: usize,
    cutoff: u64,
    limits: LogLimits,
) -> Result<Option<LogDelta>> {
    let open = usage::open(database)?;
    if !crate::logs::logs_available(&open) {
        return Ok(None);
    }
    let current = crate::logs::log_versions(&open, cutoff)?;
    let (_, parents) = load_sessions(&open)?;
    let eligible = eligible_logs(&current, tags, &parents, limits.max_sessions);
    let deleted_sessions: Vec<String> = previous
        .keys()
        .filter(|session| !eligible.contains(*session))
        .cloned()
        .collect();
    let mut rows = Vec::new();
    let mut used = 0usize;
    for (session_id, version) in &current {
        if !eligible.contains(session_id) {
            continue;
        }
        let hash = crate::logs::hash_for_limits(version.hash, limits.max_messages);
        if previous.get(session_id) == Some(&hash) {
            continue;
        }
        if !rows.is_empty() && used >= budget_bytes {
            break;
        }
        if let Some(log) =
            crate::logs::extract_log(&open, tags, &parents, session_id, hash, limits.max_messages)?
        {
            let row: LogRow = log.into_row()?;
            used = used.saturating_add(row.summary.len() + row.messages.len());
            rows.push(row);
        }
    }
    if rows.is_empty() && deleted_sessions.is_empty() {
        Ok(None)
    } else {
        Ok(Some(LogDelta {
            harness: HARNESS.to_string(),
            rows,
            deleted_sessions,
        }))
    }
}

/// Build one bounded incremental sync request for the central store.
pub fn prepare_remote_sync(
    state_dir: &Path,
    database: &Path,
    source: &str,
    server: &SourceStateResponse,
    now: u64,
    budget_bytes: usize,
) -> Result<Option<SyncRequest>> {
    prepare_remote_sync_with_limits(
        state_dir,
        database,
        source,
        server,
        now,
        budget_bytes,
        LogLimits::default(),
    )
}

/// Like `prepare_remote_sync`, using the limits the server reported (or the
/// caller's limits when talking to an older server).
#[allow(clippy::too_many_arguments)]
pub fn prepare_remote_sync_with_limits(
    state_dir: &Path,
    database: &Path,
    source: &str,
    server: &SourceStateResponse,
    now: u64,
    budget_bytes: usize,
    limits: LogLimits,
) -> Result<Option<SyncRequest>> {
    let budget_bytes = budget_bytes.max(1);
    let tags = tags::load(state_dir);
    let rows = tag_rows(&tags);
    let hash = tags_hash(&tags);
    let cutoff = now.saturating_sub(RETENTION_DAYS * DAY);
    let mut call_budget = budget_bytes;
    let mut harnesses = Vec::new();
    if let Some(delta) = build_remote_delta(
        HARNESS,
        database,
        &tags,
        &rows,
        hash,
        server.harnesses.get(HARNESS),
        now,
        cutoff,
        &mut call_budget,
    )? {
        harnesses.push(delta);
    }
    let boxes = box_usage::file(state_dir);
    if boxes.is_file() {
        let boxes_harness = harnesser_store::boxes(HARNESS);
        if let Some(delta) = build_remote_delta(
            &boxes_harness,
            &boxes,
            &tags,
            &rows,
            hash,
            server.harnesses.get(&boxes_harness),
            now,
            cutoff,
            &mut call_budget,
        )? {
            harnesses.push(delta);
        }
    }
    let logs = build_remote_logs(database, &tags, &server.logs, budget_bytes, cutoff, limits)?;
    if harnesses.is_empty() && logs.is_none() {
        Ok(None)
    } else {
        Ok(Some(SyncRequest {
            version: STORE_SYNC_VERSION,
            source: source.to_string(),
            now,
            cutoff: Some(cutoff),
            harnesses,
            logs,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harnesser_core::Error;
    use rusqlite::Connection;
    use std::fs;
    use std::path::PathBuf;

    const NOW: u64 = 1_800_000_000;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("harn-activity-{name}-{}-{NOW}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn source(path: &Path) -> Connection {
        let open = Connection::open(path).unwrap();
        open.execute_batch(
            "CREATE TABLE session_part (session_id TEXT, type TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_v2 (id TEXT, title TEXT, parent_id TEXT);
             INSERT INTO session_v2 VALUES ('s1', 'Fix the parser', NULL);
             INSERT INTO session_v2 VALUES ('sc1', 'Child work', 's1');
             INSERT INTO session_v2 VALUES ('s2', 'Loose session', NULL);",
        )
        .unwrap();
        open
    }

    fn add(open: &Connection, session: &str, at: u64, data: Value) -> i64 {
        open.execute(
            "INSERT INTO session_part VALUES (?1, 'tool', ?2, ?3)",
            (session, (at * 1000) as i64, data.to_string()),
        )
        .unwrap();
        open.last_insert_rowid()
    }

    fn call(name: &str, status: &str, input: Value, ran: Option<u64>, done: Option<u64>) -> Value {
        let mut value = serde_json::json!({
            "name": name,
            "state": { "status": status, "input": input },
        });
        if let (Some(ran), Some(done)) = (ran, done) {
            value["time"] = serde_json::json!({"ran": ran, "completed": done});
        }
        value
    }

    fn setup(name: &str) -> (PathBuf, PathBuf, Store, Connection, i64) {
        let dir = temp_dir(name);
        let state_dir = dir.join("state");
        fs::create_dir_all(state_dir.join("sessions")).unwrap();
        let tag_at = NOW - 5 * DAY;
        fs::write(
            state_dir.join("sessions/lean.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"session": "s1", "profile": "lean", "at": tag_at})
            ),
        )
        .unwrap();
        let db = dir.join("opencode.db");
        let open = source(&db);
        let first = add(
            &open,
            "s1",
            NOW - 40,
            call(
                "shell",
                "completed",
                serde_json::json!({"command": "deploy --token pw1"}),
                Some(1_000),
                Some(1_250),
            ),
        );
        add(
            &open,
            "s1",
            NOW - 30,
            call(
                "skill",
                "completed",
                serde_json::json!({"id": "docs"}),
                Some(1_000),
                Some(1_150),
            ),
        );
        let mut execute = call(
            "execute",
            "completed",
            serde_json::json!({"code": "issues.search('bugs')"}),
            Some(1_000),
            Some(2_000),
        );
        execute["state"]["metadata"] = serde_json::json!({"toolCalls": [
            {"tool": "issues.search", "status": "completed", "input": {"query": "bugs"}},
            {"tool": "issues.search", "status": "error"}
        ]});
        add(&open, "s1", NOW - 20, execute);
        add(
            &open,
            "sc1",
            NOW - 15,
            call(
                "read",
                "running",
                serde_json::json!({"path": "src/lib.rs"}),
                None,
                None,
            ),
        );
        add(
            &open,
            "s2",
            NOW - 10,
            call(
                "shell",
                "completed",
                serde_json::json!({"command": "ls"}),
                Some(1_000),
                Some(1_100),
            ),
        );
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW).unwrap();
        (dir, state_dir, store, open, first)
    }

    #[test]
    fn sync_expands_code_mode_redacts_and_tracks_live_and_owner() {
        let (dir, _state, store, _open, _first) = setup("basic");
        let from = NOW - 5 * DAY;
        let usage = store.usage(HARNESS, "lean", from, 5, NOW).unwrap();
        assert_eq!((usage.calls, usage.sessions), (4, 2));
        assert_eq!(usage.tools["shell"].calls, 1);
        assert_eq!(usage.tools["read"].calls, 1);
        assert_eq!(usage.tools["skill"].calls, 1);
        assert_eq!(usage.tools["execute"].calls, 1);
        assert_eq!(usage.skills["docs"].calls, 1);
        assert_eq!(usage.code_mode["issues.search"].calls, 2);
        assert_eq!(usage.code_mode["issues.search"].failed, 1);
        let activity = store.latest_calls(HARNESS, "lean", NOW - DAY, 50).unwrap();
        let shell = activity.iter().find(|call| call.name == "shell").unwrap();
        assert_eq!(shell.input, "deploy --token ***");
        assert_eq!(shell.session, "Fix the parser");
        assert_eq!(shell.ms, Some(250));
        assert!(!activity.iter().any(|call| call.name == "execute"));
        assert!(activity.iter().any(|call| call.name == "docs"));
        let live = store.live_calls(HARNESS, "lean", 10).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "sc1");
        assert_eq!(live[0].parent_session.as_deref(), Some("s1"));
        assert_eq!(
            store.usage(HARNESS, "other", from, 5, NOW).unwrap().calls,
            0
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_captures_and_redacts_failure_reasons() {
        let (dir, state_dir, mut store, open, _first) = setup("errors");
        let mut webfetch = call(
            "webfetch",
            "error",
            serde_json::json!({"url": "docs.rs/tokio"}),
            Some(1_000),
            Some(1_100),
        );
        webfetch["state"]["error"] = serde_json::json!(
            "QuestionRejectedError: The user rejected permission to use this tool."
        );
        add(&open, "s1", NOW - 4, webfetch);
        let mut shell = call(
            "shell",
            "error",
            serde_json::json!({"command": "curl"}),
            Some(1_000),
            Some(1_100),
        );
        shell["state"]["error"] = serde_json::json!("tool failed with API_TOKEN=supersecret");
        add(&open, "s1", NOW - 3, shell);
        add(
            &open,
            "s1",
            NOW - 2,
            call(
                "grep",
                "error",
                serde_json::json!({"pattern": "todo"}),
                Some(1_000),
                Some(1_100),
            ),
        );
        let db = dir.join("opencode.db");
        sync_to_store(&state_dir, &db, &mut store, NOW + 20).unwrap();
        let activity = store.latest_calls(HARNESS, "lean", NOW - DAY, 50).unwrap();
        let webfetch = activity
            .iter()
            .find(|call| call.name == "webfetch")
            .unwrap();
        assert_eq!(webfetch.status, "error");
        assert!(webfetch.error.contains("QuestionRejectedError"));
        assert!(webfetch.error.contains("rejected permission"));
        let shell = activity
            .iter()
            .find(|call| call.name == "shell" && call.status == "error")
            .unwrap();
        assert!(shell.error.contains("API_TOKEN=***"));
        assert!(!shell.error.contains("supersecret"));
        let grep = activity.iter().find(|call| call.name == "grep").unwrap();
        assert_eq!(grep.error, "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_sync_picks_up_new_calls_and_running_completion() {
        let (dir, state_dir, mut store, open, _first) = setup("incremental");
        let db = dir.join("opencode.db");
        // Complete the running child call without inserting a new row.
        let updated = call(
            "read",
            "completed",
            serde_json::json!({"path": "src/lib.rs"}),
            Some(1_000),
            Some(1_500),
        );
        open.execute(
            "UPDATE session_part SET data = ?1 WHERE session_id = 'sc1'",
            [updated.to_string()],
        )
        .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        assert!(store.live_calls(HARNESS, "lean", 10).unwrap().is_empty());
        let activity = store.latest_calls(HARNESS, "lean", NOW - DAY, 50).unwrap();
        let read = activity.iter().find(|call| call.name == "read").unwrap();
        assert_eq!(read.ms, Some(500));
        assert_eq!(read.status, "completed");
        // A new row after the cursor is picked up.
        add(
            &open,
            "s1",
            NOW - 5,
            call(
                "edit",
                "completed",
                serde_json::json!({"path": "a"}),
                Some(1_000),
                Some(1_200),
            ),
        );
        sync_to_store(&state_dir, &db, &mut store, NOW + 10).unwrap();
        let usage = store
            .usage(HARNESS, "lean", NOW - 5 * DAY, 5, NOW + 10)
            .unwrap();
        assert_eq!(usage.tools["edit"].calls, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn renamed_profile_tags_reassign_owners_in_the_cache() {
        let (dir, state_dir, mut store, _open, _first) = setup("rename");
        let db = dir.join("opencode.db");
        fs::rename(
            state_dir.join("sessions/lean.jsonl"),
            state_dir.join("sessions/renamed.jsonl"),
        )
        .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        let from = NOW - 5 * DAY;
        assert_eq!(store.usage(HARNESS, "lean", from, 5, NOW).unwrap().calls, 0);
        assert_eq!(
            store.usage(HARNESS, "renamed", from, 5, NOW).unwrap().calls,
            4
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_calls_are_not_cached_and_bad_sources_are_reported() {
        let dir = temp_dir("old");
        let state_dir = dir.join("state");
        let db = dir.join("opencode.db");
        let open = source(&db);
        add(
            &open,
            "s1",
            NOW - 400 * DAY,
            call(
                "shell",
                "completed",
                serde_json::json!({"command": "old"}),
                Some(1_000),
                Some(1_100),
            ),
        );
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW).unwrap();
        assert_eq!(store.oldest_at(HARNESS).unwrap(), None);
        let missing = dir.join("missing.db");
        let err = sync_to_store(&state_dir, &missing, &mut store, NOW + 1).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
        assert_eq!(
            store.state(HARNESS).unwrap().last_error.as_deref(),
            Some("OpenCode sessions are unavailable")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleted_source_rows_leave_live_and_reconcile_drops_old_calls() {
        let (dir, state_dir, mut store, open, _) = setup("delete");
        let db = dir.join("opencode.db");
        assert_eq!(store.live_calls(HARNESS, "lean", 10).unwrap().len(), 1);
        open.execute("DELETE FROM session_part WHERE session_id = 'sc1'", [])
            .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        assert!(store.live_calls(HARNESS, "lean", 10).unwrap().is_empty());
        let from = NOW - 5 * DAY;
        let usage = store.usage(HARNESS, "lean", from, 5, NOW + 5).unwrap();
        assert_eq!(usage.calls, 3);
        assert!(!usage.tools.contains_key("read"));

        let skill_rowid: i64 = open
            .query_row(
                "SELECT rowid FROM session_part WHERE session_id = 's1' AND data ->> '$.name' = 'skill'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        open.execute("DELETE FROM session_part WHERE rowid = ?1", [skill_rowid])
            .unwrap();
        // Reconciliation runs once the interval has passed.
        sync_to_store(&state_dir, &db, &mut store, NOW + RECONCILE_SECS + 10).unwrap();
        let usage = store
            .usage(HARNESS, "lean", from, 5, NOW + RECONCILE_SECS + 10)
            .unwrap();
        assert!(!usage.tools.contains_key("skill"));
        assert!(!usage.skills.contains_key("docs"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recreated_source_resets_the_cursor_and_old_cache() {
        let (dir, state_dir, mut store, open, _) = setup("reset");
        drop(open);
        let db = dir.join("opencode.db");
        fs::remove_file(&db).unwrap();
        let fresh = source(&db);
        fresh
            .execute("INSERT INTO session_v2 VALUES ('n1', 'New task', NULL)", [])
            .unwrap();
        add(
            &fresh,
            "n1",
            NOW - 5,
            call(
                "shell",
                "completed",
                serde_json::json!({"command": "echo fresh"}),
                Some(1_000),
                Some(1_200),
            ),
        );
        let mut tags = fs::read_to_string(state_dir.join("sessions/lean.jsonl")).unwrap();
        tags.push_str(&format!(
            "{}\n",
            serde_json::json!({"session": "n1", "profile": "lean", "at": NOW - 10 * DAY})
        ));
        fs::write(state_dir.join("sessions/lean.jsonl"), tags).unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 10).unwrap();
        let usage = store
            .usage(HARNESS, "lean", NOW - 5 * DAY, 5, NOW + 10)
            .unwrap();
        assert_eq!(usage.calls, 1);
        assert_eq!(usage.tools["shell"].calls, 1);
        let activity = store.latest_calls(HARNESS, "lean", NOW - DAY, 10).unwrap();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].session, "New task");
        assert!(store.live_calls(HARNESS, "lean", 10).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_changes_recompute_owner_and_unused_sessions_are_pruned() {
        let (dir, state_dir, mut store, open, _) = setup("parent");
        let db = dir.join("opencode.db");
        open.execute(
            "UPDATE session_v2 SET parent_id = NULL WHERE id = 'sc1'",
            [],
        )
        .unwrap();
        open.execute("INSERT INTO session_v2 VALUES ('u1', 'Unused', NULL)", [])
            .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        let from = NOW - 5 * DAY;
        let usage = store.usage(HARNESS, "lean", from, 5, NOW + 5).unwrap();
        assert_eq!(usage.calls, 3);
        assert!(!usage.tools.contains_key("read"));
        let sessions = store.session_ids(HARNESS).unwrap();
        assert!(!sessions.contains(&"u1".to_string()));
        assert!(sessions.contains(&"sc1".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_stores_can_sync_the_same_source_without_corrupting_state() {
        let (dir, state_dir, mut first, _open, _) = setup("parallel");
        let db = dir.join("opencode.db");
        let mut second = Store::open(&dir.join("store.db")).unwrap();
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| sync_to_store(&state_dir, &db, &mut first, NOW + 5));
            let right = scope.spawn(|| sync_to_store(&state_dir, &db, &mut second, NOW + 5));
            (left.join().unwrap(), right.join().unwrap())
        });
        assert!(left.is_ok(), "{left:?}");
        assert!(right.is_ok(), "{right:?}");
        let store = Store::open(&dir.join("store.db")).unwrap();
        let usage = store
            .usage(HARNESS, "lean", NOW - 5 * DAY, 5, NOW + 5)
            .unwrap();
        assert_eq!(usage.calls, 4);
        assert_eq!(store.live_calls(HARNESS, "lean", 10).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn full_source(path: &Path) -> Connection {
        let open = Connection::open(path).unwrap();
        open.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY, title TEXT, parent_id TEXT, agent TEXT, model TEXT,
                cost REAL DEFAULT 0, tokens_input INTEGER DEFAULT 0, tokens_output INTEGER DEFAULT 0,
                tokens_reasoning INTEGER DEFAULT 0, tokens_cache_read INTEGER DEFAULT 0,
                tokens_cache_write INTEGER DEFAULT 0, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
             );
             CREATE TABLE session_message (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
             );
             CREATE TABLE session_part (
                message_id TEXT NOT NULL, ordinal INTEGER NOT NULL, session_id TEXT NOT NULL,
                type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL, data TEXT NOT NULL,
                PRIMARY KEY (message_id, ordinal)
             );",
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_v2(id, title, parent_id, agent, model, cost, tokens_input,
                tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write,
                time_created, time_updated)
             VALUES ('s1', 'Fix the parser', NULL, 'build', '{\"providerID\":\"p\",\"id\":\"m\"}',
                0.25, 100, 20, 5, 10, 2, ?1, ?2)",
            ((NOW - 60) * 1000, (NOW - 5) * 1000),
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_message VALUES ('m1', 's1', 'user', 0, ?1, ?1, ?2)",
            (
                (NOW - 60) * 1000,
                serde_json::json!({"text": "read API_TOKEN=secret"}).to_string(),
            ),
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_message VALUES ('m2', 's1', 'assistant', 1, ?1, ?2, ?3)",
            (
                (NOW - 50) * 1000,
                (NOW - 5) * 1000,
                serde_json::json!({
                    "agent":"build",
                    "model":{"providerID":"p","id":"m"},
                    "finish":"stop",
                    "time":{"created":(NOW - 50) as i64 * 1000, "completed":(NOW - 5) as i64 * 1000},
                    "tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":10,"write":2}}
                }).to_string(),
            ),
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_part VALUES ('m2', 0, 's1', 'reasoning', NULL, ?1, ?2, ?3)",
            (
                (NOW - 50) * 1000,
                (NOW - 50) * 1000,
                serde_json::json!({"text":"thinking API_TOKEN=secret"}).to_string(),
            ),
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_part VALUES ('m2', 1, 's1', 'text', NULL, ?1, ?2, ?3)",
            (
                (NOW - 49) * 1000,
                (NOW - 49) * 1000,
                serde_json::json!({"text":"done"}).to_string(),
            ),
        )
        .unwrap();
        open.execute(
            "INSERT INTO session_part VALUES ('m2', 2, 's1', 'tool', 'call1', ?1, ?2, ?3)",
            (
                (NOW - 48) * 1000,
                (NOW - 4) * 1000,
                serde_json::json!({
                    "name": "shell",
                    "state": {
                        "status": "completed",
                        "input": {"command": "curl -H 'authorization: Bearer abcdef' https://x"},
                        "content": [{"type":"text","text":"output API_TOKEN=secret"}]
                    },
                    "time": {"ran": (NOW as f64 - 48.0) * 1000.0, "completed": (NOW as f64 - 47.5) * 1000.0}
                }).to_string(),
            ),
        )
        .unwrap();
        open
    }

    fn full_setup(name: &str) -> (PathBuf, PathBuf, Connection) {
        let dir = temp_dir(name);
        let state_dir = dir.join("state");
        fs::create_dir_all(state_dir.join("sessions")).unwrap();
        fs::write(
            state_dir.join("sessions/lean.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"session": "s1", "profile": "lean", "at": NOW - 5 * DAY})
            ),
        )
        .unwrap();
        let db = dir.join("opencode.db");
        let open = full_source(&db);
        (dir, state_dir, open)
    }

    #[test]
    fn local_sync_stores_redacted_full_logs_and_updates_changed_sessions() {
        let (dir, state_dir, open) = full_setup("logs");
        let db = dir.join("opencode.db");
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW).unwrap();
        let sessions = store.sessions_json(HARNESS, "lean", 10).unwrap();
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(
            sessions["sessions"][0]["title"],
            serde_json::json!("Fix the parser")
        );
        assert_eq!(
            sessions["sessions"][0]["profile"],
            serde_json::json!("lean")
        );
        let log = store.session_log_json(HARNESS, "lean", "s1").unwrap();
        let text = log.to_string();
        assert!(text.contains("read API_TOKEN=***"), "{text}");
        assert!(text.contains("output API_TOKEN=***"), "{text}");
        assert!(text.contains("authorization: ***"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("abcdef"), "{text}");
        assert_eq!(log["messages"].as_array().unwrap().len(), 2);

        // Session duration and token totals feed the per-task averages.
        let query = store
            .board_query(&harnesser_store::BoardQueryRequest {
                harness: HARNESS.into(),
                profile: "lean".into(),
                scope: "profile".into(),
                days: 30,
                now: NOW,
                history_days: None,
            })
            .unwrap();
        assert_eq!(
            query.task_stats,
            harnesser_store::TaskStats {
                tasks: 1,
                avg_ms_per_task: Some(45_000),
                avg_tokens_per_task: Some(137),
            }
        );

        open.execute(
            "UPDATE session_part SET time_updated = ?1, data = json_set(data, '$.state.content[0].text', 'fresh output') WHERE call_id = 'call1'",
            [(NOW - 1) * 1000],
        )
        .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        let log = store.session_log_json(HARNESS, "lean", "s1").unwrap();
        assert!(log.to_string().contains("fresh output"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_rollups_split_on_user_prompts_and_use_assistant_completion() {
        let open = Connection::open_in_memory().unwrap();
        open.execute_batch(
            "CREATE TABLE session_message (
                id TEXT, session_id TEXT, type TEXT, seq INTEGER,
                time_created INTEGER, time_updated INTEGER, data TEXT
             );",
        )
        .unwrap();
        let insert = |id: &str, kind: &str, seq: i64, created: i64, updated: i64, data: Value| {
            open.execute(
                "INSERT INTO session_message VALUES (?1, 's1', ?2, ?3, ?4, ?5, ?6)",
                (
                    id,
                    kind,
                    seq,
                    created,
                    updated,
                    serde_json::to_string(&data).unwrap(),
                ),
            )
            .unwrap();
        };
        insert(
            "u1",
            "user",
            0,
            1_000,
            1_000,
            serde_json::json!({"time":{"created":1000},"text":"first"}),
        );
        insert(
            "a1",
            "assistant",
            1,
            1_500,
            2_500,
            serde_json::json!({
                "time":{"created":1500,"completed":2500},
                "tokens":{"input":10,"output":2,"reasoning":1,"cache":{"read":3,"write":4}}
            }),
        );
        insert(
            "a2",
            "assistant",
            2,
            2_600,
            4_000,
            serde_json::json!({
                "time":{"created":2600,"completed":4000},
                "tokens":{"input":5,"output":1}
            }),
        );
        insert(
            "u2",
            "user",
            3,
            5_000,
            5_000,
            serde_json::json!({"time":{"created":5000},"text":"second"}),
        );
        insert(
            "a3",
            "assistant",
            4,
            5_100,
            6_000,
            serde_json::json!({
                "time":{"created":5100,"completed":6000},
                "tokens":{"input":7,"output":3}
            }),
        );
        let rollup = &prompt_rollups(&open)["s1"];
        assert_eq!(rollup.prompts, 2);
        // Sum of assistant durations: (2500-1500) + (4000-2600) + (6000-5100).
        assert_eq!(rollup.time_ms, 3_300);
        // All token counters count, including cache reads: 20 + 6 + 10.
        assert_eq!(rollup.tokens, 36);
        assert_eq!(rollup.months.get("1970-01"), Some(&36));
    }

    #[test]
    fn log_message_limit_keeps_latest_and_refreshes_when_changed() {
        let (dir, state_dir, _open) = full_setup("log-limit");
        let db = dir.join("opencode.db");
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        let one = LogLimits {
            max_messages: 1,
            max_sessions: 10,
        };
        sync_to_store_with_limits(&state_dir, &db, &mut store, NOW, one).unwrap();
        let log = store.session_log_json(HARNESS, "lean", "s1").unwrap();
        let messages = log["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "assistant");
        // A second sync with the same limit is a no-op.
        sync_to_store_with_limits(&state_dir, &db, &mut store, NOW + 1, one).unwrap();
        assert_eq!(
            store.session_log_json(HARNESS, "lean", "s1").unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        // Raising the limit re-extracts the older message from OpenCode.
        let two = LogLimits {
            max_messages: 2,
            max_sessions: 10,
        };
        sync_to_store_with_limits(&state_dir, &db, &mut store, NOW + 2, two).unwrap();
        let log = store.session_log_json(HARNESS, "lean", "s1").unwrap();
        let messages = log["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_sync_uploads_logs_and_tracks_source_state_without_local_db() {
        let (dir, state_dir, open) = full_setup("remote");
        let db = dir.join("opencode.db");
        let mut central = Store::open(&dir.join("central.db")).unwrap();
        let first = central
            .source_state_response(&harnesser_store::SourceStateRequest {
                source: "laptop".into(),
                harnesses: vec![HARNESS.into()],
                include_cached: true,
            })
            .unwrap();
        let request = prepare_remote_sync(&state_dir, &db, "laptop", &first, NOW, 1024 * 1024)
            .unwrap()
            .unwrap();
        central.apply_sync(&request).unwrap();
        let second = central
            .source_state_response(&harnesser_store::SourceStateRequest {
                source: "laptop".into(),
                harnesses: vec![HARNESS.into()],
                include_cached: false,
            })
            .unwrap();
        assert!(
            prepare_remote_sync(&state_dir, &db, "laptop", &second, NOW + 1, 1024 * 1024)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            central
                .usage(HARNESS, "lean", NOW - DAY, 1, NOW)
                .unwrap()
                .calls,
            1
        );
        assert_eq!(
            central.sessions_json(HARNESS, "lean", 10).unwrap()["sessions"][0]["id"],
            serde_json::json!("s1")
        );
        open.execute(
            "UPDATE session_part SET time_updated = ?1, data = json_set(data, '$.state.content[0].text', 'remote change') WHERE call_id = 'call1'",
            [(NOW - 1) * 1000],
        )
        .unwrap();
        let request = prepare_remote_sync(&state_dir, &db, "laptop", &second, NOW + 2, 1024 * 1024)
            .unwrap()
            .unwrap();
        assert!(request.logs.is_some());
        central.apply_sync(&request).unwrap();
        assert!(central
            .session_log_json(HARNESS, "lean", "s1")
            .unwrap()
            .to_string()
            .contains("remote change"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_running_calls_converge_without_resending_identical_rows() {
        let (dir, state_dir, open) = full_setup("remote-running");
        let db = dir.join("opencode.db");
        open.execute(
            "UPDATE session_part SET time_updated = ?1, data = json_set(data, '$.state.status', 'running') WHERE call_id = 'call1'",
            [(NOW - 2) * 1000],
        )
        .unwrap();
        let mut central = Store::open(&dir.join("central.db")).unwrap();
        let initial = central
            .source_state_response(&harnesser_store::SourceStateRequest {
                source: "laptop".into(),
                harnesses: vec![HARNESS.into()],
                include_cached: false,
            })
            .unwrap();
        let request = prepare_remote_sync(&state_dir, &db, "laptop", &initial, NOW, 1024 * 1024)
            .unwrap()
            .unwrap();
        central.apply_sync(&request).unwrap();
        let after_running = central
            .source_state_response(&harnesser_store::SourceStateRequest {
                source: "laptop".into(),
                harnesses: vec![HARNESS.into()],
                include_cached: false,
            })
            .unwrap();
        assert_eq!(after_running.harnesses[HARNESS].running_rows, vec![3]);
        assert!(after_running.harnesses[HARNESS]
            .running_hashes
            .contains_key(&3));
        assert!(prepare_remote_sync(
            &state_dir,
            &db,
            "laptop",
            &after_running,
            NOW + 6,
            1024 * 1024
        )
        .unwrap()
        .is_none());
        open.execute(
            "UPDATE session_part SET time_updated = ?1, data = json_set(data, '$.state.status', 'completed') WHERE call_id = 'call1'",
            [(NOW - 1) * 1000],
        )
        .unwrap();
        let request = prepare_remote_sync(
            &state_dir,
            &db,
            "laptop",
            &after_running,
            NOW + 7,
            1024 * 1024,
        )
        .unwrap()
        .unwrap();
        assert!(request.harnesses[0].calls.is_some());
        central.apply_sync(&request).unwrap();
        let after_done = central
            .source_state_response(&harnesser_store::SourceStateRequest {
                source: "laptop".into(),
                harnesses: vec![HARNESS.into()],
                include_cached: false,
            })
            .unwrap();
        assert!(after_done.harnesses[HARNESS].running_rows.is_empty());
        assert!(
            prepare_remote_sync(&state_dir, &db, "laptop", &after_done, NOW + 8, 1024 * 1024)
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_logs_are_not_extracted_or_resurrected_after_pruning() {
        let (dir, state_dir, open) = full_setup("expired");
        let db = dir.join("opencode.db");
        let old = (NOW - 400 * DAY) * 1000;
        open.execute(
            "UPDATE session_v2 SET time_created = ?1, time_updated = ?1",
            [old],
        )
        .unwrap();
        open.execute(
            "UPDATE session_message SET time_created = ?1, time_updated = ?1",
            [old],
        )
        .unwrap();
        open.execute(
            "UPDATE session_part SET time_created = ?1, time_updated = ?1",
            [old],
        )
        .unwrap();
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW).unwrap();
        assert!(store
            .log_hashes_source(HARNESS, LOCAL_SOURCE)
            .unwrap()
            .is_empty());
        store
            .upsert_logs(
                HARNESS,
                LOCAL_SOURCE,
                &[LogRow {
                    session_id: "s1".into(),
                    updated_at: NOW - 400 * DAY,
                    hash: 1,
                    has_messages: true,
                    owner: Some("lean".into()),
                    parent_id: None,
                    summary: serde_json::json!({"id": "s1", "title": "Expired"}).to_string(),
                    messages: serde_json::json!([]).to_string(),
                }],
            )
            .unwrap();
        sync_to_store(&state_dir, &db, &mut store, NOW + 5).unwrap();
        assert!(store
            .log_hashes_source(HARNESS, LOCAL_SOURCE)
            .unwrap()
            .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
