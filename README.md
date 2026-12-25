# vm-init

[![CI](https://github.com/wagga40/vm-init/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/wagga40/vm-init/actions/workflows/ci.yml)

Set up an Ubuntu development machine with an integrated terminal UI or repeatable YAML.
vm-init v2.0.0 ships as a single static Rust binary with **zero runtime prerequisites**
(no `yq`, `jq`, `python3`, or Bash 4+ required).

Defaults install essential packages and configure Fish. Docker, Python tools,
networking, security, and additional tools are opt-in.

## Get started

```bash
curl -fsSL https://raw.githubusercontent.com/wagga40/vm-init/main/scripts/install.sh | sudo bash
sudo vm-init
```

On first run, the interactive **Flipped Mission Control** TUI opens with the
**Midnight Cobalt** theme (auto-degrading to ANSI-16 and `NO_COLOR` as needed).
Toggle modules and accounts, preview the plan, and press `Enter` to save and apply.
Later runs reuse `/opt/vm-init/config/vm-init.yml`. Managed services and user shell
files remain in their standard system and home directories.

## Everyday commands

| Command | Purpose | Equivalent flags |
| --- | --- | --- |
| `sudo vm-init` | Configure on first run; apply saved settings afterward | `run`, `apply`, `--apply`, `-a` |
| `sudo vm-init plan` | Preview without system changes | `--plan`, `-p`, `--dry-run` |
| `sudo vm-init status` | Verify settings and report drift | `--status`, `-s`, `--verify` |
| `sudo vm-init setup` | Reopen guided TUI configuration | `--setup`, `-S` |
| `vm-init update --check` | Check for a newer release without installing it | `-u --check` |
| `sudo vm-init update --rollback` | Restore the previous installed binary offline | `-u --rollback` |
| `sudo vm-init update --from-file <path>` | Upgrade offline from a local binary | `-u --from-file <path>` |
| `sudo vm-init update --from-repo <dir>` | Build and upgrade from a local source checkout | `-u --from-repo <dir>` |
| `sudo vm-init update` | Update vm-init from its configured GitHub repository | `--update`, `-u` |
| `sudo vm-init repair failed` | Retry failed or interrupted work | `--repair failed`, `-r failed` |
| `sudo vm-init repair dns` | Restore DNS offline | `--repair dns`, `-r dns` |

Use `vm-init help` for all actions and options. Actions accept a command word,
a long flag, and a short flag; flags work before or after the action.

```bash
sudo vm-init --user root,alice,bob
sudo vm-init plan --config ./team.yml --only shell,docker
sudo vm-init --config ./team.yml --no-upgrade
sudo vm-init status --json
sudo vm-init --theme nord
```

Accounts share one configuration. CLI selection overrides `users: [...]` in YAML;
otherwise vm-init uses the invoking sudo user or the current account, including
root. `--all-users` explicitly selects root and all eligible human accounts.
Accounts must already exist.

For unattended first-run configuration:

```bash
sudo vm-init --yes --user root,alice --features shell,docker
```

Changes made outside vm-init are preserved and reported as drift. To restore
selected settings, preview and then apply with `--restore-config`.

## Terminal UI

Interactive terminals render a responsive Flipped Mission Control layout:
- **Header:** run mode, phase, OS/users, overall progress bar, and elapsed timer.
- **Inspector (left, top, collapsible with `i`):** selected module summary, quick options, and drift diff.
- **Activity Log (left, bottom, collapsible with `l`):** live output stream with follow mode (`f`) and search (`/`).
- **Modules Rail (right; toggleable overlay via `m` on compact terminals):** live status for all 11 modules.
- **Footer:** context-sensitive keybind hints (`Tab`/`Shift+Tab`, `Space`, `Enter`, `p`, `d`, `r`, `R`, `e`, `q`).

Choose a palette with `--theme midnight|catppuccin|nord|ansi`, `VM_INIT_THEME`, or
`ui.theme` in `vm-init.yml`. Over non-TTY streams or with `--progress plain|off`,
vm-init emits clean line-oriented progress without redraws. Use `status --json`
for automation.

## Static binary download

Download and verify the static musl binary for your architecture (`amd64` or `arm64`):

```bash
(
set -e
arch=$(uname -m)
case "$arch" in x86_64) arch=amd64 ;; aarch64|arm64) arch=arm64 ;; esac
asset="vm-init-linux-${arch}"
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL "https://github.com/wagga40/vm-init/releases/latest/download/${asset}" -o "$dir/${asset}"
curl -fsSL "https://github.com/wagga40/vm-init/releases/latest/download/${asset}.sha256" -o "$dir/${asset}.sha256"
(cd "$dir" && sha256sum -c "${asset}.sha256")
chmod +x "$dir/${asset}"
sudo "$dir/${asset}"
)
```

On its first normal run, a standalone binary installs itself to `/opt/vm-init/bin/vm-init`
(unless `VM_INIT_NO_SELF_INSTALL=1`) and symlinks `/usr/local/bin/vm-init`.

## Offline and repo-only upgrades

Upgrade an existing installation offline from a copied or locally built binary
(an adjacent `<binary>.sha256` sidecar is verified automatically when present),
or build and upgrade directly from a local git checkout:

```bash
sudo vm-init update --from-file ./vm-init-linux-amd64
sudo vm-init update --from-repo .
```

For fresh air-gapped installs or v1.x upgrades without `curl` or network access:

```bash
sudo bash scripts/install.sh --from-file ./vm-init-linux-amd64
sudo bash scripts/install.sh --from-repo .
```

See [Offline and source upgrades](docs/operations.md#offline-and-source-upgrades)
for vendored offline builds, privilege-dropped source builds, and cross-compiling
static Linux binaries.

## Upgrading from v1.x

v2.0.0 upgrades in place: running `scripts/install.sh` (or `vm-init update`) preserves
`/opt/vm-init/config`, `/opt/vm-init/state`, and `/opt/vm-init/logs`, reads existing
v1 two-line `.vm-init-managed` metadata, writes the v2 `key=value` format, installs
`/opt/vm-init/bin/vm-init`, and retires legacy `app/`, `.app-previous`, and `bin/yq`.

## Documentation

- [Configuration and features](docs/configuration.md)
- [Installation, updates, automation, and recovery](docs/operations.md)
- [Development and verification](docs/development.md)

Requires Ubuntu. System changes require root.
