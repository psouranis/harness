//! Harn's own activity store: a small local SQLite index that adapters fill
//! with normalized session calls, and that the board and usage views read
//! instead of scanning a harness's database on every request.
//!
//! The harness remains the source of truth. Everything stored here is
//! already redacted by the adapter.

use harnesser_core::{Error, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SCHEMA_VERSION: i64 = 1;
pub const LOCAL_SOURCE: &str = "local";
pub const STORE_SYNC_VERSION: u32 = 1;
pub const DAY: u64 = 86_400;

const SCHEMA: &str = "
CREATE TABLE harnesses (
    harness TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'local',
    cursor INTEGER NOT NULL DEFAULT 0,
    tags_hash INTEGER NOT NULL DEFAULT 0,
    sessions_hash INTEGER NOT NULL DEFAULT 0,
    last_reconcile_at INTEGER NOT NULL DEFAULT 0,
    last_synced_at INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY (harness, source)
);
CREATE TABLE sessions (
    harness TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'local',
    session_id TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    parent_id TEXT,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    tokens INTEGER NOT NULL DEFAULT 0,
    prompt_count INTEGER NOT NULL DEFAULT 0,
    prompt_time_ms INTEGER NOT NULL DEFAULT 0,
    prompt_tokens INTEGER NOT NULL DEFAULT 0,
    month_tokens TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (harness, source, session_id)
);
CREATE INDEX sessions_parent ON sessions(harness, parent_id);
CREATE INDEX sessions_session ON sessions(harness, session_id);
CREATE TABLE calls (
    harness TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'local',
    source_rowid INTEGER NOT NULL,
    sub_index INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    tool TEXT,
    skill_id TEXT,
    agent_id TEXT,
    status TEXT NOT NULL,
    duration_ms INTEGER,
    input TEXT NOT NULL,
    owner TEXT,
    hidden INTEGER NOT NULL DEFAULT 0,
    error TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (harness, source, source_rowid, sub_index)
);
CREATE INDEX calls_owner_at ON calls(owner, at);
CREATE INDEX calls_harness_at ON calls(harness, at);
CREATE INDEX calls_session ON calls(harness, session_id);
CREATE INDEX calls_running ON calls(harness, owner, at)
    WHERE status = 'running' AND tool IS NOT NULL;
CREATE TABLE session_tags (
    harness TEXT NOT NULL,
    source TEXT NOT NULL,
    session_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    profile TEXT NOT NULL,
    PRIMARY KEY (harness, source, session_id, at, profile)
);
CREATE INDEX session_tags_profile ON session_tags(harness, profile, at);
CREATE TABLE session_logs (
    harness TEXT NOT NULL,
    source TEXT NOT NULL,
    session_id TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    hash INTEGER NOT NULL,
    has_messages INTEGER NOT NULL DEFAULT 0,
    owner TEXT,
    parent_id TEXT,
    summary TEXT NOT NULL,
    messages TEXT NOT NULL,
    PRIMARY KEY (harness, source, session_id)
);
CREATE INDEX session_logs_owner ON session_logs(harness, owner, updated_at);
PRAGMA user_version = 1;
";

fn db(context: &str, err: rusqlite::Error) -> Error {
    Error::InvalidInput(format!("activity store: {context}: {err}"))
}

fn current_schema(conn: &Connection) -> bool {
    [
        "SELECT harness, source FROM harnesses LIMIT 0",
        "SELECT source FROM sessions LIMIT 0",
        "SELECT duration_ms, tokens, prompt_count, prompt_time_ms, prompt_tokens, month_tokens FROM sessions LIMIT 0",
        "SELECT source FROM calls LIMIT 0",
        "SELECT source FROM session_tags LIMIT 0",
        "SELECT source FROM session_logs LIMIT 0",
    ]
    .iter()
    .all(|sql| conn.prepare(sql).is_ok())
}

/// Add the session metric columns to a store created before they existed.
/// The activity store is a cache, so keeping the old rows and backfilling the
/// columns on the next sync is safe.
fn upgrade_session_metrics(conn: &Connection) -> Result<()> {
    let mut query = conn
        .prepare("PRAGMA table_info(sessions)")
        .map_err(|err| db("read sessions columns", err))?;
    let columns: HashSet<String> = query
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| db("read sessions columns", err))?
        .flatten()
        .collect();
    if columns.is_empty() {
        return Ok(());
    }
    for (name, sql) in [
        (
            "duration_ms",
            "ALTER TABLE sessions ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "tokens",
            "ALTER TABLE sessions ADD COLUMN tokens INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "prompt_count",
            "ALTER TABLE sessions ADD COLUMN prompt_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "prompt_time_ms",
            "ALTER TABLE sessions ADD COLUMN prompt_time_ms INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "prompt_tokens",
            "ALTER TABLE sessions ADD COLUMN prompt_tokens INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "month_tokens",
            "ALTER TABLE sessions ADD COLUMN month_tokens TEXT NOT NULL DEFAULT '{}'",
        ),
    ] {
        if !columns.contains(name) {
            conn.execute_batch(sql)
                .map_err(|err| db("upgrade sessions table", err))?;
        }
    }
    Ok(())
}

fn path_err(context: &str, err: std::io::Error) -> Error {
    Error::io(context, err)
}

fn to_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn to_u64(value: i64) -> u64 {
    value.max(0) as u64
}

#[cfg(unix)]
fn secure_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|err| path_err("set activity store permissions", err))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn secure_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// The name that calls from this harness's boxes are kept under. Everything
/// that counts or lists a harness's calls includes them.
pub fn boxes(harness: &str) -> String {
    format!("{harness}:boxes")
}

/// The store file for a harn state directory.
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("activity").join("store.db")
}

pub fn validate_source(source: &str) -> Result<()> {
    if source.is_empty()
        || source.len() > 64
        || source == LOCAL_SOURCE
        || !source
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(Error::InvalidInput(format!(
            "invalid store source {source:?}: use 1-64 letters, digits, '.', '_' or '-', and not {LOCAL_SOURCE:?}"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessState {
    pub cursor: i64,
    pub tags_hash: u64,
    pub sessions_hash: u64,
    pub last_reconcile_at: u64,
    pub last_synced_at: u64,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub session_id: String,
    pub title: String,
    pub parent_id: Option<String>,
    /// Whole-session wall duration in milliseconds, when reported.
    #[serde(default)]
    pub duration_ms: u64,
    /// Whole-session tokens (input + output + reasoning + cache).
    #[serde(default)]
    pub tokens: u64,
    /// Number of user prompts (tasks) in this session.
    #[serde(default)]
    pub prompt_count: u64,
    /// Sum of prompt wall durations in milliseconds.
    #[serde(default)]
    pub prompt_time_ms: u64,
    /// Sum of tokens spent across prompts in this session.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Fresh tokens spent per calendar month (`YYYY-MM`), summed over prompts.
    #[serde(default)]
    pub month_tokens: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRow {
    pub source_rowid: i64,
    pub sub_index: i64,
    pub session_id: String,
    pub at: u64,
    pub kind: String,
    pub name: String,
    pub tool: Option<String>,
    pub skill_id: Option<String>,
    pub agent_id: Option<String>,
    pub status: String,
    pub duration_ms: Option<u64>,
    pub input: String,
    pub owner: Option<String>,
    pub hidden: bool,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRow {
    pub source_rowid: i64,
    pub sub_index: i64,
    pub session_id: String,
    pub at: u64,
    pub owner: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerChange {
    pub source_rowid: i64,
    pub sub_index: i64,
    pub owner: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRow {
    pub session_id: String,
    pub at: u64,
    pub profile: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRow {
    pub session_id: String,
    pub updated_at: u64,
    pub hash: u64,
    pub has_messages: bool,
    pub owner: Option<String>,
    pub parent_id: Option<String>,
    pub summary: String,
    pub messages: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceStateRequest {
    pub source: String,
    pub harnesses: Vec<String>,
    #[serde(default)]
    pub include_cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HarnessSourceState {
    pub state: HarnessState,
    pub running_rows: Vec<i64>,
    #[serde(default)]
    pub running_hashes: BTreeMap<i64, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_rowids: Option<Vec<i64>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SourceStateResponse {
    pub harnesses: BTreeMap<String, HarnessSourceState>,
    pub logs: BTreeMap<String, u64>,
    /// Limits the server applies to the shared store; clients use the same
    /// limits so they do not re-upload logs the server just pruned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_limits: Option<harnesser_core::settings::LogLimits>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionBatch {
    pub rows: Vec<SessionRow>,
    pub hash: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TagBatch {
    pub rows: Vec<TagRow>,
    pub hash: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CallBatch {
    pub rows: Vec<CallRow>,
    #[serde(default)]
    pub cursor: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HarnessDelta {
    pub harness: String,
    #[serde(default)]
    pub reset: bool,
    #[serde(default)]
    pub sessions: Option<SessionBatch>,
    #[serde(default)]
    pub tags: Option<TagBatch>,
    #[serde(default)]
    pub calls: Option<CallBatch>,
    #[serde(default)]
    pub deleted_rowids: Vec<i64>,
    #[serde(default)]
    pub last_reconcile_at: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LogDelta {
    pub harness: String,
    pub rows: Vec<LogRow>,
    pub deleted_sessions: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncRequest {
    pub version: u32,
    pub source: String,
    pub now: u64,
    #[serde(default)]
    pub cutoff: Option<u64>,
    #[serde(default)]
    pub harnesses: Vec<HarnessDelta>,
    #[serde(default)]
    pub logs: Option<LogDelta>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardQueryRequest {
    pub harness: String,
    pub profile: String,
    pub scope: String,
    pub days: u64,
    pub now: u64,
    #[serde(default)]
    pub history_days: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionsRequest {
    pub harness: String,
    pub profile: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogRequest {
    pub harness: String,
    pub profile: String,
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnUsage {
    pub usage: Usage,
    pub first_tag: u64,
    pub sessions: u64,
}

/// Average cost of one task (one user prompt and the assistant work it
/// triggers) in a scope and window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStats {
    /// Prompts in root sessions active in scope during the window.
    pub tasks: u64,
    /// Mean wall duration per prompt, in milliseconds.
    pub avg_ms_per_task: Option<u64>,
    /// Mean tokens spent per prompt.
    pub avg_tokens_per_task: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthTokens {
    /// Calendar month, `YYYY-MM`.
    pub month: String,
    pub tokens: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardQuery {
    pub days_actual: u64,
    pub counts: Usage,
    pub recent: Vec<ActivityCall>,
    pub history: Option<Usage>,
    pub own: Option<OwnUsage>,
    pub live: Vec<LiveCall>,
    #[serde(default)]
    pub task_stats: TaskStats,
    /// Fresh tokens per month, oldest first, ending with the current month.
    #[serde(default)]
    pub monthly_tokens: Vec<MonthTokens>,
    #[serde(default)]
    pub tokens_this_month: u64,
}

/// Civil date `(year, month)` in UTC for unix seconds.
pub fn year_month(unix: u64) -> (i64, i64) {
    let days = (unix / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month)
}

/// Calendar month keys for the `count` months ending at `unix`, oldest first.
pub fn recent_months(unix: u64, count: usize) -> Vec<String> {
    let (year, month) = year_month(unix);
    let end = year * 12 + (month - 1);
    (0..count)
        .map(|back| {
            let index = end - (count as i64 - 1 - back as i64);
            let (y, m) = (index.div_euclid(12), index.rem_euclid(12) + 1);
            format!("{y:04}-{m:02}")
        })
        .collect()
}

pub fn call_rows_hash(rows: &[CallRow]) -> u64 {
    fn feed(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    fn feed_u64(hash: &mut u64, value: u64) {
        feed(hash, &value.to_le_bytes());
    }
    fn feed_opt(hash: &mut u64, value: Option<&str>) {
        match value {
            Some(value) => {
                feed(hash, &[1]);
                feed(hash, value.as_bytes());
            }
            None => feed(hash, &[0]),
        }
    }
    let mut sorted: Vec<&CallRow> = rows.iter().collect();
    sorted.sort_by_key(|row| row.sub_index);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2326;
    for row in sorted {
        feed_u64(&mut hash, row.source_rowid as u64);
        feed_u64(&mut hash, row.sub_index as u64);
        feed(&mut hash, row.session_id.as_bytes());
        feed_u64(&mut hash, row.at);
        feed(&mut hash, row.kind.as_bytes());
        feed(&mut hash, row.name.as_bytes());
        feed_opt(&mut hash, row.tool.as_deref());
        feed_opt(&mut hash, row.skill_id.as_deref());
        feed_opt(&mut hash, row.agent_id.as_deref());
        feed(&mut hash, row.status.as_bytes());
        feed_u64(&mut hash, row.duration_ms.unwrap_or(u64::MAX));
        feed(&mut hash, row.input.as_bytes());
        feed_opt(&mut hash, row.owner.as_deref());
        feed_u64(&mut hash, u64::from(row.hidden));
        feed(&mut hash, row.error.as_bytes());
    }
    hash
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Count {
    pub calls: u64,
    pub failed: u64,
    pub sessions: u64,
    pub last: u64,
    pub days: Vec<u32>,
    pub typical_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub days: u64,
    pub calls: u64,
    pub sessions: u64,
    pub tools: BTreeMap<String, Count>,
    pub code_mode: BTreeMap<String, Count>,
    pub skills: BTreeMap<String, Count>,
    pub agents: BTreeMap<String, Count>,
}

#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    Owner(&'a str),
    NoOwner,
    All,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivityCall {
    pub at: u64,
    pub kind: String,
    pub name: String,
    pub status: String,
    pub ms: Option<u64>,
    pub session: String,
    pub session_id: String,
    pub input: String,
    pub error: String,
    /// Profile the session was tagged with; None for untagged sessions.
    pub owner: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveCall {
    pub at: u64,
    pub session_id: String,
    pub session: String,
    pub parent_session: Option<String>,
    pub name: String,
    pub input: String,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open the store, creating a private (`0600`) file and its schema.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|err| path_err("create activity store folder", err))?;
            secure_mode(dir, 0o700)?;
        }
        if !path.exists() {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(path_err("create activity store", err)),
            }
        }
        secure_mode(path, 0o600)?;
        let conn = Connection::open(path).map_err(|err| db("open", err))?;
        let store = Self::prepare(conn)?;
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            for suffix in ["-wal", "-shm"] {
                let side = path.with_file_name(format!("{name}{suffix}"));
                secure_mode(&side, 0o600)?;
            }
        }
        Ok(store)
    }

    #[cfg(test)]
    fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|err| db("open memory", err))?;
        Self::prepare(conn)
    }

    fn prepare(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|err| db("set busy timeout", err))?;
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .map_err(|err| db("set journal mode", err))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|err| db("set synchronous", err))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| db("enable foreign keys", err))?;
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
            .map_err(|err| db("set auto vacuum", err))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| db("read schema version", err))?;
        if version == 0 {
            conn.execute_batch("BEGIN IMMEDIATE")
                .map_err(|err| db("begin schema init", err))?;
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|err| db("re-read schema version", err))?;
            if version == 0 {
                if let Err(err) = conn.execute_batch(SCHEMA) {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(db("create schema", err));
                }
            }
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|err| db("check schema version", err))?;
            if version != SCHEMA_VERSION {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(Error::InvalidInput(format!(
                    "activity store schema version {version} is not supported ({SCHEMA_VERSION})"
                )));
            }
            conn.execute_batch("COMMIT")
                .map_err(|err| db("commit schema init", err))?;
        } else if version != SCHEMA_VERSION {
            return Err(Error::InvalidInput(format!(
                "activity store schema version {version} is not supported ({SCHEMA_VERSION}); delete the store file to start fresh"
            )));
        } else {
            upgrade_session_metrics(&conn)?;
            if !current_schema(&conn) {
                return Err(Error::InvalidInput(
                    "activity store is an older schema; delete the store file to start fresh"
                        .into(),
                ));
            }
        }
        Ok(Self { conn })
    }

    fn state_in(&self, harness: &str, source: &str) -> Result<HarnessState> {
        let found = self
            .conn
            .query_row(
                "SELECT cursor, tags_hash, sessions_hash, last_reconcile_at, last_synced_at, last_error
                 FROM harnesses WHERE harness = ?1 AND source = ?2",
                params![harness, source],
                |row| {
                    Ok(HarnessState {
                        cursor: row.get(0)?,
                        tags_hash: row.get::<_, i64>(1)? as u64,
                        sessions_hash: row.get::<_, i64>(2)? as u64,
                        last_reconcile_at: to_u64(row.get::<_, i64>(3)?),
                        last_synced_at: to_u64(row.get::<_, i64>(4)?),
                        last_error: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(|err| db("read harness state", err))?;
        Ok(found.unwrap_or_default())
    }

    pub fn state(&self, harness: &str) -> Result<HarnessState> {
        self.state_in(harness, LOCAL_SOURCE)
    }

    pub fn state_from_source(&self, harness: &str, source: &str) -> Result<HarnessState> {
        self.state_in(harness, source)
    }

    fn record_error_in(
        &mut self,
        harness: &str,
        source: &str,
        message: &str,
        now: u64,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO harnesses(harness, source, last_synced_at, last_error)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    last_synced_at = excluded.last_synced_at,
                    last_error = excluded.last_error",
                params![harness, source, to_i64(now), message],
            )
            .map_err(|err| db("record harness error", err))?;
        Ok(())
    }

    pub fn record_error(&mut self, harness: &str, message: &str, now: u64) -> Result<()> {
        self.record_error_in(harness, LOCAL_SOURCE, message, now)
    }

    fn reset_harness_in(&mut self, harness: &str, source: &str) -> Result<()> {
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        tx.execute(
            "DELETE FROM calls WHERE harness = ?1 AND source = ?2",
            params![harness, source],
        )
        .map_err(|err| db("reset calls", err))?;
        tx.execute(
            "DELETE FROM sessions WHERE harness = ?1 AND source = ?2",
            params![harness, source],
        )
        .map_err(|err| db("reset sessions", err))?;
        tx.execute(
            "DELETE FROM session_tags WHERE harness = ?1 AND source = ?2",
            params![harness, source],
        )
        .map_err(|err| db("reset tags", err))?;
        tx.execute(
            "INSERT INTO harnesses(harness, source) VALUES (?1, ?2)
             ON CONFLICT(harness, source) DO UPDATE SET cursor = 0, tags_hash = 0,
                sessions_hash = 0, last_reconcile_at = 0, last_error = NULL",
            params![harness, source],
        )
        .map_err(|err| db("reset harness", err))?;
        tx.commit().map_err(|err| db("commit reset", err))
    }

    pub fn reset_harness(&mut self, harness: &str) -> Result<()> {
        self.reset_harness_in(harness, LOCAL_SOURCE)
    }

    pub fn reset_harness_source(&mut self, harness: &str, source: &str) -> Result<()> {
        self.reset_harness_in(harness, source)
    }

    fn set_last_reconcile_in(&mut self, harness: &str, source: &str, now: u64) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO harnesses(harness, source, last_reconcile_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    last_reconcile_at = excluded.last_reconcile_at",
                params![harness, source, to_i64(now)],
            )
            .map_err(|err| db("update reconcile time", err))?;
        Ok(())
    }

    pub fn set_last_reconcile(&mut self, harness: &str, now: u64) -> Result<()> {
        self.set_last_reconcile_in(harness, LOCAL_SOURCE, now)
    }

    pub fn set_last_reconcile_source(
        &mut self,
        harness: &str,
        source: &str,
        now: u64,
    ) -> Result<()> {
        self.set_last_reconcile_in(harness, source, now)
    }

    fn replace_sessions_in(
        &mut self,
        harness: &str,
        source: &str,
        sessions: &[SessionRow],
    ) -> Result<()> {
        {
            let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
            tx.execute(
                "DELETE FROM sessions WHERE harness = ?1 AND source = ?2",
                params![harness, source],
            )
            .map_err(|err| db("clear sessions", err))?;
            {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT INTO sessions(harness, source, session_id, title, parent_id,
                            duration_ms, tokens, prompt_count, prompt_time_ms, prompt_tokens,
                            month_tokens)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    )
                    .map_err(|err| db("prepare session insert", err))?;
                for session in sessions {
                    let months = serde_json::to_string(&session.month_tokens)?;
                    insert
                        .execute(params![
                            harness,
                            source,
                            session.session_id,
                            session.title,
                            session.parent_id,
                            to_i64(session.duration_ms),
                            to_i64(session.tokens),
                            to_i64(session.prompt_count),
                            to_i64(session.prompt_time_ms),
                            to_i64(session.prompt_tokens),
                            months
                        ])
                        .map_err(|err| db("insert session", err))?;
                }
            }
            tx.commit().map_err(|err| db("commit sessions", err))?;
        }
        self.recompute_owners(harness, source)
    }

    pub fn replace_sessions(&mut self, harness: &str, sessions: &[SessionRow]) -> Result<()> {
        self.replace_sessions_in(harness, LOCAL_SOURCE, sessions)
    }

    pub fn replace_sessions_source(
        &mut self,
        harness: &str,
        source: &str,
        sessions: &[SessionRow],
    ) -> Result<()> {
        self.replace_sessions_in(harness, source, sessions)
    }

    fn prune_sessions_in(&mut self, harness: &str, source: &str) -> Result<usize> {
        self.conn
            .execute(
                "DELETE FROM sessions
                 WHERE harness = ?1 AND source = ?2 AND session_id NOT IN (
                    WITH RECURSIVE keep(id) AS (
                        SELECT session_id FROM calls WHERE harness = ?1 AND source = ?2
                        UNION
                        SELECT s.parent_id FROM sessions s JOIN keep ON s.session_id = keep.id
                        WHERE s.harness = ?1 AND s.source = ?2 AND s.parent_id IS NOT NULL
                    )
                    SELECT id FROM keep
                 )",
                params![harness, source],
            )
            .map_err(|err| db("prune sessions", err))
    }

    pub fn prune_sessions(&mut self, harness: &str) -> Result<usize> {
        self.prune_sessions_in(harness, LOCAL_SOURCE)
    }

    pub fn prune_sessions_source(&mut self, harness: &str, source: &str) -> Result<usize> {
        self.prune_sessions_in(harness, source)
    }

    fn cached_source_rowids_in(&self, harness: &str, source: &str) -> Result<Vec<i64>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT DISTINCT source_rowid FROM calls
                 WHERE harness = ?1 AND source = ?2",
            )
            .map_err(|err| db("prepare cached rows", err))?;
        let rows = query
            .query_map(params![harness, source], |row| row.get(0))
            .map_err(|err| db("read cached rows", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read cached rows", err))
    }

    pub fn cached_source_rowids(&self, harness: &str) -> Result<Vec<i64>> {
        self.cached_source_rowids_in(harness, LOCAL_SOURCE)
    }

    pub fn cached_source_rowids_source(&self, harness: &str, source: &str) -> Result<Vec<i64>> {
        self.cached_source_rowids_in(harness, source)
    }

    fn delete_source_rows_in(
        &mut self,
        harness: &str,
        source: &str,
        rowids: &[i64],
    ) -> Result<usize> {
        if rowids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        let mut removed = 0;
        {
            let mut delete = tx
                .prepare_cached(
                    "DELETE FROM calls
                     WHERE harness = ?1 AND source = ?2 AND source_rowid = ?3",
                )
                .map_err(|err| db("prepare row delete", err))?;
            for rowid in rowids {
                removed += delete
                    .execute(params![harness, source, rowid])
                    .map_err(|err| db("delete source row", err))?;
            }
        }
        tx.commit().map_err(|err| db("commit row deletes", err))?;
        Ok(removed)
    }

    pub fn delete_source_rows(&mut self, harness: &str, rowids: &[i64]) -> Result<usize> {
        self.delete_source_rows_in(harness, LOCAL_SOURCE, rowids)
    }

    pub fn delete_source_rows_source(
        &mut self,
        harness: &str,
        source: &str,
        rowids: &[i64],
    ) -> Result<usize> {
        self.delete_source_rows_in(harness, source, rowids)
    }

    fn set_sessions_hash_in(&mut self, harness: &str, source: &str, hash: u64) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO harnesses(harness, source, sessions_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    sessions_hash = excluded.sessions_hash",
                params![harness, source, hash as i64],
            )
            .map_err(|err| db("update sessions hash", err))?;
        Ok(())
    }

    pub fn set_sessions_hash(&mut self, harness: &str, hash: u64) -> Result<()> {
        self.set_sessions_hash_in(harness, LOCAL_SOURCE, hash)
    }

    pub fn set_sessions_hash_source(
        &mut self,
        harness: &str,
        source: &str,
        hash: u64,
    ) -> Result<()> {
        self.set_sessions_hash_in(harness, source, hash)
    }

    fn upsert_sessions_in(
        &mut self,
        harness: &str,
        source: &str,
        sessions: &[SessionRow],
    ) -> Result<()> {
        if sessions.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        {
            let mut query = tx
                .prepare_cached(
                    "INSERT INTO sessions(harness, source, session_id, title, parent_id,
                        duration_ms, tokens, prompt_count, prompt_time_ms, prompt_tokens,
                        month_tokens)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(harness, source, session_id) DO UPDATE SET
                        title = excluded.title, parent_id = excluded.parent_id,
                        duration_ms = excluded.duration_ms, tokens = excluded.tokens,
                        prompt_count = excluded.prompt_count,
                        prompt_time_ms = excluded.prompt_time_ms,
                        prompt_tokens = excluded.prompt_tokens,
                        month_tokens = excluded.month_tokens",
                )
                .map_err(|err| db("prepare session upsert", err))?;
            for session in sessions {
                let months = serde_json::to_string(&session.month_tokens)?;
                query
                    .execute(params![
                        harness,
                        source,
                        session.session_id,
                        session.title,
                        session.parent_id,
                        to_i64(session.duration_ms),
                        to_i64(session.tokens),
                        to_i64(session.prompt_count),
                        to_i64(session.prompt_time_ms),
                        to_i64(session.prompt_tokens),
                        months
                    ])
                    .map_err(|err| db("upsert session", err))?;
            }
        }
        tx.commit().map_err(|err| db("commit sessions", err))?;
        self.recompute_owners(harness, source)
    }

    pub fn upsert_sessions(&mut self, harness: &str, sessions: &[SessionRow]) -> Result<()> {
        self.upsert_sessions_in(harness, LOCAL_SOURCE, sessions)
    }

    pub fn upsert_sessions_source(
        &mut self,
        harness: &str,
        source: &str,
        sessions: &[SessionRow],
    ) -> Result<()> {
        self.upsert_sessions_in(harness, source, sessions)
    }

    fn replace_calls_in(
        &mut self,
        harness: &str,
        source: &str,
        rows: &[CallRow],
        cursor: Option<i64>,
        now: u64,
    ) -> Result<()> {
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        {
            let mut deleted = HashSet::new();
            let mut delete = tx
                .prepare_cached(
                    "DELETE FROM calls
                     WHERE harness = ?1 AND source = ?2 AND source_rowid = ?3",
                )
                .map_err(|err| db("prepare call delete", err))?;
            let mut insert = tx
                .prepare_cached(
                    "INSERT INTO calls(harness, source, source_rowid, sub_index, session_id, at,
                        kind, name, tool, skill_id, agent_id, status, duration_ms, input, owner,
                        hidden, error)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                        ?16, ?17)",
                )
                .map_err(|err| db("prepare call insert", err))?;
            for row in rows {
                if deleted.insert(row.source_rowid) {
                    delete
                        .execute(params![harness, source, row.source_rowid])
                        .map_err(|err| db("delete old call", err))?;
                }
                insert
                    .execute(params![
                        harness,
                        source,
                        row.source_rowid,
                        row.sub_index,
                        row.session_id,
                        to_i64(row.at),
                        row.kind,
                        row.name,
                        row.tool,
                        row.skill_id,
                        row.agent_id,
                        row.status,
                        row.duration_ms.map(to_i64),
                        row.input,
                        row.owner,
                        i64::from(row.hidden),
                        row.error,
                    ])
                    .map_err(|err| db("insert call", err))?;
            }
            tx.execute(
                "INSERT INTO harnesses(harness, source, cursor, last_synced_at, last_error)
                 VALUES (?1, ?2, COALESCE(?3, 0), ?4, NULL)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    cursor = MAX(harnesses.cursor, COALESCE(?3, harnesses.cursor)),
                    last_synced_at = excluded.last_synced_at,
                    last_error = NULL",
                params![harness, source, cursor, to_i64(now)],
            )
            .map_err(|err| db("update cursor", err))?;
        }
        tx.commit().map_err(|err| db("commit calls", err))
    }

    pub fn replace_calls(
        &mut self,
        harness: &str,
        rows: &[CallRow],
        cursor: Option<i64>,
        now: u64,
    ) -> Result<()> {
        self.replace_calls_in(harness, LOCAL_SOURCE, rows, cursor, now)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn replace_calls_source(
        &mut self,
        harness: &str,
        source: &str,
        rows: &[CallRow],
        cursor: Option<i64>,
        now: u64,
    ) -> Result<()> {
        self.replace_calls_in(harness, source, rows, cursor, now)
    }

    fn call_owners_in(&self, harness: &str, source: &str) -> Result<Vec<OwnerRow>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT source_rowid, sub_index, session_id, at, owner
                 FROM calls WHERE harness = ?1 AND source = ?2
                 ORDER BY at, source_rowid, sub_index",
            )
            .map_err(|err| db("prepare owner scan", err))?;
        let rows = query
            .query_map(params![harness, source], |row| {
                Ok(OwnerRow {
                    source_rowid: row.get(0)?,
                    sub_index: row.get(1)?,
                    session_id: row.get(2)?,
                    at: to_u64(row.get(3)?),
                    owner: row.get(4)?,
                })
            })
            .map_err(|err| db("read owners", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read owners", err))
    }

    pub fn call_owners(&self, harness: &str) -> Result<Vec<OwnerRow>> {
        self.call_owners_in(harness, LOCAL_SOURCE)
    }

    pub fn call_owners_source(&self, harness: &str, source: &str) -> Result<Vec<OwnerRow>> {
        self.call_owners_in(harness, source)
    }

    fn update_owners_in(
        &mut self,
        harness: &str,
        source: &str,
        changes: &[OwnerChange],
        tags_hash: u64,
    ) -> Result<()> {
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        {
            let mut update = tx
                .prepare_cached(
                    "UPDATE calls SET owner = ?1
                     WHERE harness = ?2 AND source = ?3
                       AND source_rowid = ?4 AND sub_index = ?5",
                )
                .map_err(|err| db("prepare owner update", err))?;
            for change in changes {
                update
                    .execute(params![
                        change.owner,
                        harness,
                        source,
                        change.source_rowid,
                        change.sub_index
                    ])
                    .map_err(|err| db("update owner", err))?;
            }
            tx.execute(
                "INSERT INTO harnesses(harness, source, tags_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT(harness, source) DO UPDATE SET tags_hash = excluded.tags_hash",
                params![harness, source, tags_hash as i64],
            )
            .map_err(|err| db("update tags hash", err))?;
        }
        tx.commit().map_err(|err| db("commit owners", err))
    }

    pub fn update_owners(
        &mut self,
        harness: &str,
        changes: &[OwnerChange],
        tags_hash: u64,
    ) -> Result<()> {
        self.update_owners_in(harness, LOCAL_SOURCE, changes, tags_hash)
    }

    pub fn update_owners_source(
        &mut self,
        harness: &str,
        source: &str,
        changes: &[OwnerChange],
        tags_hash: u64,
    ) -> Result<()> {
        self.update_owners_in(harness, source, changes, tags_hash)
    }

    fn running_rows_in(&self, harness: &str, source: &str) -> Result<Vec<i64>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT DISTINCT source_rowid FROM calls
                 WHERE harness = ?1 AND source = ?2 AND status = 'running'",
            )
            .map_err(|err| db("prepare running rows", err))?;
        let rows = query
            .query_map(params![harness, source], |row| row.get(0))
            .map_err(|err| db("read running rows", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read running rows", err))
    }

    pub fn running_rows(&self, harness: &str) -> Result<Vec<i64>> {
        self.running_rows_in(harness, LOCAL_SOURCE)
    }

    pub fn running_rows_source(&self, harness: &str, source: &str) -> Result<Vec<i64>> {
        self.running_rows_in(harness, source)
    }

    fn session_ids_in(&self, harness: &str, source: &str) -> Result<Vec<String>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT session_id FROM sessions
                 WHERE harness = ?1 AND source = ?2 ORDER BY session_id",
            )
            .map_err(|err| db("prepare sessions", err))?;
        let rows = query
            .query_map(params![harness, source], |row| row.get(0))
            .map_err(|err| db("read sessions", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read sessions", err))
    }

    pub fn session_ids(&self, harness: &str) -> Result<Vec<String>> {
        self.session_ids_in(harness, LOCAL_SOURCE)
    }

    pub fn session_ids_source(&self, harness: &str, source: &str) -> Result<Vec<String>> {
        self.session_ids_in(harness, source)
    }

    fn replace_tags_in(
        &mut self,
        harness: &str,
        source: &str,
        rows: &[TagRow],
        tags_hash: u64,
    ) -> Result<()> {
        {
            let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
            tx.execute(
                "DELETE FROM session_tags WHERE harness = ?1 AND source = ?2",
                params![harness, source],
            )
            .map_err(|err| db("clear session tags", err))?;
            {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO session_tags(harness, source, session_id, at, profile)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(|err| db("prepare tag insert", err))?;
                for row in rows {
                    insert
                        .execute(params![
                            harness,
                            source,
                            row.session_id,
                            to_i64(row.at),
                            row.profile
                        ])
                        .map_err(|err| db("insert session tag", err))?;
                }
            }
            tx.execute(
                "INSERT INTO harnesses(harness, source, tags_hash) VALUES (?1, ?2, ?3)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    tags_hash = excluded.tags_hash",
                params![harness, source, tags_hash as i64],
            )
            .map_err(|err| db("update tags hash", err))?;
            tx.commit().map_err(|err| db("commit session tags", err))?;
        }
        self.recompute_owners(harness, source)
    }

    pub fn replace_tags(
        &mut self,
        harness: &str,
        source: &str,
        rows: &[TagRow],
        tags_hash: u64,
    ) -> Result<()> {
        self.replace_tags_in(harness, source, rows, tags_hash)
    }

    pub fn replace_tags_local(
        &mut self,
        harness: &str,
        rows: &[TagRow],
        tags_hash: u64,
    ) -> Result<()> {
        self.replace_tags_in(harness, LOCAL_SOURCE, rows, tags_hash)
    }

    fn source_tag_map(
        &self,
        harness: &str,
        source: &str,
    ) -> Result<HashMap<String, Vec<(u64, String)>>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT session_id, at, profile FROM session_tags
                 WHERE harness = ?1 AND source = ?2
                 ORDER BY session_id, at, profile",
            )
            .map_err(|err| db("prepare session tags", err))?;
        let rows = query
            .query_map(params![harness, source], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    to_u64(row.get::<_, i64>(1)?),
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|err| db("read session tags", err))?;
        let mut map: HashMap<String, Vec<(u64, String)>> = HashMap::new();
        for row in rows {
            let (session, at, profile) = row.map_err(|err| db("read session tag", err))?;
            map.entry(session).or_default().push((at, profile));
        }
        Ok(map)
    }

    fn source_parent_map(&self, harness: &str, source: &str) -> Result<HashMap<String, String>> {
        let mut map = HashMap::new();
        for table in ["sessions", "session_logs"] {
            let mut query = self
                .conn
                .prepare(&format!(
                    "SELECT session_id, parent_id FROM {table}
                     WHERE harness = ?1 AND source = ?2 AND parent_id IS NOT NULL"
                ))
                .map_err(|err| db("prepare source parents", err))?;
            let rows = query
                .query_map(params![harness, source], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| db("read source parents", err))?;
            for row in rows {
                let (session, parent) = row.map_err(|err| db("read source parent", err))?;
                map.entry(session).or_insert(parent);
            }
        }
        Ok(map)
    }

    fn resolve_owner(
        session: &str,
        at: u64,
        tags: &HashMap<String, Vec<(u64, String)>>,
        parents: &HashMap<String, String>,
    ) -> Option<String> {
        let mut session = session;
        for _ in 0..32 {
            if let Some(list) = tags.get(session) {
                if let Some((_, profile)) = list.iter().rev().find(|(when, _)| *when <= at) {
                    return Some(profile.clone());
                }
            }
            session = parents.get(session)?;
        }
        None
    }

    fn recompute_owners(&mut self, harness: &str, source: &str) -> Result<()> {
        let tags = self.source_tag_map(harness, source)?;
        let parents = self.source_parent_map(harness, source)?;
        let call_rows = {
            let mut query = self
                .conn
                .prepare(
                    "SELECT source_rowid, sub_index, session_id, at, owner
                     FROM calls WHERE harness = ?1 AND source = ?2",
                )
                .map_err(|err| db("prepare owner calls", err))?;
            let rows = query
                .query_map(params![harness, source], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        to_u64(row.get::<_, i64>(3)?),
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|err| db("read owner calls", err))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| db("read owner calls", err))?
        };
        let mut call_changes = Vec::new();
        for (rowid, sub, session, at, old) in call_rows {
            let owner = Self::resolve_owner(&session, at, &tags, &parents);
            if owner != old {
                call_changes.push(OwnerChange {
                    source_rowid: rowid,
                    sub_index: sub,
                    owner,
                });
            }
        }
        let log_rows = {
            let mut query = self
                .conn
                .prepare(
                    "SELECT session_id, updated_at, owner FROM session_logs
                     WHERE harness = ?1 AND source = ?2",
                )
                .map_err(|err| db("prepare owner logs", err))?;
            let rows = query
                .query_map(params![harness, source], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        to_u64(row.get::<_, i64>(1)?),
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(|err| db("read owner logs", err))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| db("read owner logs", err))?
        };
        let mut log_changes = Vec::new();
        for (session, at, old) in log_rows {
            let owner = Self::resolve_owner(&session, at, &tags, &parents);
            if owner != old {
                log_changes.push((session, owner));
            }
        }
        if call_changes.is_empty() && log_changes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        {
            let mut update = tx
                .prepare_cached(
                    "UPDATE calls SET owner = ?1
                     WHERE harness = ?2 AND source = ?3
                       AND source_rowid = ?4 AND sub_index = ?5",
                )
                .map_err(|err| db("prepare owner update", err))?;
            for change in call_changes {
                update
                    .execute(params![
                        change.owner,
                        harness,
                        source,
                        change.source_rowid,
                        change.sub_index
                    ])
                    .map_err(|err| db("update owner", err))?;
            }
            let mut update_log = tx
                .prepare_cached(
                    "UPDATE session_logs SET owner = ?1
                     WHERE harness = ?2 AND source = ?3 AND session_id = ?4",
                )
                .map_err(|err| db("prepare log owner update", err))?;
            for (session, owner) in log_changes {
                update_log
                    .execute(params![owner, harness, source, session])
                    .map_err(|err| db("update log owner", err))?;
            }
        }
        tx.commit().map_err(|err| db("commit owners", err))
    }

    pub fn parent_map(&self, harness: &str) -> Result<HashMap<String, String>> {
        let mut map = HashMap::new();
        for table in ["sessions", "session_logs"] {
            let mut query = self
                .conn
                .prepare(&format!(
                    "SELECT session_id, parent_id FROM {table}
                     WHERE harness IN (?1, ?1 || ':boxes') AND parent_id IS NOT NULL"
                ))
                .map_err(|err| db("prepare parents", err))?;
            let rows = query
                .query_map([harness], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| db("read parents", err))?;
            for row in rows {
                let (session, parent) = row.map_err(|err| db("read parents", err))?;
                map.entry(session).or_insert(parent);
            }
        }
        Ok(map)
    }

    pub fn oldest_at(&self, harness: &str) -> Result<Option<u64>> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT min(at) FROM calls WHERE harness IN (?1, ?1 || ':boxes')",
                [harness],
                |row| row.get(0),
            )
            .map_err(|err| db("read oldest call", err))?;
        Ok(found.map(to_u64))
    }

    fn prune_before_in(&mut self, harness: &str, source: &str, cutoff: u64) -> Result<usize> {
        let removed = self
            .conn
            .execute(
                "DELETE FROM calls
                 WHERE harness = ?1 AND source = ?2 AND at < ?3",
                params![harness, source, to_i64(cutoff)],
            )
            .map_err(|err| db("prune calls", err))?;
        if removed > 0 {
            self.conn
                .execute_batch("PRAGMA incremental_vacuum;")
                .map_err(|err| db("vacuum pruned calls", err))?;
        }
        Ok(removed)
    }

    pub fn prune_before(&mut self, harness: &str, cutoff: u64) -> Result<usize> {
        self.prune_before_in(harness, LOCAL_SOURCE, cutoff)
    }

    pub fn prune_before_source(
        &mut self,
        harness: &str,
        source: &str,
        cutoff: u64,
    ) -> Result<usize> {
        self.prune_before_in(harness, source, cutoff)
    }

    pub fn prune_all_before(&mut self, harness: &str, cutoff: u64) -> Result<usize> {
        let cutoff = to_i64(cutoff);
        let mut removed = self
            .conn
            .execute(
                "DELETE FROM calls WHERE harness = ?1 AND at < ?2",
                params![harness, cutoff],
            )
            .map_err(|err| db("prune all calls", err))?;
        removed += self
            .conn
            .execute(
                "DELETE FROM session_logs WHERE harness = ?1 AND updated_at < ?2",
                params![harness, cutoff],
            )
            .map_err(|err| db("prune all logs", err))?;
        if removed > 0 {
            self.conn
                .execute_batch("PRAGMA incremental_vacuum;")
                .map_err(|err| db("vacuum pruned data", err))?;
        }
        Ok(removed)
    }

    pub fn log_hashes_source(&self, harness: &str, source: &str) -> Result<BTreeMap<String, u64>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT session_id, hash FROM session_logs
                 WHERE harness = ?1 AND source = ?2 ORDER BY session_id",
            )
            .map_err(|err| db("prepare log hashes", err))?;
        let rows = query
            .query_map(params![harness, source], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })
            .map_err(|err| db("read log hashes", err))?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (session, hash) = row.map_err(|err| db("read log hash", err))?;
            map.insert(session, hash);
        }
        Ok(map)
    }

    pub fn upsert_logs(&mut self, harness: &str, source: &str, rows: &[LogRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        {
            let mut insert = tx
                .prepare_cached(
                    "INSERT INTO session_logs(harness, source, session_id, updated_at, hash,
                        has_messages, owner, parent_id, summary, messages)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(harness, source, session_id) DO UPDATE SET
                        updated_at = excluded.updated_at,
                        hash = excluded.hash,
                        has_messages = excluded.has_messages,
                        owner = excluded.owner,
                        parent_id = excluded.parent_id,
                        summary = excluded.summary,
                        messages = excluded.messages",
                )
                .map_err(|err| db("prepare log upsert", err))?;
            for row in rows {
                insert
                    .execute(params![
                        harness,
                        source,
                        row.session_id,
                        to_i64(row.updated_at),
                        row.hash as i64,
                        i64::from(row.has_messages),
                        row.owner,
                        row.parent_id,
                        row.summary,
                        row.messages,
                    ])
                    .map_err(|err| db("upsert session log", err))?;
            }
        }
        tx.commit().map_err(|err| db("commit session logs", err))
    }

    pub fn delete_logs(
        &mut self,
        harness: &str,
        source: &str,
        session_ids: &[String],
    ) -> Result<usize> {
        if session_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|err| db("begin", err))?;
        let mut removed = 0;
        {
            let mut delete = tx
                .prepare_cached(
                    "DELETE FROM session_logs
                     WHERE harness = ?1 AND source = ?2 AND session_id = ?3",
                )
                .map_err(|err| db("prepare log delete", err))?;
            for session in session_ids {
                removed += delete
                    .execute(params![harness, source, session])
                    .map_err(|err| db("delete session log", err))?;
            }
        }
        tx.commit()
            .map_err(|err| db("commit session log deletes", err))?;
        Ok(removed)
    }

    pub fn prune_logs_before(&mut self, harness: &str, source: &str, cutoff: u64) -> Result<usize> {
        let removed = self
            .conn
            .execute(
                "DELETE FROM session_logs
                 WHERE harness = ?1 AND source = ?2 AND updated_at < ?3",
                params![harness, source, to_i64(cutoff)],
            )
            .map_err(|err| db("prune session logs", err))?;
        if removed > 0 {
            self.conn
                .execute_batch("PRAGMA incremental_vacuum;")
                .map_err(|err| db("vacuum session logs", err))?;
        }
        Ok(removed)
    }

    /// Keep at most `max_sessions` latest logs per owner and the last
    /// `max_messages` messages in each session log. Logs owned by no profile
    /// share one `NULL` owner bucket.
    pub fn prune_logs_limits(
        &mut self,
        harness: &str,
        max_messages: usize,
        max_sessions: usize,
    ) -> Result<usize> {
        let max_messages = max_messages.max(1);
        let max_sessions = max_sessions.max(1);
        let mut changed = 0usize;
        let groups: Vec<(String, Option<String>)> = {
            let mut query = self
                .conn
                .prepare("SELECT DISTINCT source, owner FROM session_logs WHERE harness = ?1")
                .map_err(|err| db("prepare log owners", err))?;
            let rows = query
                .query_map([harness], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(|err| db("read log owners", err))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| db("read log owners", err))?
        };
        for (source, owner) in groups {
            let removed = self
                .conn
                .execute(
                    "DELETE FROM session_logs WHERE rowid IN (
                        SELECT rowid FROM session_logs
                        WHERE harness = ?1 AND source = ?2 AND owner IS ?3
                        ORDER BY updated_at DESC, rowid DESC
                        LIMIT -1 OFFSET ?4
                     )",
                    params![harness, source, owner, max_sessions as i64],
                )
                .map_err(|err| db("prune extra session logs", err))?;
            changed += removed;
        }
        let oversized: Vec<(i64, String)> = {
            let mut query = self
                .conn
                .prepare(
                    "SELECT rowid, messages FROM session_logs
                     WHERE harness = ?1 AND json_array_length(messages) > ?2",
                )
                .map_err(|err| db("prepare log message prune", err))?;
            let rows = query
                .query_map(params![harness, max_messages as i64], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| db("read log messages", err))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| db("read log messages", err))?
        };
        for (rowid, raw) in oversized {
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if items.len() <= max_messages {
                continue;
            }
            let kept = Value::Array(items[items.len() - max_messages..].to_vec());
            let text = serde_json::to_string(&kept)?;
            self.conn
                .execute(
                    "UPDATE session_logs SET messages = ?1 WHERE rowid = ?2",
                    params![text, rowid],
                )
                .map_err(|err| db("trim session log messages", err))?;
            changed += 1;
        }
        if changed > 0 {
            self.conn
                .execute_batch("PRAGMA incremental_vacuum;")
                .map_err(|err| db("vacuum pruned session logs", err))?;
        }
        Ok(changed)
    }

    fn running_hashes_in(&self, harness: &str, source: &str) -> Result<BTreeMap<i64, u64>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT source_rowid, sub_index, session_id, at, kind, name, tool, skill_id,
                    agent_id, status, duration_ms, input, owner, hidden, error
                 FROM calls
                 WHERE harness = ?1 AND source = ?2 AND source_rowid IN (
                    SELECT DISTINCT source_rowid FROM calls
                    WHERE harness = ?1 AND source = ?2 AND status = 'running'
                 )
                 ORDER BY source_rowid, sub_index",
            )
            .map_err(|err| db("prepare running hashes", err))?;
        let rows = query
            .query_map(params![harness, source], |row| {
                Ok(CallRow {
                    source_rowid: row.get(0)?,
                    sub_index: row.get(1)?,
                    session_id: row.get(2)?,
                    at: to_u64(row.get::<_, i64>(3)?),
                    kind: row.get(4)?,
                    name: row.get(5)?,
                    tool: row.get(6)?,
                    skill_id: row.get(7)?,
                    agent_id: row.get(8)?,
                    status: row.get(9)?,
                    duration_ms: row.get::<_, Option<i64>>(10)?.map(to_u64),
                    input: row.get(11)?,
                    owner: row.get(12)?,
                    hidden: row.get::<_, i64>(13)? != 0,
                    error: row.get(14)?,
                })
            })
            .map_err(|err| db("read running hashes", err))?;
        let mut grouped: BTreeMap<i64, Vec<CallRow>> = BTreeMap::new();
        for row in rows {
            let row = row.map_err(|err| db("read running hash row", err))?;
            grouped.entry(row.source_rowid).or_default().push(row);
        }
        Ok(grouped
            .into_iter()
            .map(|(rowid, rows)| (rowid, call_rows_hash(&rows)))
            .collect())
    }

    pub fn source_state_response(
        &self,
        request: &SourceStateRequest,
    ) -> Result<SourceStateResponse> {
        let mut harnesses = BTreeMap::new();
        for harness in &request.harnesses {
            let state = self.state_in(harness, &request.source)?;
            let running_rows = self.running_rows_in(harness, &request.source)?;
            let running_hashes = self.running_hashes_in(harness, &request.source)?;
            let cached_rowids = if request.include_cached {
                Some(self.cached_source_rowids_in(harness, &request.source)?)
            } else {
                None
            };
            harnesses.insert(
                harness.clone(),
                HarnessSourceState {
                    state,
                    running_rows,
                    running_hashes,
                    cached_rowids,
                },
            );
        }
        let logs = if request
            .harnesses
            .iter()
            .any(|harness| harness == "opencode")
        {
            self.log_hashes_source("opencode", &request.source)?
        } else {
            BTreeMap::new()
        };
        Ok(SourceStateResponse {
            harnesses,
            logs,
            log_limits: None,
        })
    }

    pub fn apply_sync(&mut self, request: &SyncRequest) -> Result<()> {
        if request.version != STORE_SYNC_VERSION {
            return Err(Error::InvalidInput(format!(
                "unsupported store sync version {}",
                request.version
            )));
        }
        validate_source(&request.source)?;
        for delta in &request.harnesses {
            if delta.reset {
                self.reset_harness_in(&delta.harness, &request.source)?;
            }
            if let Some(sessions) = &delta.sessions {
                self.replace_sessions_in(&delta.harness, &request.source, &sessions.rows)?;
                self.set_sessions_hash_in(&delta.harness, &request.source, sessions.hash)?;
            }
            if let Some(tags) = &delta.tags {
                self.replace_tags_in(&delta.harness, &request.source, &tags.rows, tags.hash)?;
            }
            if !delta.deleted_rowids.is_empty() {
                self.delete_source_rows_in(&delta.harness, &request.source, &delta.deleted_rowids)?;
            }
            if let Some(calls) = &delta.calls {
                self.replace_calls_in(
                    &delta.harness,
                    &request.source,
                    &calls.rows,
                    calls.cursor,
                    request.now,
                )?;
            }
            if let Some(at) = delta.last_reconcile_at {
                self.set_last_reconcile_in(&delta.harness, &request.source, at)?;
            }
            self.touch_harness(&delta.harness, &request.source, request.now)?;
            if let Some(cutoff) = request.cutoff {
                self.prune_before_in(&delta.harness, &request.source, cutoff)?;
            }
        }
        if let Some(logs) = &request.logs {
            if !logs.deleted_sessions.is_empty() {
                self.delete_logs(&logs.harness, &request.source, &logs.deleted_sessions)?;
            }
            self.upsert_logs(&logs.harness, &request.source, &logs.rows)?;
        }
        if let Some(cutoff) = request.cutoff {
            let mut harnesses: HashSet<&str> = request
                .harnesses
                .iter()
                .map(|delta| delta.harness.as_str())
                .collect();
            if let Some(logs) = &request.logs {
                harnesses.insert(logs.harness.as_str());
            }
            for harness in harnesses {
                self.prune_logs_before(harness, &request.source, cutoff)?;
            }
        }
        Ok(())
    }

    fn touch_harness(&mut self, harness: &str, source: &str, now: u64) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO harnesses(harness, source, last_synced_at, last_error)
                 VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT(harness, source) DO UPDATE SET
                    last_synced_at = excluded.last_synced_at,
                    last_error = NULL",
                params![harness, source, to_i64(now)],
            )
            .map_err(|err| db("touch harness", err))?;
        Ok(())
    }

    pub fn first_tag(&self, harness: &str, profile: &str) -> Result<Option<u64>> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT min(at) FROM session_tags WHERE harness = ?1 AND profile = ?2",
                params![harness, profile],
                |row| row.get(0),
            )
            .map_err(|err| db("read first tag", err))?;
        Ok(found.map(to_u64))
    }

    fn root_session_count(
        &self,
        harness: &str,
        profile: &str,
        from: u64,
        parents: &HashMap<String, String>,
    ) -> Result<u64> {
        let mut query = self
            .conn
            .prepare(
                "SELECT DISTINCT session_id FROM session_tags
                 WHERE harness = ?1 AND profile = ?2 AND at >= ?3",
            )
            .map_err(|err| db("prepare tag sessions", err))?;
        let rows = query
            .query_map(params![harness, profile, to_i64(from)], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|err| db("read tag sessions", err))?;
        let mut count = 0u64;
        for row in rows {
            let session = row.map_err(|err| db("read tag session", err))?;
            if !parents.contains_key(&session) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Average wall time and token spend of tasks: one user prompt and the
    /// assistant work that follows it. Root sessions active in scope during
    /// the window contribute their prompt rollups; subagent sessions belong
    /// to their parent and are not separate tasks.
    pub fn task_stats(
        &self,
        harness: &str,
        scope: Scope<'_>,
        from: u64,
        now: u64,
    ) -> Result<TaskStats> {
        let mut values = vec![
            rusqlite::types::Value::Text(harness.to_string()),
            rusqlite::types::Value::Integer(to_i64(from)),
            rusqlite::types::Value::Integer(to_i64(now)),
        ];
        let owner_filter = match scope {
            Scope::Owner(owner) => {
                values.push(rusqlite::types::Value::Text(owner.to_string()));
                "c.owner = ?4"
            }
            Scope::NoOwner => "c.owner IS NULL",
            Scope::All => "1 = 1",
        };
        // Aggregate the active sessions once, then join the (small) session
        // table. A correlated EXISTS per session scans the calls window once per
        // root session and can take many seconds on a large store.
        let sql = format!(
            "SELECT COALESCE(SUM(s.prompt_count), 0),
                CAST(ROUND(SUM(s.prompt_time_ms) * 1.0 / NULLIF(SUM(s.prompt_count), 0)) AS INTEGER),
                CAST(ROUND(SUM(s.prompt_tokens) * 1.0 / NULLIF(SUM(s.prompt_count), 0)) AS INTEGER)
             FROM sessions s
             JOIN (
               SELECT DISTINCT c.harness, c.source, c.session_id
               FROM calls c
               WHERE c.harness IN (?1, ?1 || ':boxes')
                 AND c.at >= ?2 AND c.at <= ?3
                 AND {owner_filter}
             ) active
               ON active.harness = s.harness
              AND active.source = s.source
              AND active.session_id = s.session_id
             WHERE s.harness IN (?1, ?1 || ':boxes')
               AND (s.parent_id IS NULL OR s.parent_id = '')"
        );
        let mut query = self
            .conn
            .prepare(&sql)
            .map_err(|err| db("prepare task stats", err))?;
        query
            .query_row(rusqlite::params_from_iter(values), |row| {
                let tasks: i64 = row.get(0)?;
                let avg_ms: Option<i64> = row.get(1)?;
                let avg_tokens: Option<i64> = row.get(2)?;
                Ok(TaskStats {
                    tasks: to_u64(tasks),
                    avg_ms_per_task: avg_ms.map(to_u64),
                    avg_tokens_per_task: avg_tokens.map(to_u64),
                })
            })
            .map_err(|err| db("read task stats", err))
    }

    /// Fresh tokens per month for the last 12 months, using root sessions
    /// active in scope (any call owned by that scope).
    pub fn monthly_tokens(
        &self,
        harness: &str,
        scope: Scope<'_>,
        now: u64,
    ) -> Result<Vec<MonthTokens>> {
        let months = recent_months(now, 12);
        let start = months.first().cloned().unwrap_or_default();
        let mut values = vec![
            rusqlite::types::Value::Text(harness.to_string()),
            rusqlite::types::Value::Text(start),
        ];
        let owner_filter = match scope {
            Scope::Owner(owner) => {
                values.push(rusqlite::types::Value::Text(owner.to_string()));
                "c.owner = ?3"
            }
            Scope::NoOwner => "c.owner IS NULL",
            Scope::All => "1 = 1",
        };
        let sql = format!(
            "SELECT j.key, SUM(CAST(j.value AS INTEGER))
             FROM sessions s
             JOIN (
               SELECT DISTINCT c.harness, c.source, c.session_id
               FROM calls c
               WHERE c.harness IN (?1, ?1 || ':boxes') AND {owner_filter}
             ) active
               ON active.harness = s.harness
              AND active.source = s.source
              AND active.session_id = s.session_id
             JOIN json_each(s.month_tokens) j
             WHERE s.harness IN (?1, ?1 || ':boxes')
               AND (s.parent_id IS NULL OR s.parent_id = '')
               AND j.key >= ?2
             GROUP BY j.key"
        );
        let mut query = self
            .conn
            .prepare(&sql)
            .map_err(|err| db("prepare monthly tokens", err))?;
        let rows = query
            .query_map(rusqlite::params_from_iter(values), |row| {
                Ok((row.get::<_, String>(0)?, to_u64(row.get::<_, i64>(1)?)))
            })
            .map_err(|err| db("read monthly tokens", err))?;
        let mut found = BTreeMap::new();
        for row in rows {
            let (month, tokens) = row.map_err(|err| db("read monthly tokens", err))?;
            found.insert(month, tokens);
        }
        Ok(months
            .into_iter()
            .map(|month| MonthTokens {
                tokens: found.get(&month).copied().unwrap_or(0),
                month,
            })
            .collect())
    }

    pub fn board_query(&self, request: &BoardQueryRequest) -> Result<BoardQuery> {
        let harness = request.harness.as_str();
        let scope = match request.scope.as_str() {
            "profile" => Scope::Owner(&request.profile),
            "all" => Scope::All,
            "other" => Scope::NoOwner,
            _ => {
                return Err(Error::InvalidInput(
                    "scope must be profile, all or other".into(),
                ))
            }
        };
        let requested = request.days.clamp(1, 365);
        let asked_start = request.now.saturating_sub(requested * DAY);
        let oldest = self.oldest_at(harness)?;
        let start = asked_start.max(oldest.unwrap_or(asked_start));
        let days_actual = request
            .now
            .saturating_sub(start)
            .div_ceil(DAY)
            .clamp(1, requested);
        let window_start = request.now.saturating_sub(days_actual * DAY);
        let task_stats = self.task_stats(harness, scope, window_start, request.now)?;
        let monthly_tokens = self.monthly_tokens(harness, scope, request.now)?;
        let tokens_this_month = monthly_tokens.last().map(|month| month.tokens).unwrap_or(0);
        let mut counts =
            self.usage_scope(harness, scope, window_start, days_actual, request.now)?;
        counts.days = days_actual;
        let since = request.now.saturating_sub(requested * DAY);
        let recent = self.latest_calls_scope(harness, scope, since, 100)?;
        let history = match request.history_days {
            Some(days) => {
                let days = days.clamp(1, 3650);
                let mut usage = self.usage_scope(
                    harness,
                    scope,
                    request.now.saturating_sub(days * DAY),
                    days,
                    request.now,
                )?;
                usage.days = days;
                Some(usage)
            }
            None => None,
        };
        let own = if let Some(first_tag) = self.first_tag(harness, &request.profile)? {
            let from = window_start.max(first_tag);
            let own_days = request
                .now
                .saturating_sub(from)
                .div_ceil(DAY)
                .clamp(1, days_actual);
            let own_start = request.now.saturating_sub(own_days * DAY);
            let mut usage = self.usage_scope(
                harness,
                Scope::Owner(&request.profile),
                own_start,
                own_days,
                request.now,
            )?;
            usage.days = own_days;
            let parents = self.parent_map(harness)?;
            let sessions = self.root_session_count(harness, &request.profile, from, &parents)?;
            Some(OwnUsage {
                usage,
                first_tag,
                sessions,
            })
        } else {
            None
        };
        let live = self.live_calls(harness, &request.profile, 20)?;
        Ok(BoardQuery {
            days_actual,
            counts,
            recent,
            history,
            own,
            live,
            task_stats,
            monthly_tokens,
            tokens_this_month,
        })
    }

    pub fn sessions_json(&self, harness: &str, profile: &str, limit: usize) -> Result<Value> {
        let limit = limit.clamp(1, harnesser_core::settings::MAX_LOG_SESSIONS) as i64;
        let mut query = self
            .conn
            .prepare(
                "SELECT summary, owner, max(updated_at) AS updated
                 FROM session_logs
                 WHERE harness = ?1 AND owner = ?2 AND has_messages = 1
                 GROUP BY session_id
                 ORDER BY updated DESC, session_id DESC
                 LIMIT ?3",
            )
            .map_err(|err| db("prepare sessions list", err))?;
        let rows = query
            .query_map(params![harness, profile, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|err| db("read sessions list", err))?;
        let mut sessions = Vec::new();
        for row in rows {
            let (summary, owner) = row.map_err(|err| db("read session summary", err))?;
            let mut value: Value = serde_json::from_str(&summary).map_err(|err| {
                Error::InvalidInput(format!("activity store: session summary: {err}"))
            })?;
            if let Value::Object(map) = &mut value {
                map.insert(
                    "profile".to_string(),
                    owner.map(Value::String).unwrap_or(Value::Null),
                );
            }
            sessions.push(value);
        }
        Ok(json!({ "sessions": sessions }))
    }

    pub fn session_log_json(&self, harness: &str, profile: &str, id: &str) -> Result<Value> {
        if id.is_empty() || id.len() > 256 {
            return Err(Error::InvalidInput("invalid session id".into()));
        }
        let row = self
            .conn
            .query_row(
                "SELECT summary, messages, owner FROM session_logs
                 WHERE harness = ?1 AND session_id = ?2
                 ORDER BY updated_at DESC LIMIT 1",
                params![harness, id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| db("read session log", err))?;
        let Some((summary, messages, owner)) = row else {
            return Err(Error::InvalidInput("unknown session".into()));
        };
        if owner.as_deref() != Some(profile) {
            return Err(Error::InvalidInput(
                "session is not part of this profile".into(),
            ));
        }
        let mut session: Value = serde_json::from_str(&summary).map_err(|err| {
            Error::InvalidInput(format!("activity store: session summary: {err}"))
        })?;
        if let Value::Object(map) = &mut session {
            map.insert(
                "profile".to_string(),
                owner.map(Value::String).unwrap_or(Value::Null),
            );
        }
        let messages: Value = serde_json::from_str(&messages).map_err(|err| {
            Error::InvalidInput(format!("activity store: session messages: {err}"))
        })?;
        Ok(json!({
            "session": session,
            "messages": messages,
        }))
    }

    /// Counts for one owner scope inside `[from, from + days * DAY]`, with
    /// per-day buckets oldest first.
    pub fn usage_scope(
        &self,
        harness: &str,
        scope: Scope<'_>,
        from: u64,
        days: u64,
        now: u64,
    ) -> Result<Usage> {
        let days = days.clamp(1, 3_650);
        let mut values = vec![rusqlite::types::Value::Text(harness.to_string())];
        let filter = match scope {
            Scope::Owner(owner) => {
                values.push(rusqlite::types::Value::Text(owner.to_string()));
                values.push(rusqlite::types::Value::Integer(to_i64(from)));
                values.push(rusqlite::types::Value::Integer(to_i64(now)));
                "owner = ?2 AND at >= ?3 AND at <= ?4"
            }
            Scope::NoOwner => {
                values.push(rusqlite::types::Value::Integer(to_i64(from)));
                values.push(rusqlite::types::Value::Integer(to_i64(now)));
                "owner IS NULL AND at >= ?2 AND at <= ?3"
            }
            Scope::All => {
                values.push(rusqlite::types::Value::Integer(to_i64(from)));
                values.push(rusqlite::types::Value::Integer(to_i64(now)));
                "at >= ?2 AND at <= ?3"
            }
        };
        let sql = format!(
            "SELECT at, session_id, kind, name, tool, skill_id, agent_id, status, duration_ms
             FROM calls WHERE harness IN (?1, ?1 || ':boxes') AND {filter}"
        );
        let mut query = self
            .conn
            .prepare(&sql)
            .map_err(|err| db("prepare usage", err))?;
        let mut rows = query
            .query(rusqlite::params_from_iter(values))
            .map_err(|err| db("read usage", err))?;
        let mut acc = Acc::default();
        while let Some(row) = rows.next().map_err(|err| db("read usage row", err))? {
            let at = to_u64(row.get(0).map_err(|err| db("usage at", err))?);
            let session: String = row.get(1).map_err(|err| db("usage session", err))?;
            let kind: String = row.get(2).map_err(|err| db("usage kind", err))?;
            let name: String = row.get(3).map_err(|err| db("usage name", err))?;
            let tool: Option<String> = row.get(4).map_err(|err| db("usage tool", err))?;
            let skill: Option<String> = row.get(5).map_err(|err| db("usage skill", err))?;
            let agent: Option<String> = row.get(6).map_err(|err| db("usage agent", err))?;
            let status: String = row.get(7).map_err(|err| db("usage status", err))?;
            let duration: Option<i64> = row.get(8).map_err(|err| db("usage duration", err))?;
            let failed = status == "error";
            let duration = duration.map(to_u64);
            acc.raw += u64::from(tool.is_some());
            if tool.is_some() {
                acc.sessions.insert(session.clone());
            }
            if let Some(tool) = tool {
                acc.tool(tool)
                    .add(at, &session, failed, duration, from, days);
            }
            match kind.as_str() {
                "code" => acc
                    .code_mode
                    .entry(name)
                    .or_default()
                    .add(at, &session, failed, None, from, days),
                "skill" => {
                    if let Some(id) = skill {
                        acc.skills
                            .entry(id)
                            .or_default()
                            .add(at, &session, failed, duration, from, days);
                    }
                }
                "subagent" => {
                    if let Some(id) = agent {
                        acc.agents
                            .entry(id)
                            .or_default()
                            .add(at, &session, failed, duration, from, days);
                    }
                }
                _ => {}
            }
        }
        Ok(acc.finish(days))
    }

    /// Counts for one profile.
    pub fn usage(
        &self,
        harness: &str,
        owner: &str,
        from: u64,
        days: u64,
        now: u64,
    ) -> Result<Usage> {
        self.usage_scope(harness, Scope::Owner(owner), from, days, now)
    }

    /// Latest calls for one owner scope, newest first.
    pub fn latest_calls_scope(
        &self,
        harness: &str,
        scope: Scope<'_>,
        since: u64,
        limit: usize,
    ) -> Result<Vec<ActivityCall>> {
        let limit = limit.clamp(1, 200) as i64;
        let mut values = vec![rusqlite::types::Value::Text(harness.to_string())];
        let filter = match scope {
            Scope::Owner(owner) => {
                values.push(rusqlite::types::Value::Text(owner.to_string()));
                values.push(rusqlite::types::Value::Integer(to_i64(since)));
                values.push(rusqlite::types::Value::Integer(limit));
                "c.owner = ?2 AND c.at >= ?3 AND c.hidden = 0"
            }
            Scope::NoOwner => {
                values.push(rusqlite::types::Value::Integer(to_i64(since)));
                values.push(rusqlite::types::Value::Integer(limit));
                "c.owner IS NULL AND c.at >= ?2 AND c.hidden = 0"
            }
            Scope::All => {
                values.push(rusqlite::types::Value::Integer(to_i64(since)));
                values.push(rusqlite::types::Value::Integer(limit));
                "c.at >= ?2 AND c.hidden = 0"
            }
        };
        let last = values.len();
        let sql = format!(
            "SELECT c.at, c.kind, c.name, c.status, c.duration_ms, COALESCE(s.title, ''), c.input, c.error, c.owner, c.session_id
             FROM calls c
             LEFT JOIN sessions s ON s.harness = c.harness AND s.source = c.source AND s.session_id = c.session_id
             WHERE c.harness IN (?1, ?1 || ':boxes') AND {filter}
             ORDER BY c.at DESC, c.source_rowid DESC, c.sub_index ASC
             LIMIT ?{last}"
        );
        let mut query = self
            .conn
            .prepare(&sql)
            .map_err(|err| db("prepare activity", err))?;
        let rows = query
            .query_map(rusqlite::params_from_iter(values), |row| {
                Ok(ActivityCall {
                    at: to_u64(row.get::<_, i64>(0)?),
                    kind: row.get(1)?,
                    name: row.get(2)?,
                    status: row.get(3)?,
                    ms: row.get::<_, Option<i64>>(4)?.map(to_u64),
                    session: row.get(5)?,
                    input: row.get(6)?,
                    error: row.get(7)?,
                    owner: row.get(8)?,
                    session_id: row.get(9)?,
                })
            })
            .map_err(|err| db("read activity", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read activity", err))
    }

    pub fn latest_calls(
        &self,
        harness: &str,
        owner: &str,
        since: u64,
        limit: usize,
    ) -> Result<Vec<ActivityCall>> {
        self.latest_calls_scope(harness, Scope::Owner(owner), since, limit)
    }

    /// Calls explicitly recorded as running, newest first.
    pub fn live_calls(&self, harness: &str, owner: &str, limit: usize) -> Result<Vec<LiveCall>> {
        let limit = limit.clamp(1, 100) as i64;
        let mut query = self
            .conn
            .prepare(
                "SELECT c.at, c.session_id, COALESCE(s.title, ''), s.parent_id,
                    COALESCE(c.tool, c.name), c.input
                 FROM calls c
                 LEFT JOIN sessions s ON s.harness = c.harness AND s.source = c.source AND s.session_id = c.session_id
                 WHERE c.harness IN (?1, ?1 || ':boxes') AND c.owner = ?2 AND c.status = 'running' AND c.tool IS NOT NULL
                 ORDER BY c.at DESC, c.source_rowid DESC
                 LIMIT ?3",
            )
            .map_err(|err| db("prepare live", err))?;
        let rows = query
            .query_map(params![harness, owner, limit], |row| {
                Ok(LiveCall {
                    at: to_u64(row.get::<_, i64>(0)?),
                    session_id: row.get(1)?,
                    session: row.get(2)?,
                    parent_session: row.get(3)?,
                    name: row.get(4)?,
                    input: row.get(5)?,
                })
            })
            .map_err(|err| db("read live", err))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| db("read live", err))
    }
}

#[derive(Default)]
struct Tally {
    calls: u64,
    failed: u64,
    last: u64,
    days: Vec<u32>,
    sessions: HashSet<String>,
    times: Vec<u64>,
}

impl Tally {
    fn add(&mut self, at: u64, session: &str, failed: bool, ms: Option<u64>, from: u64, days: u64) {
        self.calls += 1;
        self.failed += u64::from(failed);
        self.last = self.last.max(at);
        if self.days.len() < days as usize {
            self.days.resize(days as usize, 0);
        }
        let day = (at.saturating_sub(from) / DAY) as usize;
        if let Some(slot) = self.days.get_mut(day.min(days as usize - 1)) {
            *slot += 1;
        }
        self.sessions.insert(session.to_string());
        if let Some(ms) = ms {
            self.times.push(ms);
        }
    }

    fn finish(mut self) -> Count {
        self.times.sort_unstable();
        let typical_ms = self.times.get(self.times.len() / 2).copied().unwrap_or(0);
        Count {
            calls: self.calls,
            failed: self.failed,
            sessions: self.sessions.len() as u64,
            last: self.last,
            days: self.days,
            typical_ms,
        }
    }
}

#[derive(Default)]
struct Acc {
    raw: u64,
    sessions: HashSet<String>,
    tools: BTreeMap<String, Tally>,
    code_mode: BTreeMap<String, Tally>,
    skills: BTreeMap<String, Tally>,
    agents: BTreeMap<String, Tally>,
}

impl Acc {
    fn tool(&mut self, name: String) -> &mut Tally {
        self.tools.entry(name).or_default()
    }

    fn finish(self, days: u64) -> Usage {
        fn finish_map(map: BTreeMap<String, Tally>) -> BTreeMap<String, Count> {
            map.into_iter()
                .map(|(name, tally)| (name, tally.finish()))
                .collect()
        }
        Usage {
            days,
            calls: self.raw,
            sessions: self.sessions.len() as u64,
            tools: finish_map(self.tools),
            code_mode: finish_map(self.code_mode),
            skills: finish_map(self.skills),
            agents: finish_map(self.agents),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARNESS: &str = "opencode";

    fn call(
        rowid: i64,
        sub: i64,
        session: &str,
        at: u64,
        kind: &str,
        name: &str,
        tool: Option<&str>,
    ) -> CallRow {
        CallRow {
            source_rowid: rowid,
            sub_index: sub,
            session_id: session.into(),
            at,
            kind: kind.into(),
            name: name.into(),
            tool: tool.map(str::to_string),
            skill_id: if kind == "skill" {
                Some(name.into())
            } else {
                None
            },
            agent_id: if kind == "subagent" {
                Some(name.into())
            } else {
                None
            },
            status: "completed".into(),
            duration_ms: Some(40),
            input: "redacted input".into(),
            owner: Some("lean".into()),
            hidden: false,
            error: String::new(),
        }
    }

    #[test]
    fn schema_is_idempotent_v1_and_other_versions_are_refused() {
        let dir = std::env::temp_dir().join(format!("harn-store-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = path(&dir);
        let first = Store::open(&file).unwrap();
        assert_eq!(first.state(HARNESS).unwrap().cursor, 0);
        drop(first);
        let second = Store::open(&file).unwrap();
        assert_eq!(second.state(HARNESS).unwrap().cursor, 0);
        drop(second);
        let conn = Connection::open(&file).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        conn.execute_batch("PRAGMA user_version = 2;").unwrap();
        drop(conn);
        let err = Store::open(&file).err().unwrap();
        assert!(matches!(err, Error::InvalidInput(_)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_v1_layout_is_refused_without_migration() {
        let dir = std::env::temp_dir().join(format!("harn-store-old-v1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = path(&dir);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(
            "CREATE TABLE harnesses (name TEXT PRIMARY KEY);
             CREATE TABLE sessions (harness TEXT, session_id TEXT);
             CREATE TABLE calls (harness TEXT, source_rowid INTEGER);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);
        let err = Store::open(&file).err().unwrap();
        assert!(matches!(err, Error::InvalidInput(_)));
        assert!(err.to_string().contains("delete the store file"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_permissions_are_private() {
        let dir = std::env::temp_dir().join(format!("harn-store-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = path(&dir);
        let _store = Store::open(&file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(file.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_aggregates_tools_code_mode_skills_agents_and_days() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        let from = now - 3 * DAY;
        let mut rows = vec![
            call(1, 0, "s1", from + 10, "tool", "shell", Some("shell")),
            call(1, 1, "s1", from + 10, "code", "fetch", None),
            call(1, 2, "s1", from + 10, "code", "fetch", None),
            call(2, 0, "s1", from + DAY + 5, "tool", "shell", Some("shell")),
            call(
                3,
                0,
                "s2",
                from + 2 * DAY + 5,
                "skill",
                "docs",
                Some("skill"),
            ),
            call(
                4,
                0,
                "s2",
                from + 2 * DAY + 6,
                "subagent",
                "coder",
                Some("subagent"),
            ),
        ];
        rows[3].status = "error".into();
        rows[3].duration_ms = Some(100);
        rows[1].status = "error".into();
        store.replace_calls(HARNESS, &rows, Some(4), now).unwrap();
        let usage = store.usage(HARNESS, "lean", from, 3, now).unwrap();
        assert_eq!((usage.calls, usage.sessions, usage.days), (4, 2, 3));
        let shell = &usage.tools["shell"];
        assert_eq!((shell.calls, shell.failed, shell.sessions), (2, 1, 1));
        assert_eq!(shell.days, vec![1, 1, 0]);
        assert_eq!(shell.typical_ms, 100);
        assert_eq!(usage.tools["skill"].calls, 1);
        assert_eq!(usage.tools["subagent"].calls, 1);
        assert_eq!(usage.code_mode["fetch"].calls, 2);
        assert_eq!(usage.code_mode["fetch"].failed, 1);
        assert_eq!(usage.skills["docs"].calls, 1);
        assert_eq!(usage.agents["coder"].calls, 1);
        assert_eq!(usage.code_mode["fetch"].typical_ms, 0);
    }

    #[test]
    fn task_stats_average_root_sessions_by_scope_and_ignore_children() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        store
            .replace_sessions(
                HARNESS,
                &[
                    SessionRow {
                        session_id: "r1".into(),
                        title: "Leaned task".into(),
                        parent_id: None,
                        duration_ms: 10_000,
                        tokens: 1_000,
                        prompt_count: 2,
                        prompt_time_ms: 10_000,
                        prompt_tokens: 1_000,
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "r2".into(),
                        title: "Slim task".into(),
                        parent_id: None,
                        duration_ms: 30_000,
                        tokens: 3_000,
                        prompt_count: 1,
                        prompt_time_ms: 30_000,
                        prompt_tokens: 3_000,
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "c1".into(),
                        title: "Child".into(),
                        parent_id: Some("r1".into()),
                        duration_ms: 999_999,
                        tokens: 999_999,
                        prompt_count: 1,
                        prompt_time_ms: 999_999,
                        prompt_tokens: 999_999,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        let mut rows = vec![
            call(1, 0, "r1", now - 20, "tool", "shell", Some("shell")),
            call(2, 0, "r2", now - 20, "tool", "shell", Some("shell")),
            call(3, 0, "c1", now - 20, "tool", "read", Some("read")),
        ];
        rows[1].owner = Some("slim".into());
        store.replace_calls(HARNESS, &rows, Some(3), now).unwrap();
        let query = |scope: &str, profile: &str| {
            store
                .board_query(&BoardQueryRequest {
                    harness: HARNESS.into(),
                    profile: profile.into(),
                    scope: scope.into(),
                    days: 30,
                    now,
                    history_days: None,
                })
                .unwrap()
                .task_stats
        };
        assert_eq!(
            query("profile", "lean"),
            TaskStats {
                tasks: 2,
                avg_ms_per_task: Some(5_000),
                avg_tokens_per_task: Some(500),
            }
        );
        assert_eq!(
            query("all", "lean"),
            TaskStats {
                tasks: 3,
                avg_ms_per_task: Some(13_333),
                avg_tokens_per_task: Some(1_333),
            }
        );
        assert_eq!(
            query("other", "lean"),
            TaskStats {
                tasks: 0,
                avg_ms_per_task: None,
                avg_tokens_per_task: None,
            }
        );
    }

    #[test]
    fn old_v1_sessions_table_gains_metric_columns_on_open() {
        let dir = std::env::temp_dir().join(format!("harn-store-migrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = path(&dir);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let old_schema = SCHEMA.replace(
            "    duration_ms INTEGER NOT NULL DEFAULT 0,\n    tokens INTEGER NOT NULL DEFAULT 0,\n    prompt_count INTEGER NOT NULL DEFAULT 0,\n    prompt_time_ms INTEGER NOT NULL DEFAULT 0,\n    prompt_tokens INTEGER NOT NULL DEFAULT 0,\n    month_tokens TEXT NOT NULL DEFAULT '{}',\n",
            "",
        );
        assert_ne!(old_schema, SCHEMA);
        let conn = Connection::open(&file).unwrap();
        conn.execute_batch(&old_schema).unwrap();
        drop(conn);
        let mut store = Store::open(&file).unwrap();
        store
            .replace_sessions(
                HARNESS,
                &[SessionRow {
                    session_id: "s1".into(),
                    title: "Migrated".into(),
                    parent_id: None,
                    duration_ms: 1234,
                    tokens: 5678,
                    prompt_count: 2,
                    prompt_time_ms: 1111,
                    prompt_tokens: 2222,
                    month_tokens: BTreeMap::from([("2026-12".to_string(), 2222)]),
                }],
            )
            .unwrap();
        let saved: (i64, i64, i64, i64, i64, String) = store
            .conn
            .query_row(
                "SELECT duration_ms, tokens, prompt_count, prompt_time_ms, prompt_tokens,
                    month_tokens
                 FROM sessions WHERE session_id = 's1'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            saved,
            (1234, 5678, 2, 1111, 2222, r#"{"2026-12":2222}"#.to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn monthly_tokens_aggregate_root_sessions_and_fill_missing_months() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000; // 2027-01-15 UTC
        store
            .replace_sessions(
                HARNESS,
                &[
                    SessionRow {
                        session_id: "r1".into(),
                        title: "Root".into(),
                        parent_id: None,
                        month_tokens: BTreeMap::from([
                            ("2026-11".to_string(), 100),
                            ("2026-12".to_string(), 200),
                            ("2027-01".to_string(), 300),
                        ]),
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "c1".into(),
                        title: "Child".into(),
                        parent_id: Some("r1".into()),
                        month_tokens: BTreeMap::from([("2027-01".to_string(), 9999)]),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        let mut rows = vec![
            call(1, 0, "r1", now - 20, "tool", "shell", Some("shell")),
            call(2, 0, "c1", now - 20, "tool", "read", Some("read")),
        ];
        rows[0].owner = Some("lean".into());
        rows[1].owner = Some("lean".into());
        store.replace_calls(HARNESS, &rows, Some(2), now).unwrap();
        let months = store
            .monthly_tokens(HARNESS, Scope::Owner("lean"), now)
            .unwrap();
        assert_eq!(months.len(), 12);
        assert_eq!(months[0].month, "2026-02");
        assert_eq!(months[9].month, "2026-11");
        assert_eq!(months[9].tokens, 100);
        assert_eq!(
            months[11],
            MonthTokens {
                month: "2027-01".into(),
                tokens: 300
            }
        );
        assert_eq!(
            store.monthly_tokens(HARNESS, Scope::NoOwner, now).unwrap()[11].tokens,
            0
        );
        let query = store
            .board_query(&BoardQueryRequest {
                harness: HARNESS.into(),
                profile: "lean".into(),
                scope: "profile".into(),
                days: 30,
                now,
                history_days: None,
            })
            .unwrap();
        assert_eq!(query.tokens_this_month, 300);
        assert_eq!(
            query.monthly_tokens[11],
            MonthTokens {
                month: "2027-01".into(),
                tokens: 300,
            }
        );
    }

    #[test]
    fn log_limits_trim_messages_and_keep_latest_sessions_per_owner() {
        let mut store = Store::in_memory().unwrap();
        let log = |session: &str, updated_at: u64, owner: Option<&str>, count: usize| LogRow {
            session_id: session.into(),
            updated_at,
            hash: 1,
            has_messages: true,
            owner: owner.map(str::to_string),
            parent_id: None,
            summary: json!({"id": session}).to_string(),
            messages: Value::Array(
                (0..count)
                    .map(|index| json!({"role": "user", "text": format!("m{index}")}))
                    .collect(),
            )
            .to_string(),
        };
        store
            .upsert_logs(
                HARNESS,
                LOCAL_SOURCE,
                &[
                    log("old", 10, Some("lean"), 5),
                    log("mid", 20, Some("lean"), 3),
                    log("new", 30, Some("lean"), 4),
                    log("other-old", 10, Some("slim"), 1),
                    log("other-new", 20, Some("slim"), 1),
                    log("loose", 10, None, 1),
                ],
            )
            .unwrap();
        // One session removed for `lean`, two kept logs trimmed to two messages.
        assert_eq!(store.prune_logs_limits(HARNESS, 2, 2).unwrap(), 3);
        let sessions = store.log_hashes_source(HARNESS, LOCAL_SOURCE).unwrap();
        assert_eq!(
            sessions.keys().cloned().collect::<Vec<_>>(),
            ["loose", "mid", "new", "other-new", "other-old"]
        );
        let messages = |session: &str| -> Vec<String> {
            let raw: String = store
                .conn
                .query_row(
                    "SELECT messages FROM session_logs WHERE session_id = ?1",
                    [session],
                    |row| row.get(0),
                )
                .unwrap();
            serde_json::from_str::<Vec<Value>>(&raw)
                .unwrap()
                .iter()
                .map(|item| item["text"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(messages("mid"), ["m1", "m2"]);
        assert_eq!(messages("new"), ["m2", "m3"]);
    }

    #[test]
    fn replacing_a_source_row_updates_its_calls_once() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        let mut rows = vec![call(7, 0, "s1", now - 10, "tool", "shell", Some("shell"))];
        rows[0].status = "running".into();
        store.replace_calls(HARNESS, &rows, Some(7), now).unwrap();
        assert_eq!(store.running_rows(HARNESS).unwrap(), vec![7]);
        rows[0].status = "error".into();
        rows.push(call(7, 1, "s1", now - 10, "code", "fetch", None));
        store.replace_calls(HARNESS, &rows, None, now).unwrap();
        assert!(store.running_rows(HARNESS).unwrap().is_empty());
        let usage = store.usage(HARNESS, "lean", now - DAY, 1, now).unwrap();
        assert_eq!(usage.calls, 1);
        assert_eq!(usage.tools["shell"].failed, 1);
        assert_eq!(usage.code_mode["fetch"].calls, 1);
        assert_eq!(store.state(HARNESS).unwrap().cursor, 7);
    }

    #[test]
    fn activity_and_live_join_sessions_and_filter_owner() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        store
            .upsert_sessions(
                HARNESS,
                &[
                    SessionRow {
                        session_id: "parent".into(),
                        title: "Parent task".into(),
                        parent_id: None,
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "child".into(),
                        title: "Child task".into(),
                        parent_id: Some("parent".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        let mut rows = vec![
            call(1, 0, "child", now - 20, "tool", "shell", Some("shell")),
            call(2, 0, "parent", now - 10, "tool", "read", Some("read")),
        ];
        rows[0].status = "running".into();
        rows[0].duration_ms = None;
        rows[0].input = "cargo test".into();
        store.replace_calls(HARNESS, &rows, Some(2), now).unwrap();
        let activity = store.latest_calls(HARNESS, "lean", now - DAY, 10).unwrap();
        assert_eq!(activity.len(), 2);
        assert_eq!(activity[0].session, "Parent task");
        assert_eq!(activity[1].session, "Child task");
        let live = store.live_calls(HARNESS, "lean", 10).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "child");
        assert_eq!(live[0].parent_session.as_deref(), Some("parent"));
        assert!(store.live_calls(HARNESS, "other", 10).unwrap().is_empty());
        assert_eq!(
            store
                .parent_map(HARNESS)
                .unwrap()
                .get("child")
                .map(String::as_str),
            Some("parent")
        );
    }

    #[test]
    fn owners_can_be_recomputed_and_old_calls_pruned() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        let rows = vec![
            call(1, 0, "s1", now - 100 * DAY, "tool", "shell", Some("shell")),
            call(2, 0, "s1", now - 10, "tool", "shell", Some("shell")),
        ];
        store.replace_calls(HARNESS, &rows, Some(2), now).unwrap();
        assert_eq!(store.oldest_at(HARNESS).unwrap(), Some(now - 100 * DAY));
        let owners = store.call_owners(HARNESS).unwrap();
        assert_eq!(owners.len(), 2);
        store
            .update_owners(
                HARNESS,
                &[OwnerChange {
                    source_rowid: 2,
                    sub_index: 0,
                    owner: Some("renamed".into()),
                }],
                99,
            )
            .unwrap();
        assert_eq!(store.state(HARNESS).unwrap().tags_hash, 99);
        assert_eq!(
            store
                .usage(HARNESS, "renamed", now - DAY, 1, now)
                .unwrap()
                .calls,
            1
        );
        assert_eq!(
            store
                .usage(HARNESS, "lean", now - DAY, 1, now)
                .unwrap()
                .calls,
            0
        );
        assert_eq!(store.prune_before(HARNESS, now - 30 * DAY).unwrap(), 1);
        assert_eq!(store.prune_before(HARNESS, now - 30 * DAY).unwrap(), 0);
    }

    #[test]
    fn sessions_prune_drops_unreferenced_rows_and_keeps_ancestors() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        store
            .replace_sessions(
                HARNESS,
                &[
                    SessionRow {
                        session_id: "root".into(),
                        title: "Root".into(),
                        parent_id: None,
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "child".into(),
                        title: "Child".into(),
                        parent_id: Some("root".into()),
                        ..Default::default()
                    },
                    SessionRow {
                        session_id: "unused".into(),
                        title: "Unused".into(),
                        parent_id: None,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        assert_eq!(store.session_ids(HARNESS).unwrap().len(), 3);
        let mut row = call(1, 0, "child", now - 10, "tool", "shell", Some("shell"));
        row.status = "running".into();
        store.replace_calls(HARNESS, &[row], Some(1), now).unwrap();
        assert_eq!(store.prune_sessions(HARNESS).unwrap(), 1);
        assert_eq!(store.session_ids(HARNESS).unwrap(), vec!["child", "root"]);
        // A deleted source call can be removed directly.
        assert_eq!(store.delete_source_rows(HARNESS, &[1]).unwrap(), 1);
        assert!(store
            .session_ids(HARNESS)
            .unwrap()
            .contains(&"root".to_string()));
        store.prune_sessions(HARNESS).unwrap();
        assert!(store.session_ids(HARNESS).unwrap().is_empty());
    }

    #[test]
    fn resolving_tracks_last_reconcile_and_reset_clears_cache() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        store.set_last_reconcile(HARNESS, now).unwrap();
        store.set_sessions_hash(HARNESS, 9).unwrap();
        store
            .conn
            .execute(
                "UPDATE harnesses SET tags_hash = 8 WHERE harness = ?1 AND source = ?2",
                [HARNESS, LOCAL_SOURCE],
            )
            .unwrap();
        let rows = vec![call(1, 0, "s1", now - 10, "tool", "shell", Some("shell"))];
        store.replace_calls(HARNESS, &rows, Some(1), now).unwrap();
        assert_eq!(store.state(HARNESS).unwrap().last_reconcile_at, now);
        assert_eq!(store.state(HARNESS).unwrap().sessions_hash, 9);
        store.reset_harness(HARNESS).unwrap();
        let state = store.state(HARNESS).unwrap();
        assert_eq!(
            (
                state.cursor,
                state.sessions_hash,
                state.tags_hash,
                state.last_reconcile_at
            ),
            (0, 0, 0, 0)
        );
        assert!(store
            .latest_calls(HARNESS, "lean", 0, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sources_aggregate_without_rowid_collisions_and_tags_update_calls_and_logs() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        for (source, session, profile) in [("server", "s1", "server"), ("laptop", "s2", "lean")] {
            store
                .replace_sessions_source(
                    HARNESS,
                    source,
                    &[SessionRow {
                        session_id: session.into(),
                        title: format!("{source} session"),
                        parent_id: None,
                        ..Default::default()
                    }],
                )
                .unwrap();
            let mut row = call(1, 0, session, now - 10, "tool", "shell", Some("shell"));
            row.owner = None;
            store
                .replace_calls_source(HARNESS, source, &[row], Some(1), now)
                .unwrap();
            store
                .upsert_logs(
                    HARNESS,
                    source,
                    &[LogRow {
                        session_id: session.into(),
                        updated_at: now - 10,
                        hash: 1,
                        has_messages: true,
                        owner: None,
                        parent_id: None,
                        summary: json!({"id": session, "title": format!("{source} session")})
                            .to_string(),
                        messages: json!([]).to_string(),
                    }],
                )
                .unwrap();
            store
                .replace_tags(
                    HARNESS,
                    source,
                    &[TagRow {
                        session_id: session.into(),
                        at: now - 60,
                        profile: profile.into(),
                    }],
                    42,
                )
                .unwrap();
        }
        let all = store
            .usage_scope(HARNESS, Scope::All, now - DAY, 1, now)
            .unwrap();
        assert_eq!(all.calls, 2);
        assert_eq!(all.sessions, 2);
        assert_eq!(
            store
                .latest_calls_scope(HARNESS, Scope::Owner("server"), 0, 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.sessions_json(HARNESS, "server", 10).unwrap()["sessions"][0]["profile"],
            json!("server")
        );
        assert_eq!(
            store.session_log_json(HARNESS, "lean", "s2").unwrap()["session"]["profile"],
            json!("lean")
        );
        // Changing a tag updates both calls and stored log ownership.
        store
            .replace_tags(
                HARNESS,
                "server",
                &[TagRow {
                    session_id: "s1".into(),
                    at: now - 60,
                    profile: "minerva".into(),
                }],
                43,
            )
            .unwrap();
        assert!(store
            .latest_calls_scope(HARNESS, Scope::Owner("server"), 0, 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .latest_calls_scope(HARNESS, Scope::Owner("minerva"), 0, 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.sessions_json(HARNESS, "minerva", 10).unwrap()["sessions"][0]["id"],
            json!("s1")
        );
        assert!(matches!(
            store.session_log_json(HARNESS, "server", "s1"),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn apply_sync_accepts_multi_source_payloads_and_prunes_logs() {
        let mut store = Store::in_memory().unwrap();
        let now = 1_800_000_000;
        let cutoff = now - DAY;
        let request = SyncRequest {
            version: STORE_SYNC_VERSION,
            source: "laptop".into(),
            now,
            cutoff: Some(cutoff),
            harnesses: vec![HarnessDelta {
                harness: HARNESS.into(),
                reset: false,
                sessions: Some(SessionBatch {
                    rows: vec![SessionRow {
                        session_id: "s1".into(),
                        title: "Laptop work".into(),
                        parent_id: None,
                        ..Default::default()
                    }],
                    hash: 10,
                }),
                tags: Some(TagBatch {
                    rows: vec![TagRow {
                        session_id: "s1".into(),
                        at: now - 100,
                        profile: "lean".into(),
                    }],
                    hash: 11,
                }),
                calls: Some(CallBatch {
                    rows: vec![call(1, 0, "s1", now - 10, "tool", "shell", Some("shell"))],
                    cursor: Some(1),
                }),
                deleted_rowids: vec![],
                last_reconcile_at: Some(now),
            }],
            logs: Some(LogDelta {
                harness: HARNESS.into(),
                rows: vec![LogRow {
                    session_id: "s1".into(),
                    updated_at: now - 10,
                    hash: 7,
                    has_messages: true,
                    owner: Some("lean".into()),
                    parent_id: None,
                    summary: json!({"id": "s1", "title": "Laptop work"}).to_string(),
                    messages: json!([{"role":"user","text":"hello"}]).to_string(),
                }],
                deleted_sessions: vec!["gone".into()],
            }),
        };
        store.apply_sync(&request).unwrap();
        assert_eq!(
            store.state_from_source(HARNESS, "laptop").unwrap().cursor,
            1
        );
        assert_eq!(
            store
                .board_query(&BoardQueryRequest {
                    harness: HARNESS.into(),
                    profile: "lean".into(),
                    scope: "profile".into(),
                    days: 7,
                    now,
                    history_days: Some(30),
                })
                .unwrap()
                .counts
                .calls,
            1
        );
        assert_eq!(
            store
                .source_state_response(&SourceStateRequest {
                    source: "laptop".into(),
                    harnesses: vec![HARNESS.into()],
                    include_cached: true,
                })
                .unwrap()
                .logs
                .get("s1"),
            Some(&7)
        );
        let mut local = request.clone();
        local.source = LOCAL_SOURCE.into();
        assert!(store.apply_sync(&local).is_err());
        // Retention pruning removes old logs as well as old calls.
        let old_request = SyncRequest {
            version: STORE_SYNC_VERSION,
            source: "laptop".into(),
            now: now + 3 * DAY,
            cutoff: Some(now + DAY),
            harnesses: vec![],
            logs: Some(LogDelta {
                harness: HARNESS.into(),
                rows: vec![LogRow {
                    session_id: "s1".into(),
                    updated_at: now - 10,
                    hash: 8,
                    has_messages: true,
                    owner: Some("lean".into()),
                    parent_id: None,
                    summary: json!({"id": "s1", "title": "Expired"}).to_string(),
                    messages: json!([]).to_string(),
                }],
                deleted_sessions: vec![],
            }),
        };
        store.apply_sync(&old_request).unwrap();
        assert!(store.session_log_json(HARNESS, "lean", "s1").is_err());
        store.prune_all_before(HARNESS, now + DAY).unwrap();
        assert_eq!(
            store
                .usage_scope(HARNESS, Scope::All, 0, 3_650, now + 3 * DAY)
                .unwrap()
                .calls,
            0
        );
        assert_eq!(
            store.session_ids_source(HARNESS, "laptop").unwrap(),
            vec!["s1"]
        );
    }
}
