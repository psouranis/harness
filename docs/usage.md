# How to use harn

`harn` manages OpenCode profiles. A profile chooses which agents, commands,
skills, plugins, MCP servers, and built-in tools OpenCode sees, plus optional
OpenCode settings, agent overrides, and permission rules. Everything is
materialized from a machine-owned catalog into an isolated config directory.

## Install and update

Prebuilt binaries target Linux x86_64 (statically linked), macOS arm64 and
macOS x86_64. Building from source needs Rust 1.85+ or newer.

Shell installer:

```sh
curl -fsSL https://raw.githubusercontent.com/psouranis/harness/main/install.sh | sh
```

It downloads the latest GitHub Release tarball for your platform, verifies the
SHA-256 checksum, installs `harn` in `~/.local/bin`, and seeds
`~/.config/harnesser/profiles` only when that path does not exist. Re-run the
same command or use `harn upgrade` to update. Set `HARNESSER_VERSION=vX.Y.Z`
to pin a release or `HARNESSER_INSTALL_DIR=/path` to change the binary folder.

Update an installed binary with `harn upgrade`:

```sh
harn upgrade                  # install the latest GitHub Release
harn upgrade --check          # report current and latest versions
harn upgrade --version v0.1.0 # install a specific release tag
harn upgrade --force          # reinstall the current version
```

`harn upgrade` verifies the release SHA-256, checks that the downloaded binary
runs, and replaces the current executable atomically. Homebrew no longer ships
harn: if yours came from there, `brew uninstall harn` and use the installer.

From a checkout:

```sh
git clone git@github.com:psouranis/harness.git
cd harness
make install
```

`make install` builds the release binary, installs `~/.local/bin/harn`, and
links `profiles/` into `~/.config/harnesser/profiles`. `make check` runs
formatting, clippy, and tests.

OpenCode itself must be installed and on `PATH`; set `HARNESSER_OPENCODE_BIN`
to point at a different binary. Model providers come from OpenCode's stored
logins and config.

## Quick start

```sh
harn board                     # open the local browser dashboard
harn profile list              # list profiles
harn launch lean               # launch OpenCode with the lean profile
harn profile doctor            # check profiles, state, and config warnings
```

Profiles are JSON files in `~/.config/harnesser/profiles/<id>.json`:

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
  "permissions": [
    { "action": "shell", "resource": "*", "effect": "ask" }
  ],
  "settings": {
    "model": "local/qwen4",
    "tool_output": { "max_lines": 1200 }
  },
  "agents": {
    "coder": { "model": "local/qwen4#think", "steps": 12 }
  }
}
```

Everything in the catalog is enabled unless listed in `disabled`. Unknown ids
stay in the profile so an item that reappears stays off; `harn profile doctor` reports
them. `harness` defaults to `opencode`.

## Catalog and generated profiles

The catalog at `~/.harnesser/catalog/` is the source for every profile. It
holds base config files (`opencode.json`, `opencode.jsonc`, `cli.json`,
`tui.json`, `AGENTS.md`), `agents/`, `commands/`, `skills/`, and `plugins/`.
Each profile is reconstructed as a complete copy in
`~/.harnesser/opencode/<id>/` on apply or launch, so the generated directory
never uses symlinks and edits inside it are overwritten.

Seed the catalog from an existing OpenCode config directory:

```sh
harn catalog import [dir]          # default ~/.config/opencode
harn catalog path                  # print the catalog path
```

Vendor plugins into the catalog:

```sh
harn catalog add plugin ./path/to/plugin
harn catalog add plugin github:owner/repo#main
harn catalog add plugin package-name@git+https://example.com/repo.git
harn catalog update                # re-fetch all recorded plugin sources
harn catalog update plugin-name    # refresh one plugin
```

Non-local sources are recorded in `catalog/manifest.json`. Local plugin
directories are copied under `catalog/plugins/<name>`.

Remove a catalog plugin or MCP server after a backup:

```sh
harn profile remove plugin <id> --yes
harn profile remove mcp <id> --yes
```

Removed assets and backups are written under
`~/.local/state/harnesser/removed/`.

## Profile overlays

The catalog is shared by every profile. A profile can also have a private
overlay that adds, patches, or shadows assets for that profile only:

```text
~/.harnesser/profiles/<id>/
  manifest.json          recorded sources, hashes, and versions
  plugins/<name>/        profile-local plugin copy
  agents/<id>.md         add or shadow an agent
  commands/<id>.md       add or shadow a command
  skills/<id>/           add or shadow a skill
  AGENTS.md              replace catalog instructions for this profile
  mcp.json               profile-local MCP server definitions
  opencode.json(c)       partial config patch merged over catalog config
  cli.json, tui.json     partial UI config patches
```

Install an asset into one profile with `harn profile install`:

```sh
harn profile install plugin ./plugins/caveman --profile minimal
harn profile install plugin github:owner/caveman#main --profile minimal --name caveman
harn profile install agent coder --profile minimal --from-catalog
harn profile install agent ./reviewer.md --profile minimal --name reviewer
harn profile install command ./check.md --profile minimal
harn profile install skill ./my-skill --profile minimal
harn profile install instructions ./AGENTS.md --profile minimal
harn profile install mcp demo --profile minimal --from ./mcp-server.json
harn profile install config opencode.jsonc ./patch.jsonc --profile minimal
```

* `--from-catalog` copies a catalog asset (agent, command, skill, plugin, or
  instructions/config file) into the profile so it can be customized without
  touching other profiles.
* `--replace` is required to overwrite an existing overlay entry. Installing a
  named asset with the same id as a catalog asset also asks for `--replace`
  unless `--from-catalog` is used.
* `instructions` and `config` patches layer over the catalog by design, so
  they do not need `--replace` the first time.
* A profile-local plugin is copied into the profile overlay and injected only
  into that profile's generated `plugins` config. Other profiles, including
  profiles created later, never see it.

Inspect, update, and remove overlay entries:

```sh
harn profile overlay list --profile minimal
harn profile overlay path --profile minimal
harn profile update --profile minimal                 # refresh all recorded sources
harn profile update --profile minimal plugin caveman  # one entry
harn profile remove plugin caveman --profile minimal --yes
harn profile remove mcp demo --profile minimal --yes
harn profile remove instructions --profile minimal --yes
harn profile remove config opencode.jsonc --profile minimal --yes
```

Overlay resolution is layered in this order: catalog, profile overlay, typed
profile JSON fields (`disabled`, `permissions`, `settings`, `agents`), then
harn-managed deny policies and overrides. An overlay item with the same id as
a catalog item shadows the catalog copy for that profile only. Asset ids are
portable names; local catalog plugins use their directory/file name instead
of absolute paths, and older profiles that disabled plugins by absolute path
are still recognized.

Config patches merge objects recursively. `plugins`/`plugin` arrays combine
and deduplicate by resolved name, `permissions` and `policies` arrays append,
and other arrays replace the catalog value. `mcp.json` merges into
`mcp.servers`; an overlay `AGENTS.md` replaces the catalog instructions copy.
Profile clone, rename, and delete carry or back up the overlay directory with
the profile JSON. `harn profile doctor` checks overlay manifests, missing files,
unrecorded assets, config patches, and MCP/plugin JSON.

## Prompt cost and usage

The top of the board answers one question: how many tokens does this profile
spend before your first word? The bar splits that number into harness,
instructions, MCP, skills, and tools and other. Every profile uses the same
scale, so the empty part of the bar is what a lighter profile saves.

### Token numbers

Measure a profile with `harn prompt context <profile>` or from the board. The
result is saved, and the board says when it was taken and whether the catalog
changed since then.

After you change something, the total is an estimate and starts with `~`. Skill
costs are estimated from their name and description, plugin costs from the
skills they bring, and an MCP server's from a profile that was measured with
it on. Text a plugin injects in other ways is counted under tools and other
once you measure again. Skills and plugins are listed heaviest first.

### Usage

Every profile harn generates records which sessions run under it, so each
profile has its own numbers. The board's Usage & Activity view and `harn usage`
show how often agents in a profile loaded a skill or called a server, up to 30
days back. A skill that costs tokens and shows `0` is a candidate to turn off.

The board's Usage & Activity view lists tools, MCP servers, agents (subagent
launches), Code Mode calls, and skills, with how many calls failed and a chart
by day. The scope selector switches between this profile, all profiles, and
sessions no profile ran. OpenCode records which agent ran subagent work, not
which primary agent ran ordinary calls; MCP server counts include direct
calls and calls made through Code Mode.

Counting starts with the first session a profile runs after this version, so
a new profile shows no numbers at first. Older history, and sessions started
without harn, appear under all profiles and no profile. harn's own runs
(measuring, checks, previews and evals) are not counted.

The numbers come from OpenCode's own session database, which harn only reads.
Common secrets in commands are masked, but a list of commands can still be
private: look before you share a screenshot.

Overview and Activity & Usage also report the average time per task and the
average tokens spent per task for the selected scope and window. A task here
is one user prompt and the assistant work it triggers, until the next user
prompt. Time is the sum of completed assistant response times for that prompt
(idle time, failed/hung responses and server restarts are not counted), and
tokens are input + output + reasoning + cache read + cache write spent by that
prompt's assistant steps, matching OpenCode's session token total. Subagent
sessions are not counted as separate tasks. Activity & Usage also charts tokens
for each of the last 12 months, with this month, the monthly average and the
best month; Overview shows this month's token count and the average number of
calls per prompt.

### The pruning alert

When too much of a profile's prompt goes to things nothing used in it, harn
says so in the board and when `harn launch` starts it, for example
`7.4% unused in 30 days`. The default limit is 5%. A profile is judged only
once it has 7 days and 10 sessions of its own; until then the board says how
long it has been collecting.

From the CLI:

```sh
harn usage                           # every profile, last 30 days
harn usage --profile lean            # one profile, its unused share and items
harn usage --profile lean --alert 8  # warn above 8%; 0 turns it off
harn usage --days 7
harn usage webfetch                  # the latest 50 calls of one tool, skill or agent
```

## Folder links

`harn profile use` links the current folder to a profile, or clears the link.
From then on `harn launch` needs no name there:

```sh
harn profile use lean          # link this folder
harn profile use               # show the link that applies here, and all others
harn launch            # launch the linked profile
harn launch ./api      # the same for another folder
harn profile use --clear       # unlink
```

A link also covers the folders inside it, unless one has its own. Git worktrees
follow their main checkout, wherever they are. In the board, link or unlink the
folder `harn board` was started from under **Settings → Harness** (Context), the
**Profile** action strip, or the **Profile page**.

## Session stats and agent worktrees

`harn stats sessions` reports OpenCode session efficiency: sessions, turns,
output/input tokens per turn, cache-read share, cost per session, tools per
turn and subagents per 100 turns. `--split YYYY-MM-DD` compares before and
after a date, useful when judging a plugin change.

`harn stats skills` counts skill tool calls and lists local catalog skills
that were not used in the window. Both accept `--days N` and `--json`.

`harn worktree` manages one Git worktree per parallel agent task, outside the
repository under `HARNESSER_WORKTREES_DIR` (default
`~/.local/state/harnesser/worktrees/<repository>/<name>`):

```sh
harn worktree new fix-login        # create branch fix-login + worktree, print its path
harn worktree run fix-login -- git status
harn worktree list
harn worktree rm fix-login         # refuses when dirty
```

`harn wt` is a short alias for `harn worktree`.

## Dashboard

`harn board` starts a local dashboard in your browser for profile management,
assets, settings, permissions, usage pruning, overlay assets, prompt views,
background jobs and an in-browser editor. Its ink-and-paper styles, Windblown
horse mark and XCharter (Bitstream Charter) / JetBrains Mono fonts are embedded
(free licenses, see `docs/fonts/`), so it makes no external requests.

The top bar shows the active harness and profile (`OpenCode / minimal`) as a
switcher: click it to filter and switch profiles (grouped by harness when more
than one exists) or run profile actions (new profile from a chosen source,
rename, edit JSON, check, delete, profile page). The sidebar holds Overview,
Assets, Usage & Activity, Sessions, Prompt, Changes, Policies and Overlay, with
Settings alone above the footer.

![Harness board overview](screenshots/board-overview.png)

![Usage & Activity with tokens by month, activity carpet and function calls](screenshots/board-activity.png)

![General settings with appearance, startup, live updates and privacy](screenshots/board-settings.png)

![Changes with proposed autofix for stale disabled entries](screenshots/board-changes.png)

- **Overview:** prompt cost with the full token split, calls, failures, active
  days, average time per task, average tokens per task, live calls, recent
  sessions, and latest calls with a stacked time
  graph beside the details table, toggled between functions, agents and MCP
  calls; clicking a latest-call row opens that call in Usage & Activity, with
  its details expanded and scrolled into view. When nothing is running, **Running now** collapses to a slim live-status line.
  Clicking the **harness** logo returns to Overview. Agent toggles live in
  Assets.
- **Assets:** every agent, command, skill, plugin, MCP server and tool in one
  profile. Toggle anything on or off, inspect its description, source and
  30-day usage, edit a file-backed source, pin or unpin a plugin, and remove
  plugins, MCP servers or profile overlay assets (a backup is kept). Shared
  overlay MCP definitions in `mcp.json` stay in the terminal editor.
- **Sessions:** the full logs of this profile's OpenCode sessions, read from
  OpenCode's local session database, newest messages first: user prompts,
  assistant text, reasoning ("Thought") blocks, and every tool call in order
  inside each message with its input, output, status, duration and error.
  Reasoning and failed tool calls open first; any
  block can be expanded or collapsed (`Expand all` / `Collapse all`). Session
  titles in Overview, Running now, Recent sessions and Function calls open
  directly in this view. Logs are redacted best-effort and long thoughts or
  outputs are marked truncated; they can still contain private text, so look
  before sharing a screenshot.
- **Usage & Activity:** one combined view with the profile/scope selector
  (this profile, all profiles, no profile), a compact call/session/failure
  summary strip with the shell share, average time per task and average tokens
  per task, a compact activity carpet sized to the recent history,
  filterable/searchable function calls, and a **Breakdown**
  card with tabs for tools, MCP servers, agents, and Code Mode/skills.
  Function calls are paged eight at a time with filters and search. Failed
  calls show the
  error message OpenCode recorded (redacted), along with a plain category such
  as permission/denial, timeout or tool error; failed counts jump to those
  failed calls. When OpenCode recorded no error message, the detail says so
  instead of guessing.
- **Prompt:** the measured prompt breakdown and the instruction and config
  files behind it. Click a prompt part to open it: instruction parts open
  their file with View / Edit when it is readable, built-in parts (base
  prompt, model identity, date, environment, Code Mode) explain what OpenCode
  supplies and link to the settings or tools that change them, and generated
  parts list the enabled MCP servers, skills, tools and plugins with a
  shortcut to Assets. Instruction files in
  harn's catalog or this profile's overlay can be edited in the browser
  editor; the profile JSON opens in the profile editor; other prompt files
  are viewable read-only with secrets masked or blocked and paths outside
  harn's folders stay terminal-only. Measure and verify with one live turn,
  and read the latest session's base or assembled prompt with paths shortened
  and secret-looking text blocked. Assets also expose an agent's exact
  captured prompt and the text a plugin adds to the prompt.
- **Policies:** edit profile permission rules and see each action's inherited
  default from the overlay or catalog. Click Cycle on an action to change its
  wildcard rule between allow, ask, deny and inherit.
- **Changes:** everything customized in the profile compared with defaults and
  the catalog — disabled assets, setting overrides, permission rules, kept
  skills and the alert threshold, overlay assets, pinned plugins and a folder
  link. Category chips filter the list. Every row can be reverted in place
  (re-enable, reset override, remove rule, unkeep, reset alert, remove overlay
  asset, unpin or unlink), keeping backups where harn normally does, and the
  profile is applied immediately. Disabled entries missing from the current
  inventory are flagged `not in inventory`; a **Proposed fix** card (and an
  **Autofix** button on matching warnings) cleans them up in one action.
- **Settings:** a hub with three areas in the rail plus profile/agent scope and
  setting groups:
  - **General:** appearance (dark/light/system theme, interface scale auto or
    90–160%, comfortable/compact density, reduce motion), startup (start view,
    remember last profile), live updates (auto-refresh off/5/15/30s),
    formatting (24h/12h time, compact numbers) and data & privacy (session log
    limits, export/import/reset local preferences). General preferences live in
    browser `localStorage` and never modify profiles.
  - **Harness:** the active harness picker, profile cards for the harness,
    folder-default link/unlink, profile actions and workspace context facts.
  - **Profiles:** select a profile in the rail or strip; profile actions (new
    from source, rename, edit JSON, check, folder link, delete, profile page)
    sit above the override table.
  - **Profile overrides:** per-profile and per-agent overrides with provenance
    from the profile, overlay, catalog or agent file, plus the **Trim & pruning
    alert** card. Toggle booleans, cycle choices, edit or add dotted keys and
    remove overrides. Values that look like secrets stay hidden and cannot be
    saved from the browser. The trim card lists unused skills, MCP servers and
    plugins in a filterable/searchable table with estimated token cost,
    kept-skill controls and the alert threshold.
- **Overlay:** list profile-only assets with kind chips and a filter, edit
  their text files, update recorded sources and remove them with a backup. The
  **Install asset…** button opens a compact form (kind, source, optional name,
  catalog copy / replace) and **Terminal commands** shows the matching CLI. The
  browser installs git/npm plugin specs, inline JSON MCP definitions, or
  catalog copies; local file paths are not accepted as install sources. An
  inline MCP definition is saved as normal profile MCP config and its command
  runs as your user when OpenCode connects. MCP servers share `mcp.json`, so
  edit that file in a terminal.
- **Profile:** switch profiles from the top-bar harness/profile switcher or
  **Settings → Profiles**, and run New profile (clone from a chosen source),
  Rename, Edit JSON, Check and Delete (delete and rename require OpenCode
  closed for that profile) from the switcher, the Profile action strip or
  **Settings → Profiles**. Link or unlink the folder `harn board` was started
  from from the same actions or **Settings → Harness**. The **Profile page**
  lists the
  **Board & sync** card, which explains whether this profile is linked to a
  service at a server URL, with its listen address and role. Add, edit or
  remove services there: choose **Serve all profiles from this machine**
  (listen address and server URL, with a pairing token generated and shown
  once) or **Link this machine to a harn hub** (server URL and pairing token).
  The service is shared by every profile rather than stored per profile; saved
  changes apply after restarting the harn service process. The same options
  remain available from the CLI with `harn service`.
  Clone and rename never replace an existing profile, and warnings and doctor
  messages shorten home paths. The **Find** action **Run in terminal commands**
  copies terminal commands such as `harn launch <id>`.
- **Editor:** edits profile JSON and file-backed overlay or catalog assets
  inside harn's own folders, up to 256 KiB. Saves check the profile revision
  and file hash, keep plugin pins in their sidecar, and apply the profile;
  asset saves leave the profile JSON untouched. Binary, oversized and
  out-of-folder files are refused, and files that look secret-bearing are
  blocked with a note to use a terminal editor. Secret detection is best
  effort; do not edit secrets through a browser.

Press `/` or use the **Search everything** button in the top bar to search
profiles, views, actions, assets, settings, policies, overlay entries and
prompt files. Assets, Activity, Changes, Policies, Settings and Overlay have
per-view filters; the Assets filter searches across all kinds, and Settings
has group tabs plus its own search box. Keyboard shortcuts are `1`-`9` for
views (Overview, Assets, Usage & Activity, Sessions, Prompt, Changes, Policies,
Settings, Overlay), `r` for refresh, `t` for the theme, `/` for Search
everything, `?` for help, `Esc` to close a modal, and `Backspace` (or Alt+Left
or the mouse Back button) to return to the previous view, profile, filter or
close a modal without reloading the page. Auto-refresh pauses while a modal is
open, a job is running, or you are typing.

Measure, verify, agent prompt capture, plugin prompt text and overlay
install/update run as background jobs, one at a time, while the board keeps
showing progress in the header. Measure and verify run one live turn through
OpenCode; agent prompt capture uses the same temporary probe plugin as
`harn prompt agent` and makes no model call; plugin prompt text is computed
offline from the plugin's own code. Prompt and file reads make no model call.

Interactive OpenCode and `$EDITOR` are not spawned by the board. Copy
terminal commands from **Find → Run in terminal commands**; local overlay
installs, launching OpenCode and terminal edits stay in the terminal with
`harn profile install`, `harn launch`, `$EDITOR` or `harn profile overlay`.

`harn board` listens only on `127.0.0.1` and prints `http://127.0.0.1:3000/` in
the terminal; Ctrl-C stops it. It listens on port `3000` by default; `--port <n>`
picks another port and `--port 0` picks any free port. The local board checks
the Host header and requires same-origin JSON writes, but any local process or
browser tab that can reach `127.0.0.1` can use it while it runs. There is no
token in the URL. To run the board continuously on a server behind Tailscale
HTTPS, use `harn service serve <name>` (see **Services** below); that mode
requires the service token (Bearer or browser Basic auth) and validates the
configured public URL's Host and Origin headers.

### Session log limits

The Sessions view reads cached logs from the activity store. By default harn
keeps the latest **500 messages per session** and the latest **200 session
logs per profile**. Change either limit in `~/.config/harnesser/config.json`:

```json
{
  "logs": {
    "max_messages": 500,
    "max_sessions": 200
  }
}
```

`max_messages` keeps the newest messages of each session; older messages are
dropped from the cached log. `max_sessions` keeps the newest sessions per
profile (per profile and source in a shared store) and deletes older cached
logs. Raising a limit re-extracts the logs from OpenCode on the next sync.
Limits accept 1 to 10,000 messages and 1 to 1,000 sessions. `HARNESSER_LOG_MAX_MESSAGES` and `HARNESSER_LOG_MAX_SESSIONS`
override the config values. On a shared store the server's limits are returned
to linked clients and used by both sides. The same limits can be edited in the
board's **Sessions** view under **Session log limits**.

OpenCode does not record which permission rule matched, blocked attempts, or
which primary agent ran a call. Failed calls may carry the error text OpenCode
recorded; when that text is missing the board says the reason is not recorded.
The dashboard shows only what is recorded:
recent calls, failures, subagent launches, and live calls only when OpenCode
marks a call `running`.

The board reads from a SQLite activity store that harn keeps at
`~/.local/state/harnesser/activity/store.db` (or under `$XDG_STATE_HOME`). It caches
redacted calls, session metadata and full redacted session logs copied from
OpenCode, keeps activity for about a year, and syncs incrementally: new calls
are read by row id, calls OpenCode still marks `running` are refreshed until
they finish, and changed session logs are detected by per-session watermarks.
OpenCode's own database stays the source of truth. The store uses a single
fresh v1 schema; older or incompatible store files are refused, and deleting
the store file is safe because the next refresh rebuilds it, which takes
longer once and then returns to fast reads. The file and its folder are
private (`0600` and `0700`).

### Shared activity database

By default each harn uses its local activity store. To share one database
hosted on the server (for example so the laptop board shows Orca sessions,
failures and full logs), use the existing `harn service serve` listener and
token: there is no second database and no new port.

On the server, run `harn service serve <name>` as above; the same listener
hosts `/v1/store/*` behind the same Bearer token. On each client (laptop,
another server, etc.) point harn at that URL with a unique source id:

```sh
harn service show hub --show-token       # on the server, to pair
harn store link https://host.example:8505 --token-file ~/.config/harnesser/hub.token --source laptop
# or reuse an existing service link's URL and token:
harn store link --from-service hub --source laptop
harn store show                           # URL and source; token hidden unless --show-token
harn store sync                           # push local activity and logs now
harn store unlink                         # go back to the local activity store
```

The client stores the URL, source and token in
`~/.config/harnesser/store.json` (0600). Non-loopback URLs must be `https://`;
plain `http://` is accepted only for loopback addresses. The source defaults to
the sanitized hostname and cannot be `local` (reserved for the database owner). The board
syncs the client's local OpenCode changes to the server before each read and
queries the central database; the server refreshes its own local OpenCode
activity into the same database before answering. Full session logs are
redacted by the adapter before upload and retained alongside calls for about
a year. Any holder of the service token can read/write all sources in that
store; only expose the listener over loopback or a private encrypted network
such as Tailscale HTTPS. Local `harn usage` and `harn stats` reports still read
this machine's OpenCode database directly.

## Editing profiles from the CLI

```sh
harn profile permissions lean                                  # list rules
harn profile permissions lean set shell ask                    # wildcard shell rule
harn profile permissions lean set shell allow "git status *"
harn profile permissions lean set shell deny "git push *"
harn profile permissions lean reset shell "git push *"
harn profile permissions lean reset shell
harn profile permissions lean reset

harn profile settings lean                         # show profile settings overrides
harn profile settings lean set update disable
harn profile settings lean set tool_output.max_lines 1200
harn profile settings lean set automations false
harn profile settings lean reset tool_output.max_lines
harn profile settings lean reset --all

harn profile agents lean                           # show profile agent overrides
harn profile agents lean set coder steps 12
harn profile agents lean set coder model local/qwen4#think
harn profile agents lean reset coder steps
harn profile agents lean reset coder
```

Values are parsed as JSON when valid, otherwise stored as strings. Setting,
resetting, or saving edits applies immediately (`--live` when the profile is
running), and overrides are written to the profile's `overrides.json`, merged
with harn's permission and deny policies.

## Inspecting prompts and contexts

```sh
harn prompt show [session] [--base|--raw]   # prompt assembled for a known session
harn prompt agent <profile> <agent>    # exact system + tools for one agent
harn prompt agent lean coder --raw     # system text only
harn prompt agent lean coder --json    # structured capture
harn prompt context lean                      # measure context tokens with one turn
harn prompt verify lean                       # live check of a profile's assembly
```

`agent-prompt` materializes a throwaway copy of the profile, installs a
temporary probe plugin, captures OpenCode's context hook, and aborts before
any provider call. The result includes the agent prompt, model block, combined
instructions, plugin injections, and tool definitions.

## Evaluating profiles

```sh
harn eval run evals/hard.json --profile minimal --model local/qwen4 --auto --sandbox
harn eval compare <run-dir> <run-dir> ...
```

`--auto` requires `--sandbox` (each case and its `shell` checks run in a
[box](boxes.md), without internet) or `--unsafe`. Reports include pass rate, wall time,
tool calls, tokens, and per-case stdout/stderr logs. See
[../evals/README.md](../evals/README.md) and [eval.md](eval.md) for the suite
format and methodology.

## OpenAI-compatible gateway

```sh
harn gateway --port 8091 --workspace /work --timeout 600
```

`harn gateway` (alias `harn serve-gateway`) serves an OpenAI-compatible
`GET /v1/models` and `POST /v1/chat/completions` endpoint. It lets a
ChatGPT-like frontend such as OpenWebUI pick harn presets without owning any
harness logic, model credentials or agent selection:

- each `/v1/models` entry is a `harness/profile/agent/model` preset built from
  the profiles, each profile's enabled catalog agents, and the models in the
  catalog (built-in OpenCode agents are not listed);
- a request's `model` picks the preset; `harness` is the adapter selected by
  that profile (`Harness::chat`, gated by `Capability::Chat`). The current
  OpenCode adapter uses OpenCode's server API (`POST /api/session`,
  `POST /api/session/{id}/prompt`) and follows the server's `/api/event`
  stream; it uses the running server when `OPENCODE_SERVER_PASSWORD` is set
  (or `HARNESSER_OPENCODE_SERVER_URL`/`OPENCODE_SERVER_URL` is configured) and
  otherwise starts a private loopback `opencode serve` for the turn;
- `/v1/models` includes OpenWebUI-friendly metadata: a clear `name`,
  `info.meta.description` (harness/profile, agent mode and catalog
  description, model label and known context/output limits) and
  `info.meta.tags` (harness, profile, agent, agent mode and model provider) so
  the model picker can show and filter what each preset is;
- `POST /v1/chat/completions` requires `Content-Type: application/json`; a
  different content type is rejected with `415`, so a browser page cannot drive
  a keyless loopback gateway with a CORS-simple request;
- `stream: true` returns OpenAI chat-completion chunks over SSE as OpenCode
  emits them: `delta.content` for answer text, `delta.reasoning_content` for
  live thinking/reasoning, and rendered Markdown blocks for file diffs;
  otherwise a JSON completion includes `message.reasoning_content` and any
  diff blocks when the model reasoned/changed files. Usage tokens come from
  the harness's step events;
- when a harness asks a question (OpenCode's `question` tool/form), the
  prompt, field description and recommended options are rendered into chat
  content and the turn finishes there; the user's next chat message is
  posted back as the form answer and resumes the same harness turn;
- file changes from tool results stream as Markdown diff blocks
  (`**Written:**`, `**Added:**`, `**Changed:**`, `**Deleted:**` with
  `+N -M`); writes without diff metadata get an added-file diff from the
  tool input. Gateway rendering caps a patch at 400 lines / 20 KB;
- workspace selection is fixed by `--workspace` (default: current directory),
  and each turn is bounded by `--timeout` seconds (or
  `HARNESSER_OPENAI_TIMEOUT_SECONDS`, default 600).

A conversation maps to a harness session and the map is kept in
`~/.local/state/harnesser/openai/sessions.json`. The key uses an explicit
`conversation_id`, `chat_id`, `metadata.conversation_id` or
`metadata.chat_id` when the client sends one (scoped by `user`/`metadata.user_id`
when present); otherwise it hashes the preset, system prompt and first user
message. The first turn sends the client's system instructions and any prior
transcript to a new session; later turns send only the latest user message to
the remembered session. A turn that hits an existing OpenCode session resumes
it even after harn restarts.

A non-loopback bind requires an API key via `--api-key` or
`HARNESSER_GATEWAY_API_KEY` (or `HARNESSER_OPENAI_API_KEY` / `HARNESSER_API_KEY`) or a file via `--api-key-file` / `HARNESSER_GATEWAY_API_KEY_FILE`; requests use
`Authorization: Bearer <key>` or `X-API-KEY`. `GET /health` stays
unauthenticated. Pi currently supports the basic profile lifecycle only and
does not claim `Capability::Chat`, so Pi profiles are not exposed by the
gateway yet.

Fallback deployments can narrow and mark what the gateway exposes:
`--model-filter` (or `HARNESSER_OPENAI_MODEL_FILTER`) takes comma-separated
model-id prefixes and keeps only presets whose model matches (e.g.
`opencode-go/`); `--label-prefix` (or `HARNESSER_OPENAI_LABEL_PREFIX`)
prefixes every preset name, adds a leading tag and description line; and
`--banner` (or `HARNESSER_OPENAI_BANNER`) prepends a Markdown warning block to
every response, both streamed and non-streamed.

## CLI reference

Inspection commands accept `--json` for the protocol envelope described in
[protocol.md](protocol.md); `harn board` and `harn launch` are interactive.

| Command | Purpose |
|---|---|
| `harn profile list` | list profiles |
| `harn profile inventory [--profile <id>]` | list catalog or merged profile inventory |
| `harn profile show <id>` | show one profile |
| `harn profile plan <id>` | show the files a profile will materialize |
| `harn profile apply <id> [--live] [--stdin-json]` | generate a profile's config directory |
| `harn launch [id] [dir] [-- args]` | apply and launch OpenCode with a profile, by default the folder's own |
| `harn launch [id] [dir] --box <name> [-- args]` | the same, confined to its own Git worktree; see [boxes.md](boxes.md) |
| `harn profile use [id] [dir] [--clear]` | link a folder to a profile, or show its link |
| `harn usage [name] [--days <n>] [--profile <id>] [--alert <n>]` | tools, MCP servers, agents, skills and Code Mode calls, the latest calls of one thing, or a profile's pruning alert |
| `harn stats sessions [--days N] [--split YYYY-MM-DD] [--json]` | session efficiency: turns, tokens, cache share, cost, tools, subagents |
| `harn stats skills [--days N] [--json]` | skill usage counts and unused local catalog skills |
| `harn worktree new\|path\|list\|rm\|run ...` | manage one Git worktree per parallel agent task |
| `harn board [--port <n>]` | open the local browser dashboard for agents, calls and permission rules |
| `harn gateway [--host host] [--port 8091] [--api-key key \| --api-key-file file] [--workspace dir] [--timeout seconds] [--model-filter prefixes] [--label-prefix text] [--banner text]` | OpenAI-compatible `/v1` gateway over profile/agent/model presets |
| `harn catalog ...` | show/import/update/add catalog plugins |
| `harn profile install <kind> <source> --profile <id> ...` | install one asset into a profile overlay |
| `harn profile overlay list\|path --profile <id>` | inspect a profile overlay |
| `harn profile update --profile <id> [kind] [id]` | refresh overlay entries from their sources |
| `harn upgrade [--check] [--version <tag>] [--force]` | update the harn binary from GitHub Releases |
| `harn profile permissions <id> ...` | inspect or edit profile permission rules |
| `harn profile settings <id> ...` | inspect or edit profile settings overrides |
| `harn profile agents <id> ...` | inspect or edit profile agent overrides |
| `harn prompt show [session] ...` | show a session's assembled prompt |
| `harn prompt agent <profile> <agent>` | capture one agent's exact prompt and tools |
| `harn prompt verify <profile>` | run one live turn and check the profile |
| `harn prompt context <profile>` | measure assembled context tokens |
| `harn eval run` / `harn eval compare` | run or compare evaluation suites |
| `harn profile remove <plugin\|mcp> <id> --yes` | remove a catalog asset into backups |
| `harn profile remove <kind> <id> --profile <id> --yes` | remove a profile overlay entry into backups |
| `harn profile doctor [id]` | check profiles, state, and catalog warnings |
| `harn protocol` / `harn version` | print protocol version or binary version |

## Services: server-hosted board and all-profile sync

A service is a server-hosted Harn instance that owns the canonical catalog,
all profiles, their portable overlays, and the shared activity store. It runs
the board and sync API on one authenticated listener, normally behind
Tailscale Serve HTTPS. Clients link to it and pull profiles; the server never
connects to clients.

On the server (where profiles and the board are canonical):

```sh
harn service bind hub --listen 127.0.0.1:8098 --public-url https://host.example:8505
# new binding: prints the one-time pairing token; later binds keep it
harn service show hub --show-token     # print the token again for pairing
harn service serve hub                 # foreground server service
```

`public-url` is the external HTTPS URL that reaches the listener through
Tailscale Serve (or another reverse proxy). It is required so the board checks
the exact public Host and Origin headers; plain `http://` is accepted only for
loopback addresses. `serve` hosts:

- `/` and `/api/*`: the Harn board, with profiles/catalog/overlay edits applied
  on the server.
- `GET /v1/profiles`: the version 1 all-profile bundle (catalog, every
  `profiles/<id>.json`, and portable `~/.harnesser/profiles/<id>/` overlays),
  with an ETag for conditional polling.
- `/v1/store/*`: the shared activity database endpoints from the previous
  section.
- `GET /health`: an unauthenticated liveness check.

The dashboard and API require the same Bearer token as sync. A browser can
open the board URL and use the token as the Basic-auth password (username is
ignored); API clients send `Authorization: Bearer <token>`. Only expose the
plain listener on loopback, or through Tailscale Serve/another HTTPS reverse
proxy; token holders can read and edit all profiles and read/write the shared
activity store. Board edits write the server's profile files and overlays;
generated harness configs, machine-local pins/short skills (`profile-extras`),
credentials and environment state are not part of the bundle.

With `--json`, `bind` includes `"token"` only when it created a new token (or
with `--show-token`). The binding, public URL, listen address and token live in
`~/.config/harnesser/services.json` (0600).

On each client (laptop, Orca container, another machine):

```sh
harn service link hub https://host.example:8505 --token-file ~/.config/harnesser/hub.token
harn service pull hub                    # mirror all profiles/catalog once
harn service watch hub --interval 5      # keep pulling (run as a user service)
harn service list                        # bindings and links; never shows tokens
harn service unlink hub
```

`link` reads `--token` or `--token-file`; URL and token are stored in
`services.json` (0600). `pull` fetches the bundle, validates it before writing,
and mirrors the catalog, all profile JSON files and portable overlays; stale
server-side catalog files, profiles and overlays are removed locally, while
generated configs and machine-local state are preserved. Profiles in the
bundle are applied with `ApplyMode::Live` (full when not generated yet), so a
failed apply is retried on the next pull. `watch` polls with `If-None-Match`;
a matching ETag returns `304` and does nothing. Server
edits can update overlay manifests whose source paths refer to the server, so
run `harn profile update` on the server, not on clients. Local edits to files
managed by the server are overwritten on the next successful pull.

Legacy profile-scoped service entries from older Harn versions are refused
with a re-link message; re-run `harn service link`/`bind` with this syntax.

The board reads and edits `services.json` without exposing saved tokens. The
**Profile** page has a **Board & sync** card that explains whether this machine
serves the board for all profiles or pulls profiles from a hub, with its server
URL, listen address and role; services can be added, edited or removed there.
A newly generated pairing token is shown once. The service applies to every
profile.

## Files and state

```
~/.config/harnesser/profiles/<id>.json    portable profile definitions
~/.config/harnesser/config.json           folder links and session log limits
~/.config/harnesser/services.json         service bindings/links and tokens (0600)
~/.config/harnesser/store.json            shared activity store URL/source/token (0600)
~/.harnesser/catalog/                     OpenCode source catalog for all profiles
~/.harnesser/profiles/<id>/               per-profile overlay and manifest.json
~/.harnesser/opencode/<id>/               generated complete OpenCode config copy
~/.local/state/harnesser/profile-extras/  machine-local pins and short_skills
~/.local/state/harnesser/context/         saved context measurements
~/.local/state/harnesser/openai/          OpenAI gateway conversation→session map
~/.local/state/harnesser/removed/         backups and removed assets
~/.local/state/harnesser/running/         active profile process state
~/.local/state/harnesser/locks/           per-profile apply locks
```

Environment overrides: `HARNESSER_CONFIG_DIR`, `HARNESSER_PROFILES_DIR`,
`HARNESSER_CATALOG_DIR` (legacy alias `HARNESSER_OPENCODE_CONFIG_DIR`),
`HARNESSER_CACHE_DIR`, `HARNESSER_STATE_DIR`, `HARNESSER_WORKTREES_DIR`,
`HARNESSER_OPENCODE_BIN`, `HARNESSER_STORE_URL`, `HARNESSER_STORE_TOKEN`,
`HARNESSER_STORE_SOURCE`, `HARNESSER_LOG_MAX_MESSAGES`,
`HARNESSER_LOG_MAX_SESSIONS`, `VISUAL`, and `EDITOR`.

## Troubleshooting

- `no profiles in ...`: copy the example profiles from a release tarball or
  repository into `~/.config/harnesser/profiles`, or run `make install` from a
  checkout to link them.
- Missing models or providers: check `opencode auth list` and the provider
  policies in `~/.harnesser/catalog/opencode.json`.
- Profile does not show expected items: run `harn profile apply <profile>` after
  catalog or overlay edits; `harn profile inventory --profile <profile>` and
  `harn profile plan <profile>` show what is found. Use `harn profile overlay list --profile
  <profile>` and `harn profile doctor <profile>` to inspect overlay sources and shadowed
  ids.
- Agent prompt capture fails: make sure the profile exists and the agent is
  enabled; the capture needs the `opencode` binary on `PATH` but does not call
  a model provider.
- Plugin errors or stale config: check `harn profile doctor`, `harn prompt verify <profile>`,
  and reload or restart the OpenCode process using the profile.
- More detail on profiles, pins, and catalog behavior:
  [profiles.md](profiles.md). Prompt assembly:
  [prompt.md](prompt.md). Architecture: [architecture.md](architecture.md).
