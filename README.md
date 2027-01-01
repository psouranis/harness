# Harness

<img src="docs/logo.svg" alt="Harness — one binary. every profile." width="720">

Give every task an OpenCode profile: agents, commands, skills, plugins, MCP
servers, and built-in tools, toggled per profile and launched isolated. One
binary: `harn`.

The local board was rebuilt for **Harness 0.1**: an ink-and-paper interface with the Windblown horse mark, Charter + JetBrains Mono typography, top-bar harness/profile switcher, a Settings hub (General, Harness, Profiles, overrides), autofix for stale disabled entries, and adjustable appearance, startup, formatting, live-update and privacy preferences.

| | |
| --- | --- |
| ![Harness board overview](docs/screenshots/board-overview.png) | ![Usage & Activity with tokens by month, activity carpet and function calls](docs/screenshots/board-activity.png) |
| ![General settings with appearance, startup, live updates and privacy](docs/screenshots/board-settings.png) | ![Changes with proposed autofix for stale disabled entries](docs/screenshots/board-changes.png) |

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/psouranis/harness/main/install.sh | sh
harn upgrade
```

From source:

```sh
git clone git@github.com:psouranis/harness.git
cd harness
make install
```

## Use

```sh
harn board            # local browser dashboard
harn gateway          # OpenAI-compatible /v1 gateway over profile presets
harn service watch hub     # pull all profiles and catalog from your server
harn store link https://host.example:8505 --token-file token --source laptop  # share activity/logs
harn launch lean      # launch OpenCode with a profile
harn launch lean --box fix-login   # the same, confined to its own Git worktree
harn profile use lean         # make this folder use that profile
harn usage            # what agents used, per profile
harn upgrade          # update harn
```

See [docs/usage.md](docs/usage.md) for the full guide, plus
[profiles](docs/profiles.md), [boxes](docs/boxes.md), [architecture](docs/architecture.md),
[evaluation](docs/eval.md), and the [audit notes](docs/audit.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
