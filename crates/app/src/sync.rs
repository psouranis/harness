//! `harn service`: an always-on Harn server that hosts the board, pulls all
//! profiles/catalog/overlays to clients, and serves the shared activity store.
//!
//! The server binds one authenticated HTTPS-backed listener (normally behind
//! Tailscale Serve). One token authorizes the board (Bearer or Basic), the
//! `/v1/profiles` bundle, and the `/v1/store/*` activity endpoints.

use crate::board;
use crate::http::{self, Head, HttpError, Request};
use harnesser_core::ports::ApplyMode;
use harnesser_core::services::{self, Bundle, Service, ALL_PROFILES_MODE, BUNDLE_VERSION};
use harnesser_core::{Core, Error, Result};
use harnesser_opencode::{activity, usage};
use harnesser_store as activity_store;
use harnesser_store::{
    BoardQueryRequest, LogRequest, SessionsRequest, SourceStateRequest, SyncRequest,
};
use serde_json::{json, Value};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const MAX_BODY: usize = 64 * 1024 * 1024;
const DEFAULT_LISTEN: &str = "127.0.0.1:8098";
const DEFAULT_INTERVAL: u64 = 5;
const LOCAL_REFRESH_SECS: u64 = 2;
const MAX_CONNECTIONS: usize = 64;
static LOCAL_REFRESH: Mutex<Option<u64>> = Mutex::new(None);
static STORE_APPLY: Mutex<()> = Mutex::new(());

pub fn run(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let sub = args
        .first()
        .map(String::as_str)
        .filter(|value| !value.starts_with('-'))
        .ok_or_else(|| {
            Error::InvalidInput(
                "service takes bind, link, list, show, unlink, serve, pull or watch".into(),
            )
        })?;
    let rest = &args[1..];
    match sub {
        "bind" => bind(core, rest, json),
        "link" => link(core, rest, json),
        "list" => list(core, json),
        "show" => show(core, rest, json),
        "unlink" => unlink(core, rest, json),
        "serve" => serve(core, rest),
        "pull" => pull_command(core, rest, json),
        "watch" => watch(core, rest),
        other => Err(Error::InvalidInput(format!(
            "unknown service command {other:?}; expected bind, link, list, show, unlink, serve, pull or watch"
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

fn word(args: &[String], index: usize, name: &str) -> Result<String> {
    words(
        args,
        &[
            "--listen",
            "--public-url",
            "--token",
            "--token-file",
            "--interval",
        ],
    )
    .get(index)
    .cloned()
    .ok_or_else(|| Error::InvalidInput(format!("missing {name}")))
}

pub(crate) fn validate_public_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let uri: ureq::http::Uri = url
        .parse()
        .map_err(|_| Error::InvalidInput("public URL is not valid".into()))?;
    let scheme = uri.scheme_str().unwrap_or("");
    if scheme != "http" && scheme != "https" {
        return Err(Error::InvalidInput(
            "public URL must start with http:// or https://".into(),
        ));
    }
    let authority = uri.authority().map(|value| value.as_str()).unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('%') {
        return Err(Error::InvalidInput(
            "public URL must name a host without userinfo".into(),
        ));
    }
    let path = uri.path();
    if !path.is_empty() && path != "/" {
        return Err(Error::InvalidInput(
            "public URL must not contain a path".into(),
        ));
    }
    if scheme == "http" {
        let host = uri.host().unwrap_or("").to_ascii_lowercase();
        if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
            return Err(Error::InvalidInput(
                "public URL must use https:// (plain http is only allowed for loopback)".into(),
            ));
        }
    }
    Ok(url.to_string())
}

pub(crate) fn validate_service_url(url: &str) -> Result<String> {
    validate_public_url(url)
}

fn bind(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    services::validate_name(&name)?;
    let listen = flag_value(args, "--listen")?.unwrap_or_else(|| DEFAULT_LISTEN.to_string());
    if listen.trim().is_empty() {
        return Err(Error::InvalidInput("--listen cannot be empty".into()));
    }
    let public_url = flag_value(args, "--public-url")?
        .ok_or_else(|| Error::InvalidInput("bind needs --public-url <url>".into()))?;
    let public_url = validate_public_url(&public_url)?;
    let mut services_map = services::all(&core.roots().config_dir)?;
    let entry = services_map.entry(name.clone()).or_default();
    entry.mode = Some(ALL_PROFILES_MODE.to_string());
    entry.listen = Some(listen.clone());
    entry.public_url = Some(public_url.clone());
    entry.url = None;
    let new_token = entry.token.is_none();
    if new_token {
        entry.token = Some(services::new_token()?);
    }
    let token = entry.token.clone().unwrap_or_default();
    services::save(&core.roots().config_dir, &services_map)?;
    if json {
        let mut data = json!({
            "service": name,
            "mode": ALL_PROFILES_MODE,
            "listen": listen,
            "public_url": public_url,
            "token_created": new_token,
        });
        if new_token || flag_present(args, "--show-token") {
            data["token"] = json!(token);
        }
        crate::print_json(&data, vec![])?;
    } else {
        println!("service {name} serves all profiles on {listen} ({public_url})");
        if new_token || flag_present(args, "--show-token") {
            println!("Pairing token: {token}");
        }
    }
    Ok(0)
}

fn link(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let url = word(args, 1, "service URL")?;
    services::validate_name(&name)?;
    let url = validate_service_url(&url)?;
    let token = if let Some(path) = flag_value(args, "--token-file")? {
        std::fs::read_to_string(&path)
            .map_err(|err| Error::io(format!("read {path}"), err))?
            .trim()
            .to_string()
    } else {
        flag_value(args, "--token")?
            .ok_or_else(|| Error::InvalidInput("link needs --token or --token-file".into()))?
    };
    if token.is_empty() {
        return Err(Error::InvalidInput("service token cannot be empty".into()));
    }
    let mut services_map = services::all(&core.roots().config_dir)?;
    let entry = services_map.entry(name.clone()).or_default();
    entry.mode = Some(ALL_PROFILES_MODE.to_string());
    entry.url = Some(url.trim_end_matches('/').to_string());
    entry.listen = None;
    entry.public_url = None;
    entry.token = Some(token);
    services::save(&core.roots().config_dir, &services_map)?;
    if json {
        crate::print_json(
            &json!({"service": name, "mode": ALL_PROFILES_MODE, "url": url, "linked": true}),
            vec![],
        )?;
    } else {
        println!("linked service {name} -> {url}");
    }
    Ok(0)
}

fn list(core: &Core, json: bool) -> Result<i32> {
    let services_map = services::all(&core.roots().config_dir)?;
    let mut rows = Vec::new();
    for (name, service) in &services_map {
        rows.push(json!({
            "name": name,
            "mode": service.mode,
            "listen": service.listen,
            "public_url": service.public_url,
            "url": service.url,
            "has_token": service.token.as_deref().is_some_and(|token| !token.is_empty()),
        }));
    }
    if json {
        crate::print_json(&json!({"services": rows}), vec![])?;
    } else if rows.is_empty() {
        println!(
            "no services in {}",
            services::file(&core.roots().config_dir).display()
        );
    } else {
        for (name, service) in &services_map {
            let mut parts = Vec::new();
            if service.is_all_profiles() {
                parts.push("all profiles".to_string());
            } else {
                parts.push("legacy (re-link required)".to_string());
            }
            if let Some(listen) = &service.listen {
                parts.push(format!("listens on {listen}"));
            }
            if let Some(public_url) = &service.public_url {
                parts.push(format!("public {public_url}"));
            }
            if let Some(url) = &service.url {
                parts.push(format!("pulls from {url}"));
            }
            if service.token.is_some() {
                parts.push("token set".to_string());
            }
            println!("{name:<16} {}", parts.join(", "));
        }
    }
    Ok(0)
}

fn show(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let service = services::get(&core.roots().config_dir, &name)?
        .ok_or_else(|| Error::InvalidInput(format!("service {name} is not configured")))?;
    let show_token = flag_present(args, "--show-token");
    if json {
        let mut data = json!({
            "service": name,
            "mode": service.mode,
            "listen": service.listen,
            "public_url": service.public_url,
            "url": service.url,
            "has_token": service.token.is_some(),
        });
        if show_token {
            data["token"] = json!(service.token);
        }
        crate::print_json(&data, vec![])?;
    } else {
        println!("service {name}");
        if service.is_all_profiles() {
            println!("  mode:    {ALL_PROFILES_MODE}");
        } else {
            println!("  mode:    legacy (re-link required)");
        }
        if let Some(listen) = &service.listen {
            println!("  listen:  {listen}");
        }
        if let Some(public_url) = &service.public_url {
            println!("  public:  {public_url}");
        }
        if let Some(url) = &service.url {
            println!("  url:     {url}");
        }
        if show_token {
            println!("  token:   {}", service.token.as_deref().unwrap_or(""));
        } else {
            println!(
                "  token:   {}",
                if service.token.is_some() {
                    "set (use --show-token to print)"
                } else {
                    "unset"
                }
            );
        }
    }
    Ok(0)
}

fn unlink(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let removed = services::remove(&core.roots().config_dir, &name)?;
    if json {
        crate::print_json(&json!({"service": name, "removed": removed}), vec![])?;
    } else if removed {
        println!("removed service {name}");
    } else {
        println!("no service {name}");
    }
    Ok(0)
}

fn require_all_profiles(name: &str, service: &Service) -> Result<()> {
    if !service.is_all_profiles() {
        return Err(Error::InvalidInput(format!(
            "service {name} is a legacy profile-scoped entry; re-link it with `harn service link {name} <url> --token-file FILE`"
        )));
    }
    Ok(())
}

fn require_url_token(name: &str, service: &Service) -> Result<(String, String)> {
    require_all_profiles(name, service)?;
    let url = service
        .url
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "service {name} has no url; run `harn service link` first"
            ))
        })?;
    let token = service
        .token
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "service {name} has no token; run `harn service link` first"
            ))
        })?;
    Ok((url, token))
}

fn serve(core: &Core, args: &[String]) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let service = services::get(&core.roots().config_dir, &name)?
        .ok_or_else(|| Error::InvalidInput(format!("service {name} is not configured")))?;
    require_all_profiles(&name, &service)?;
    let listen = service.listen.clone().ok_or_else(|| {
        Error::InvalidInput(format!(
            "service {name} has no listen address; run bind first"
        ))
    })?;
    let public_url = service.public_url.clone().ok_or_else(|| {
        Error::InvalidInput(format!("service {name} has no public URL; run bind again"))
    })?;
    let token = service
        .token
        .clone()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::InvalidInput(format!("service {name} has no token")))?;
    let context = board::Context::service(&public_url, token.clone())?;
    let listener =
        TcpListener::bind(&listen).map_err(|err| Error::io(format!("bind {listen}"), err))?;
    println!("harn service {name}: serving board and sync on {public_url} ({listen})");
    let _ = std::io::stdout().flush();
    let active = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| -> Result<()> {
        for stream in listener.incoming() {
            match stream {
                Ok(mut stream) => {
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    if count > MAX_CONNECTIONS {
                        active.fetch_sub(1, Ordering::SeqCst);
                        let _ = http::send_json(
                            &mut stream,
                            503,
                            &json!({"ok": false, "error": "busy", "message": "Too many connections"}),
                            &[],
                        );
                        continue;
                    }
                    let active = active.clone();
                    let token = token.clone();
                    let context = &context;
                    scope.spawn(move || {
                        let _ = handle_connection(stream, core, context, &token);
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                Err(err) => return Err(Error::io("accept service connection", err)),
            }
        }
        Ok(())
    })?;
    Ok(0)
}

struct ConnectionContext<'a> {
    core: &'a Core,
    board: &'a board::Context,
}

fn handle_connection(
    mut stream: TcpStream,
    core: &Core,
    context: &board::Context,
    token: &str,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let ctx = ConnectionContext {
        core,
        board: context,
    };
    let head = match http::read_head(&mut stream) {
        Ok(head) => head,
        Err(error) => return send_failure(&mut stream, error),
    };
    if head.path.starts_with("/v1/") {
        if let Err(error) = authorize(head.headers.get("authorization"), token) {
            return send_failure(&mut stream, error);
        }
        return handle_api(&mut stream, &ctx, head);
    }
    if head.path == "/health" {
        if head.method != "GET" {
            return send_failure(
                &mut stream,
                HttpError::new(405, "method_not_allowed", "Use GET"),
            );
        }
        return http::send_json(&mut stream, 200, &json!({"ok": true}), &[]);
    }
    let loopback = stream
        .peer_addr()
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false);
    board::handle_service_head(stream, core, context, head, loopback)
}

fn authorize(header: Option<&String>, token: &str) -> std::result::Result<(), HttpError> {
    let header = header.map(String::as_str).unwrap_or("");
    let Some((scheme, value)) = header.split_once(' ') else {
        return Err(HttpError::new(401, "unauthorized", "Invalid service token"));
    };
    if scheme.eq_ignore_ascii_case("bearer") && services::constant_time_eq(value.trim(), token) {
        Ok(())
    } else {
        Err(HttpError::new(401, "unauthorized", "Invalid service token"))
    }
}

fn send_failure(stream: &mut TcpStream, error: HttpError) -> std::io::Result<()> {
    http::send_json(
        stream,
        error.status,
        &json!({"ok": false, "error": error.code, "message": error.message}),
        &[],
    )
}

fn handle_api(
    stream: &mut TcpStream,
    ctx: &ConnectionContext<'_>,
    head: Head,
) -> std::io::Result<()> {
    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/v1/profiles") => {
            let prepared = {
                let _guard = ctx
                    .board
                    .writes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let bundle = match Bundle::collect(ctx.core.roots()) {
                    Ok(bundle) => bundle,
                    Err(err) => {
                        return send_failure(
                            stream,
                            HttpError::new(500, "bundle_failed", err.to_string()),
                        )
                    }
                };
                let etag = format!("\"{:016x}\"", bundle.content_hash());
                let not_modified = head
                    .headers
                    .get("if-none-match")
                    .is_some_and(|value| value.trim() == etag);
                if not_modified {
                    (etag, None)
                } else {
                    match serde_json::to_vec(&bundle) {
                        Ok(body) => (etag, Some(body)),
                        Err(err) => {
                            return send_failure(
                                stream,
                                HttpError::new(500, "bundle_failed", err.to_string()),
                            )
                        }
                    }
                }
            };
            let (etag, body) = prepared;
            return match body {
                Some(body) => http::respond(
                    stream,
                    200,
                    "application/json; charset=utf-8",
                    &body,
                    &[("ETag", &etag)],
                ),
                None => http::respond(
                    stream,
                    304,
                    "application/json; charset=utf-8",
                    &[],
                    &[("ETag", &etag)],
                ),
            };
        }
        ("POST", "/v1/store/state")
        | ("POST", "/v1/store/sync")
        | ("POST", "/v1/store/query")
        | ("POST", "/v1/store/sessions")
        | ("POST", "/v1/store/log") => {}
        (_, path) if path.starts_with("/v1/store/") => {
            return send_failure(
                stream,
                HttpError::new(405, "method_not_allowed", "Use POST"),
            )
        }
        _ => return send_failure(stream, HttpError::new(404, "not_found", "Not found")),
    }
    let content_type = head
        .headers
        .get("content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if content_type != "application/json" {
        return send_failure(
            stream,
            HttpError::new(415, "unsupported_media_type", "Send application/json"),
        );
    }
    let request = match http::read_body(stream, head, MAX_BODY) {
        Ok(request) => request,
        Err(error) => return send_failure(stream, error),
    };
    match route_store(ctx.core, &request) {
        Ok((status, value)) => http::send_json(stream, status, &value, &[]),
        Err(error) => send_failure(stream, error),
    }
}

fn refresh_local_store(core: &Core) -> Result<()> {
    let now = harnesser_core::util::now_unix();
    let mut last = LOCAL_REFRESH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(at) = *last {
        if now.saturating_sub(at) < LOCAL_REFRESH_SECS {
            return Ok(());
        }
    }
    *last = Some(now);
    let state_dir = &core.roots().state_dir;
    let mut store = activity_store::Store::open(&activity_store::path(state_dir))?;
    let database = usage::database(&core.roots().home);
    let limits = harnesser_core::settings::LogLimits::load(&core.roots().config_dir)?;
    activity::sync_to_store_with_limits(state_dir, &database, &mut store, now, limits)
}

fn open_store(core: &Core) -> Result<activity_store::Store> {
    activity_store::Store::open(&activity_store::path(&core.roots().state_dir))
}

fn prune_store(_core: &Core, store: &mut activity_store::Store) -> Result<()> {
    let now = harnesser_core::util::now_unix();
    let cutoff = now.saturating_sub(activity::RETENTION_DAYS * activity_store::DAY);
    store.prune_all_before(activity::HARNESS, cutoff)?;
    store.prune_all_before(&activity_store::boxes(activity::HARNESS), cutoff)?;
    Ok(())
}

fn store_failure(err: Error) -> HttpError {
    match &err {
        Error::InvalidInput(message)
            if message == "unknown session" || message == "session is not part of this profile" =>
        {
            HttpError::new(404, "not_found", message.clone())
        }
        _ => HttpError::new(500, "store_failed", err.to_string()),
    }
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> std::result::Result<T, HttpError> {
    serde_json::from_slice(body)
        .map_err(|err| HttpError::new(400, "invalid_request", format!("invalid request: {err}")))
}

fn route_store(core: &Core, request: &Request) -> std::result::Result<(u16, Value), HttpError> {
    match request.path.as_str() {
        "/v1/store/state" => {
            let body: SourceStateRequest = parse_body(&request.body)?;
            activity_store::validate_source(&body.source)
                .map_err(|err| HttpError::new(400, "invalid_source", err.to_string()))?;
            let store = open_store(core).map_err(store_failure)?;
            let mut response = store.source_state_response(&body).map_err(store_failure)?;
            response.log_limits = Some(
                harnesser_core::settings::LogLimits::load(&core.roots().config_dir)
                    .map_err(store_failure)?,
            );
            let value = serde_json::to_value(response)
                .map_err(|err| HttpError::new(500, "store_failed", err.to_string()))?;
            Ok((200, value))
        }
        "/v1/store/sync" => {
            let body: SyncRequest = parse_body(&request.body)?;
            if body.version != activity_store::STORE_SYNC_VERSION {
                return Err(HttpError::new(
                    400,
                    "unsupported_version",
                    format!("unsupported store sync version {}", body.version),
                ));
            }
            activity_store::validate_source(&body.source)
                .map_err(|err| HttpError::new(400, "invalid_source", err.to_string()))?;
            let _guard = STORE_APPLY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut store = open_store(core).map_err(store_failure)?;
            store.apply_sync(&body).map_err(store_failure)?;
            prune_store(core, &mut store).map_err(store_failure)?;
            Ok((200, json!({"ok": true, "source": body.source})))
        }
        "/v1/store/query" => {
            let body: BoardQueryRequest = parse_body(&request.body)?;
            let _ = refresh_local_store(core);
            let _guard = STORE_APPLY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut store = open_store(core).map_err(store_failure)?;
            prune_store(core, &mut store).map_err(store_failure)?;
            let result = store.board_query(&body).map_err(store_failure)?;
            let value = serde_json::to_value(result)
                .map_err(|err| HttpError::new(500, "store_failed", err.to_string()))?;
            Ok((200, value))
        }
        "/v1/store/sessions" => {
            let body: SessionsRequest = parse_body(&request.body)?;
            let _ = refresh_local_store(core);
            let _guard = STORE_APPLY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut store = open_store(core).map_err(store_failure)?;
            prune_store(core, &mut store).map_err(store_failure)?;
            let value = store
                .sessions_json(&body.harness, &body.profile, body.limit.unwrap_or(80))
                .map_err(store_failure)?;
            Ok((200, value))
        }
        "/v1/store/log" => {
            let body: LogRequest = parse_body(&request.body)?;
            let _ = refresh_local_store(core);
            let _guard = STORE_APPLY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut store = open_store(core).map_err(store_failure)?;
            prune_store(core, &mut store).map_err(store_failure)?;
            let value = store
                .session_log_json(&body.harness, &body.profile, &body.id)
                .map_err(store_failure)?;
            Ok((200, value))
        }
        _ => Err(HttpError::new(404, "not_found", "Not found")),
    }
}

#[derive(Clone, Debug)]
enum FetchedBundle {
    NotModified,
    Bundle {
        bundle: Bundle,
        etag: Option<String>,
    },
}

fn fetch_bundle(service: &Service, etag: Option<&str>) -> Result<FetchedBundle> {
    let url = service
        .url
        .as_deref()
        .ok_or_else(|| Error::InvalidInput("service has no url".into()))?;
    let token = service
        .token
        .as_deref()
        .ok_or_else(|| Error::InvalidInput("service has no token".into()))?;
    let endpoint = format!("{}/v1/profiles", url.trim_end_matches('/'));
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .max_idle_connections(0)
        .timeout_global(Some(Duration::from_secs(60)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut builder = ureq::http::Request::builder()
        .method("GET")
        .uri(&endpoint)
        .header("authorization", format!("Bearer {token}"));
    if let Some(etag) = etag {
        builder = builder.header("if-none-match", etag);
    }
    let request = builder
        .body(())
        .map_err(|err| Error::InvalidInput(format!("build bundle request: {err}")))?;
    let mut response = agent
        .run(request)
        .map_err(|err| Error::InvalidInput(format!("bundle request failed: {err}")))?;
    let status = response.status().as_u16();
    if status == 304 {
        return Ok(FetchedBundle::NotModified);
    }
    let response_etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY as u64)
        .read_to_string()
        .map_err(|err| Error::InvalidInput(format!("read bundle response: {err}")))?;
    if !(200..300).contains(&status) {
        let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
        let message = value["message"].as_str().unwrap_or("bundle failed");
        return Err(Error::InvalidInput(format!(
            "service rejected bundle (HTTP {status}): {message}"
        )));
    }
    let bundle: Bundle = serde_json::from_str(&text)
        .map_err(|err| Error::InvalidInput(format!("invalid bundle response: {err}")))?;
    if bundle.version != BUNDLE_VERSION {
        return Err(Error::InvalidInput(format!(
            "unsupported bundle version {}",
            bundle.version
        )));
    }
    Ok(FetchedBundle::Bundle {
        bundle,
        etag: response_etag,
    })
}

fn apply_bundle(core: &Core, bundle: &Bundle) -> Result<services::BundleReport> {
    let report = bundle.apply(core.roots())?;
    // Apply every profile in the bundle, not only files that changed in this
    // process, so a failed apply is retried on the next pull even though the
    // files already match.
    for id in bundle.profiles.keys() {
        if core.profile(id).is_ok() {
            core.apply(id, None, ApplyMode::Live)?;
        }
    }
    Ok(report)
}

fn pull_command(core: &Core, args: &[String], json: bool) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let service = services::get(&core.roots().config_dir, &name)?
        .ok_or_else(|| Error::InvalidInput(format!("service {name} is not configured")))?;
    require_url_token(&name, &service)?;
    let FetchedBundle::Bundle { bundle, .. } = fetch_bundle(&service, None)? else {
        return Err(Error::InvalidInput("service returned no bundle".into()));
    };
    let report = apply_bundle(core, &bundle)?;
    if json {
        crate::print_json(
            &json!({
                "service": name,
                "files_changed": report.files_changed,
                "profiles_changed": report.profiles_changed,
            }),
            vec![],
        )?;
    } else {
        println!(
            "pulled {name}: {} file(s) changed{}",
            report.files_changed,
            if report.profiles_changed.is_empty() {
                String::new()
            } else {
                format!(" ({})", report.profiles_changed.join(", "))
            }
        );
    }
    Ok(0)
}

fn watch_round(
    core: &Core,
    name: &str,
    service: &Service,
    etag: &mut Option<String>,
) -> Result<Option<services::BundleReport>> {
    require_url_token(name, service)?;
    match fetch_bundle(service, etag.as_deref())? {
        FetchedBundle::NotModified => Ok(None),
        FetchedBundle::Bundle { bundle, etag: next } => {
            let report = apply_bundle(core, &bundle)?;
            *etag = next;
            Ok(Some(report))
        }
    }
}

fn watch_cycle(core: &Core, name: &str, service: &Service, etag: &mut Option<String>) {
    match watch_round(core, name, service, etag) {
        Ok(Some(report)) => {
            println!(
                "pulled {name}: {} file(s) changed{}",
                report.files_changed,
                if report.profiles_changed.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", report.profiles_changed.join(", "))
                }
            );
            let _ = std::io::stdout().flush();
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("harn service watch {name}: {err}; retrying");
            let _ = std::io::stderr().flush();
        }
    }
    match crate::board_store::sync_linked(core, harnesser_core::util::now_unix()) {
        Ok(Some((source, rounds))) if rounds > 0 => {
            println!("pushed {source} activity: {rounds} request(s)");
            let _ = std::io::stdout().flush();
        }
        Ok(_) => {}
        Err(err) => {
            eprintln!("harn service watch {name}: activity store: {err}; retrying");
            let _ = std::io::stderr().flush();
        }
    }
}

fn watch(core: &Core, args: &[String]) -> Result<i32> {
    let name = word(args, 0, "service name")?;
    let service = services::get(&core.roots().config_dir, &name)?
        .ok_or_else(|| Error::InvalidInput(format!("service {name} is not configured")))?;
    require_url_token(&name, &service)?;
    let interval = flag_value(args, "--interval")?
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|_| Error::InvalidInput("--interval takes seconds".into()))?
        .unwrap_or(DEFAULT_INTERVAL)
        .max(1);
    let mut etag: Option<String> = None;
    loop {
        watch_cycle(core, &name, &service, &mut etag);
        thread::sleep(Duration::from_secs(interval));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Context;
    use harnesser_core::domain::{Inventory, Profile, RemovalReport};
    use harnesser_core::ports::{
        ApplyMode, ApplyReport, Harness, LaunchRequest, LaunchSpec, Plan, ReloadHint, ScanContext,
    };
    use harnesser_core::Roots;
    use harnesser_opencode::OpenCodeHarness;
    use harnesser_store::SourceStateRequest;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    fn temp_core(name: &str) -> (Core, PathBuf) {
        let home = std::env::temp_dir().join(format!(
            "harn-service-{name}-{}-{}",
            std::process::id(),
            harnesser_core::util::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let core = Core::new(Roots::for_home(&home), Box::new(OpenCodeHarness));
        (core, home)
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn raw_request(
        core: &Core,
        context: &Context,
        token: &str,
        raw: &str,
    ) -> (u16, HashMap<String, String>, String) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.write_all(raw.as_bytes()).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        handle_connection(server, core, context, token).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        (status, headers, body.to_string())
    }

    fn context(_core: &Core, port: u16) -> Context {
        Context::service(&format!("http://127.0.0.1:{port}"), "tok".into()).unwrap()
    }

    #[test]
    fn bind_and_link_use_the_all_profiles_v1_mode() {
        let (core, home) = temp_core("config");
        assert_eq!(
            bind(
                &core,
                &args(&[
                    "hub",
                    "--listen",
                    "127.0.0.1:0",
                    "--public-url",
                    "http://127.0.0.1:4321",
                ]),
                false
            )
            .unwrap(),
            0
        );
        let service = services::get(&core.roots().config_dir, "hub")
            .unwrap()
            .unwrap();
        assert!(service.is_all_profiles());
        assert_eq!(service.listen.as_deref(), Some("127.0.0.1:0"));
        assert_eq!(service.public_url.as_deref(), Some("http://127.0.0.1:4321"));
        assert_eq!(service.token.as_ref().unwrap().len(), 64);
        assert_eq!(
            link(
                &core,
                &args(&["hub", "http://127.0.0.1:4321", "--token", "tok"]),
                false
            )
            .unwrap(),
            0
        );
        let linked = services::get(&core.roots().config_dir, "hub")
            .unwrap()
            .unwrap();
        assert!(linked.is_all_profiles());
        assert_eq!(linked.url.as_deref(), Some("http://127.0.0.1:4321"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn service_bundle_requires_bearer_and_supports_etag_and_board_basic_auth() {
        let (core, home) = temp_core("http");
        std::fs::create_dir_all(&core.roots().catalog_dir).unwrap();
        std::fs::write(core.roots().catalog_dir.join("opencode.json"), "{}").unwrap();
        core.save_profile("server", &Profile::default()).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let context = context(&core, port);
        let host = format!("127.0.0.1:{port}");
        let health = raw_request(
            &core,
            &context,
            "tok",
            &format!("GET /health HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        assert_eq!(health.0, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&health.2).unwrap()["ok"],
            true
        );

        let denied = raw_request(
            &core,
            &context,
            "tok",
            &format!("GET /v1/profiles HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        assert_eq!(denied.0, 401);
        let bundle = raw_request(
            &core,
            &context,
            "tok",
            &format!(
                "GET /v1/profiles HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer tok\r\n\r\n"
            ),
        );
        assert_eq!(bundle.0, 200);
        assert!(bundle.1.contains_key("etag"));
        let etag = bundle.1.get("etag").unwrap();
        let parsed: Bundle = serde_json::from_str(&bundle.2).unwrap();
        assert_eq!(parsed.version, BUNDLE_VERSION);
        assert!(parsed.profiles.contains_key("server"));
        let not_modified = raw_request(
            &core,
            &context,
            "tok",
            &format!(
                "GET /v1/profiles HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer tok\r\nIf-None-Match: {etag}\r\n\r\n"
            ),
        );
        assert_eq!(not_modified.0, 304);

        let board_denied = raw_request(
            &core,
            &context,
            "tok",
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n"),
        );
        assert_eq!(board_denied.0, 401);
        assert!(board_denied.1.contains_key("www-authenticate"));
        let board_ok = raw_request(
            &core,
            &context,
            "tok",
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer tok\r\n\r\n"),
        );
        assert_eq!(board_ok.0, 200);
        assert!(board_ok.2.to_lowercase().contains("<!doctype html"));
        let basic_ok = raw_request(
            &core,
            &context,
            "tok",
            &format!("GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic YW55OnRvaw==\r\n\r\n"),
        );
        assert_eq!(basic_ok.0, 200);
        let wrong_host = raw_request(
            &core,
            &context,
            "tok",
            "GET / HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer tok\r\n\r\n",
        );
        assert_eq!(wrong_host.0, 403);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn store_routes_remain_on_the_same_listener() {
        let (core, home) = temp_core("store");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let context = context(&core, port);
        let host = format!("127.0.0.1:{port}");
        let body = serde_json::to_string(&SourceStateRequest {
            source: "laptop".into(),
            harnesses: vec!["opencode".into()],
            include_cached: false,
        })
        .unwrap();
        let response = raw_request(
            &core,
            &context,
            "tok",
            &format!(
                "POST /v1/store/state HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(response.0, 200);
        assert!(
            serde_json::from_str::<Value>(&response.2).unwrap()["harnesses"]["opencode"]
                .is_object()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn pull_mirrors_the_server_bundle_to_a_client_and_applies_profiles() {
        let (server, server_home) = temp_core("pull-server");
        std::fs::create_dir_all(&server.roots().catalog_dir).unwrap();
        std::fs::write(server.roots().catalog_dir.join("opencode.json"), "{}").unwrap();
        server.save_profile("server", &Profile::default()).unwrap();
        server.save_profile("minimal", &Profile::default()).unwrap();
        let overlay = server.roots().overlay_dir("server");
        std::fs::create_dir_all(overlay.join("agents")).unwrap();
        std::fs::write(overlay.join("AGENTS.md"), "server rules").unwrap();
        std::fs::write(overlay.join("agents/coder.md"), "agent").unwrap();
        let (client, client_home) = temp_core("pull-client");
        std::fs::create_dir_all(client.roots().catalog_dir.join("old")).unwrap();
        std::fs::write(client.roots().catalog_dir.join("old/stale.txt"), "old").unwrap();
        std::fs::create_dir_all(&client.roots().profiles_dir).unwrap();
        std::fs::write(
            client.roots().profiles_dir.join("old.json"),
            b"{\"harness\":\"opencode\"}\n",
        )
        .unwrap();
        std::fs::create_dir_all(client.roots().generated_dir("opencode", "server")).unwrap();
        std::fs::write(
            client
                .roots()
                .generated_dir("opencode", "server")
                .join("keep.json"),
            "generated",
        )
        .unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let context = context(&server, port);
        let url = format!("http://127.0.0.1:{port}");
        assert_eq!(
            link(&client, &args(&["hub", &url, "--token", "tok"]), false).unwrap(),
            0
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| {
            let server = &server;
            let context = &context;
            let stop_thread = stop.clone();
            let handle = scope.spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = handle_connection(stream, server, context, "tok");
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            assert_eq!(pull_command(&client, &args(&["hub"]), false).unwrap(), 0);
            stop.store(true, Ordering::Relaxed);
            handle.join().unwrap();
        });
        assert_eq!(
            std::fs::read(client.roots().profiles_dir.join("server.json")).unwrap(),
            std::fs::read(server.roots().profiles_dir.join("server.json")).unwrap()
        );
        assert!(!client.roots().profiles_dir.join("old.json").exists());
        assert!(!client.roots().catalog_dir.join("old/stale.txt").exists());
        assert_eq!(
            std::fs::read(client.roots().overlay_dir("server").join("AGENTS.md")).unwrap(),
            b"server rules"
        );
        assert!(client.roots().generated_dir("opencode", "server").is_dir());
        let _ = std::fs::remove_dir_all(&server_home);
        let _ = std::fs::remove_dir_all(&client_home);
    }

    struct FlakyHarness {
        applies: Arc<AtomicUsize>,
    }

    impl Harness for FlakyHarness {
        fn id(&self) -> &'static str {
            "opencode"
        }
        fn scan(&self, ctx: &ScanContext) -> Result<Inventory> {
            Ok(Inventory {
                harness: "opencode".into(),
                source_dir: ctx.config_dir.clone(),
                items: Vec::new(),
                warnings: Vec::new(),
            })
        }
        fn plan(
            &self,
            _profile: &Profile,
            _inventory: &Inventory,
            dest: &Path,
            _overlay_dir: Option<&Path>,
        ) -> Result<Plan> {
            Ok(Plan {
                profile_id: String::new(),
                harness: "opencode".into(),
                dest: dest.to_path_buf(),
                links: Vec::new(),
                files: Vec::new(),
                managed_dirs: Vec::new(),
                overrides: json!({}),
                warnings: Vec::new(),
            })
        }
        fn apply(&self, _plan: &Plan, _mode: ApplyMode) -> Result<ApplyReport> {
            let previous = self.applies.fetch_add(1, Ordering::SeqCst);
            if previous == 0 {
                return Err(Error::InvalidInput("transient apply failure".into()));
            }
            Ok(ApplyReport {
                changed: Vec::new(),
                warnings: Vec::new(),
                reload: ReloadHint::None,
            })
        }
        fn launch_spec(&self, _plan: &Plan, _request: &LaunchRequest) -> Result<LaunchSpec> {
            unreachable!()
        }
        fn remove(
            &self,
            _config_dir: &Path,
            _item: &harnesser_core::domain::Item,
            _backup_dir: &Path,
        ) -> Result<RemovalReport> {
            unreachable!()
        }
    }

    #[test]
    fn service_checks_auth_host_and_size_before_reading_bodies() {
        let (core, home) = temp_core("headers-first");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let context = context(&core, port);
        let host = format!("127.0.0.1:{port}");
        let unauthorized = raw_request(
            &core,
            &context,
            "tok",
            &format!(
                "POST /v1/store/state HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n"
            ),
        );
        assert_eq!(unauthorized.0, 401);
        let wrong_host = raw_request(
            &core,
            &context,
            "tok",
            "GET / HTTP/1.1\r\nHost: evil.example\r\nContent-Length: 100\r\n\r\n",
        );
        assert_eq!(wrong_host.0, 403);
        let too_large = raw_request(
            &core,
            &context,
            "tok",
            &format!(
                "POST /v1/store/state HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY + 1
            ),
        );
        assert_eq!(too_large.0, 413);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn watch_round_retries_apply_failures_and_uses_conditional_requests() {
        let (server, server_home) = temp_core("watch-server");
        server.save_profile("server", &Profile::default()).unwrap();
        let client_home = std::env::temp_dir().join(format!(
            "harn-service-watch-client-{}-{}",
            std::process::id(),
            harnesser_core::util::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&client_home);
        let applies = Arc::new(AtomicUsize::new(0));
        let client = Core::new(
            Roots::for_home(&client_home),
            Box::new(FlakyHarness {
                applies: applies.clone(),
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let context = context(&server, port);
        let url = format!("http://127.0.0.1:{port}");
        assert_eq!(
            link(&client, &args(&["hub", &url, "--token", "tok"]), false).unwrap(),
            0
        );
        let service = services::get(&client.roots().config_dir, "hub")
            .unwrap()
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let server = &server;
            let context = &context;
            let stop_thread = stop.clone();
            let handle = scope.spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = handle_connection(stream, server, context, "tok");
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            let mut etag = None;
            assert!(watch_round(&client, "hub", &service, &mut etag).is_err());
            assert_eq!(applies.load(Ordering::SeqCst), 1);
            assert!(etag.is_none());
            let report = watch_round(&client, "hub", &service, &mut etag)
                .unwrap()
                .unwrap();
            assert_eq!(applies.load(Ordering::SeqCst), 2);
            assert!(etag.is_some());
            assert_eq!(report.files_changed, 0);
            assert!(watch_round(&client, "hub", &service, &mut etag)
                .unwrap()
                .is_none());
            assert_eq!(applies.load(Ordering::SeqCst), 2);
            stop.store(true, Ordering::Relaxed);
            handle.join().unwrap();
        });
        let _ = std::fs::remove_dir_all(&server_home);
        let _ = std::fs::remove_dir_all(&client_home);
    }
}
