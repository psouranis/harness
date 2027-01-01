# Protocol

Version: 1. Every JSON response carries `protocol`.

## Success

```json
{
  "protocol": 1,
  "ok": true,
  "data": {},
  "warnings": [{ "code": "unknown_disabled_id", "message": "..." }]
}
```

## Error

```json
{
  "protocol": 1,
  "ok": false,
  "error": { "code": "profile_not_found", "message": "profile not found: work" }
}
```

Exit code 0 on success, 1 on error.

## Commands

| Command | Data |
|---|---|
| `harn profile list --json` | `{ "profiles": [...] }` |
| `harn profile inventory [--profile <id>] --json` | `Inventory` (catalog or merged with profile overlay) |
| `harn profile show <id> --json` | `{ "profile": ..., "running": ... }` |
| `harn profile plan <id> --json` | `Plan` |
| `harn profile apply <id> --json` | `ApplyReport` |
| `harn profile permissions <id> --json` | `{ "profile": ..., "permissions": [...] }` |
| `harn profile permissions <id> set <action> <effect> [resource] --json` | `{ "profile": ..., "permissions": [...], "apply": ApplyReport }` |
| `harn profile permissions <id> reset [action] --json` | `{ "profile": ..., "permissions": [...], "apply": ApplyReport }` |
| `harn profile settings <id> --json` | `{ "profile": ..., "settings": {...} }` |
| `harn profile settings <id> set <key> <value> --json` | `{ "profile": ..., "settings": {...}, "apply": ApplyReport }` |
| `harn profile settings <id> reset <key>` / `--all --json` | `{ "profile": ..., "settings": {...}, "apply": ApplyReport }` |
| `harn profile agents <id> --json` | `{ "profile": ..., "agents": {...}, "disabled": [...] }` |
| `harn profile agents <id> set <agent> <key> <value> --json` | `{ "profile": ..., "agents": {...}, "apply": ApplyReport }` |
| `harn profile agents <id> reset <agent> [key] --json` | `{ "profile": ..., "agents": {...}, "apply": ApplyReport }` |
| `harn prompt agent <profile> <agent> --json` | `AgentPrompt` (system parts + tools) |
| `harn profile install <kind> <source> --profile <id> [--name n] [--replace] [--from-catalog] --json` | `OverlayOperationReport` |
| `harn profile overlay list --profile <id> --json` | `{ "profile": ..., "overlay_dir": ..., "manifest": ..., "entries": [...] }` |
| `harn profile overlay path --profile <id> --json` | `{ "profile": ..., "overlay_dir": ... }` |
| `harn profile update --profile <id> [kind] [id] --json` | `{ "profile": ..., "updated": [OverlayOperationReport] }` |
| `harn upgrade [--check] [--version <tag>] [--force] --json` | `{ "current": ..., "target": ..., "updated": ..., "check": ..., "path": ..., "message": ... }` |
| `harn profile remove <plugin|mcp> <id> --yes --json` | `RemovalReport` |
| `harn profile remove <kind> <id> --profile <id> --yes --json` | `OverlayRemovalReport` |
| `harn profile doctor [id] --json` | `DoctorReport` (includes profile overlays) |
| `harn service bind <name> --listen <addr> --public-url <url> --json` | `{ "service": ..., "mode": "all-profiles", "listen": ..., "public_url": ..., "token_created": ..., "token"?: ... }` |
| `harn service link <name> <url> --token ... --json` | `{ "service": ..., "mode": "all-profiles", "url": ..., "linked": true }` |
| `harn service list --json` | `{ "services": [{ "name", "mode", "listen", "public_url", "url", "has_token" }] }` |
| `harn service show <name> [--show-token] --json` | service fields; `token` only with `--show-token` |
| `harn service unlink <name> --json` | `{ "service": ..., "removed": ... }` |
| `harn service pull <name> --json` | `{ "service": ..., "files_changed": ..., "profiles_changed": [...] }` |
| `harn store show [--show-token] --json` | `{ "linked", "url", "source", "has_token", "file", "token"?: ... }` |
| `harn store link [<url>] --token-file <file> [--from-service <name>] [--source <id>] --json` | `{ "linked": true, "url", "source", "has_token": true }` |
| `harn store unlink --json` | `{ "removed": ... }` |
| `harn store sync --json` | `{ "source", "requests" }` |
| `harn stats sessions [--days n] [--split YYYY-MM-DD] --json` | `{ "windows": [...] }` session efficiency summaries |
| `harn stats skills [--days n] --json` | `{ "days", "skills": { name: { uses, last } }, "unused_local": [...] }` |

`apply` additions:

- `--live`: incremental apply to an existing generated directory.
- `--stdin-json`: read the desired disabled sets from stdin.

```json
{"disabled":{"agents":["coder"],"commands":[],"skills":[],"plugins":[],"mcps":[],"tools":["shell"]}}
```

The shorthand form with the six arrays at the top level is also accepted.

Overlay install kinds are `plugin`, `agent`, `command`, `skill`, `mcp`,
`instructions`, and `config`. For `config`, the kind is followed by the
config filename and source file (`harn profile install config opencode.jsonc patch.jsonc
--profile minimal`). For `mcp`, the server name is positional and the JSON
definition comes from `--from <json-file>` (or inline JSON). `--name` sets the
overlay id for named assets.

## Types

`Inventory`

```json
{
  "harness": "opencode",
  "source_dir": "/home/me/.harnesser/catalog",
  "items": [
    {
      "id": "coder",
      "kind": "agent",
      "name": "coder",
      "description": "...",
      "source": "global",
      "path": "/home/me/.harnesser/catalog/agents/coder.md",
      "policy": null,
      "detail": "mode subagent · model local/qwen4",
      "shadows_catalog": false
    }
  ],
  "warnings": []
}
```

With `--profile`, overlay items use `"source": "profile"` and
`"shadows_catalog": true` when they replace a catalog or builtin item with
the same kind and id.

`ApplyReport`

```json
{
  "changed": [{ "action": "create", "path": "/home/me/.harnesser/opencode/default/agents/coder.md" }],
  "warnings": [],
  "reload": "live"
}
```

`reload` is `live`, `manual`, or `none`.

`RemovalReport`

```json
{
  "kind": "plugin",
  "id": "orca",
  "backup": "/home/me/.local/state/harnesser/removed/1797-plugin-orca",
  "removed": ["/home/me/.config/opencode/plugins/orca"],
  "config_files": ["/home/me/.config/opencode/tui.json"],
  "warnings": []
}
```

`OverlayOperationReport`

```json
{
  "profile": "minimal",
  "kind": "plugin",
  "id": "caveman",
  "path": "/home/me/.harnesser/profiles/minimal/plugins/caveman",
  "manifest": "/home/me/.harnesser/profiles/minimal/manifest.json",
  "source": "path",
  "spec": "/home/me/src/caveman",
  "version": "local",
  "shadows_catalog": false,
  "warnings": []
}
```

`source` is one of `catalog`, `path`, `git`, `npm`, or `local`. Overlay list
entries flatten `OverlayEntry` fields (`kind`, `id`, `source`, `spec`,
`version`, `hash`, `installed_at`, `shadows_catalog`) and add `path` and
`exists`.

`OverlayRemovalReport`

```json
{
  "profile": "minimal",
  "kind": "plugin",
  "id": "caveman",
  "backup": "/home/me/.local/state/harnesser/removed/1797-profile-minimal-plugins-caveman",
  "removed": ["/home/me/.harnesser/profiles/minimal/plugins/caveman"],
  "manifest": "/home/me/.harnesser/profiles/minimal/manifest.json",
  "warnings": []
}
```
