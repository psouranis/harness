//! Session efficiency and skill usage reports ported from the old llm repo
//! `session-stats` and `skills-stats` scripts.

use harnesser_core::{Error, Result};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Clone, Debug, Serialize)]
pub struct SessionWindow {
    pub window: String,
    pub sessions: u64,
    pub turns: u64,
    pub out_per_turn: f64,
    pub in_per_turn: f64,
    pub cache_pct: f64,
    pub cost_per_session: f64,
    pub tools_per_turn: f64,
    pub subs_per_100_turns: f64,
}

#[derive(Clone, Debug, Default)]
pub struct SkillUse {
    pub uses: u64,
    pub last: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkillReport {
    pub days: u64,
    pub skills: BTreeMap<String, SkillStats>,
    pub unused_local: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkillStats {
    pub uses: u64,
    pub last: String,
}

struct Row {
    turns: u64,
    tools: u64,
    subs: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
}

fn open(database: &Path) -> Result<Connection> {
    if !database.is_file() {
        return Err(Error::InvalidInput(format!(
            "no OpenCode sessions at {}",
            database.display()
        )));
    }
    let con = Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| Error::InvalidInput(format!("cannot read OpenCode's sessions: {err}")))?;
    con.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|err| Error::InvalidInput(format!("cannot read OpenCode's sessions: {err}")))?;
    Ok(con)
}

fn session_stats(database: &Path, since_ms: i64, until_ms: i64) -> Result<Vec<Row>> {
    if !database.is_file() {
        return Ok(Vec::new());
    }
    let con = open(database)?;
    let mut raw: Vec<(String, u64, u64, u64, u64, f64)> = Vec::new();
    for table in ["session", "session_v2"] {
        let sql = format!(
            "select id, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, cost from {table} where time_created >= ?1 and time_created < ?2"
        );
        let Ok(mut stmt) = con.prepare(&sql) else {
            continue;
        };
        let Ok(iter) = stmt.query_map([since_ms, until_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?.unwrap_or(0).max(0) as u64,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as u64,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
                row.get::<_, Option<i64>>(4)?.unwrap_or(0).max(0) as u64,
                row.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            ))
        }) else {
            continue;
        };
        for row in iter.flatten() {
            raw.push((row.0, row.1, row.2, row.3, row.4, row.5));
        }
    }
    let mut turns: HashMap<String, u64> = HashMap::new();
    if let Ok(mut stmt) = con.prepare(
        "select session_id, count(*) from session_message where type='user' group by session_id",
    ) {
        if let Ok(iter) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        }) {
            for row in iter.flatten() {
                turns.insert(row.0, row.1);
            }
        }
    }
    let mut tools: HashMap<String, u64> = HashMap::new();
    let mut subs: HashMap<String, u64> = HashMap::new();
    for (table, toolkey) in [("part", "tool"), ("session_part", "name")] {
        let sql = format!("select data, session_id from {table}");
        let Ok(mut stmt) = con.prepare(&sql) else {
            continue;
        };
        let Ok(iter) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            continue;
        };
        for (data, session_id) in iter.flatten() {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&data) else {
                continue;
            };
            if value.get("type").and_then(|v| v.as_str()) != Some("tool") {
                continue;
            }
            *tools.entry(session_id.clone()).or_default() += 1;
            if value.get(toolkey).and_then(|v| v.as_str()) == Some("subagent") {
                *subs.entry(session_id).or_default() += 1;
            }
        }
    }
    Ok(raw
        .into_iter()
        .map(|(id, input, output, cache_read, cache_write, cost)| Row {
            turns: *turns.get(&id).unwrap_or(&0),
            tools: *tools.get(&id).unwrap_or(&0),
            subs: *subs.get(&id).unwrap_or(&0),
            input,
            output,
            cache_read,
            cache_write,
            cost,
        })
        .collect())
}

fn summarize(label: &str, sessions: &[Row]) -> SessionWindow {
    let n = sessions.len() as u64;
    let turns = sessions.iter().map(|s| s.turns).sum::<u64>();
    let tools = sessions.iter().map(|s| s.tools).sum::<u64>();
    let subs = sessions.iter().map(|s| s.subs).sum::<u64>();
    let out = sessions.iter().map(|s| s.output).sum::<u64>();
    let inp = sessions.iter().map(|s| s.input).sum::<u64>();
    let cr = sessions.iter().map(|s| s.cache_read).sum::<u64>();
    let cw = sessions.iter().map(|s| s.cache_write).sum::<u64>();
    let cost = sessions.iter().map(|s| s.cost).sum::<f64>();
    let denom = inp + cr + cw;
    let per_turn = |v: f64| if turns == 0 { 0.0 } else { v / turns as f64 };
    SessionWindow {
        window: label.to_string(),
        sessions: n,
        turns,
        out_per_turn: per_turn(out as f64),
        in_per_turn: per_turn((inp + cr + cw) as f64),
        cache_pct: if denom == 0 {
            0.0
        } else {
            100.0 * cr as f64 / denom as f64
        },
        cost_per_session: if n == 0 { 0.0 } else { cost / n as f64 },
        tools_per_turn: per_turn(tools as f64),
        subs_per_100_turns: per_turn(100.0 * subs as f64),
    }
}

fn date_ms(text: &str) -> Result<i64> {
    let mut parts = text.split('-');
    let year: i64 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| Error::InvalidInput(format!("bad date {text:?}, expected YYYY-MM-DD")))?;
    let month: i64 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| Error::InvalidInput(format!("bad date {text:?}, expected YYYY-MM-DD")))?;
    let day: i64 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| Error::InvalidInput(format!("bad date {text:?}, expected YYYY-MM-DD")))?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return Err(Error::InvalidInput(format!(
            "bad date {text:?}, expected YYYY-MM-DD"
        )));
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Ok(days * 86_400_000)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

pub fn session_windows(
    database: &Path,
    days: u64,
    split: Option<&str>,
    now_ms: i64,
) -> Result<Vec<SessionWindow>> {
    let start = now_ms - days as i64 * 86_400_000;
    let edges: Vec<(&str, i64, i64)> = match split {
        Some(text) => {
            let cut = date_ms(text)?;
            vec![("before", start, cut), ("after", cut, now_ms)]
        }
        None => vec![("all", start, now_ms)],
    };
    let mut out = Vec::new();
    for (label, lo, hi) in edges {
        let sessions = session_stats(database, lo, hi)?;
        out.push(summarize(label, &sessions));
    }
    Ok(out)
}

fn normalize_ms(value: i64) -> i64 {
    if value < 1_000_000_000_000 {
        value * 1000
    } else {
        value
    }
}

fn skill_id(raw: &str) -> String {
    raw.rsplit_once(':')
        .map(|(_, id)| id.to_string())
        .unwrap_or_else(|| raw.to_string())
}

pub fn skill_uses(database: &Path, since_ms: i64) -> Result<Vec<(String, i64)>> {
    if !database.is_file() {
        return Ok(Vec::new());
    }
    let con = open(database)?;
    let mut out = Vec::new();
    for (table, toolkey) in [("part", "tool"), ("session_part", "name")] {
        let sql = format!("select data, time_created from {table}");
        let Ok(mut stmt) = con.prepare(&sql) else {
            continue;
        };
        let Ok(iter) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, rusqlite::types::Value>(1)?,
            ))
        }) else {
            continue;
        };
        for (data, ts) in iter.flatten() {
            let Some(ts) = timestamp_ms(ts) else {
                continue;
            };
            if ts < since_ms {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&data) else {
                continue;
            };
            if value.get("type").and_then(|v| v.as_str()) != Some("tool")
                || value.get(toolkey).and_then(|v| v.as_str()) != Some("skill")
            {
                continue;
            }
            let raw = value
                .get("state")
                .and_then(|v| v.get("input"))
                .and_then(|v| v.get("id").or_else(|| v.get("skill")))
                .and_then(|v| v.as_str());
            if let Some(raw) = raw {
                out.push((skill_id(raw), ts));
            }
        }
    }
    Ok(out)
}

fn timestamp_ms(value: rusqlite::types::Value) -> Option<i64> {
    match value {
        rusqlite::types::Value::Integer(v) => Some(normalize_ms(v)),
        rusqlite::types::Value::Real(v) => Some(normalize_ms(v as i64)),
        rusqlite::types::Value::Text(text) => {
            if let Ok(v) = text.parse::<i64>() {
                Some(normalize_ms(v))
            } else if let Ok(v) = text.parse::<f64>() {
                Some(normalize_ms(v as i64))
            } else {
                parse_iso_ms(&text)
            }
        }
        _ => None,
    }
}

fn parse_iso_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text
        .split_once('T')
        .or_else(|| text.split_once(' '))
        .unwrap_or((text, "00:00:00"));
    let day_ms = date_ms(date).ok()?;
    let (time, offset_min) = if let Some(time) = rest.strip_suffix('Z') {
        (time, 0i64)
    } else if let Some(index) = rest.rfind(['+', '-']) {
        let (time, zone) = rest.split_at(index);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let zone = &zone[1..];
        let (hours, minutes) = zone.split_once(':').unwrap_or((zone, "0"));
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (time, sign * (hours * 60 + minutes))
    } else {
        (rest, 0i64)
    };
    let (clock, millis) = time.split_once('.').unwrap_or((time, "0"));
    let mut parts = clock.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let fraction = millis.trim_end_matches('0');
    let millis: i64 = if fraction.is_empty() {
        0
    } else {
        let padded = format!("{fraction:0<3}");
        padded[..3].parse().ok()?
    };
    let time_ms = ((hours * 60 + minutes) * 60 + seconds) * 1000 + millis;
    Some(day_ms + time_ms - offset_min * 60_000)
}

pub fn local_skill_ids(catalog_dir: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(catalog_dir.join("skills"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    ids.sort();
    ids
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

pub fn skill_report(
    database: &Path,
    catalog_dir: &Path,
    days: u64,
    now_ms: i64,
) -> Result<SkillReport> {
    let since_ms = now_ms - days as i64 * 86_400_000;
    let uses = skill_uses(database, since_ms)?;
    let mut stats: BTreeMap<String, SkillUse> = BTreeMap::new();
    for (name, ts) in uses {
        let entry = stats.entry(name).or_default();
        entry.uses += 1;
        entry.last = entry.last.max(ts);
    }
    let local = local_skill_ids(catalog_dir);
    let unused_local = local
        .into_iter()
        .filter(|name| !stats.contains_key(name))
        .collect();
    let skills = stats
        .into_iter()
        .map(|(name, use_)| {
            let last = if use_.last == 0 {
                String::new()
            } else {
                let (y, m, d) = civil_from_days(use_.last.div_euclid(86_400_000));
                format!("{y:04}-{m:02}-{d:02}")
            };
            (
                name,
                SkillStats {
                    uses: use_.uses,
                    last,
                },
            )
        })
        .collect();
    Ok(SkillReport {
        days,
        skills,
        unused_local,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "harn-stats-{}-{}",
            std::process::id(),
            harnesser_core::util::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("oc.db");
        let con = Connection::open(&db).unwrap();
        con.execute_batch(
            "create table session (id text, time_created int, tokens_input int, tokens_output int, tokens_cache_read int, tokens_cache_write int, cost real);
             create table session_message (session_id text, type text);
             create table session_part (session_id text, data text, time_created int);
             create table part (session_id text, data text, time_created int);
             insert into session values ('s1', 1000, 100, 50, 300, 10, 0.5);
             insert into session_message values ('s1', 'user');
             insert into session_message values ('s1', 'user');
             insert into session_part values ('s1', '{\"type\":\"tool\",\"name\":\"subagent\"}', 1000);
             insert into session_part values ('s1', '{\"type\":\"tool\",\"name\":\"read\"}', 1000);
             insert into part values ('s1', '{\"type\":\"tool\",\"tool\":\"skill\",\"state\":{\"input\":{\"id\":\"superpowers:brainstorming\"}}}', 1000);",
        )
        .unwrap();
        (root, db)
    }

    #[test]
    fn summarizes_sessions_and_skills() {
        let (root, db) = temp_db();
        let windows = session_windows(&db, 30, None, 10_000).unwrap();
        assert_eq!(windows.len(), 1);
        let all = &windows[0];
        assert_eq!(all.sessions, 1);
        assert_eq!(all.turns, 2);
        assert_eq!(all.tools_per_turn, 1.5);
        assert!((all.cache_pct - 73.17073170731707).abs() < 1e-6);
        assert_eq!(all.subs_per_100_turns, 50.0);
        let uses = skill_uses(&db, 0).unwrap();
        assert_eq!(uses.len(), 1);
        assert!(uses.iter().all(|(name, _)| name == "brainstorming"));
        std::fs::create_dir_all(root.join("catalog/skills/unused")).unwrap();
        std::fs::write(root.join("catalog/skills/unused/SKILL.md"), "x").unwrap();
        let report = skill_report(&db, &root.join("catalog"), 30, 2_000_000_000).unwrap();
        assert_eq!(report.unused_local, vec!["unused"]);
        assert_eq!(report.skills["brainstorming"].uses, 1);
        assert_eq!(date_ms("1970-01-01").unwrap(), 0);
        assert_eq!(date_ms("2000-01-01").unwrap(), 10957 * 86_400_000);
        assert!(date_ms("2026-02-29").is_err());
        assert_eq!(
            date_ms("2024-02-29").unwrap() - date_ms("2024-03-01").unwrap(),
            -86_400_000
        );
        assert_eq!(
            parse_iso_ms("2026-12-26T00:00:00Z").unwrap(),
            date_ms("2026-12-26").unwrap()
        );
        assert_eq!(
            parse_iso_ms("2026-12-26T02:00:00+02:00").unwrap(),
            date_ms("2026-12-26").unwrap()
        );
        let missing = root.join("missing.db");
        assert_eq!(
            session_windows(&missing, 30, None, 10_000).unwrap().len(),
            1
        );
        assert!(skill_uses(&missing, 0).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
