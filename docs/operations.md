# Operations

## Installation and updates

The default layout is `/opt/vm-init/{bin,config,state,logs}` with the single static
Rust executable at `/opt/vm-init/bin/vm-init` and a symlink at `/usr/local/bin/vm-init`.
Configuration and saved run data are private to root; use `sudo` to inspect saved
configuration. No runtime dependencies (`yq`, `jq`, `python3`, or Bash 4+) are needed.

`scripts/install.sh` supports the following options:

| Flag | Environment variable | Default |
| --- | --- | --- |
| `--repo <owner/repo>` | `VM_INIT_REPO` | `wagga40/vm-init` |
| `--version <tag>` | `VM_INIT_VERSION` | `latest` |
| `--from-file <path>` | `VM_INIT_FROM_FILE` | *(unset; online download)* |
| `--from-repo <dir>` | `VM_INIT_FROM_REPO` | *(unset; online download)* |
| `--prefix <dir>` | `VM_INIT_PREFIX` | `/opt/vm-init` |
| `--no-symlink` | `VM_INIT_NO_SYMLINK` | `0` |

`VM_INIT_BIN_DIR` (default `/usr/local/bin`) controls the symlink target directory.
The installer detects `x86_64` (`amd64`) and `aarch64`/`arm64` (`arm64`), downloads
`vm-init-linux-<arch>` and its `.sha256` sidecar, verifies the exact asset digest,
validates `--version` and `--help`, atomically swaps `<prefix>/bin/vm-init`, creates
the symlink (if enabled), and records installation metadata in `<prefix>/.vm-init-managed`.

### Private repositories

Set `GH_TOKEN` or `GITHUB_TOKEN` when installing or updating from a private GitHub
repository. Tokens are sent only to the matching origin (stripped automatically
across redirects) and are redacted from logs and diagnostics.

### Self-update and rollback

```bash
vm-init update --check
sudo vm-init update
sudo vm-init update --from-file ./vm-init-linux-amd64
sudo vm-init update --from-repo .
sudo vm-init update --rollback
```

Normal runs perform a non-fatal four-second redirect check for a newer stable
release without calling the GitHub REST API and never auto-install updates. Set
`VM_INIT_UPDATE_CHECK=0` to disable passive notices; explicit `update --check`
still runs.

The updater resolves the target tag from saved `.vm-init-managed`, falling back
to the GitHub REST API when redirect lookup fails with 401/403/404 and a token is
set. It pins both binary and `.sha256` sidecar to one release tag, requires
checksum verification, validates `--version` and `--help` before and after atomic
swap, and keeps one previous binary at `<prefix>/.bin-previous` for offline
rollback. Standalone binaries keep a private `.<filename>.rollback` directory
beside the resolved executable.

A failed swap restores `<prefix>/.bin-pending` automatically; an interrupted update
is recovered on the next `update` or installer run. Rollback restores the binary
only and never reverts packages or system settings.

### Offline and source upgrades

`vm-init update` and `scripts/install.sh` support two local source flags with no
release server required (`scripts/install.sh` does not require `curl` in either mode):

- `--from-file <path>`: installs or upgrades from a prebuilt binary with **zero
  network access**. If an adjacent `<path>.sha256` file exists beside the binary,
  its SHA-256 digest is verified against the staged copy before activation (a
  mismatched or corrupt sidecar aborts the upgrade). When no `.sha256` file is
  present, the binary is validated directly via `--version` and `--help`.
- `--from-repo <dir>`: validates that `<dir>/Cargo.toml` defines `vm-init`, runs
  `cargo build --release --locked` (automatically adding `--offline` when
  `<dir>/vendor/` exists), and installs the compiled binary. When invoked under
  `sudo` on a non-root checkout, the Cargo build runs as the repository owner using
  their `~/.cargo/bin` toolchain so build scripts do not execute as root and
  `<dir>/target/` keeps normal user ownership.

Both modes stage on the target filesystem, validate `--version` and `--help`
before and after atomic swap into `<prefix>/bin/vm-init`, save the previous binary
to `<prefix>/.bin-previous` (so `sudo vm-init update --rollback` works offline),
verify the command symlink, retire legacy v1 artifacts (`app/`, `.app-previous`,
`bin/yq`), and allow reinstalling the same version for local rebuilds.

#### Upgrade an existing v2 installation offline

```bash
# Copy vm-init-linux-amd64 (and optionally vm-init-linux-amd64.sha256) to the VM, then:
sudo vm-init update --from-file ./vm-init-linux-amd64
```

Both `--from-file` and `--from-repo` work for managed installations
(`/opt/vm-init/bin/vm-init`) and standalone executables (preserving rollback
history in `.<filename>.rollback/previous`).

#### Fresh air-gapped install or v1.x offline upgrade

```bash
sudo bash scripts/install.sh --from-file ./vm-init-linux-amd64
```

`--from-file` and `--from-repo` are mutually exclusive, cannot be combined with
`--version`, and support `--prefix` and `--no-symlink` just like online installs.
Alternatively, running a standalone v2 binary directly on a fresh or v1.x VM
(`sudo VM_INIT_UPDATE_CHECK=0 ./vm-init-linux-amd64`) self-installs it into
`/opt/vm-init/bin/vm-init` on its first normal run.

#### Build and upgrade from a git repository only

**On the target Ubuntu machine** (requires Rust, `cmake`, and `build-essential`):

```bash
git pull --ff-only
sudo vm-init update --from-repo .
# Or for a fresh install / v1.x upgrade:
sudo bash scripts/install.sh --from-repo .
```

For completely air-gapped hosts with no crates.io access, run `cargo vendor` once on
a connected machine and copy the repository along with `vendor/` and
`.cargo/config.toml` to the target host — `--from-repo` detects `vendor/` and
passes `--offline` automatically (or set `CARGO_NET_OFFLINE=true` to use cached
crates in `~/.cargo`). You can also build manually with
`cargo build --release --locked` and pass `target/release/vm-init` to `--from-file`.

**Cross-compiling static binaries from a workstation** (requires `zig` and
`cargo-zigbuild`):

```bash
task build-musl   # builds dist/vm-init-linux-{amd64,arm64} and .sha256 sidecars
task verify
scp dist/vm-init-linux-amd64 dist/vm-init-linux-amd64.sha256 user@vm:/tmp/
ssh user@vm 'sudo vm-init update --from-file /tmp/vm-init-linux-amd64'
```

On air-gapped VMs, export `VM_INIT_UPDATE_CHECK=0` to skip the non-fatal 4-second
passive update check on normal runs.

### Upgrading from v1.x

v2.0.0 upgrades in place over v1.x installations:
- Legacy two-line `.vm-init-managed` files remain readable and are rewritten to
  the v2 `key=value` format.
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
| `VM_INIT_FROM_FILE` | Local binary path for offline `scripts/install.sh` installs |
| `VM_INIT_FROM_REPO` | Local source checkout path for `scripts/install.sh` builds |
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
