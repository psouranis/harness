//! Full session logs from OpenCode's local database: user prompts, assistant
//! text, reasoning and tool calls with their inputs and outputs. Text is
//! redacted best-effort before it reaches the board.

use crate::tags;
use crate::usage::{self, owner_of, parent_map};
use harnesser_core::settings::LogLimits;
use harnesser_core::{redact, Core, Error, Result};
use harnesser_store::LogRow;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_REASONING: usize = 6_000;
const MAX_TEXT: usize = 6_000;
const MAX_INPUT: usize = 4_000;
const MAX_OUTPUT: usize = 6_000;
const MAX_ERROR: usize = 2_000;

fn failed(err: rusqlite::Error) -> Error {
    Error::InvalidInput(format!("cannot read OpenCode's sessions: {err}"))
}

fn open(core: &Core) -> Result<Connection> {
    let database = usage::database(&core.roots().home);
    usage::open(&database)
}

fn clip(raw: &str, limit: usize) -> (String, bool) {
    if raw.chars().count() <= limit {
        (raw.to_string(), false)
    } else {
        let mut out: String = raw.chars().take(limit).collect();
        out.push('…');
        (out, true)
    }
}

/// Redact each line while keeping its leading indentation and line breaks.
fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim_start_matches([' ', '\t']);
        let lead = &line[..line.len() - trimmed.len()];
        out.push_str(lead);
        if !trimmed.is_empty() {
            out.push_str(&redact::line(trimmed));
        }
    }
    out
}

fn model_value(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

struct RawSession {
    id: String,
    title: String,
    parent_id: Option<String>,
    agent: String,
    model: String,
    cost: f64,
    input: i64,
    output: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    created: i64,
    updated: i64,
}

fn session_json(session: &RawSession, owner: Option<String>) -> Value {
    json!({
        "id": session.id,
        "title": redact::line(&session.title),
        "parent_id": session.parent_id,
        "agent": session.agent,
        "model": model_value(&session.model),
        "time_created": session.created / 1000,
        "time_updated": session.updated / 1000,
        "cost": session.cost,
        "tokens": {
            "input": session.input,
            "output": session.output,
            "reasoning": session.reasoning,
            "cache_read": session.cache_read,
            "cache_write": session.cache_write,
        },
        "profile": owner,
    })
}

const SESSION_COLUMNS: &str = "s.id, COALESCE(s.title, ''), s.parent_id, COALESCE(s.agent, ''), COALESCE(s.model, ''), \
    COALESCE(s.cost, 0), COALESCE(s.tokens_input, 0), COALESCE(s.tokens_output, 0), \
    COALESCE(s.tokens_reasoning, 0), COALESCE(s.tokens_cache_read, 0), COALESCE(s.tokens_cache_write, 0), \
    s.time_created, s.time_updated";

fn read_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSession> {
    Ok(RawSession {
        id: row.get(0)?,
        title: row.get(1)?,
        parent_id: row.get(2)?,
        agent: row.get(3)?,
        model: row.get(4)?,
        cost: row.get(5)?,
        input: row.get(6)?,
        output: row.get(7)?,
        reasoning: row.get(8)?,
        cache_read: row.get(9)?,
        cache_write: row.get(10)?,
        created: row.get(11)?,
        updated: row.get(12)?,
    })
}

/// Recent sessions with messages that belong to `profile`, newest first.
pub fn sessions(core: &Core, profile: &str, limit: usize) -> Result<Value> {
    let open = open(core)?;
    let tags = tags::load(&core.roots().state_dir);
    let parents = parent_map(&open);
    let limit = limit.clamp(1, 200);
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM session_v2 s \
         WHERE EXISTS (SELECT 1 FROM session_message m WHERE m.session_id = s.id) \
         ORDER BY s.time_updated DESC"
    );
    let mut query = open.prepare(&sql).map_err(failed)?;
    let rows = query.query_map([], read_session).map_err(failed)?;
    let mut list = Vec::new();
    for row in rows {
        let session = row.map_err(failed)?;
        let at = (session.updated / 1000).max(0) as u64;
        let owner = owner_of(&session.id, at, &tags, &parents);
        if owner.as_deref() != Some(profile) {
            continue;
        }
        list.push(session_json(&session, owner));
        if list.len() >= limit {
            break;
        }
    }
    Ok(json!({ "sessions": list }))
}

fn output_text(state: &Value) -> String {
    if let Some(Value::Array(items)) = state.get("content") {
        return items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Object(map) => map.get("text").and_then(Value::as_str).map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(Value::String(text)) = state.get("content") {
        return text.clone();
    }
    if let Some(Value::String(text)) = state.get("output") {
        return text.clone();
    }
    String::new()
}

fn error_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            let message = map.get("message").and_then(Value::as_str);
            let name = map.get("name").and_then(Value::as_str);
            match (name, message) {
                (Some(name), Some(message)) => format!("{name}: {message}"),
                (None, Some(message)) => message.to_string(),
                (Some(name), None) => name.to_string(),
                (None, None) => value.to_string(),
            }
        }
        other => other.to_string(),
    }
}

fn redact_input(value: &Value) -> String {
    let mut copy = value.clone();
    redact::json(&mut copy);
    let raw = match &copy {
        Value::Object(map) if map.len() == 1 => match map.get("command") {
            Some(Value::String(command)) => command.clone(),
            _ => serde_json::to_string_pretty(&copy).unwrap_or_default(),
        },
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    redact_text(&raw)
}

fn tool_json(data: &Value, part_time_ms: i64) -> Value {
    let name = data.get("name").and_then(Value::as_str).unwrap_or("tool");
    let state = data.get("state");
    let input_value = state
        .and_then(|state| state.get("input"))
        .cloned()
        .unwrap_or(Value::Null);
    let input_raw = redact_input(&input_value);
    let (input, input_truncated) = clip(&input_raw, MAX_INPUT);
    let output_raw = state.map(output_text).unwrap_or_default();
    let output_clean = redact_text(&output_raw);
    let (output, output_truncated) = clip(&output_clean, MAX_OUTPUT);
    let error_raw = state
        .and_then(|state| state.get("error"))
        .map(error_text)
        .unwrap_or_default();
    let error_clean = redact_text(&error_raw);
    let (error, error_truncated) = clip(&error_clean, MAX_ERROR);
    let status = state
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ran = data.pointer("/time/ran").and_then(Value::as_f64);
    let completed = data.pointer("/time/completed").and_then(Value::as_f64);
    let duration_ms = match (ran, completed) {
        (Some(start), Some(end)) if end > start => Some((end - start).round() as u64),
        _ => None,
    };
    let at = ran
        .map(|ms| (ms / 1000.0) as i64)
        .unwrap_or(part_time_ms / 1000);
    let call_id = data
        .get("call_id")
        .and_then(Value::as_str)
        .or_else(|| data.get("id").and_then(Value::as_str));
    json!({
        "kind": "tool",
        "name": name,
        "call_id": call_id,
        "status": status,
        "at": at,
        "duration_ms": duration_ms,
        "input": input,
        "input_truncated": input_truncated,
        "output": output,
        "output_truncated": output_truncated,
        "error": error,
        "error_truncated": error_truncated,
    })
}

#[derive(Clone, Debug)]
pub struct ExtractedLog {
    pub session_id: String,
    pub updated_at: u64,
    pub hash: u64,
    pub has_messages: bool,
    pub owner: Option<String>,
    pub parent_id: Option<String>,
    pub summary: Value,
    pub messages: Value,
}

impl ExtractedLog {
    pub fn into_row(self) -> Result<LogRow> {
        Ok(LogRow {
            session_id: self.session_id,
            updated_at: self.updated_at,
            hash: self.hash,
            has_messages: self.has_messages,
            owner: self.owner,
            parent_id: self.parent_id,
            summary: serde_json::to_string(&self.summary)?,
            messages: serde_json::to_string(&self.messages)?,
        })
    }
}

fn schema_columns(open: &Connection, table: &str) -> HashSet<String> {
    let Ok(mut query) = open.prepare(&format!("PRAGMA table_info({table})")) else {
        return HashSet::new();
    };
    let Ok(rows) = query.query_map([], |row| row.get::<_, String>(1)) else {
        return HashSet::new();
    };
    rows.flatten().collect()
}

pub fn logs_available(open: &Connection) -> bool {
    logs_schema_ready(open)
}

fn logs_schema_ready(open: &Connection) -> bool {
    let has = |table: &str, required: &[&str]| {
        let cols = schema_columns(open, table);
        required.iter().all(|name| cols.contains(*name))
    };
    has(
        "session_v2",
        &[
            "id",
            "title",
            "parent_id",
            "agent",
            "model",
            "cost",
            "tokens_input",
            "tokens_output",
            "tokens_reasoning",
            "tokens_cache_read",
            "tokens_cache_write",
            "time_created",
            "time_updated",
        ],
    ) && has(
        "session_message",
        &[
            "id",
            "session_id",
            "type",
            "seq",
            "time_created",
            "time_updated",
            "data",
        ],
    ) && has(
        "session_part",
        &[
            "message_id",
            "ordinal",
            "session_id",
            "type",
            "time_created",
            "time_updated",
            "data",
        ],
    )
}

fn feed_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn feed_u64(hash: &mut u64, value: u64) {
    feed_bytes(hash, &value.to_le_bytes());
}

#[derive(Clone, Copy, Debug)]
pub struct LogVersion {
    pub hash: u64,
    /// Session last-updated time in unix seconds.
    pub updated_at: u64,
}

/// Mix the effective message limit into a source log hash so changing the
/// limit re-extracts the session instead of keeping a stale truncated copy.
pub fn hash_for_limits(hash: u64, max_messages: usize) -> u64 {
    let mut value = hash ^ 0x9e37_79b9_7f4a_7c15;
    for byte in (max_messages as u64).to_le_bytes() {
        value ^= u64::from(byte);
        value = value.wrapping_mul(0x0000_0100_0000_01b3);
    }
    value
}

/// A cheap version per session: summary fields plus message/part watermarks.
/// Any edit that changes displayable log data bumps one of these values.
/// Sessions last updated before `cutoff` (unix seconds) are omitted so
/// retention pruning cannot resurrect them on the next sync.
pub fn log_versions(open: &Connection, cutoff: u64) -> Result<BTreeMap<String, LogVersion>> {
    if !logs_schema_ready(open) {
        return Ok(BTreeMap::new());
    }
    let min_ms = cutoff.saturating_mul(1000).min(i64::MAX as u64) as i64;
    let mut query = open
        .prepare(
            "SELECT s.id, COALESCE(s.title, ''), COALESCE(s.parent_id, ''),
                COALESCE(s.agent, ''), COALESCE(s.model, ''), COALESCE(s.cost, 0),
                COALESCE(s.tokens_input, 0), COALESCE(s.tokens_output, 0),
                COALESCE(s.tokens_reasoning, 0), COALESCE(s.tokens_cache_read, 0),
                COALESCE(s.tokens_cache_write, 0), s.time_created, s.time_updated,
                COALESCE(m.max_updated, 0), COALESCE(m.count, 0), COALESCE(m.max_rowid, 0),
                COALESCE(p.max_updated, 0), COALESCE(p.count, 0), COALESCE(p.max_rowid, 0)
             FROM session_v2 s
             LEFT JOIN (
                SELECT session_id, max(time_updated) AS max_updated, count(*) AS count,
                    max(rowid) AS max_rowid
                FROM session_message GROUP BY session_id
             ) m ON m.session_id = s.id
             LEFT JOIN (
                SELECT session_id, max(time_updated) AS max_updated, count(*) AS count,
                    max(rowid) AS max_rowid
                FROM session_part GROUP BY session_id
             ) p ON p.session_id = s.id
             WHERE s.time_updated >= ?1",
        )
        .map_err(failed)?;
    let mut rows = query.query([min_ms]).map_err(failed)?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let id: String = row.get(0).map_err(failed)?;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for text in [
            row.get::<_, String>(1).map_err(failed)?,
            row.get::<_, String>(2).map_err(failed)?,
            row.get::<_, String>(3).map_err(failed)?,
            row.get::<_, String>(4).map_err(failed)?,
        ] {
            feed_bytes(&mut hash, text.as_bytes());
            feed_bytes(&mut hash, &[0]);
        }
        let cost: f64 = row.get(5).map_err(failed)?;
        feed_u64(&mut hash, cost.to_bits());
        for index in 6..=12 {
            feed_u64(&mut hash, row.get::<_, i64>(index).map_err(failed)? as u64);
        }
        for index in 13..=18 {
            feed_u64(&mut hash, row.get::<_, i64>(index).map_err(failed)? as u64);
        }
        let updated_at = (row.get::<_, i64>(12).map_err(failed)? / 1000).max(0) as u64;
        out.insert(id, LogVersion { hash, updated_at });
    }
    Ok(out)
}

fn load_session(open: &Connection, id: &str) -> Result<Option<RawSession>> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2 s WHERE s.id = ?1");
    open.query_row(&sql, [id], read_session)
        .optional()
        .map_err(failed)
}

fn render_messages(open: &Connection, id: &str, max_messages: usize) -> Result<Vec<Value>> {
    let limit = max_messages.max(1) as i64;
    let mut message_query = open
        .prepare(
            "SELECT id, type, time_created, data FROM session_message \
             WHERE session_id = ?1 \
             ORDER BY seq DESC, time_created DESC, id DESC LIMIT ?2",
        )
        .map_err(failed)?;
    let message_rows = message_query
        .query_map(rusqlite::params![id, limit], |row| {
            let raw: String = row.get(3)?;
            let data = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                data,
            ))
        })
        .map_err(failed)?;
    let mut messages = Vec::new();
    for row in message_rows {
        messages.push(row.map_err(failed)?);
    }
    // The SQL query walks newest-first; rendering and storage stay chronological.
    messages.reverse();

    let mut part_query = open
        .prepare(
            "SELECT message_id, ordinal, type, time_created, data FROM session_part \
             WHERE session_id = ?1 AND message_id IN (
                SELECT id FROM session_message WHERE session_id = ?1
                ORDER BY seq DESC, time_created DESC, id DESC LIMIT ?2
             ) ORDER BY message_id, ordinal",
        )
        .map_err(failed)?;
    let part_rows = part_query
        .query_map(rusqlite::params![id, limit], |row| {
            let raw: String = row.get(4)?;
            let data = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                data,
            ))
        })
        .map_err(failed)?;
    let mut parts: HashMap<String, Vec<(i64, String, i64, Value)>> = HashMap::new();
    for row in part_rows {
        let (message_id, ordinal, kind, time_created, data) = row.map_err(failed)?;
        parts
            .entry(message_id)
            .or_default()
            .push((ordinal, kind, time_created, data));
    }

    let mut out = Vec::new();
    for (message_id, kind, created, data) in messages {
        let mut message_parts = parts.remove(&message_id).unwrap_or_default();
        message_parts.sort_by_key(|part| part.0);
        match kind.as_str() {
            "user" => {
                let raw = data.get("text").and_then(Value::as_str).unwrap_or("");
                let text = redact_text(raw);
                if text.trim().is_empty() {
                    continue;
                }
                let (text, truncated) = clip(&text, MAX_TEXT);
                out.push(json!({
                    "role": "user",
                    "at": created / 1000,
                    "text": text,
                    "truncated": truncated,
                }));
            }
            "assistant" => {
                let mut event_parts = Vec::new();
                for (_, part_kind, part_time, part_data) in message_parts {
                    match part_kind.as_str() {
                        "reasoning" => {
                            let raw = part_data.get("text").and_then(Value::as_str).unwrap_or("");
                            let text = redact_text(raw);
                            if text.trim().is_empty() {
                                continue;
                            }
                            let (text, truncated) = clip(&text, MAX_REASONING);
                            let at = part_data
                                .pointer("/time/created")
                                .and_then(Value::as_i64)
                                .map(|ms| ms / 1000)
                                .unwrap_or(part_time / 1000);
                            event_parts.push(json!({
                                "kind": "reasoning",
                                "at": at,
                                "text": text,
                                "truncated": truncated,
                            }));
                        }
                        "text" => {
                            let raw = part_data.get("text").and_then(Value::as_str).unwrap_or("");
                            let text = redact_text(raw);
                            if text.trim().is_empty() {
                                continue;
                            }
                            let (text, truncated) = clip(&text, MAX_TEXT);
                            let at = part_data
                                .pointer("/time/created")
                                .and_then(Value::as_i64)
                                .map(|ms| ms / 1000)
                                .unwrap_or(part_time / 1000);
                            event_parts.push(json!({
                                "kind": "text",
                                "at": at,
                                "text": text,
                                "truncated": truncated,
                            }));
                        }
                        "tool" => event_parts.push(tool_json(&part_data, part_time)),
                        _ => {}
                    }
                }
                if event_parts.is_empty() {
                    continue;
                }
                let at = data
                    .pointer("/time/created")
                    .and_then(Value::as_i64)
                    .map(|ms| ms / 1000)
                    .unwrap_or(created / 1000);
                out.push(json!({
                    "role": "assistant",
                    "at": at,
                    "agent": data.get("agent").cloned().unwrap_or(Value::Null),
                    "model": data.get("model").cloned().unwrap_or(Value::Null),
                    "finish": data.get("finish").cloned().unwrap_or(Value::Null),
                    "cost": data.get("cost").cloned().unwrap_or(Value::Null),
                    "tokens": data.get("tokens").cloned().unwrap_or(Value::Null),
                    "parts": event_parts,
                }));
            }
            _ => {}
        }
    }
    Ok(out)
}

pub fn extract_log(
    open: &Connection,
    tags: &tags::Tags,
    parents: &HashMap<String, String>,
    id: &str,
    hash: u64,
    max_messages: usize,
) -> Result<Option<ExtractedLog>> {
    let Some(session) = load_session(open, id)? else {
        return Ok(None);
    };
    let messages = render_messages(open, id, max_messages)?;
    let at = (session.updated / 1000).max(0) as u64;
    let owner = owner_of(&session.id, at, tags, parents);
    let has_messages = open
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1)",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .unwrap_or(false);
    let summary = session_json(&session, owner.clone());
    Ok(Some(ExtractedLog {
        session_id: session.id.clone(),
        updated_at: at,
        hash,
        has_messages,
        owner,
        parent_id: session.parent_id.clone(),
        summary,
        messages: Value::Array(messages),
    }))
}

/// Full log of one session: ordered user and assistant messages with reasoning,
/// text and tool parts.
pub fn session_log(core: &Core, profile: &str, id: &str) -> Result<Value> {
    if id.is_empty() || id.len() > 256 {
        return Err(Error::InvalidInput("invalid session id".into()));
    }
    let open = open(core)?;
    let tags = tags::load(&core.roots().state_dir);
    let parents = parent_map(&open);
    let session =
        load_session(&open, id)?.ok_or_else(|| Error::InvalidInput("unknown session".into()))?;
    let at = (session.updated / 1000).max(0) as u64;
    let owner = owner_of(&session.id, at, &tags, &parents);
    if owner.as_deref() != Some(profile) {
        return Err(Error::InvalidInput(
            "session is not part of this profile".into(),
        ));
    }
    let limits = LogLimits::load(&core.roots().config_dir)?;
    let messages = render_messages(&open, id, limits.max_messages)?;
    Ok(json!({
        "session": session_json(&session, owner),
        "messages": messages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_text_inputs_and_clips_long_parts() {
        let text = redact_text("run API_TOKEN=supersecret now\n  keep indent");
        assert!(text.contains("API_TOKEN=***"));
        assert!(!text.contains("supersecret"));
        assert!(text.contains("\n  keep indent"));
        let input = redact_input(&serde_json::json!({
            "command": "curl -H 'authorization: Bearer abcdef' https://user:pass@example.com/x"
        }));
        assert!(!input.contains("abcdef"));
        assert!(!input.contains("user:pass"));
        let (clipped, truncated) = clip("abcdef", 3);
        assert_eq!(clipped, "abc…");
        assert!(truncated);
    }

    #[test]
    fn tool_json_extracts_status_error_output_and_duration() {
        let data = serde_json::json!({
            "name": "shell",
            "state": {
                "status": "error",
                "input": {"command": "API_TOKEN=secret curl https://example.com"},
                "error": {"name": "Error", "message": "request failed"},
                "content": [{"type": "text", "text": "API_TOKEN=secret leaked"}]
            },
            "time": {"ran": 1000.0, "completed": 1500.0}
        });
        let tool = tool_json(&data, 0);
        assert_eq!(tool["name"], "shell");
        assert_eq!(tool["status"], "error");
        assert_eq!(tool["duration_ms"], 500);
        assert!(tool["error"].as_str().unwrap().contains("request failed"));
        assert!(!tool.to_string().contains("secret"));
        assert!(!tool.to_string().contains("API_TOKEN=secret"));
    }
}
