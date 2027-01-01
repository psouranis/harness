//! Shared helpers for the board: setting definitions, prompt assembly
//! helpers and prompt-file discovery.

use harnesser_core::domain::{Inventory, Item, ItemKind, PermissionEffect, Profile, Source};
use harnesser_core::redact;
use harnesser_opencode::{adapters, packages};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
pub enum Values {
    Bool,
    Choice(&'static [&'static str]),
    Free,
}

pub struct SettingDef {
    pub group: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub about: &'static str,
    pub values: Values,
}

const fn def(
    group: &'static str,
    key: &'static str,
    label: &'static str,
    values: Values,
    about: &'static str,
) -> SettingDef {
    SettingDef {
        group,
        key,
        label,
        about,
        values,
    }
}

use Values::{Bool, Choice, Free};

#[rustfmt::skip]
pub const SETTINGS: &[SettingDef] = &[
    def("Model", "model", "Default model", Free, "Model used when an agent does not pick its own: provider/model#variant."),
    def("Model", "default_agent", "Default agent", Free, "Primary agent a new session starts with."),
    def("Session", "snapshots", "Snapshots", Bool, "Filesystem snapshots, used by undo and revert."),
    def("Session", "compaction", "Compaction", Free, "When and how long conversations are summarized."),
    def("Session", "tool_output", "Tool output limit", Free, "Truncation thresholds: max_lines and max_bytes."),
    def("Session", "references", "References", Free, "Named extra directories or repos for context."),
    def("Session", "media", "Images", Free, "Image attachment limits and resizing."),
    def("Editing", "formatter", "Formatters", Bool, "Format files after the agent edits them."),
    def("Editing", "lsp", "Language servers", Bool, "Feed diagnostics back to the agent."),
    def("Editing", "watcher", "File watcher", Free, "Paths the file watcher skips."),
    def("Editing", "shell", "Shell", Free, "Shell for the terminal and the shell tool."),
    def("Background", "automations", "Automations", Bool, "Timers, cron and MCP push."),
    def("Background", "warming", "Keep sessions warm", Bool, "Keep active sessions warm between turns."),
    def("Background", "websearch", "Web search", Free, "Web search provider. Off disables it."),
    def("Background", "update", "Updates", Choice(&["disable", "notify", "auto"]), "Self-update behavior."),
    def("Background", "share", "Sharing", Choice(&["manual", "auto", "disabled"]), "Session sharing."),
    def("Background", "timezone", "Timezone", Free, "IANA timezone for schedules."),
];

#[rustfmt::skip]
pub const AGENT_SETTINGS: &[SettingDef] = &[
    def("Model", "model", "Model", Free, "provider/model#variant for this agent only."),
    def("Model", "temperature", "Temperature", Free, "Sampling temperature."),
    def("Model", "top_p", "Top-p", Free, "Nucleus sampling."),
    def("Behavior", "steps", "Step limit", Free, "Most model steps it may take in one turn."),
    def("Behavior", "mode", "Mode", Choice(&["primary", "subagent", "all"]), "Pick it yourself, let other agents call it, or both."),
    def("Behavior", "description", "Description", Free, "Tells the parent agent when to use it."),
    def("Display", "hidden", "Hidden", Bool, "Leave it out of @ autocomplete."),
    def("Display", "color", "Color", Free, "Hex color or a theme color name."),
];

/// Turns typed text into a value. Settings that only take text stay text, so a
/// model called "1" is not a number.
pub fn typed_value(key: &str, raw: &str) -> Value {
    const TEXT: &[&str] = &[
        "model",
        "default_agent",
        "shell",
        "timezone",
        "update",
        "share",
        "mode",
        "description",
        "color",
    ];
    if TEXT.contains(&key) {
        Value::String(raw.trim().to_string())
    } else {
        parse_value(raw)
    }
}

#[derive(Clone, Debug)]
pub struct SettingRow {
    pub key: String,
    pub label: String,
    pub about: String,
    pub values: Values,
    /// This profile's override, if any.
    pub own: Option<Value>,
    /// Where the value comes from without an override.
    pub inherited: Option<(&'static str, Value)>,
}

#[derive(Clone, Debug)]
pub struct FileRow {
    pub name: String,
    pub note: String,
    pub path: PathBuf,
    pub tokens: u64,
}

/// Everyday wording for OpenCode's permission actions, safest first.
pub const ACTIONS: &[(&str, &str)] = &[
    ("read", "Read files"),
    ("glob", "Find paths"),
    ("grep", "Search contents"),
    ("edit", "Change files"),
    ("external_directory", "Leave the project folder"),
    ("shell", "Run commands"),
    ("execute", "Run Code Mode"),
    ("webfetch", "Fetch a URL"),
    ("websearch", "Search the web"),
    ("browser", "Control the browser"),
    ("generate_image", "Make images"),
    ("subagent", "Launch subagents"),
    ("skill", "Load skills"),
    ("question", "Ask you questions"),
    ("opencode_list_mcp_resources", "List MCP resources"),
    ("opencode_read_mcp_resource", "Read MCP resources"),
];

pub fn action_label(action: &str) -> String {
    ACTIONS
        .iter()
        .find(|(id, _)| *id == action)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| action.to_string())
}

/// Agent mode and model, as its definition sets them.
pub fn agent_facts(item: &Item) -> (&'static str, Option<String>) {
    let detail = item.detail.as_deref().unwrap_or_default();
    let field = |name: &str| {
        detail
            .split(" · ")
            .find_map(|part| part.strip_prefix(name))
            .map(str::to_string)
    };
    let mode = match field("mode ").as_deref() {
        Some("primary") => "primary",
        Some("all") => "both",
        Some(_) => "subagent",
        None if item.source == Source::Builtin && matches!(item.id.as_str(), "build" | "plan") => {
            "primary"
        }
        None if item.source == Source::Builtin => "subagent",
        None => "both",
    };
    (mode, field("model "))
}

pub fn prompt_part_text(title: &str) -> (String, String) {
    if title.starts_with('/') {
        // Two files can share a name, so keep the folder.
        let mut parts = title.rsplit('/');
        let file = parts.next().unwrap_or(title);
        let folder = parts.next().unwrap_or_default();
        return (
            format!("{folder}/{file}"),
            format!("Instructions OpenCode found here when this profile was measured: {title}"),
        );
    }
    let (name, about) = match title {
        "Base harness prompt" => (
            "Base system prompt",
            "Built into OpenCode. Every profile gets it.",
        ),
        "Model identity" => ("Model identity", "Tells the model which model it is."),
        "date" => ("Date", "Today's date."),
        "environment" => ("Environment", "Working folder, platform and shell."),
        _ if title.starts_with("codemode") => (
            "Code Mode",
            "How to call tools from JavaScript. Sent while the execute tool is on.",
        ),
        _ => (title, "Part of the prompt."),
    };
    (name.to_string(), about.to_string())
}

/// The catch-all permission effect an action inherits from the overlay or
/// catalog config, without a profile rule.
pub fn inherited_effect(
    overlay: &Value,
    catalog: &Value,
    action: &str,
) -> Option<(&'static str, PermissionEffect)> {
    [("Overlay", overlay), ("Catalog", catalog)]
        .into_iter()
        .find_map(|(layer, config)| {
            config
                .get("permissions")?
                .as_array()?
                .iter()
                .rev()
                .find(|rule| {
                    let field = |name: &str| rule.get(name).and_then(Value::as_str);
                    matches!(field("action"), Some(found) if found == action || found == "*")
                        && field("resource") == Some("*")
                })
                .and_then(|rule| serde_json::from_value(rule.get("effect")?.clone()).ok())
                .map(|effect| (layer, effect))
        })
}

/// Setting rows for a profile, with profile, overlay and catalog provenance.
pub fn settings_for(profile: &Profile, overlay: &Value, catalog: &Value) -> Vec<SettingRow> {
    let inherited = |key: &str| {
        [("Overlay", overlay), ("Catalog", catalog)]
            .into_iter()
            .find_map(|(layer, config)| Some((layer, lookup(config, key)?.clone())))
    };
    setting_list(SETTINGS, &profile.settings, inherited)
        .into_iter()
        .filter(|row| {
            !matches!(
                row.key.as_str(),
                "$schema" | "permissions" | "policies" | "agents"
            )
        })
        .collect()
}

/// Setting rows for one agent override.
pub fn agent_settings_for(
    profile: &Profile,
    inventory: &Inventory,
    overlay: &Value,
    catalog: &Value,
    agent: &str,
) -> Vec<SettingRow> {
    let empty = serde_json::Map::new();
    let own = profile
        .agents
        .get(agent)
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let item = inventory.find(ItemKind::Agent, agent);
    let inherited = |key: &str| {
        let shared = [("Overlay", overlay), ("Catalog", catalog)]
            .into_iter()
            .find_map(|(layer, config)| {
                Some((layer, config.get("agents")?.get(agent)?.get(key)?.clone()))
            });
        shared.or_else(|| {
            let item = item?;
            let value = match key {
                "model" => agent_facts(item).1?,
                "mode" if item.path.is_some() => match agent_facts(item).0 {
                    "both" => "all".to_string(),
                    mode => mode.to_string(),
                },
                "description" if item.path.is_some() && !item.description.is_empty() => {
                    item.description.clone()
                }
                _ => return None,
            };
            Some(("Agent file", Value::String(value)))
        })
    };
    setting_list(AGENT_SETTINGS, own, inherited)
}

fn setting_list(
    defs: &[SettingDef],
    own: &serde_json::Map<String, Value>,
    inherited: impl Fn(&str) -> Option<(&'static str, Value)>,
) -> Vec<SettingRow> {
    let mut rows: Vec<SettingRow> = defs
        .iter()
        .map(|def| SettingRow {
            key: def.key.to_string(),
            label: def.label.to_string(),
            about: def.about.to_string(),
            values: def.values,
            own: own.get(def.key).cloned(),
            inherited: inherited(def.key),
        })
        .collect();
    for (key, value) in own {
        if !defs.iter().any(|def| def.key == key) {
            rows.push(SettingRow {
                key: key.clone(),
                label: key.clone(),
                about: "Added by hand. harn passes it to OpenCode unchanged.".to_string(),
                values: Free,
                own: Some(value.clone()),
                inherited: inherited(key),
            });
        }
    }
    rows
}

/// Text a plugin adds to the prompt, from its pinned copy when it has one.
pub fn plugin_text(
    core: &harnesser_core::Core,
    profile_id: &str,
    profile: &Profile,
    item: &Item,
) -> Option<String> {
    let pin = profile.plugins.iter().find(|pin| pin.name == item.name);
    let pinned = pin.and_then(|pin| match packages::current_mode(&pin.name) {
        Some(mode) if mode == "off" => None,
        Some(mode) => packages::preview_mode(&pin.dir, &pin.name, &mode),
        None => packages::preview(&pin.dir, &pin.name).map(|(text, _)| text),
    });
    let dir = pin
        .map(|pin| pin.dir.clone())
        .or_else(|| harnesser_opencode::estimate::plugin_dir(item));
    pinned
        .or_else(|| {
            let dir = dir.as_ref()?;
            adapters::offline(core, profile_id, &item.name, dir).map(|(text, _)| text)
        })
        .or_else(|| packages::skill_catalog(dir.as_ref()?))
        .filter(|text| !text.trim().is_empty())
}

/// Whether a plugin contributes text or prompt code to OpenCode.
pub fn plugin_injects(item: &Item) -> bool {
    let Some(dir) = item
        .path
        .clone()
        .or_else(|| harnesser_opencode::estimate::plugin_dir(item))
    else {
        return false;
    };
    adapters::injects(&dir)
        || packages::skill_catalog(&dir).is_some()
        || !packages::modes(&item.name).is_empty()
}

/// Text each enabled plugin adds to the prompt, built offline.
pub fn injected_blocks(
    core: &harnesser_core::Core,
    profile_id: &str,
    profile: &Profile,
    inventory: &Inventory,
) -> String {
    let mut out = String::new();
    for item in inventory.of_kind(ItemKind::Plugin) {
        if profile.item_disabled(item) || !plugin_injects(item) {
            continue;
        }
        if let Some(text) = plugin_text(core, profile_id, profile, item) {
            out.push_str(&format!(
                "\n===== injected by {} =====\n{text}\n",
                item.name
            ));
        }
    }
    out
}

/// Files that shape the prompt or the generated config.
pub fn prompt_files(
    core: &harnesser_core::Core,
    profile: &str,
    catalog_config: &serde_json::Value,
) -> Vec<FileRow> {
    let roots = core.roots();
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |name: &str, note: &str, path: PathBuf| {
        let path = expand_home(&path);
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        if meta.is_file() && seen.insert(path.clone()) {
            rows.push(FileRow {
                name: name.to_string(),
                note: note.to_string(),
                path,
                tokens: meta.len() / 4,
            });
        }
    };
    let overlay = roots.overlay_dir(profile);
    let catalog = &roots.catalog_dir;
    add(
        "AGENTS.md",
        "Instructions for this profile only",
        overlay.join("AGENTS.md"),
    );
    add(
        "AGENTS.md",
        "Instructions shared by every profile",
        catalog.join("AGENTS.md"),
    );
    add(
        "AGENTS.md",
        "Instructions in your home folder",
        roots.home.join("AGENTS.md"),
    );
    add(
        "AGENTS.md",
        "Claude's shared instructions",
        roots.home.join(".claude/AGENTS.md"),
    );
    add(
        "CLAUDE.md",
        "Claude's shared instructions",
        roots.home.join(".claude/CLAUDE.md"),
    );
    if let Some(path) = std::env::current_dir().ok().and_then(|dir| {
        dir.ancestors()
            .map(|dir| dir.join("AGENTS.md"))
            .find(|path| path.is_file())
    }) {
        add(
            "AGENTS.md",
            "Instructions for the folder harn runs in",
            path,
        );
    }
    let listed = catalog_config.get("instructions");
    for raw in listed
        .and_then(|list| list.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(raw) = raw.as_str().filter(|raw| !raw.starts_with("http")) {
            let name = raw.rsplit('/').next().unwrap_or(raw);
            add(
                name,
                "Listed under instructions in the catalog",
                PathBuf::from(raw),
            );
        }
    }
    for name in [
        "opencode.json",
        "opencode.jsonc",
        "opencode.jsonc",
        "cli.json",
        "tui.json",
        "mcp.json",
    ] {
        add(name, "Config for this profile only", overlay.join(name));
    }
    for name in ["opencode.json", "opencode.jsonc", "cli.json", "tui.json"] {
        add(name, "Config shared by every profile", catalog.join(name));
    }
    add(
        &format!("{profile}.json"),
        "This profile",
        roots.profiles_dir.join(format!("{profile}.json")),
    );
    add(
        "overrides.json",
        "Generated from this profile. Edits are overwritten",
        roots
            .generated_dir(core.harness_id(), profile)
            .join("overrides.json"),
    );
    rows
}

/// Removes disabled skills, tools and MCP servers from an assembled prompt.
pub fn filter_assembly(data: &mut serde_json::Value, profile: &Profile, inventory: &Inventory) {
    let Some(parts) = data.get_mut("parts").and_then(|parts| parts.as_array_mut()) else {
        return;
    };
    for part in parts {
        let title = part
            .get("title")
            .and_then(|title| title.as_str())
            .unwrap_or_default()
            .to_string();
        if title.contains("skill-guidance") {
            let mut lines = Vec::new();
            for item in inventory
                .items
                .iter()
                .filter(|item| item.kind == ItemKind::Skill)
            {
                if profile.item_disabled(item) {
                    continue;
                }
                lines.push(format!("- {}: {}", item.id, item.description));
            }
            let text = format!(
                "Skills available to this profile (disabled ones removed):\n{}",
                lines.join("\n")
            );
            if let Some(slot) = part.get_mut("text") {
                *slot = serde_json::Value::String(text.clone());
            }
            if let Some(tokens) = part.get_mut("tokens") {
                *tokens = serde_json::json!(text.chars().count() / 4);
            }
        } else if title.contains("Tool definitions") {
            if let Some(text) = part.get("text").and_then(|text| text.as_str()) {
                if let Ok(defs) = serde_json::from_str::<Vec<serde_json::Value>>(text) {
                    let kept: Vec<serde_json::Value> = defs
                        .into_iter()
                        .filter(|def| {
                            def.get("name")
                                .and_then(|name| name.as_str())
                                .map(|name| !profile.disabled.is_disabled(ItemKind::Tool, name))
                                .unwrap_or(true)
                        })
                        .collect();
                    if let Ok(pretty) = serde_json::to_string_pretty(&kept) {
                        if let Some(slot) = part.get_mut("text") {
                            *slot = serde_json::Value::String(pretty.clone());
                        }
                        if let Some(tokens) = part.get_mut("tokens") {
                            *tokens = serde_json::json!(pretty.chars().count() / 4);
                        }
                    }
                }
            }
        } else if title.contains("mcp-guidance") {
            if let Some(text) = part.get("text").and_then(|text| text.as_str()) {
                if let Ok(servers) = serde_json::from_str::<Vec<serde_json::Value>>(text) {
                    let kept: Vec<serde_json::Value> = servers
                        .into_iter()
                        .filter(|server| {
                            server
                                .get("server")
                                .and_then(|name| name.as_str())
                                .map(|name| !profile.disabled.is_disabled(ItemKind::Mcp, name))
                                .unwrap_or(true)
                        })
                        .collect();
                    if let Ok(pretty) = serde_json::to_string_pretty(&kept) {
                        if let Some(slot) = part.get_mut("text") {
                            *slot = serde_json::Value::String(pretty.clone());
                        }
                        if let Some(tokens) = part.get_mut("tokens") {
                            *tokens = serde_json::json!(pretty.chars().count() / 4);
                        }
                    }
                }
            }
        }
    }
}

pub fn masked(key: &str, value: &Value) -> Value {
    let mut wrapped = serde_json::json!({ key: value });
    redact::json(&mut wrapped);
    wrapped[key].take()
}

pub fn holds_secret(key: &str, value: &Value) -> bool {
    masked(key, value) != *value
}

/// Where an overlay asset came from. Inline MCP configs show only their
/// address or program, because arguments can hold keys too.
pub fn safe_source(spec: &str) -> String {
    if !spec.trim_start().starts_with('{') {
        return redact::urls(spec);
    }
    let config: Value = serde_json::from_str(spec).unwrap_or_default();
    let program = match config.get("command") {
        Some(Value::Array(words)) => words.first().and_then(Value::as_str),
        Some(Value::String(line)) => line.split_whitespace().next(),
        _ => None,
    };
    match (config.get("url").and_then(Value::as_str), program) {
        (Some(url), _) => format!("inline config for {}", redact::urls(url)),
        (None, Some(program)) => format!("inline config running {program}"),
        _ => "inline config".to_string(),
    }
}

pub fn expand_home(path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let raw = path
        .to_string_lossy()
        .replace("{env:HOME}", &home.to_string_lossy());
    if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

pub fn lookup<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(value, |at, part| at.get(part))
}

pub fn parse_value(raw: &str) -> Value {
    serde_json::from_str(raw.trim()).unwrap_or_else(|_| Value::String(raw.trim().to_string()))
}

/// `opencode.json` and `opencode.jsonc` as OpenCode sees them together.
pub fn read_configs(dir: &Path) -> Value {
    let mut all = serde_json::Map::new();
    for name in ["opencode.json", "opencode.jsonc"] {
        let Ok(Value::Object(config)) = harnesser_core::jsonc::read_jsonc(&dir.join(name)) else {
            continue;
        };
        for (key, value) in config {
            match (key.as_str(), all.get_mut(&key), value) {
                ("permissions", Some(Value::Array(rules)), Value::Array(more)) => {
                    rules.extend(more);
                }
                (_, _, value) => {
                    all.insert(key, value);
                }
            }
        }
    }
    Value::Object(all)
}

pub fn newest_change(dir: &Path, depth: usize) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut newest = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if entry.file_name().to_string_lossy().starts_with('.') || depth > 8 {
            continue;
        }
        newest = newest.max(if meta.is_dir() {
            newest_change(&entry.path(), depth + 1)
        } else {
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |age| age.as_secs())
        });
    }
    newest
}
