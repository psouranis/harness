# Architecture

`Harnesser` separates the domain from every frontend so a new harness or UI
does not duplicate profile logic.

```
core  <-  store  <-  harness-opencode
core  <-  harness-opencode
core + store + harness-opencode + harness-pi  <-  app (harn)
```

## Crates

| Crate | Owns | Must not know |
|---|---|---|
| `harnesser-core` | domain, ports, services, profile store, state, locks, boxes and their network gate | OpenCode, rendering |
| `harnesser-store` | harness-neutral SQLite activity store, sync upserts and usage/activity queries | OpenCode, Pi, UI, CLI |
| `harnesser-opencode` | scan, plan, apply, policy map, launch spec, packages, OpenCode-to-store activity sync | UI, CLI |
| `harnesser-pi` | Pi agent directory: shared catalog to AGENTS.md, skills, prompt templates; Pi model/settings launch; capability gate for OpenCode-only features | OpenCode, UI, CLI |
| `harnesser` | CLI, browser board, composition root, process launch | harness scan, plan, policy |

`Harness` is the only extension point:

```rust
pub trait Harness: Send + Sync {
    fn id(&self) -> &'static str;
    fn scan(&self, ctx: &ScanContext) -> Result<Inventory>;
    fn plan(
        &self,
        profile: &Profile,
        inventory: &Inventory,
        dest: &Path,
        overlay_dir: Option<&Path>,
    ) -> Result<Plan>;
    fn apply(&self, plan: &Plan, mode: ApplyMode) -> Result<ApplyReport>;
    fn launch_spec(&self, plan: &Plan, request: &LaunchRequest) -> Result<LaunchSpec>;
    fn chat(
        &self,
        request: &ChatRequest,
        on_delta: &mut dyn FnMut(ChatDelta<'_>) -> Result<()>,
    ) -> Result<ChatOutcome>;
}
```

Only OpenCode and Pi implement it today. Core holds a registry of adapters and
selects one per profile (`profile.harness`); profile-less operations use the
first registered/default adapter. A second harness is a new adapter crate
registered with `Core::with_harnesses`, not a fork of the core. OpenCode
implements all capabilities, including `Chat` (server session API + streamed
text/reasoning/diff deltas and question forms); Pi implements basic profile lifecycle
(scan/plan/apply/launch) for AGENTS.md, skills and prompt templates, and
declares the OpenCode-specific capabilities (chat, usage, context, verify,
eval, overlay, packages, source) unsupported. App commands that call those
capability modules still need to move behind adapter methods before Pi gets
the full harn UI feature set.

## Frontends

The CLI links `harnesser-core` directly; there is no separate IPC protocol.
Inspection commands accept `--json` as a stable interface for scripts and
automated checks (see [protocol.md](protocol.md)). `harn board` serves its read
models and serialized writes on localhost; slow
operations (measure, verify, agent prompt capture, prompt reads and overlay
install/update) run as one-at-a-time background jobs using a fresh `Core`
over the same roots, with errors redacted before reaching the browser.

`harn gateway` serves the OpenAI-compatible facade on its own listener,
delegating chat turns to the profile's adapter via `Harness::chat` so
OpenWebUI or another frontend never talks to OpenCode or model providers
directly. Its conversation→session state is persisted beside other harn
state.

`Plan` is pure: materialized files, managed directories, filtered config values, warnings.
`apply` executes a plan; it does not decide what the plan should be. This makes
preview, tests, and live diffs deterministic.

## Data

```
profiles/<id>.json                  repo source (portable)
~/.config/harnesser/profiles/       installed symlink to repo profiles
~/.config/harnesser/config.json     folder links
~/.config/harnesser/store.json      remote shared activity store URL/source/token (0600)
~/.local/state/harnesser/profile-extras/<id>.json
                                    machine-local pins and short_skills
~/.harnesser/catalog/               source config, agents, skills, plugins
~/.harnesser/profiles/<id>/         per-profile overlay + manifest.json
~/.harnesser/opencode/<id>/         generated config dir
~/.cache/harnesser/plugin-store/<id>/<name>/
                                    pinned plugin copies
~/.local/state/harnesser/activity/store.db
                                    private SQLite activity store (redacted calls
                                    and full session logs; or the single database
                                    hosted by a linked remote store)
~/.local/state/harnesser/running/   pid state
~/.local/state/harnesser/locks/     per-profile write lock
```

`plugins` (pins) and `short_skills` are deliberately kept out of the portable
profile JSON: they reference absolute paths and installed versions. The profile
store merges the sidecar on load and splits it on save, so profiles can be
shared between machines.

Service bindings and links live in `~/.config/harnesser/services.json` (0600):
a server binds a listen address, public HTTPS URL and shared token; a client
stores the server URL and token. `harn service serve` hosts the board, the
`/v1/profiles` version 1 all-profile bundle endpoint, and the `/v1/store/*`
shared activity endpoints on one token-authenticated listener. The bundle
contains the catalog, every profile JSON and portable profile overlays;
clients mirror it with `harn service pull` or `harn service watch` (conditional
ETag polling) and apply changed profiles. Profile JSON and overlays are written
with safe path checks; generated configs, machine-local pins and credentials
stay local. Legacy profile-scoped push entries are refused until re-linked.

The activity store is a cache, not a source of truth. Each harness adapter
syncs its own sessions into the normalized `sessions`, `calls`, `session_tags`
and `session_logs` tables; OpenCode remains authoritative for OpenCode. Every
row carries a source id (`local` on the machine that owns the database, or the
linked client's source id). Queries aggregate all sources, so one database can
hold activity and full redacted logs from the server and laptops together. The
board reads the store, so a refresh does not scan a large harness database.
Session rows also carry cached prompt rollups (prompt count, summed wall time
and tokens, and per-month token buckets) for per-task and monthly statistics. Session logs are capped by `logs.max_messages` and `logs.max_sessions`
in `config.json`; the shared store reports its limits to clients so both sides
agree on which logs are kept. Redaction happens in the adapter before rows are
written, and the database file and folder are private (`0600` inside `0700`).

A client with `~/.config/harnesser/store.json` does not keep a local activity
database: it syncs its local OpenCode deltas to the server's
`harn service serve` listener over authenticated HTTPS (`/v1/store/*`, same
Bearer token as profile sync) and reads board queries and session logs back
from the server. `harn service watch` also runs that local activity sync on
every poll cycle, so a client with the watcher enabled keeps the central
database current without another daemon or timer. The server refreshes its own
local Orca activity into the same SQLite database before serving board queries.
Remote store syncs are incremental and bounded; tokens never appear in URLs or
logs.

## Apply modes

- **Full** removes and rebuilds the generated directory. Used by `harn profile apply`
  and by the board when the profile is not running.
- **Live** diffs the managed `agents/`, `commands/`, `skills/`, and `plugins/`
  directories and rewrites the config last, returning a reload hint. Used by
  the board while the profile is running; OpenCode picks the changes up at the
  next model step.

A per-profile lock serializes writers.

Deny `policies` are still hard denies. Profile `permissions` are ordered
OpenCode rules appended after the shared configuration; they can override
shared allow/ask/deny permission rules, while hard deny policies still apply.

## Overlay resolution

`ScanContext` optionally carries a profile overlay directory. The OpenCode
adapter scans the catalog first, then merges overlay agents, commands, skills,
plugins, and MCP servers. Overlay entries with the same kind and id replace
the catalog item and set `shadows_catalog`; `Inventory` items carry `source:
"profile"` for overlay assets.

`Plan` materializes overlay assets over catalog copies, injects overlay
plugins into that profile's config only, merges overlay config patches
(`opencode.json(c)`, `cli.json`, `tui.json`), merges `mcp.json` into
`mcp.servers`, and substitutes overlay `AGENTS.md` for the catalog copy.
Profile lifecycle methods in `Core` copy, move, or back up the overlay
directory with the profile JSON. `harnesser-core` also owns the overlay
manifest store, validation in `doctor`, and the shared JSONC lexer so the
overlay layer stays independent of the OpenCode adapter and UI.
