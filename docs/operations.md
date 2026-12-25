# Operations

## Installation and updates

The default layout is `/opt/vm-init/{bin,config,state,logs}` with the single static
Rust executable at `/opt/vm-init/bin/vm-init` and a symlink at `/usr/local/bin/vm-init`.
Configuration and saved run data are private to root; use `sudo` to inspect saved
configuration. No runtime dependencies (`yq`, `jq`, `python3`, or Bash 4+) are needed.

`scripts/install.sh` supports both GitHub and Forgejo instances:

| Flag | Environment variable | Default |
| --- | --- | --- |
| `--forge-url <url>` | `VM_INIT_FORGE_URL` | `https://github.com` |
| `--repo <owner/repo>` | `VM_INIT_REPO` | `wagga40/vm-init` |
| `--version <tag>` | `VM_INIT_VERSION` | `latest` |
| `--prefix <dir>` | `VM_INIT_PREFIX` | `/opt/vm-init` |
| `--no-symlink` | `VM_INIT_NO_SYMLINK` | `0` |

`VM_INIT_BIN_DIR` (default `/usr/local/bin`) controls the symlink target directory.
The installer detects `x86_64` (`amd64`) and `aarch64`/`arm64` (`arm64`), downloads
`vm-init-linux-<arch>` and its `.sha256` sidecar, verifies the exact asset digest,
validates `--version` and `--help`, atomically swaps `<prefix>/bin/vm-init`, creates
the symlink (if enabled), and records metadata in `<prefix>/.vm-init-managed`:

```ini
bin_dir=/usr/local/bin
no_symlink=0
forge_url=https://github.com
repo=wagga40/vm-init
```

### Private repositories

Set `FORGEJO_TOKEN` when installing or updating from a private Forgejo instance,
or `GH_TOKEN` / `GITHUB_TOKEN` for private GitHub repositories. Tokens are sent
only to the matching origin (stripped automatically across redirects) and are
redacted from logs and diagnostics.

### Self-update and rollback

```bash
vm-init update --check
sudo vm-init update
sudo vm-init update --forge-url https://codeberg.org
sudo vm-init update --rollback
```

Normal runs perform a non-fatal four-second redirect check for a newer stable
release without calling forge REST APIs and never auto-install updates. Set
`VM_INIT_UPDATE_CHECK=0` to disable passive notices; explicit `update --check`
still runs.

The updater resolves the target tag from `--forge-url` / `VM_INIT_FORGE_URL` /
saved `.vm-init-managed`, falling back to the forge REST API when redirect lookup
fails with 401/403/404 and a matching token is set. It pins both binary and
`.sha256` sidecar to one release tag, requires checksum verification, validates
`--version` and `--help` before and after atomic swap, and keeps one previous
binary at `<prefix>/.bin-previous` for offline rollback. Standalone binaries keep
a private `.<filename>.rollback` directory beside the resolved executable.

A failed swap restores `<prefix>/.bin-pending` automatically; an interrupted update
is recovered on the next `update` or installer run. Rollback restores the binary
only and never reverts packages or system settings.

### Upgrading from v1.x

v2.0.0 upgrades in place over v1.x installations:
- Legacy two-line `.vm-init-managed` files remain readable and are rewritten to
  the v2 `key=value` format (`bin_dir`, `no_symlink`, `forge_url`, `repo`).
- `/opt/vm-init/config`, `/opt/vm-init/state`, and `/opt/vm-init/logs` are preserved.
- Legacy `<prefix>/app/`, `<prefix>/.app-previous`, and `<prefix>/bin/yq` are
  removed after the new binary is validated and activated.
- Legacy `/etc/vm-init`, `/var/lib/vm-init`, and `vm-init-*.log` paths migrate into
  the canonical layout with compatibility symlinks during mutating runs unless a
  conflict or pending firewall confirmation exists.

## Terminal UI and keybinds

When attached to a TTY with `--progress auto`, vm-init launches the Flipped Mission
Control TUI (responsive tiers: Wide `>=110x20`, Medium `80..109`, Compact `<80` or
`<18`).

| Key | Action |
| --- | --- |
| `Tab` / `Shift+Tab` | Cycle focus across Modules, Inspector, and Activity Log |
| `Up`/`Down`, `j`/`k` | Navigate modules or scroll focused pane |
| `PgUp`/`PgDn`, `Home`/`End` | Scroll Activity Log or Inspector |
| `i` / `l` | Collapse or expand Inspector / Activity Log panes |
| `m` | Toggle Modules Rail overlay (compact terminals) |
| `/` | Filter Activity Log lines |
| `f` | Toggle Activity Log follow mode |
| `Space` | Toggle selected module enabled/disabled (setup or plan) |
| `u` | Cycle target accounts (setup) |
| `Left`/`Right`, `o`, `1`-`5` | Select or toggle quick module options (setup or plan) |
| `d` | Focus drift diff in Inspector |
| `p` | Run dry-run plan |
| `Enter` | Save configuration and apply (setup) |
| `r` | Restore drifted module to YAML (when mutable) |
| `R` | Retry failed modules (when mutable) |
| `e` | Suspend TUI and open configuration in `$EDITOR` |
| `Esc` | Close overlay, clear filter, or exit drift view |
| `q` | Quit when idle |
| `Ctrl+C` | Interrupt active run and trigger graceful cleanup |

Set `--theme midnight|catppuccin|nord|ansi`, `VM_INIT_THEME`, or `ui.theme` in
YAML. Truecolor terminals default to Midnight Cobalt and degrade cleanly to
ANSI-16 or `NO_COLOR`.

## Automation and diagnostics

```bash
sudo vm-init --yes --user root,alice --features shell,docker
sudo vm-init --config /opt/vm-init/config/team.yml --user alice,bob --fail-fast
sudo vm-init status --json --config /opt/vm-init/config/team.yml > status.json
sudo vm-init repair failed
```

First-run configuration needs a terminal or `--yes`. An existing explicit
configuration applies without prompting. Configuration is saved before modules
run; retries use the exact saved configuration, accounts, and unfinished modules.

For non-TTY streams, `--progress plain` emits periodic lines, and `--progress off`
suppresses periodic updates. Logs omit redraws and ANSI escape sequences.

`status --json` emits schema version 1 on stdout and diagnostics on stderr,
including run/configuration identifiers, module outcomes, `configuration_state`
(`in_sync`, `pending`, `drifted`, `unknown`, `not_checked`), diffs, and messages.

## Interruption and package recovery

A failed module normally leaves independent modules running; blocked work appears
as **Not run** with a reason. Use `--fail-fast` to stop scheduling after the first
failure. Press Ctrl+C once to interrupt: vm-init signals the supervised command
group, waits `VM_INIT_STOP_GRACE`, and exits with code 130 (SIGINT), 143 (SIGTERM),
or 129 (SIGHUP).

After an interrupted package operation, wait for other APT tasks to finish, never
remove lock files, inspect `sudo dpkg --audit`, run `sudo dpkg --configure -a` if
needed, and resume with `sudo vm-init repair failed`.

## Environment settings

| Environment setting | Default |
| --- | --- |
| `VM_INIT_PREFIX` | `/opt/vm-init` |
| `VM_INIT_BIN_DIR` | `/usr/local/bin` |
| `VM_INIT_NO_SYMLINK` | `0`; `1` skips command symlink |
| `VM_INIT_NO_SELF_INSTALL` | `0`; `1` skips standalone self-install |
| `VM_INIT_FORGE_URL` | `https://github.com` |
| `VM_INIT_REPO` | `wagga40/vm-init` |
| `VM_INIT_THEME` | `midnight` (`catppuccin`, `nord`, `ansi`) |
| `VM_INIT_MIN_DISK_MB` | `2048`; `0` disables the disk preflight |
| `VM_INIT_APT_LOCK_TIMEOUT` | `1800` seconds |
| `VM_INIT_CMD_TIMEOUT` | `900` seconds; `0` disables it |
| `VM_INIT_STOP_GRACE` | `15` seconds before force-stopping a command group |
| `VM_INIT_PROGRESS_INTERVAL` | `15` seconds between plain progress lines |
| `VM_INIT_PROGRESS` | `auto` (`plain`, `off`) |
| `VM_INIT_CURL_CONNECT_TIMEOUT` | `15` seconds |
| `VM_INIT_CURL_MAX_TIME` | `300` seconds per transfer |
| `VM_INIT_RETRIES` | `3` attempts for transient failures, up to `10` |
| `VM_INIT_RETRY_DELAY` | `2` seconds initial retry backoff |
| `VM_INIT_UPDATE_CHECK` | `1`; `0` disables passive release notices |
| `FORGEJO_TOKEN` | Token for private Forgejo instances |
| `GH_TOKEN` / `GITHUB_TOKEN` | Token for private GitHub repositories |
| `NO_COLOR` / `VM_INIT_NO_COLOR` | Disable colors |
| `VM_INIT_FORCE_COLOR` | `1` forces colors |

## Firewall and DNS recovery

Remote firewall changes preserve the current SSH port and schedule rollback after
120 seconds (`VM_INIT_FIREWALL_CONFIRM_SECONDS`). Confirm from a **new SSH session**:

```bash
sudo vm-init confirm-firewall
```

Only vm-init-tagged rules are removed when deleted from YAML; unrelated rules are
preserved. If SSH detection is unavailable, use `sudo --preserve-env=SSH_CONNECTION`.

DNS activation saves files, resolver links, service state, and per-link settings,
and rolls back automatically on failure. Offline recovery is built directly into
the binary:

```bash
sudo vm-init repair dns
sudo vm-init repair dns --with-fallback
```

`--with-fallback` permits temporary public DNS if restoration is insufficient.
Use `--iface <name>` or `--fallback "1.1.1.1 9.9.9.9"` when needed. After recovery,
disable DNS management or restore explicitly with `--only dns --restore-config`.

Fail2ban supports `fail2ban.jails.sshd.enabled`. Inspect failures with
`systemctl status fail2ban` and `journalctl -u fail2ban`.
