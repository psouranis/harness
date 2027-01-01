# Profiles

A profile is a JSON file in `profiles/` named `<id>.json`. The id is the
filename: lowercase letters, digits, and hyphens.

```json
{
  "description": "Read-only review",
  "harness": "opencode",
  "disabled": {
    "agents": ["coder"],
    "commands": ["caveman"],
    "skills": ["ui-ux-pro-max"],
    "plugins": ["auto-router"],
    "mcps": ["claude-mem"],
    "tools": ["shell", "edit"]
  },
  "settings": {
    "model": "local/qwen4",
    "tool_output": { "max_lines": 1200 },
    "automations": false
  },
  "agents": {
    "coder": { "model": "local/qwen4#think", "steps": 12 }
  }
}
```

## Semantics

Everything installed is enabled. Only ids in `disabled` are off. New assets
default on. Unknown ids stay in the file so an asset that returns stays off;
`harn profile doctor` reports them.

`harness` defaults to `opencode`.

Local plugin ids are portable names (their plugin directory or file name),
not absolute catalog paths. Profiles that still list an old absolute plugin
path under `disabled.plugins` keep working; harn matches the legacy path to
the current plugin item. Overlay assets listed under `disabled` are disabled
for that profile like catalog assets.

## Permissions

OpenCode V2 permissions are ordered rules; the last matching rule wins. Add
per-profile rules (appended after the shared OpenCode config) under
`permissions`:

```json
{
  "permissions": [
    { "action": "shell", "resource": "*", "effect": "ask" },
    { "action": "shell", "resource": "git status *", "effect": "allow" },
    { "action": "edit", "resource": "*", "effect": "allow" }
  ]
}
```

`effect` is `allow`, `ask`, or `deny`. Wildcard rules bound an action while
more specific rules after them keep their exceptions. Because the profile
rules come after the shared config, they can override its permission rules;
hard deny `policies` still apply and cannot be widened.

To block only GitHub pushes while keeping other shell commands allowed:

```json
{
  "permissions": [
    { "action": "shell", "resource": "*", "effect": "allow" },
    { "action": "shell", "resource": "git push *", "effect": "deny" }
  ]
}
```

In the board, **Policies** lists profile rules with their action, resource
and effect, and shows each action's inherited default from the overlay or
catalog. Use **Add rule** for a new action/resource/effect rule, **Edit** or
**Delete** on a rule, and **Cycle** on an action to move its wildcard rule
between allow, ask, deny and inherit. Changes apply immediately.

From the CLI:

```sh
harn profile permissions default                      # list profile rules
harn profile permissions default set shell ask        # resource defaults to *
harn profile permissions default set shell allow "git status *"
harn profile permissions default set shell deny "git push *"
harn profile permissions default reset shell "git push *"   # delete one rule
harn profile permissions default reset shell                # delete the action's rules
harn profile permissions default reset                      # delete all profile rules
```

Setting or resetting applies immediately (live when the profile is running).

## Settings and agent overrides

`settings` is a map of OpenCode config overrides for this profile; any key
from the OpenCode config schema works (`model`, `default_agent`, `update`,
`share`, `automations`, `shell`, `tool_output`, `compaction`, `watcher`,
`formatter`, `lsp`, `snapshots`, `websearch`, `references`, ...). It is
written into the profile's `overrides.json`, layered over the catalog
`opencode.json(c)`. `policies`, `permissions`, and `agents` in `settings` are
merged with the profile's managed values; harn's deny policies still win.

`agents` maps an agent id to OpenCode agent config overrides
(`agents.<id>.*`): `model`, `steps`, `mode`, `hidden`, `color`,
`description`, `temperature`, `top_p`, `permissions`, etc. Disabled agents
keep `disabled: true` in the merged override.

In the board, **Settings** shows each value in use and where it comes from:
this profile, its overlay, the catalog, or OpenCode's default. Toggle booleans,
cycle choices, edit other values (JSON is parsed, anything else is kept as
text), add dotted keys such as `tool_output.max_lines`, and remove overrides.
Select an agent tab for its profile overrides. Secret-looking keys, tokens,
headers and environment values stay hidden and are edited in the profile file
from a terminal; **Edit profile JSON** in the top-bar harness/profile switcher,
the Settings action strip, or the Profile page opens the raw profile JSON in
the board editor.

From the CLI:

```sh
harn profile settings lean                         # show profile config overrides
harn profile settings lean set update disable
harn profile settings lean set tool_output.max_lines 1200
harn profile settings lean reset tool_output.max_lines
harn profile settings lean reset --all
harn profile agents lean                           # show profile agent overrides
harn profile agents lean set coder steps 12
harn profile agents lean set coder model local/qwen4#think
harn profile agents lean reset coder steps
harn profile agents lean reset coder
```

Values are parsed as JSON when possible, otherwise as a string.

## Exact prompt for one agent

OpenCode assembles a different system prompt and tool set per agent. To see
exactly what one agent receives in a profile:

```sh
harn prompt agent <profile> <agent>          # labelled system parts + tools
harn prompt agent <profile> <agent> --raw    # system text only
harn prompt agent <profile> <agent> --json   # structured capture
```

In the board, select an agent in **Assets** and press **View exact prompt**;
the prompt is captured from OpenCode's own context hook
with a temporary probe plugin in a throwaway profile copy. The probe aborts
the request before any provider call, so no model runs, and shows the exact
system parts plus tool definitions with model/provider metadata.

## Profile overlays

Each profile can have a private overlay under `~/.harnesser/profiles/<id>/`:

```text
manifest.json          tracked entries, sources, versions, hashes
plugins/<name>/        profile-local plugin code
agents/<id>.md         add or shadow an agent
commands/<id>.md       add or shadow a command
skills/<id>/           add or shadow a skill
AGENTS.md              profile instructions (replaces catalog copy)
mcp.json               profile-local MCP server definitions
opencode.json(c)       partial config patch merged over catalog config
cli.json, tui.json     partial UI config patches
```

Overlay entries resolve after the global catalog and before the typed profile
JSON fields. An overlay asset with the same kind and id as a catalog asset
shadows the catalog asset for that profile only. Overlay-only assets are
visible only in that profile and are never copied to another profile.

Install into one profile:

```sh
harn profile install plugin ./plugins/caveman --profile minimal
harn profile install plugin github:owner/repo#main --profile minimal --name repo
harn profile install agent coder --profile minimal --from-catalog
harn profile install agent ./reviewer.md --profile minimal --name reviewer
harn profile install command ./check.md --profile minimal
harn profile install skill ./my-skill --profile minimal
harn profile install instructions ./AGENTS.md --profile minimal
harn profile install mcp demo --profile minimal --from ./server.json
harn profile install config opencode.jsonc ./patch.jsonc --profile minimal
```

`--from-catalog` copies a catalog asset into the overlay so it can be
customized for one profile. `--replace` overwrites an existing overlay entry;
it is also required when a named asset would shadow a catalog asset unless
`--from-catalog` is used. Instructions and config patches layer by design and
do not need `--replace` on first install. Git/npm plugin specs are fetched with
the same mechanism as catalog plugins; origin, original spec, version, and
content hash are recorded in `manifest.json`.

Inspect and maintain overlays:

```sh
harn profile overlay list --profile minimal
harn profile overlay path --profile minimal
harn profile update --profile minimal
harn profile update --profile minimal plugin caveman
harn profile remove plugin caveman --profile minimal --yes
harn profile remove instructions --profile minimal --yes
```

Config patch merge rules:

- Objects merge recursively.
- `plugins` and `plugin` arrays combine and deduplicate by resolved plugin
  name.
- `permissions` and `policies` arrays append overlay entries after catalog
  entries; harn-managed hard denies still apply afterwards.
- Other arrays replace the catalog value.
- `mcp.json` servers merge into `mcp.servers`.
- Overlay `AGENTS.md` replaces the catalog `AGENTS.md` copy for that profile.

Profile clone copies the overlay, rename moves the profile JSON, sidecar
extras, overlay, and generated directory together, and delete moves the
overlay into the removed backup. `harn profile doctor` validates manifests, missing
overlay files, unrecorded files, config patches, and plugin/MCP JSON.

## How a profile is applied

- Agents and commands are removed by omitting their copied files from the
  generated configuration directory.
- Built-in and custom agents also get `agents.<id>.disabled` in
  `overrides.json`, which blocks project-level definitions too.
- Skills, plugins, MCP servers, and built-in tools get hard `deny` policies.
- Plugin entries filtered out by the profile are also removed from the
  generated `plugin` / `plugins` arrays, so a relative spec cannot point at a
  file the profile does not include.
- Profile-overlay plugins are copied into the generated `plugins/` directory
  and injected into that profile's generated config; overlay agents, commands,
  and skills replace or add to catalog copies.
- Overlay config patches are merged into the generated `opencode.json`,
  `cli.json`, and `tui.json`; overlay `mcp.json` merges into `mcp.servers`.
- Profile `permissions` are written to `overrides.json` after the shared
  config rules; deny `policies` remain hard denies.

## Live changes

Edits saved in the board or with profile commands apply immediately. If the
profile is running, harn switches to a live apply: it rewrites the managed
files and policies and OpenCode takes them at the next model step. With the
profile stopped, apply rebuilds the generated directory from scratch.

A profile switch is not live: quit and run `harn launch <other> -- --continue`
to resume the session under the new profile.

## Inspecting and editing items

In the board, open an item in **Assets** to see its description, source and
usage. On a plugin that changes the prompt, its exact capture shows the text it
adds (read from its pinned copy when one exists). Directories list readable
source files. Secret names and binary files are skipped. Built-in tools have
no local source; local MCP server scripts are detected from their command
path. Editable files inside harn's catalog or this profile's overlay open in
the browser editor; other files stay terminal-only.

## Pins (machine-local)

Pinned plugin copies (pin or unpin them in the board's **Assets** view) never
go into the portable profile JSON: the pin stores absolute paths and the
installed version. Pins live in
`~/.local/state/harnesser/profile-extras/<id>.json`; the store merges them on
load and strips them on save, so renaming, deleting, or publishing a profile
does not leak paths. Pinning copies the installed plugin into
`~/.cache/harnesser/plugin-store/<profile>/<name>/<version>/` and points the
generated profile at a copy of that directory; the profile stops following
upstream updates until you unpin it or pin again. `harn profile doctor` warns
when a pinned directory is missing.

`short_skills` is different: it is a plain list of item ids, like `disabled`,
so it stays in the profile. Those skills are copied into the generated config
with a one-line catalog description (bodies and resources untouched); the
`lean` profile shortens every installed skill this way.

## Usage alert

```json
{ "usage": { "alert_percent": 8, "keep": ["brainstorming"] } }
```

`alert_percent` is how much of the prompt may go to unused skills, MCP servers
and plugin skills before harn warns (default 5, 0 turns it off). `keep` lists
skills started by hand with `/`; they never count as unused. Set the alert with
`harn usage --profile <id> --alert <n>` and mark kept skills with **Keep** or
**Unkeep** on the board's trim card (or edit the profile JSON). Update harn on
every machine that reads the profile first: older versions refuse fields they
do not know.

## Files

```
profiles/<id>.json              portable profile
~/.harnesser/profiles/<id>/     profile-local overlay + manifest.json
~/.harnesser/opencode/<id>/
  opencode.json                 filtered shared settings
  cli.json, tui.json            OpenCode terminal UI settings
  overrides.json                profile settings, agents, permissions + deny policies
  AGENTS.md                     aggregated instructions
  agents/, commands/, skills/, plugins/
```

The profile directory is a complete materialized copy of the enabled config
files, agents, commands, skills, and local plugin directories (no symlinks).
It is rebuilt from the profile and the catalog at `~/.harnesser/catalog/` on
apply/launch, so edits inside it are overwritten. Credentials stay in their
original files.

## Catalog and plugins

`~/.harnesser/catalog/` is the OpenCode source for every profile: base config
files (`opencode.json(c)`, `cli.json`, `tui.json`, `AGENTS.md`), `agents/`,
`commands/`, `skills/`, and `plugins/`. Seed it from an existing config dir
with `harn catalog import`. Local plugin directories, git specs
(`github:owner/repo#ref`, `git+https://...`) and npm specs are vendored into
`catalog/plugins/<name>` with `harn catalog add plugin <source>`; git/npm
sources are recorded in `catalog/manifest.json` and refreshed with `harn
catalog update`.

## Removing installed assets

Profiles can disable any catalog asset. Remove a catalog plugin or MCP server
with:

```sh
harn profile remove plugin <id> --yes
harn profile remove mcp <id> --yes
```

The adapter moves local plugin files or symlinks into
`~/.local/state/harnesser/removed/<timestamp>-<kind>-<id>/assets/`, backs up
the edited config under `config/`, and writes `manifest.json`. Package plugins
and MCP entries are removed from the machine-local `opencode.jsonc`; shared
symlinked configs are refused.

To remove only a profile overlay entry, add `--profile <id>`:

```sh
harn profile remove plugin <id> --profile minimal --yes
harn profile remove agent <id> --profile minimal --yes
harn profile remove command <id> --profile minimal --yes
harn profile remove skill <id> --profile minimal --yes
harn profile remove mcp <id> --profile minimal --yes
harn profile remove instructions --profile minimal --yes
harn profile remove config opencode.jsonc --profile minimal --yes
```

Overlay removals move the backing file into a profile-scoped backup under
`~/.local/state/harnesser/removed/`, update `manifest.json`, clear matching
disabled state, and leave the global catalog untouched. Nothing is permanently
deleted.
