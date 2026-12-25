# vm-init

[![CI](https://github.com/wagga40/vm-init/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/wagga40/vm-init/actions/workflows/ci.yml)

Provision Ubuntu development machines with an integrated terminal UI or repeatable YAML.
Ships as a single static Rust binary (`amd64` / `arm64`) with zero runtime prerequisites
— defaults install core CLI packages and Fish, while Docker, Python, networking,
security, and extra tools are opt-in.

![vm-init terminal UI showing interactive setup, live progress, SSH firewall safety countdown, drift diff, and collapsible panes](docs/assets/tui-demo.gif)

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/wagga40/vm-init/main/scripts/install.sh | sudo bash
sudo vm-init
```

First run opens the interactive TUI and saves `/opt/vm-init/config/vm-init.yml` for
subsequent runs. For air-gapped or source-only installs without `curl`:

```bash
sudo bash scripts/install.sh --from-file ./vm-init-linux-amd64
sudo bash scripts/install.sh --from-repo .
```

See [Operations](docs/operations.md#installation-and-updates) for manual static binary
downloads, v1.x in-place upgrades, and offline/vendored builds.

## Commands

| Command | Purpose | Aliases |
| --- | --- | --- |
| `sudo vm-init` | Configure on first run; apply saved settings afterward | `run`, `apply`, `--apply`, `-a` |
| `sudo vm-init plan` | Preview changes without modifying the machine | `--plan`, `-p`, `--dry-run` |
| `sudo vm-init status` | Verify settings and report configuration drift | `--status`, `-s`, `--verify` |
| `sudo vm-init setup` | Reopen guided TUI configuration | `--setup`, `-S` |
| `vm-init update --check` | Check for a newer release | `-u --check` |
| `sudo vm-init update` | Upgrade from GitHub (verified SHA-256 + rollback) | `--update`, `-u` |
| `sudo vm-init update --from-file <path>` | Upgrade offline from a local binary | `-u --from-file <path>` |
| `sudo vm-init update --from-repo <dir>` | Build and upgrade from a local git checkout | `-u --from-repo <dir>` |
| `sudo vm-init update --rollback` | Restore the previous binary offline | `-u --rollback` |
| `sudo vm-init repair failed` | Retry failed or interrupted modules | `-r failed` |
| `sudo vm-init repair dns` | Restore DNS offline | `-r dns` |

Flags work before or after the command word; run `vm-init help` for the full reference.

```bash
sudo vm-init --yes --user root,alice --features shell,docker   # unattended first run
sudo vm-init plan --config ./team.yml --only shell,docker      # targeted dry run
sudo vm-init --only shell,ufw --restore-config --no-upgrade    # restore drifted configs
sudo vm-init status --json                                     # machine-readable status
```

External edits are preserved and reported as drift rather than silently overwritten.
CLI `--user` overrides YAML `users: [...]` (otherwise the invoking sudo user is used;
`--all-users` selects root and all eligible human accounts).

## Terminal UI

Interactive TTYs render a responsive three-pane layout (auto-adapting across wide,
medium, and compact terminals):

- **Header:** mode, OS/accounts, overall status badge, and elapsed timer.
- **Inspector (left, top — `i` to fold):** selected module options, live progress, SSH firewall countdown, and drift diff (`r` restore, `k` keep).
- **Live Activity (left, bottom — `l` to fold):** auto-collapsed while idle, auto-expands on run, with follow (`f`) and live filter (`/`).
- **Modules Rail (right — `m` overlay on compact terminals):** live status and progress for all 11 modules.

Themes default to Midnight Cobalt (`--theme midnight|catppuccin|nord|ansi`, `VM_INIT_THEME`,
or `ui.theme`) and degrade automatically to ANSI-16 and `NO_COLOR`. Non-TTY streams and
`--progress plain|off` emit clean line-oriented logs without redraws.

## Documentation

- [Configuration](docs/configuration.md) — YAML schema, accounts, all 11 modules, and drift reconciliation
- [Operations](docs/operations.md) — installation, offline/source upgrades, TUI keybinds, automation, env vars, and firewall/DNS recovery
- [Development](docs/development.md) — building, testing, architecture, and release workflows

Requires Ubuntu. System changes require root.
