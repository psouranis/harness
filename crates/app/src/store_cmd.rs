//! `harn store`: point this harn at a shared activity store hosted by another
//! harn's authenticated HTTPS service.

use crate::board_store::{self, StoreLink};
use harnesser_core::services;
use harnesser_core::{util, Core, Error, Result};
use serde_json::json;

pub fn run(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let sub = args
        .first()
        .map(String::as_str)
        .filter(|value| !value.starts_with('-'))
        .unwrap_or("show");
    match sub {
        "show" => show(core, &args[1..], json),
        "link" => link(core, &args[1..], json),
        "unlink" => unlink(core, json),
        "sync" => sync(core, json),
        "help" | "-h" | "--help" => {
            print_help();
            Ok(0)
        }
        other => Err(Error::InvalidInput(format!(
            "unknown store command {other:?}; expected show, link, unlink or sync"
        ))),
    }
}

fn flag_value(args: &[String], flag: &str) -> Result<Option<String>> {
    let prefix = format!("{flag}=");
    let mut index = 0;
    while index < args.len() {
        if args[index] == flag {
            let Some(value) = args.get(index + 1) else {
                return Err(Error::InvalidInput(format!("{flag} requires a value")));
            };
            if value.starts_with("--") {
                return Err(Error::InvalidInput(format!("{flag} requires a value")));
            }
            return Ok(Some(value.clone()));
        }
        if let Some(value) = args[index].strip_prefix(&prefix) {
            return Ok(Some(value.to_string()));
        }
        index += 1;
    }
    Ok(None)
}

fn flag_present(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

fn words(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if value_flags.contains(&arg.as_str()) {
            index += 2;
            continue;
        }
        if value_flags
            .iter()
            .any(|flag| arg.starts_with(&format!("{flag}=")))
        {
            index += 1;
            continue;
        }
        if arg.starts_with("--") {
            index += 1;
            continue;
        }
        out.push(arg.clone());
        index += 1;
    }
    out
}

fn show(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let show_token = flag_present(args, "--show-token");
    let value = board_store::show(core, show_token)?;
    if json {
        crate::print_json(&value, vec![])?;
        return Ok(0);
    }
    if value["linked"].as_bool() != Some(true) {
        println!("no remote store linked; using the local activity store");
        return Ok(0);
    }
    println!("store:    {}", value["url"].as_str().unwrap_or(""));
    println!("source:   {}", value["source"].as_str().unwrap_or(""));
    if show_token {
        println!("token:    {}", value["token"].as_str().unwrap_or(""));
    } else {
        println!(
            "token:    {}",
            if value["has_token"].as_bool() == Some(true) {
                "set (use --show-token to print)"
            } else {
                "unset"
            }
        );
    }
    Ok(0)
}

fn link(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let value_flags = ["--token", "--token-file", "--from-service", "--source"];
    let positional = words(args, &value_flags);
    if positional.len() > 1 {
        return Err(Error::InvalidInput(
            "store link takes at most one URL".into(),
        ));
    }
    let from_service = flag_value(args, "--from-service")?;
    let service = match &from_service {
        Some(name) => Some(
            services::get(&core.roots().config_dir, name)?
                .ok_or_else(|| Error::InvalidInput(format!("service {name} is not configured")))?,
        ),
        None => None,
    };
    if let Some(entry) = &service {
        if !entry.is_all_profiles() {
            return Err(Error::InvalidInput(format!(
                "service {} is a legacy profile-scoped entry; re-link it with `harn service link` first",
                from_service.as_deref().unwrap_or("?")
            )));
        }
    }
    let url = positional
        .first()
        .cloned()
        .or_else(|| service.as_ref().and_then(|entry| entry.url.clone()))
        .ok_or_else(|| {
            Error::InvalidInput("store link needs a URL or --from-service <name>".into())
        })?;
    let url = board_store::validate_url(&url)?;
    let token = if let Some(path) = flag_value(args, "--token-file")? {
        std::fs::read_to_string(&path)
            .map_err(|err| Error::io(format!("read {path}"), err))?
            .trim()
            .to_string()
    } else if let Some(token) = flag_value(args, "--token")? {
        token
    } else if let Some(entry) = &service {
        entry
            .token
            .clone()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| Error::InvalidInput("linked service has no token".into()))?
    } else {
        return Err(Error::InvalidInput(
            "store link needs --token, --token-file or --from-service".into(),
        ));
    };
    if token.is_empty() {
        return Err(Error::InvalidInput("store token cannot be empty".into()));
    }
    let source = flag_value(args, "--source")?.unwrap_or_else(board_store::default_source);
    let link = StoreLink { url, token, source };
    board_store::save_link(core, &link)?;
    if json {
        crate::print_json(
            &json!({
                "linked": true,
                "url": link.url,
                "source": link.source,
                "has_token": true,
            }),
            vec![],
        )?;
    } else {
        println!("linked store source {} -> {}", link.source, link.url);
    }
    Ok(0)
}

fn unlink(core: &Core, json: bool) -> Result<i32> {
    let removed = board_store::remove_link(core)?;
    if json {
        crate::print_json(&json!({"removed": removed}), vec![])?;
    } else if removed {
        println!("unlinked remote store; using the local activity store");
    } else {
        println!("no remote store linked");
    }
    Ok(0)
}

fn sync(core: &Core, json: bool) -> Result<i32> {
    let (source, rounds) = board_store::sync_now(core, util::now_unix())?;
    if json {
        crate::print_json(&json!({"source": source, "requests": rounds}), vec![])?;
    } else {
        println!("synced store source {source} ({rounds} request(s))");
    }
    Ok(0)
}

fn print_help() {
    println!(
        "\
usage: harn store <command> [options]

point this harn at a shared activity database hosted by another harn:
  show [--show-token]               show the linked store (default)
  link [<url>] --token <t> | --token-file <file> | --from-service <name>
       [--source <id>]              link this harn and name its source (default: hostname)
  unlink                            use the local activity store again
  sync                              push local activity and logs once"
    );
}
