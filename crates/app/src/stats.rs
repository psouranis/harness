//! `harn stats`: session efficiency and skill usage reports.

use harnesser_core::{Core, Error, Result};
use harnesser_opencode::stats;
use harnesser_opencode::usage;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn run(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let Some(command) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(2);
    };
    if matches!(command, "help" | "-h" | "--help") {
        print_usage();
        return Ok(0);
    }
    if !matches!(command, "sessions" | "skills") {
        return Err(Error::InvalidInput(format!(
            "stats expects sessions or skills, not {command:?}"
        )));
    }
    let rest = &args[1..];
    let days = match flag_value(rest, "--days")? {
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|days| (1..=3650).contains(days))
            .ok_or_else(|| Error::InvalidInput("--days takes 1 to 3650".into()))?,
        None => 30,
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let database = usage::database(&core.roots().home);
    match command {
        "sessions" => {
            let split = flag_value(rest, "--split")?;
            let windows = stats::session_windows(&database, days, split.as_deref(), now_ms)?;
            if json {
                crate::print_json(&serde_json::json!({ "windows": windows }), vec![])?;
                return Ok(0);
            }
            let mut out = String::new();
            writeln!(
                out,
                "{:8} {:>6} {:>6} {:>8} {:>10} {:>7} {:>8} {:>10} {:>8}",
                "WINDOW",
                "SESS",
                "TURNS",
                "OUT/TRN",
                "IN/TRN",
                "CACHE%",
                "$/SESS",
                "TOOLS/TRN",
                "SUB/100"
            )
            .unwrap();
            for row in windows {
                writeln!(
                    out,
                    "{:8} {:>6} {:>6} {:>8.0} {:>10.0} {:>6.1}% {:>8.2} {:>10.1} {:>8.1}",
                    row.window,
                    row.sessions,
                    row.turns,
                    row.out_per_turn,
                    row.in_per_turn,
                    row.cache_pct,
                    row.cost_per_session,
                    row.tools_per_turn,
                    row.subs_per_100_turns
                )
                .unwrap();
            }
            crate::show(&out);
        }
        "skills" => {
            if rest
                .iter()
                .any(|arg| arg == "--split" || arg.starts_with("--split="))
            {
                return Err(Error::InvalidInput(
                    "--split is only for stats sessions".into(),
                ));
            }
            let report = stats::skill_report(&database, &core.roots().catalog_dir, days, now_ms)?;
            if json {
                crate::print_json(&report, vec![])?;
                return Ok(0);
            }
            let mut out = String::new();
            if report.skills.is_empty() {
                writeln!(out, "No skill use in the last {days} days.").unwrap();
            } else {
                writeln!(out, "Skill use, last {days} days  (tool = skill tool)").unwrap();
                writeln!(out, "{:<28} {:>5}  LAST", "SKILL", "USES").unwrap();
                let mut rows: Vec<_> = report.skills.iter().collect();
                rows.sort_by(|(a_name, a), (b_name, b)| {
                    b.uses.cmp(&a.uses).then_with(|| a_name.cmp(b_name))
                });
                for (name, stat) in rows {
                    writeln!(out, "{name:<28} {:>5}  {}", stat.uses, stat.last).unwrap();
                }
            }
            if !report.unused_local.is_empty() {
                writeln!(
                    out,
                    "\nInstalled locally, not used in window: {}",
                    report.unused_local.join(", ")
                )
                .unwrap();
            }
            crate::show(&out);
        }
        _ => unreachable!(),
    }
    Ok(0)
}

fn print_usage() {
    println!(
        "usage:\n  harn stats sessions [--days N] [--split YYYY-MM-DD] [--json]\n  harn stats skills [--days N] [--json]"
    );
}

fn flag_value(args: &[String], flag: &str) -> Result<Option<String>> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == flag {
            let Some(value) = args.get(index + 1) else {
                return Err(Error::InvalidInput(format!("{flag} needs a value")));
            };
            if value.starts_with("--") {
                return Err(Error::InvalidInput(format!("{flag} needs a value")));
            }
            return Ok(Some(value.clone()));
        }
        if let Some(value) = args[index].strip_prefix(&format!("{flag}=")) {
            return Ok(Some(value.to_string()));
        }
        index += 1;
    }
    Ok(None)
}
