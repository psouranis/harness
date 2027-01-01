//! `harn board`: a localhost-only browser dashboard for profiles, live and
//! recent agent activity, and profile permission rules.

use crate::board_data::{self, RuleEdit};
use crate::http::{self, Head, HttpError, Request};
use harnesser_core::{util, Core, Error, OverlayKind, Result};
use harnesser_opencode::OpenCodeHarness;
use harnesser_pi::PiHarness;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HTML: &str = include_str!("board.html");
const MAX_BODY: usize = 16 * 1024;
/// Editor saves may carry a full 256 KiB text file inside JSON (escapes can
/// expand a byte up to six times) plus the other request fields.
const MAX_EDITOR_BODY: usize = board_data::MAX_EDITOR_BYTES * 6 + 16 * 1024;
const MAX_JOB_BODY: usize = board_data::MAX_INSTALL_SOURCE * 6 + 16 * 1024;
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub(crate) struct Context {
    local_hosts: BTreeSet<String>,
    local_origins: BTreeSet<String>,
    public_hosts: BTreeSet<String>,
    public_origins: BTreeSet<String>,
    auth: Option<String>,
    /// Browser writes, background jobs, and server bundle reads are
    /// serialized, so two edits with the same revision resolve to one success
    /// and one conflict.
    pub(crate) writes: Arc<Mutex<()>>,
    jobs: Arc<Mutex<JobState>>,
}

impl Context {
    fn local(host: String, origin: String) -> Self {
        Self {
            local_hosts: BTreeSet::from([host]),
            local_origins: BTreeSet::from([origin]),
            public_hosts: BTreeSet::new(),
            public_origins: BTreeSet::new(),
            auth: None,
            writes: Arc::new(Mutex::new(())),
            jobs: Arc::new(Mutex::new(JobState::default())),
        }
    }

    pub(crate) fn service(public_url: &str, token: String) -> Result<Self> {
        let uri: ureq::http::Uri = public_url
            .parse()
            .map_err(|_| Error::InvalidInput("public URL is not valid".into()))?;
        let scheme = uri.scheme_str().unwrap_or("");
        if scheme != "http" && scheme != "https" {
            return Err(Error::InvalidInput(
                "public URL must start with http:// or https://".into(),
            ));
        }
        let authority = uri.authority().map(|value| value.as_str()).unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return Err(Error::InvalidInput("public URL must name a host".into()));
        }
        let path = uri.path();
        if !path.is_empty() && path != "/" {
            return Err(Error::InvalidInput(
                "public URL must not contain a path".into(),
            ));
        }
        let public_origin = format!("{scheme}://{authority}");
        Ok(Self {
            local_hosts: BTreeSet::new(),
            local_origins: BTreeSet::new(),
            public_hosts: BTreeSet::from([authority.to_string()]),
            public_origins: BTreeSet::from([public_origin]),
            auth: Some(token),
            writes: Arc::new(Mutex::new(())),
            jobs: Arc::new(Mutex::new(JobState::default())),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
struct JobView {
    id: u64,
    action: String,
    profile: String,
    label: String,
    status: String,
    started_at: u64,
    finished_at: Option<u64>,
    result: Option<Value>,
    error: Option<String>,
}

#[derive(Default)]
struct JobState {
    next_id: u64,
    current: Option<JobView>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleRequest {
    profile: String,
    revision: u64,
    agent: String,
    disabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleItemRequest {
    profile: String,
    revision: u64,
    kind: String,
    id: String,
    disabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloneRequest {
    source: String,
    revision: u64,
    new_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameRequest {
    profile: String,
    revision: u64,
    new_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileRevisionRequest {
    profile: String,
    revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderRequest {
    profile: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingRequest {
    profile: String,
    revision: u64,
    #[serde(default)]
    agent: Option<String>,
    key: String,
    #[serde(default)]
    raw: Option<String>,
    #[serde(default)]
    remove: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinRequest {
    profile: String,
    revision: u64,
    plugin: String,
    pin: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetRequest {
    profile: String,
    revision: u64,
    kind: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditorSaveRequest {
    profile: String,
    revision: u64,
    target: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    hash: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrimRequest {
    profile: String,
    revision: u64,
    items: Vec<board_data::TrimItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepRequest {
    profile: String,
    revision: u64,
    skill: String,
    keep: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AlertRequest {
    profile: String,
    revision: u64,
    alert: Option<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceRemoveRequest {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogLimitsRequest {
    max_messages: u64,
    max_sessions: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobRequest {
    profile: String,
    action: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    plugin: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    from_catalog: bool,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    full: bool,
}

/// Serve the dashboard on 127.0.0.1 until interrupted.
pub fn serve(core: &Core, port: u16) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|err| Error::io(format!("bind 127.0.0.1:{port}"), err))?;
    let addr = listener
        .local_addr()
        .map_err(|err| Error::io("read board address", err))?;
    let host = format!("127.0.0.1:{}", addr.port());
    let origin = format!("http://{host}");
    let url = format!("{origin}/");
    println!("harn board: {url}");
    println!("Local only. Ctrl-C stops the board.");
    let _ = std::io::stdout().flush();
    let context = Context::local(host, origin);
    serve_listener(core, listener, &context)
}

pub(crate) fn serve_listener(core: &Core, listener: TcpListener, context: &Context) -> Result<()> {
    std::thread::scope(|scope| -> Result<()> {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    scope.spawn(move || {
                        let _ = handle_request(stream, core, context);
                    });
                }
                Err(err) => return Err(Error::io("accept board connection", err)),
            }
        }
        Ok(())
    })
}

fn max_body_for_path(path: &str) -> usize {
    if path == "/api/editor/save" {
        MAX_EDITOR_BODY
    } else if path == "/api/jobs" {
        MAX_JOB_BODY
    } else {
        MAX_BODY
    }
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        if pad > 2 || chunk[..4 - pad].contains(&b'=') {
            return None;
        }
        let mut block = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            let value = if *byte == b'=' {
                0
            } else {
                let value = value(*byte)?;
                if index < 4 - pad && value > 63 {
                    return None;
                }
                value
            };
            block = (block << 6) | u32::from(value);
        }
        let decoded = [
            ((block >> 16) & 0xff) as u8,
            ((block >> 8) & 0xff) as u8,
            (block & 0xff) as u8,
        ];
        out.extend_from_slice(&decoded[..3 - pad]);
    }
    Some(out)
}

fn check_board_auth(
    ctx: &Context,
    headers: &HashMap<String, String>,
) -> std::result::Result<(), HttpError> {
    let Some(token) = &ctx.auth else {
        return Ok(());
    };
    let given = headers
        .get("authorization")
        .map(String::as_str)
        .unwrap_or("");
    let Some((scheme, value)) = given.split_once(' ') else {
        return Err(HttpError::new(
            401,
            "unauthorized",
            "Authentication required",
        ));
    };
    let ok = if scheme.eq_ignore_ascii_case("bearer") {
        harnesser_core::services::constant_time_eq(value.trim(), token)
    } else if scheme.eq_ignore_ascii_case("basic") {
        base64_decode(value.trim())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| {
                text.split_once(':')
                    .map(|(_, password)| password.to_string())
            })
            .is_some_and(|password| harnesser_core::services::constant_time_eq(&password, token))
    } else {
        false
    };
    if ok {
        Ok(())
    } else {
        Err(HttpError::new(
            401,
            "unauthorized",
            "Authentication required",
        ))
    }
}

fn allowed_host(ctx: &Context, value: &str, loopback: bool) -> bool {
    ctx.public_hosts.contains(value) || (loopback && ctx.local_hosts.contains(value))
}

fn allowed_origin(ctx: &Context, value: &str, loopback: bool) -> bool {
    ctx.public_origins.contains(value) || (loopback && ctx.local_origins.contains(value))
}

fn handle_head(
    mut stream: TcpStream,
    core: &Core,
    ctx: &Context,
    head: Head,
    loopback: bool,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let host = head.headers.get("host").map(String::as_str).unwrap_or("");
    if !allowed_host(ctx, host, loopback) {
        return http::send_http_error(
            &mut stream,
            HttpError::new(403, "forbidden", "Invalid Host header"),
        );
    }
    if let Some(origin) = head.headers.get("origin") {
        if !allowed_origin(ctx, origin, loopback) {
            return http::send_http_error(
                &mut stream,
                HttpError::new(403, "forbidden", "Invalid Origin header"),
            );
        }
    }
    let is_api = head.path.starts_with("/api/");
    if is_api && head.method == "POST" && !head.headers.contains_key("origin") {
        return http::send_http_error(
            &mut stream,
            HttpError::new(403, "forbidden", "Missing Origin header"),
        );
    }
    if let Err(error) = check_board_auth(ctx, &head.headers) {
        let extra = if error.status == 401 {
            vec![("WWW-Authenticate", "Basic realm=\"harn\"")]
        } else {
            Vec::new()
        };
        return http::send_json_error(&mut stream, &error, &extra);
    }
    let max_body = max_body_for_path(&head.path);
    let request = match http::read_body(&mut stream, head, max_body) {
        Ok(request) => request,
        Err(error) => return http::send_http_error(&mut stream, error),
    };
    handle_parsed(&mut stream, core, ctx, &request)
}

fn send_error(stream: &mut TcpStream, error: &Error) -> std::io::Result<()> {
    let (status, code, message) = match error {
        Error::ProfileNotFound(_) => (404, "not_found", error.to_string()),
        Error::InvalidProfileId(_) => (400, "invalid_profile", error.to_string()),
        Error::InvalidProfile { .. } => (400, "invalid_profile", error.to_string()),
        Error::InvalidInput(_) => (400, "invalid_input", error.to_string()),
        Error::Conflict(_) => (409, "conflict", error.to_string()),
        Error::Locked(_) => (423, "locked", error.to_string()),
        _ => (
            500,
            "internal",
            "Could not complete the request".to_string(),
        ),
    };
    http::send_json(
        stream,
        status,
        &json!({ "error": code, "message": message }),
        &[],
    )
}

fn require_json(request: &Request) -> std::result::Result<(), HttpError> {
    let content_type = request
        .headers
        .get("content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if content_type != "application/json" {
        return Err(HttpError::new(
            415,
            "unsupported_media_type",
            "Send application/json",
        ));
    }
    Ok(())
}

fn query_profile(request: &Request) -> std::result::Result<String, HttpError> {
    request
        .query
        .get("profile")
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| HttpError::new(400, "bad_request", "Missing profile parameter"))
}

fn parse_days(request: &Request) -> std::result::Result<u64, HttpError> {
    match request.query.get("days") {
        None => Ok(30),
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|days| (1..=365).contains(days))
            .ok_or_else(|| HttpError::new(400, "bad_request", "days takes 1 to 365")),
    }
}

fn start_job(
    core: &Core,
    ctx: &Context,
    request: JobRequest,
) -> std::result::Result<Value, FlowError> {
    let profile = request.profile;
    core.profile(&profile).map_err(FlowError::Core)?;
    let action = request.action;
    let kind = match action.as_str() {
        "measure" => board_data::JobKind::Measure,
        "verify" => board_data::JobKind::Verify,
        "agent-prompt" => {
            let agent = request.agent.unwrap_or_default();
            if agent.is_empty() {
                return Err(FlowError::Core(Error::InvalidInput("missing agent".into())));
            }
            board_data::JobKind::AgentPrompt(agent)
        }
        "plugin-text" => {
            let plugin = request.plugin.unwrap_or_default();
            if plugin.is_empty() {
                return Err(FlowError::Core(Error::InvalidInput(
                    "missing plugin".into(),
                )));
            }
            board_data::JobKind::PluginText(plugin)
        }
        "prompt-latest" => board_data::JobKind::LatestPrompt(request.full),
        "overlay-install" => {
            let raw = request.kind.unwrap_or_default();
            let kind = OverlayKind::parse(&raw).ok_or_else(|| {
                FlowError::Core(Error::InvalidInput(format!("unknown overlay kind: {raw}")))
            })?;
            let source = request.source.unwrap_or_default().trim().to_string();
            let name = request
                .name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            board_data::JobKind::OverlayInstall(board_data::InstallArguments {
                kind,
                source,
                name,
                replace: request.replace,
                from_catalog: request.from_catalog,
            })
        }
        "overlay-update" => {
            let kind = match request
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                Some(raw) => Some(OverlayKind::parse(raw).ok_or_else(|| {
                    FlowError::Core(Error::InvalidInput(format!("unknown overlay kind: {raw}")))
                })?),
                None => None,
            };
            let id = request
                .id
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            board_data::JobKind::OverlayUpdate { kind, id }
        }
        other => {
            return Err(FlowError::Core(Error::InvalidInput(format!(
                "unknown job action: {other}"
            ))))
        }
    };
    let label = board_data::validate_job_request(core, &profile, &kind).map_err(FlowError::Core)?;
    let (id, view, kind) = {
        let mut state = ctx
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(current) = &state.current {
            if current.status == "running" {
                return Err(FlowError::Core(Error::Conflict(format!(
                    "a job is already running: {}",
                    current.label
                ))));
            }
        }
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let view = JobView {
            id,
            action: action.clone(),
            profile: profile.clone(),
            label,
            status: "running".to_string(),
            started_at: util::now_unix(),
            finished_at: None,
            result: None,
            error: None,
        };
        state.current = Some(view.clone());
        (id, view, kind)
    };
    let jobs = ctx.jobs.clone();
    let writes = ctx.writes.clone();
    let roots = core.roots().clone();
    let job_profile = profile.clone();
    std::thread::spawn(move || {
        let _write = writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let core =
                Core::with_harnesses(roots, vec![Box::new(OpenCodeHarness), Box::new(PiHarness)])?;
            board_data::run_job(&core, &job_profile, &kind)
        }))
        .unwrap_or_else(|_| Err(Error::InvalidInput("job stopped unexpectedly".into())));
        let mut state = jobs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(job) = state.current.as_mut().filter(|job| job.id == id) {
            job.finished_at = Some(util::now_unix());
            match outcome {
                Ok(value) => {
                    job.status = "done".to_string();
                    job.result = Some(value);
                }
                Err(err) => {
                    job.status = "error".to_string();
                    job.error = Some(board_data::job_error_message(&err));
                }
            }
        }
    });
    Ok(json!({ "job": view }))
}

fn handle_request(mut stream: TcpStream, core: &Core, ctx: &Context) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let head = match http::read_head(&mut stream) {
        Ok(head) => head,
        Err(error) => return http::send_http_error(&mut stream, error),
    };
    handle_head(stream, core, ctx, head, true)
}

pub(crate) fn handle_service_head(
    stream: TcpStream,
    core: &Core,
    ctx: &Context,
    head: Head,
    loopback: bool,
) -> std::io::Result<()> {
    handle_head(stream, core, ctx, head, loopback)
}

fn handle_parsed(
    stream: &mut TcpStream,
    core: &Core,
    ctx: &Context,
    request: &Request,
) -> std::io::Result<()> {
    let is_api = request.path.starts_with("/api/");
    let _write = (is_api && request.method == "POST").then(|| {
        ctx.writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    });

    if request.path == "/" || request.path == "/index.html" {
        if request.method != "GET" {
            return http::send_http_error(
                stream,
                HttpError::new(405, "method_not_allowed", "Use GET"),
            );
        }
        return http::respond(
            stream,
            200,
            "text/html; charset=utf-8",
            HTML.as_bytes(),
            &[("Content-Security-Policy", CSP)],
        );
    }

    let known_path = matches!(
        request.path.as_str(),
        "/api/profiles"
            | "/api/board"
            | "/api/permissions"
            | "/api/agents/toggle"
            | "/api/inventory"
            | "/api/items/toggle"
            | "/api/items/remove"
            | "/api/plugins/pin"
            | "/api/profile/clone"
            | "/api/profile/rename"
            | "/api/profile/delete"
            | "/api/doctor"
            | "/api/folder/link"
            | "/api/settings"
            | "/api/settings/set"
            | "/api/logs/limits"
            | "/api/services"
            | "/api/services/save"
            | "/api/services/remove"
            | "/api/overlay"
            | "/api/overlay/remove"
            | "/api/changes"
            | "/api/editor"
            | "/api/editor/save"
            | "/api/usage"
            | "/api/sessions"
            | "/api/session"
            | "/api/usage/trim"
            | "/api/usage/keep"
            | "/api/usage/alert"
            | "/api/prompt"
            | "/api/prompt/file"
            | "/api/search"
            | "/api/job"
            | "/api/jobs"
    );
    if !known_path {
        return http::send_http_error(stream, HttpError::new(404, "not_found", "Not found"));
    }
    let result: std::result::Result<Value, FlowError> =
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/profiles") => {
                let folder =
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                board_data::profiles(core, &folder).map_err(FlowError::Core)
            }
            ("GET", "/api/board") => (|| {
                let profile = query_profile(request)?;
                let days = parse_days(request)?;
                board_data::snapshot(core, &profile, days, util::now_unix())
                    .map_err(FlowError::Core)
            })(),
            ("GET", "/api/permissions") => (|| {
                let profile = query_profile(request)?;
                board_data::permissions(core, &profile).map_err(FlowError::Core)
            })(),
            ("POST", "/api/agents/toggle") => (|| {
                require_json(request)?;
                let body: ToggleRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid toggle request")
                })?;
                board_data::toggle_agent(
                    core,
                    &body.profile,
                    body.revision,
                    &body.agent,
                    body.disabled,
                )
                .map_err(FlowError::Core)
            })(),
            ("POST", "/api/permissions") => (|| {
                require_json(request)?;
                let edit: RuleEdit = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid rule request"))?;
                board_data::apply_rule_edit(core, edit).map_err(FlowError::Core)
            })(),
            ("GET", "/api/inventory") => (|| {
                let profile = query_profile(request)?;
                board_data::inventory_view(core, &profile).map_err(FlowError::Core)
            })(),
            ("POST", "/api/items/toggle") => (|| {
                require_json(request)?;
                let body: ToggleItemRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid item request"))?;
                board_data::toggle_item(
                    core,
                    &body.profile,
                    body.revision,
                    &body.kind,
                    &body.id,
                    body.disabled,
                )
                .map_err(FlowError::Core)
            })(),
            ("POST", "/api/items/remove") => (|| {
                require_json(request)?;
                let body: AssetRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid remove request")
                })?;
                board_data::remove_asset(core, &body.profile, body.revision, &body.kind, &body.id)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/plugins/pin") => (|| {
                require_json(request)?;
                let body: PinRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid pin request"))?;
                board_data::pin_plugin(core, &body.profile, body.revision, &body.plugin, body.pin)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/profile/clone") => (|| {
                require_json(request)?;
                let body: CloneRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid clone request"))?;
                board_data::clone_profile_action(core, &body.source, body.revision, &body.new_id)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/profile/rename") => (|| {
                require_json(request)?;
                let body: RenameRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid rename request")
                })?;
                board_data::rename_profile_action(core, &body.profile, body.revision, &body.new_id)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/profile/delete") => (|| {
                require_json(request)?;
                let body: ProfileRevisionRequest =
                    serde_json::from_slice(&request.body).map_err(|_| {
                        HttpError::new(400, "invalid_request", "Invalid delete request")
                    })?;
                board_data::delete_profile_action(core, &body.profile, body.revision)
                    .map_err(FlowError::Core)
            })(),
            ("GET", "/api/doctor") => (|| {
                let profile = query_profile(request)?;
                board_data::doctor_view(core, &profile).map_err(FlowError::Core)
            })(),
            ("POST", "/api/folder/link") => (|| {
                require_json(request)?;
                let body: FolderRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid folder request")
                })?;
                let folder = std::env::current_dir().map_err(|_| {
                    FlowError::Http(HttpError::new(500, "internal", "No current folder"))
                })?;
                board_data::folder_link_action(core, &body.profile, &body.action, &folder)
                    .map_err(FlowError::Core)
            })(),
            ("GET", "/api/settings") => (|| {
                let profile = query_profile(request)?;
                let agent = request
                    .query
                    .get("agent")
                    .map(String::as_str)
                    .filter(|value| !value.is_empty());
                board_data::settings_view(core, &profile, agent).map_err(FlowError::Core)
            })(),
            ("POST", "/api/settings/set") => (|| {
                require_json(request)?;
                let body: SettingRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid setting request")
                })?;
                board_data::set_setting(
                    core,
                    &body.profile,
                    body.revision,
                    body.agent.as_deref().filter(|value| !value.is_empty()),
                    &body.key,
                    body.raw.as_deref(),
                    body.remove,
                )
                .map_err(FlowError::Core)
            })(),
            ("GET", "/api/overlay") => (|| {
                let profile = query_profile(request)?;
                board_data::overlay_view(core, &profile).map_err(FlowError::Core)
            })(),
            ("GET", "/api/changes") => (|| {
                let profile = query_profile(request)?;
                board_data::changes_view(core, &profile).map_err(FlowError::Core)
            })(),
            ("GET", "/api/services") => board_data::services_view(core).map_err(FlowError::Core),
            ("POST", "/api/services/save") => (|| {
                require_json(request)?;
                let body: board_data::ServiceInput = serde_json::from_slice(&request.body)
                    .map_err(|_| {
                        HttpError::new(400, "invalid_request", "Invalid service request")
                    })?;
                board_data::save_service(core, body).map_err(FlowError::Core)
            })(),
            ("POST", "/api/services/remove") => (|| {
                require_json(request)?;
                let body: ServiceRemoveRequest =
                    serde_json::from_slice(&request.body).map_err(|_| {
                        HttpError::new(400, "invalid_request", "Invalid service request")
                    })?;
                board_data::remove_service(core, &body.name).map_err(FlowError::Core)
            })(),
            ("GET", "/api/logs/limits") => {
                board_data::log_limits_view(core).map_err(FlowError::Core)
            }
            ("POST", "/api/logs/limits") => (|| {
                require_json(request)?;
                let body: LogLimitsRequest =
                    serde_json::from_slice(&request.body).map_err(|_| {
                        HttpError::new(400, "invalid_request", "Invalid log limits request")
                    })?;
                board_data::set_log_limits(core, body.max_messages, body.max_sessions)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/overlay/remove") => (|| {
                require_json(request)?;
                let body: AssetRequest = serde_json::from_slice(&request.body).map_err(|_| {
                    HttpError::new(400, "invalid_request", "Invalid overlay remove request")
                })?;
                board_data::overlay_remove(core, &body.profile, body.revision, &body.kind, &body.id)
                    .map_err(FlowError::Core)
            })(),
            ("GET", "/api/editor") => (|| {
                let profile = query_profile(request)?;
                let target = request
                    .query
                    .get("target")
                    .map(String::as_str)
                    .unwrap_or("profile");
                let kind = request.query.get("kind").map(String::as_str);
                let id = request.query.get("id").map(String::as_str);
                board_data::editor_read(core, &profile, target, kind, id).map_err(FlowError::Core)
            })(),
            ("POST", "/api/editor/save") => (|| {
                require_json(request)?;
                let body: EditorSaveRequest =
                    serde_json::from_slice(&request.body).map_err(|_| {
                        HttpError::new(400, "invalid_request", "Invalid editor save request")
                    })?;
                board_data::editor_save(
                    core,
                    &body.profile,
                    body.revision,
                    &body.target,
                    body.kind.as_deref(),
                    body.id.as_deref(),
                    &body.hash,
                    &body.content,
                )
                .map_err(FlowError::Core)
            })(),
            ("GET", "/api/usage") => (|| {
                let profile = query_profile(request)?;
                let scope = request
                    .query
                    .get("scope")
                    .map(String::as_str)
                    .unwrap_or("profile");
                let days = parse_days(request)?;
                board_data::usage_view(core, &profile, scope, days).map_err(FlowError::Core)
            })(),
            ("POST", "/api/usage/trim") => (|| {
                require_json(request)?;
                let body: TrimRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid trim request"))?;
                board_data::apply_trim(core, &body.profile, body.revision, &body.items)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/usage/keep") => (|| {
                require_json(request)?;
                let body: KeepRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid keep request"))?;
                board_data::keep_skill(core, &body.profile, body.revision, &body.skill, body.keep)
                    .map_err(FlowError::Core)
            })(),
            ("POST", "/api/usage/alert") => (|| {
                require_json(request)?;
                let body: AlertRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid alert request"))?;
                board_data::set_alert(core, &body.profile, body.revision, body.alert)
                    .map_err(FlowError::Core)
            })(),
            ("GET", "/api/prompt") => (|| {
                let profile = query_profile(request)?;
                board_data::prompt_view(core, &profile, util::now_unix()).map_err(FlowError::Core)
            })(),
            ("GET", "/api/search") => (|| {
                let profile = query_profile(request)?;
                let query = request
                    .query
                    .get("q")
                    .map(String::as_str)
                    .unwrap_or_default();
                board_data::search_view(core, &profile, query).map_err(FlowError::Core)
            })(),
            ("GET", "/api/sessions") => (|| {
                let profile = query_profile(request)?;
                board_data::sessions(core, &profile).map_err(FlowError::Core)
            })(),
            ("GET", "/api/session") => (|| {
                let profile = query_profile(request)?;
                let id = request
                    .query
                    .get("id")
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| HttpError::new(400, "bad_request", "Missing id parameter"))?;
                board_data::session_log(core, &profile, id).map_err(FlowError::Core)
            })(),
            ("GET", "/api/prompt/file") => (|| {
                let profile = query_profile(request)?;
                let key = request
                    .query
                    .get("key")
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| HttpError::new(400, "bad_request", "Missing key parameter"))?;
                board_data::prompt_file_read(core, &profile, key).map_err(FlowError::Core)
            })(),
            ("GET", "/api/job") => (|| {
                let wanted = match request.query.get("id").map(String::as_str) {
                    Some(raw) if !raw.is_empty() => Some(
                        raw.parse::<u64>()
                            .map_err(|_| HttpError::new(400, "bad_request", "Invalid job id"))?,
                    ),
                    _ => None,
                };
                let state = ctx
                    .jobs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let job = match (wanted, &state.current) {
                    (Some(id), Some(job)) if job.id == id => Some(job.clone()),
                    (None, Some(job)) => Some(job.clone()),
                    _ => None,
                };
                drop(state);
                Ok(json!({ "job": job }))
            })(),
            ("POST", "/api/jobs") => (|| {
                require_json(request)?;
                let body: JobRequest = serde_json::from_slice(&request.body)
                    .map_err(|_| HttpError::new(400, "invalid_request", "Invalid job request"))?;
                start_job(core, ctx, body)
            })(),
            _ => {
                return http::send_http_error(
                    stream,
                    HttpError::new(405, "method_not_allowed", "Method not allowed"),
                )
            }
        };
    match result {
        Ok(value) => http::send_json(stream, 200, &value, &[]),
        Err(FlowError::Http(error)) => http::send_http_error(stream, error),
        Err(FlowError::Core(error)) => send_error(stream, &error),
    }
}

enum FlowError {
    Http(HttpError),
    Core(Error),
}

impl From<HttpError> for FlowError {
    fn from(error: HttpError) -> Self {
        Self::Http(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harnesser_core::domain::{
        Inventory, Item, ItemKind, PermissionEffect, PermissionRule, Profile, RemovalReport, Source,
    };
    use harnesser_core::ports::{
        ApplyMode, ApplyReport, Harness, LaunchRequest, LaunchSpec, Plan, ReloadHint, ScanContext,
    };
    use harnesser_core::Roots;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::path::{Path, PathBuf};

    struct TestHarness;

    impl Harness for TestHarness {
        fn id(&self) -> &'static str {
            "opencode"
        }
        fn scan(&self, _ctx: &ScanContext) -> Result<Inventory> {
            Ok(Inventory {
                harness: "opencode".into(),
                source_dir: PathBuf::from("/tmp/harn-board-catalog"),
                items: vec![Item {
                    id: "coder".into(),
                    kind: ItemKind::Agent,
                    name: "coder".into(),
                    description: "Local coder".into(),
                    source: Source::Builtin,
                    path: None,
                    policy: None,
                    detail: Some("mode subagent · model local/qwen4".into()),
                    shadows_catalog: false,
                }],
                warnings: vec![],
            })
        }
        fn plan(
            &self,
            _profile: &Profile,
            _inventory: &Inventory,
            dest: &Path,
            _overlay: Option<&Path>,
        ) -> Result<Plan> {
            Ok(Plan {
                profile_id: String::new(),
                harness: "opencode".into(),
                dest: dest.to_path_buf(),
                links: vec![],
                files: vec![],
                managed_dirs: vec![],
                overrides: json!({}),
                warnings: vec![],
            })
        }
        fn apply(&self, _plan: &Plan, _mode: ApplyMode) -> Result<ApplyReport> {
            Ok(ApplyReport {
                changed: vec![],
                warnings: vec![],
                reload: ReloadHint::None,
            })
        }
        fn launch_spec(&self, _plan: &Plan, _request: &LaunchRequest) -> Result<LaunchSpec> {
            unreachable!()
        }
        fn supports(&self, _capability: harnesser_core::ports::Capability) -> bool {
            true
        }
        fn remove(
            &self,
            _config_dir: &Path,
            _item: &Item,
            _backup_dir: &Path,
        ) -> Result<RemovalReport> {
            unreachable!()
        }
    }

    fn temp_core(name: &str) -> (Core, PathBuf) {
        let home = std::env::temp_dir().join(format!(
            "harn-board-{name}-{}-{}",
            std::process::id(),
            util::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let core = Core::new(Roots::for_home(&home), Box::new(TestHarness));
        (core, home)
    }

    fn context() -> Context {
        Context::local("127.0.0.1:4321".into(), "http://127.0.0.1:4321".into())
    }

    fn request(core: &Core, ctx: &Context, raw: &str) -> (u16, String) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.write_all(raw.as_bytes()).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        handle_request(server, core, ctx).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    fn get(_ctx: &Context, path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: {}\r\n\r\n", "127.0.0.1:4321")
    }

    fn post(_ctx: &Context, path: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            "127.0.0.1:4321", "http://127.0.0.1:4321", body.len()
        )
    }

    fn body_json(body: &str) -> Value {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn static_page_is_local_and_api_checks_host_and_paths() {
        let (core, home) = temp_core("auth");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(
            &core,
            &ctx,
            &format!("GET / HTTP/1.1\r\nHost: {}\r\n\r\n", "127.0.0.1:4321"),
        );
        assert_eq!(status, 200);
        assert!(body.to_lowercase().contains("<!doctype html"));

        let (status, body) = request(
            &core,
            &ctx,
            &format!(
                "GET /api/profiles HTTP/1.1\r\nHost: {}\r\n\r\n",
                "127.0.0.1:4321"
            ),
        );
        assert_eq!(status, 200);
        assert_eq!(body_json(&body)["profiles"][0]["id"], "default");
        let (status, _) = request(
            &core,
            &ctx,
            "GET /api/profiles HTTP/1.1\r\nHost: evil.example\r\n\r\n",
        );
        assert_eq!(status, 403);

        let (status, _) = request(
            &core,
            &ctx,
            &format!(
                "GET /../etc/passwd HTTP/1.1\r\nHost: {}\r\n\r\n",
                "127.0.0.1:4321"
            ),
        );
        assert_eq!(status, 404);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn writes_need_origin_json_and_are_bounded() {
        let (core, home) = temp_core("writes");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/permissions?profile=default"));
        assert_eq!(status, 200);
        let revision = body_json(&body)["revision"].as_u64().unwrap();

        let no_origin = format!(
            "POST /api/permissions HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}",
            "127.0.0.1:4321"
        );
        let (status, _) = request(&core, &ctx, &no_origin);
        assert_eq!(status, 403);

        let bad_origin = format!(
            "POST /api/permissions HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}",
            "127.0.0.1:4321"
        );
        let (status, _) = request(&core, &ctx, &bad_origin);
        assert_eq!(status, 403);

        let wrong_type = format!(
            "POST /api/permissions HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{{}}",
            "127.0.0.1:4321", "http://127.0.0.1:4321"
        );
        let (status, _) = request(&core, &ctx, &wrong_type);
        assert_eq!(status, 415);

        let huge = format!(
            "POST /api/permissions HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: 99999\r\n\r\n",
            "127.0.0.1:4321", "http://127.0.0.1:4321"
        );
        let (status, _) = request(&core, &ctx, &huge);
        assert_eq!(status, 413);

        let (status, _) = request(
            &core,
            &ctx,
            &format!(
                "GET /api/permissions HTTP/1.1\r\nHost: {}\r\n\r\n",
                "127.0.0.1:4321"
            ),
        );
        assert_eq!(status, 400);

        let _ = revision;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rule_editor_adds_edits_moves_deletes_and_rejects_conflicts() {
        let (core, home) = temp_core("rules");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/permissions?profile=default"));
        assert_eq!(status, 200);
        let first = body_json(&body);
        let revision1 = first["revision"].as_u64().unwrap();
        assert!(first["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["id"] == "shell"));

        let set = |revision: u64, original: Value, rule: Value| {
            json!({
                "op": "set",
                "profile": "default",
                "revision": revision,
                "original": original,
                "rule": rule,
            })
            .to_string()
        };
        let body1 = set(
            revision1,
            Value::Null,
            json!({"action": "shell", "resource": "git *", "effect": "allow"}),
        );
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &body1));
        assert_eq!(status, 200, "{reply}");
        let reply1 = body_json(&reply);
        let revision2 = reply1["revision"].as_u64().unwrap();
        assert_eq!(reply1["rules"][0]["resource"], "git *");

        let body2 = set(
            revision2,
            Value::Null,
            json!({"action": "shell", "resource": "*", "effect": "ask"}),
        );
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &body2));
        assert_eq!(status, 200, "{reply}");
        let reply2 = body_json(&reply);
        let revision3 = reply2["revision"].as_u64().unwrap();
        assert_eq!(reply2["rules"][0]["resource"], "*");
        assert_eq!(reply2["rules"][1]["resource"], "git *");

        // Moving and editing keeps the rule list valid and ordered.
        let body3 = set(
            revision3,
            json!({"action": "shell", "resource": "git *"}),
            json!({"action": "shell", "resource": "git status", "effect": "deny"}),
        );
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &body3));
        assert_eq!(status, 200, "{reply}");
        let reply3 = body_json(&reply);
        let revision4 = reply3["revision"].as_u64().unwrap();
        assert_eq!(reply3["rules"].as_array().unwrap().len(), 2);
        assert_eq!(reply3["rules"][1]["resource"], "git status");
        assert_eq!(reply3["rules"][1]["effect"], "deny");

        // A stale revision changes nothing.
        let stale = set(
            revision1,
            Value::Null,
            json!({"action": "shell", "resource": "rm *", "effect": "deny"}),
        );
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &stale));
        assert_eq!(status, 409, "{reply}");
        assert_eq!(core.profile("default").unwrap().permissions.len(), 2);

        // Missing original and delete of a missing rule are conflicts.
        let missing = set(
            revision4,
            json!({"action": "shell", "resource": "git *"}),
            json!({"action": "shell", "resource": "git status", "effect": "ask"}),
        );
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/permissions", &missing));
        assert_eq!(status, 409);
        let missing_delete = json!({
            "op": "delete", "profile": "default", "revision": revision4,
            "rule": {"action": "shell", "resource": "nope"}
        })
        .to_string();
        let (status, _) = request(
            &core,
            &ctx,
            &post(&ctx, "/api/permissions", &missing_delete),
        );
        assert_eq!(status, 409);

        let delete = json!({
            "op": "delete", "profile": "default", "revision": revision4,
            "rule": {"action": "shell", "resource": "git status"}
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &delete));
        assert_eq!(status, 200, "{reply}");
        let reply4 = body_json(&reply);
        assert_eq!(reply4["rules"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rule_editor_validates_requests_and_limits() {
        let (core, home) = temp_core("rulecheck");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let revision = core.profile_revision("default").unwrap();

        for (label, body) in [
            (
                "unknown effect",
                json!({"op":"set","profile":"default","revision":revision,"original":null,
                       "rule":{"action":"shell","resource":"*","effect":"maybe"}}),
            ),
            (
                "unknown action",
                json!({"op":"set","profile":"default","revision":revision,"original":null,
                       "rule":{"action":"nope","resource":"*","effect":"allow"}}),
            ),
            (
                "control characters",
                json!({"op":"set","profile":"default","revision":revision,"original":null,
                       "rule":{"action":"shell","resource":"a\u{7}b","effect":"allow"}}),
            ),
            (
                "long resource",
                json!({"op":"set","profile":"default","revision":revision,"original":null,
                       "rule":{"action":"shell","resource":"x".repeat(257),"effect":"allow"}}),
            ),
            (
                "extra field",
                json!({"op":"set","profile":"default","revision":revision,"original":null,
                       "rule":{"action":"shell","resource":"*","effect":"allow"},"extra":1}),
            ),
            (
                "unknown op",
                json!({"op":"move","profile":"default","revision":revision}),
            ),
        ] {
            let (status, reply) = request(
                &core,
                &ctx,
                &post(&ctx, "/api/permissions", &body.to_string()),
            );
            assert_eq!(status, 400, "{label}: {reply}");
            assert!(
                core.profile("default").unwrap().permissions.is_empty(),
                "{label}"
            );
        }

        let mut full = Profile::default();
        for index in 0..board_data::MAX_RULES {
            full.permissions.push(PermissionRule {
                action: "shell".into(),
                resource: format!("cmd{index}"),
                effect: harnesser_core::domain::PermissionEffect::Allow,
            });
        }
        core.save_profile("default", &full).unwrap();
        let revision = core.profile_revision("default").unwrap();
        let over = json!({"op":"set","profile":"default","revision":revision,"original":null,
            "rule":{"action":"shell","resource":"one-more","effect":"allow"}})
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &over));
        assert_eq!(status, 400, "{reply}");
        assert_eq!(
            core.profile("default").unwrap().permissions.len(),
            board_data::MAX_RULES
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn board_snapshot_and_agent_toggle_use_real_profile_data() {
        let (core, home) = temp_core("board");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/board?profile=default&days=30"),
        );
        assert_eq!(status, 200, "{body}");
        let snap = body_json(&body);
        assert_eq!(snap["agents"][0]["id"], "coder");
        assert_eq!(snap["agents"][0]["enabled"], true);
        assert_eq!(snap["agents"][0]["mode"], "subagent");
        assert_eq!(snap["agents"][0]["model"], "local/qwen4");
        assert_eq!(snap["usage"]["available"], false);
        assert_eq!(snap["activity"].as_array().unwrap().len(), 0);
        let revision = snap["revision"].as_u64().unwrap();

        let toggle = json!({
            "profile": "default", "revision": revision, "agent": "coder", "disabled": true
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/agents/toggle", &toggle));
        assert_eq!(status, 200, "{reply}");
        let reply = body_json(&reply);
        assert_eq!(reply["enabled"], false);
        let (_, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/board?profile=default&days=30"),
        );
        assert_eq!(body_json(&body)["agents"][0]["enabled"], false);

        let stale = json!({
            "profile": "default", "revision": revision, "agent": "coder", "disabled": false
        })
        .to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/agents/toggle", &stale));
        assert_eq!(status, 409);

        let unknown = json!({
            "profile": "default", "revision": core.profile_revision("default").unwrap(),
            "agent": "ghost", "disabled": true
        })
        .to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/agents/toggle", &unknown));
        assert_eq!(status, 400);

        let (status, _) = request(&core, &ctx, &get(&ctx, "/api/board?profile=ghost&days=30"));
        assert_eq!(status, 404);
        let (status, _) = request(&core, &ctx, &get(&ctx, "/api/board?profile=default&days=0"));
        assert_eq!(status, 400);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn moving_a_rule_keeps_its_position_and_refuses_an_existing_target() {
        let (core, home) = temp_core("move");
        let rule = |action: &str, resource: &str, effect| PermissionRule {
            action: action.into(),
            resource: resource.into(),
            effect,
        };
        let profile = Profile {
            permissions: vec![
                rule("shell", "*", PermissionEffect::Ask),
                rule("shell", "git *", PermissionEffect::Allow),
                rule("shell", "rm *", PermissionEffect::Allow),
            ],
            ..Default::default()
        };
        core.save_profile("default", &profile).unwrap();
        let ctx = context();
        let revision = core.profile_revision("default").unwrap();
        let body = json!({
            "op": "set", "profile": "default", "revision": revision,
            "original": {"action": "shell", "resource": "git *"},
            "rule": {"action": "edit", "resource": "git status", "effect": "deny"}
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &body));
        assert_eq!(status, 200, "{reply}");
        let reply = body_json(&reply);
        let rules: Vec<(&str, &str, &str)> = reply["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| {
                (
                    rule["action"].as_str().unwrap(),
                    rule["resource"].as_str().unwrap(),
                    rule["effect"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rules,
            vec![
                ("shell", "*", "ask"),
                ("edit", "git status", "deny"),
                ("shell", "rm *", "allow"),
            ]
        );
        let revision = reply["revision"].as_u64().unwrap();
        let conflict = json!({
            "op": "set", "profile": "default", "revision": revision,
            "original": {"action": "shell", "resource": "rm *"},
            "rule": {"action": "shell", "resource": "*", "effect": "allow"}
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/permissions", &conflict));
        assert_eq!(status, 409, "{reply}");
        assert_eq!(core.profile("default").unwrap().permissions.len(), 3);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn connect_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    fn read_response(stream: &mut TcpStream) -> (u16, String) {
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[test]
    fn concurrent_rule_edits_with_one_revision_leave_one_winner() {
        let (core, home) = temp_core("concurrent");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let revision = core.profile_revision("default").unwrap();
        let body = |resource: &str| {
            post(
                &ctx,
                "/api/permissions",
                &json!({
                    "op": "set", "profile": "default", "revision": revision,
                    "original": null,
                    "rule": {"action": "shell", "resource": resource, "effect": "allow"}
                })
                .to_string(),
            )
        };
        let (mut client_a, server_a) = connect_pair();
        let (mut client_b, server_b) = connect_pair();
        client_a.write_all(body("first *").as_bytes()).unwrap();
        client_b.write_all(body("second *").as_bytes()).unwrap();
        let (response_a, response_b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| handle_request(server_a, &core, &ctx).unwrap());
            let b = scope.spawn(|| handle_request(server_b, &core, &ctx).unwrap());
            a.join().unwrap();
            b.join().unwrap();
            (read_response(&mut client_a), read_response(&mut client_b))
        });
        let statuses = [response_a.0, response_b.0];
        let mut sorted = statuses;
        sorted.sort_unstable();
        assert_eq!(sorted, [200, 409], "{:?}", [&response_a, &response_b]);
        let saved = core.profile("default").unwrap();
        assert_eq!(saved.permissions.len(), 1);
        let winner = if response_a.0 == 200 {
            "first *"
        } else {
            "second *"
        };
        assert_eq!(saved.permissions[0].resource, winner);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phase1_settings_items_profiles_editor_and_usage_routes() {
        let (core, home) = temp_core("phase1");
        let pin = harnesser_core::domain::PluginPin {
            name: "p".into(),
            spec: "github:p".into(),
            version: "1".into(),
            dir: home.join("pin"),
            hash: "abc".into(),
            source: None,
        };
        core.save_profile(
            "default",
            &Profile {
                description: "before".into(),
                plugins: vec![pin.clone()],
                ..Default::default()
            },
        )
        .unwrap();
        let ctx = context();
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/inventory?profile=default"));
        assert_eq!(status, 200, "{body}");
        let inv = body_json(&body);
        assert_eq!(inv["items"][0]["id"], "coder");
        let revision = inv["revision"].as_u64().unwrap();

        let toggle = json!({"profile":"default","revision":revision,"kind":"agents","id":"coder","disabled":true}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/items/toggle", &toggle));
        assert_eq!(status, 200, "{reply}");
        assert!(core
            .profile("default")
            .unwrap()
            .disabled
            .agents
            .contains("coder"));
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/items/toggle", &toggle));
        assert_eq!(status, 409);
        let unknown = json!({"profile":"default","revision":core.profile_revision("default").unwrap(),"kind":"bogus","id":"x","disabled":true}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/items/toggle", &unknown));
        assert_eq!(status, 400);

        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/settings?profile=default"));
        assert_eq!(status, 200, "{body}");
        let settings = body_json(&body);
        assert!(settings["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["key"] == "model"));
        let rev = settings["revision"].as_u64().unwrap();
        let set_model =
            json!({"profile":"default","revision":rev,"key":"model","raw":"local/test"})
                .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/settings/set", &set_model));
        assert_eq!(status, 200, "{reply}");
        let saved = core.profile("default").unwrap();
        assert_eq!(saved.settings["model"], "local/test");
        let rev = body_json(&reply)["revision"].as_u64().unwrap();
        let nested =
            json!({"profile":"default","revision":rev,"key":"tool_output.max_lines","raw":"50"})
                .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/settings/set", &nested));
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            core.profile("default").unwrap().settings["tool_output"]["max_lines"],
            50
        );
        let rev = body_json(&reply)["revision"].as_u64().unwrap();
        let secret = json!({"profile":"default","revision":rev,"key":"provider","raw":"{\"apiKey\":\"sk-supersecret\"}"}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/settings/set", &secret));
        assert_eq!(status, 400);
        assert!(core
            .profile("default")
            .unwrap()
            .settings
            .get("provider")
            .is_none());
        let agent_set = json!({"profile":"default","revision":rev,"agent":"coder","key":"model","raw":"local/coder"}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/settings/set", &agent_set));
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            core.profile("default").unwrap().agents["coder"]["model"],
            "local/coder"
        );
        let rev = body_json(&reply)["revision"].as_u64().unwrap();
        let remove =
            json!({"profile":"default","revision":rev,"key":"tool_output.max_lines","remove":true})
                .to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/settings/set", &remove));
        assert_eq!(status, 200);
        let saved = core.profile("default").unwrap();
        assert!(saved
            .settings
            .get("tool_output")
            .and_then(|value| value.get("max_lines"))
            .is_none());

        let rev = core.profile_revision("default").unwrap();
        let alert = json!({"profile":"default","revision":rev,"alert":8}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/usage/alert", &alert));
        assert_eq!(status, 200, "{reply}");
        assert_eq!(core.profile("default").unwrap().usage.threshold(), 8);
        let rev = body_json(&reply)["revision"].as_u64().unwrap();
        let reset = json!({"profile":"default","revision":rev,"alert":null}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/usage/alert", &reset));
        assert_eq!(status, 200);
        assert_eq!(core.profile("default").unwrap().usage.threshold(), 5);
        let bad = json!({"profile":"default","revision":core.profile_revision("default").unwrap(),"alert":101}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/usage/alert", &bad));
        assert_eq!(status, 400);

        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/doctor?profile=default"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["profile"], "default");
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/overlay?profile=default"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["items"].as_array().unwrap().len(), 0);
        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/usage?profile=default&scope=profile"),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["available"], false);

        // In-browser editor reads raw profile JSON, saves with pins kept, and blocks secrets.
        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/editor?profile=default&target=profile"),
        );
        assert_eq!(status, 200, "{body}");
        let editor = body_json(&body);
        let mut edited: Value = serde_json::from_str(editor["content"].as_str().unwrap()).unwrap();
        edited["description"] = json!("after");
        let save = json!({
            "profile":"default","revision":editor["revision"],"target":"profile",
            "hash":editor["hash"],"content":edited.to_string()
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/editor/save", &save));
        assert_eq!(status, 200, "{reply}");
        let saved = core.profile("default").unwrap();
        assert_eq!(saved.description, "after");
        assert_eq!(saved.plugins, vec![pin]);
        let (_, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/editor?profile=default&target=profile"),
        );
        let editor = body_json(&body);
        let mut sneaky: Value = serde_json::from_str(editor["content"].as_str().unwrap()).unwrap();
        sneaky["settings"] = json!({"provider": {"apiKey": "sk-supersecret-value"}});
        let bad_save = json!({
            "profile":"default","revision":editor["revision"],"target":"profile",
            "hash":editor["hash"],"content":sneaky.to_string()
        })
        .to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/editor/save", &bad_save));
        assert_eq!(status, 400);
        let (status, _) = request(
            &core,
            &ctx,
            &get(
                &ctx,
                "/api/editor?profile=default&target=asset&kind=agents&id=coder",
            ),
        );
        assert_eq!(status, 400);

        // Clone, rename and delete with revisions.
        let rev = core.profile_revision("default").unwrap();
        let clone = json!({"source":"default","revision":rev,"new_id":"copy"}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/profile/clone", &clone));
        assert_eq!(status, 200, "{reply}");
        assert!(core.profile("copy").is_ok());
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/profile/clone", &clone));
        assert_eq!(status, 400);
        let stale_clone =
            json!({"source":"default","revision":rev - 1,"new_id":"other"}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/profile/clone", &stale_clone));
        assert_eq!(status, 409);
        let rename = json!({"profile":"copy","revision":core.profile_revision("copy").unwrap(),"new_id":"copy2"}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/profile/rename", &rename));
        assert_eq!(status, 200, "{reply}");
        assert!(core.profile("copy2").is_ok());
        let delete = json!({"profile":"copy2","revision":core.profile_revision("copy2").unwrap()})
            .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/profile/delete", &delete));
        assert_eq!(status, 200, "{reply}");
        assert!(core.profile("copy2").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn log_limits_routes_read_validate_and_preserve_config() {
        let (core, home) = temp_core("loglimits");
        let ctx = context();
        let config = core.roots().config_dir.join("config.json");
        std::fs::create_dir_all(&core.roots().config_dir).unwrap();
        std::fs::write(&config, r#"{"folders":{"/work":"default"},"theme":"nord"}"#).unwrap();

        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/logs/limits"));
        assert_eq!(status, 200, "{body}");
        let limits = body_json(&body);
        assert_eq!(limits["max_messages"], 500);
        assert_eq!(limits["max_sessions"], 200);
        assert_eq!(limits["max"]["max_messages"], 10_000);

        for bad in [
            json!({"max_messages": 0, "max_sessions": 10}),
            json!({"max_messages": 10, "max_sessions": 1001}),
            json!({"max_messages": 10}),
        ] {
            let (status, body) = request(
                &core,
                &ctx,
                &post(&ctx, "/api/logs/limits", &bad.to_string()),
            );
            assert_eq!(status, 400, "{body}");
        }

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/logs/limits",
                &json!({"max_messages": 12, "max_sessions": 5}).to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        let saved = body_json(&body);
        assert_eq!(saved["max_messages"], 12);
        assert_eq!(saved["max_sessions"], 5);
        let raw: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(raw["folders"]["/work"], "default");
        assert_eq!(raw["theme"], "nord");
        assert_eq!(raw["logs"]["max_messages"], 12);
        assert_eq!(raw["logs"]["max_sessions"], 5);

        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/logs/limits"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["max_messages"], 12);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn service_routes_validate_and_never_leak_tokens() {
        let (core, home) = temp_core("services");
        let ctx = context();

        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/services"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["services"].as_array().unwrap().len(), 0);

        for bad in [
            json!({"name":"Bad Name","role":"serve","public_url":"https://hub.example"}),
            json!({"name":"hub","role":"serve","public_url":"http://hub.example"}),
            json!({"name":"hub","role":"link","url":"https://hub.example"}),
            json!({"name":"hub","role":"nope"}),
            json!({"name":"hub","role":"serve","public_url":"https://hub.example","extra":true}),
        ] {
            let (status, body) = request(
                &core,
                &ctx,
                &post(&ctx, "/api/services/save", &bad.to_string()),
            );
            assert_eq!(status, 400, "{body}");
        }

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/services/save",
                &json!({
                    "name":"hub","role":"serve","listen":"0.0.0.0:8098",
                    "public_url":"https://hub.example"
                })
                .to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        let saved = body_json(&body);
        let token = saved["token"].as_str().unwrap().to_string();
        assert_eq!(token.len(), 64);
        assert_eq!(saved["saved"], "hub");
        assert_eq!(saved["services"][0]["has_token"], true);
        assert_eq!(saved["services"][0]["bound"], true);
        assert_eq!(saved["services"][0]["linked"], false);
        assert!(saved["services"][0].get("token").is_none());
        let (status, listed) = request(&core, &ctx, &get(&ctx, "/api/services"));
        assert_eq!(status, 200);
        assert!(!listed.contains(&token), "{listed}");

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/services/save",
                &json!({
                    "name":"hub","original_name":"hub","role":"serve",
                    "listen":"127.0.0.1:9000","public_url":"https://hub.example"
                })
                .to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        let edited = body_json(&body);
        assert!(edited.get("token").is_none(), "token must not be reissued");
        assert_eq!(edited["services"][0]["listen"], "127.0.0.1:9000");
        let stored: Value = serde_json::from_slice(
            &std::fs::read(core.roots().config_dir.join("services.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["hub"]["token"], token);

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/services/save",
                &json!({
                    "name":"hub","original_name":"hub","role":"serve",
                    "listen":"127.0.0.1:9000","public_url":"https://hub.example",
                    "replace_token":true
                })
                .to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        let rotated = body_json(&body);
        assert_ne!(rotated["token"].as_str().unwrap(), token);

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/services/save",
                &json!({
                    "name":"laptop","role":"link","url":"https://hub.example",
                    "token":"client-token"
                })
                .to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        let linked = body_json(&body);
        let laptop = linked["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "laptop")
            .unwrap();
        assert_eq!(laptop["url"], "https://hub.example");
        assert_eq!(laptop["bound"], false);
        assert_eq!(laptop["linked"], true);
        assert_eq!(laptop["has_token"], true);

        let (status, body) = request(
            &core,
            &ctx,
            &post(
                &ctx,
                "/api/services/remove",
                &json!({"name":"laptop"}).to_string(),
            ),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body_json(&body)["services"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn editor_save_accepts_large_text_and_other_writes_stay_bounded() {
        let (core, home) = temp_core("largebody");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/profiles"));
        assert_eq!(status, 200, "{body}");
        let folder = body_json(&body)["folder"].as_str().unwrap().to_string();
        assert!(!folder.starts_with('/'), "{folder}");
        assert!(!folder.contains(&home.display().to_string()), "{folder}");

        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/editor?profile=default&target=profile"),
        );
        assert_eq!(status, 200, "{body}");
        let editor = body_json(&body);
        let mut edited: Value = serde_json::from_str(editor["content"].as_str().unwrap()).unwrap();
        edited["description"] = json!("x".repeat(20_000));
        let save = json!({
            "profile":"default","revision":editor["revision"],"target":"profile",
            "hash":editor["hash"],"content":edited.to_string()
        })
        .to_string();
        assert!(save.len() > MAX_BODY);
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/editor/save", &save));
        assert_eq!(status, 200, "{reply}");
        assert_eq!(core.profile("default").unwrap().description.len(), 20_000);

        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/editor?profile=default&target=profile"),
        );
        assert_eq!(status, 200, "{body}");
        let editor = body_json(&body);
        let too_big = json!({
            "profile":"default","revision":editor["revision"],"target":"profile",
            "hash":editor["hash"],"content":"x".repeat(board_data::MAX_EDITOR_BYTES + 1)
        })
        .to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/editor/save", &too_big));
        assert_eq!(status, 400);

        let other = format!(
            "POST /api/permissions HTTP/1.1\r\nHost: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            "127.0.0.1:4321",
            "http://127.0.0.1:4321",
            MAX_BODY + 1
        );
        let (status, _) = request(&core, &ctx, &other);
        assert_eq!(status, 413);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phase2_prompt_views_and_job_routes() {
        let (core, home) = temp_core("phase2");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let dir = core.roots().state_dir.join("context");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("default.json"),
            json!({
                "profile":"default","measured_prompt":1000,
                "parts":[["Base harness prompt",600],["/AGENTS.md",400]],
                "measured_at":123
            })
            .to_string(),
        )
        .unwrap();
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/prompt?profile=default"));
        assert_eq!(status, 200, "{body}");
        let prompt = body_json(&body);
        assert_eq!(prompt["measured"], true);
        assert!(prompt["rows"].as_array().unwrap().len() >= 2);
        assert!(!body.contains(&home.display().to_string()), "{body}");
        let key = prompt["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == "default.json")
            .unwrap()["key"]
            .as_str()
            .unwrap();
        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, &format!("/api/prompt/file?profile=default&key={key}")),
        );
        assert_eq!(status, 200, "{body}");
        let file = body_json(&body);
        assert!(file["text"].as_str().unwrap().contains("\"harness\""));
        let (status, _) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/prompt/file?profile=default&key=999"),
        );
        assert_eq!(status, 400);

        let bad = json!({
            "profile":"default","action":"overlay-install","kind":"plugins",
            "source":"/etc/passwd"
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/jobs", &bad));
        assert_eq!(status, 400, "{reply}");
        assert!(ctx.jobs.lock().unwrap().current.is_none());
        let unknown = json!({"profile":"default","action":"nonsense"}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/jobs", &unknown));
        assert_eq!(status, 400);
        let no_agent =
            json!({"profile":"default","action":"agent-prompt","agent":"missing"}).to_string();
        let (status, _) = request(&core, &ctx, &post(&ctx, "/api/jobs", &no_agent));
        assert_eq!(status, 400);

        {
            let mut state = ctx.jobs.lock().unwrap();
            state.next_id = 6;
            state.current = Some(JobView {
                id: 7,
                action: "measure".into(),
                profile: "default".into(),
                label: "Measuring default".into(),
                status: "running".into(),
                started_at: 1,
                finished_at: None,
                result: None,
                error: None,
            });
        }
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/job?id=7"));
        assert_eq!(status, 200);
        assert_eq!(body_json(&body)["job"]["id"], 7);
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/job?id=8"));
        assert_eq!(status, 200);
        assert!(body_json(&body)["job"].is_null());
        let update = json!({"profile":"default","action":"overlay-update"}).to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/jobs", &update));
        assert_eq!(status, 409, "{reply}");
        ctx.jobs.lock().unwrap().current = None;

        let install = json!({
            "profile":"default","action":"overlay-install","kind":"mcps","name":"demo",
            "source":"{\"type\":\"local\",\"command\":[\"echo\"]}"
        })
        .to_string();
        let (status, reply) = request(&core, &ctx, &post(&ctx, "/api/jobs", &install));
        assert_eq!(status, 200, "{reply}");
        let id = body_json(&reply)["job"]["id"].as_u64().unwrap();
        let mut finished = None;
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(25));
            let (status, body) = request(&core, &ctx, &get(&ctx, &format!("/api/job?id={id}")));
            assert_eq!(status, 200);
            let job = body_json(&body)["job"].clone();
            if job["status"] != "running" {
                finished = Some(job);
                break;
            }
        }
        let job = finished.expect("job finishes");
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["result"]["report"]["id"], "demo");
        assert!(core
            .roots()
            .overlay_dir("default")
            .join("mcp.json")
            .is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phase3_search_route_finds_profile_items_safely() {
        let (core, home) = temp_core("searchapi");
        core.save_profile("default", &Profile::default()).unwrap();
        let ctx = context();
        let (status, body) = request(
            &core,
            &ctx,
            &get(&ctx, "/api/search?profile=default&q=coder"),
        );
        assert_eq!(status, 200, "{body}");
        let results = body_json(&body);
        assert!(results["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["type"] == "asset" && row["id"] == "coder" }));
        assert!(!body.contains(&home.display().to_string()), "{body}");
        let (status, body) = request(&core, &ctx, &get(&ctx, "/api/search?profile=default&q="));
        assert_eq!(status, 200);
        assert!(body_json(&body)["results"].as_array().unwrap().is_empty());
        let long = "x".repeat(101);
        let (status, _) = request(
            &core,
            &ctx,
            &get(&ctx, &format!("/api/search?profile=default&q={long}")),
        );
        assert_eq!(status, 400);
        let _ = std::fs::remove_dir_all(&home);
    }
}
