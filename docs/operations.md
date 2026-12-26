# Operations

## Installation and updates

The managed layout lives under `/opt/vm-init/{bin,config,state,logs}` with the static
executable at `/opt/vm-init/bin/vm-init` and a symlink at `/usr/local/bin/vm-init`.
Configuration and state are private to root.

### Installer (`scripts/install.sh`)

| Flag | Environment variable | Default |
| --- | --- | --- |
| `--repo <owner/repo>` | `VM_INIT_REPO` | `wagga40/vm-init` |
| `--version <tag>` | `VM_INIT_VERSION` | `latest` |
| `--from-file <path>` | `VM_INIT_FROM_FILE` | *(unset; online download)* |
| `--from-repo <dir>` | `VM_INIT_FROM_REPO` | *(unset; online download)* |
| `--prefix <dir>` | `VM_INIT_PREFIX` | `/opt/vm-init` |
| `--no-symlink` | `VM_INIT_NO_SYMLINK` | `0` |

`VM_INIT_BIN_DIR` (default `/usr/local/bin`) overrides the symlink directory. Online
installs detect `amd64` / `arm64`, verify the `.sha256` sidecar, validate `--version`
and `--help`, swap atomically on the target filesystem, and write `<prefix>/.vm-init-managed`.
Set `GH_TOKEN` or `GITHUB_TOKEN` for private repositories (tokens are stripped across
redirects and redacted from logs).

### Manual static binary download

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

On its first normal run, a standalone binary self-installs into `/opt/vm-init/bin/vm-init`
(unless `VM_INIT_NO_SELF_INSTALL=1`) and links `/usr/local/bin/vm-init`.

### Self-update and rollback

```bash
vm-init update --check
sudo vm-init update
sudo vm-init update --from-file ./vm-init-linux-amd64
sudo vm-init update --from-repo .
sudo vm-init update --rollback
```

- Normal runs do a non-fatal 4-second redirect check for newer releases without calling
  the GitHub API and never auto-install; set `VM_INIT_UPDATE_CHECK=0` on air-gapped
  machines (`update --check` still works explicitly).
- Online `update` pins binary and `.sha256` to one release tag (falling back to the
  GitHub API on 401/403/404 when a token is set) and refuses releases without a valid
  checksum.
- Every upgrade validates `--version` and `--help` before and after atomic swap,
  auto-recovers `<prefix>/.bin-pending` if interrupted, and keeps the previous binary
  at `<prefix>/.bin-previous` (or `.<filename>.rollback/previous` for standalone
  binaries) so `update --rollback` works offline. Rollback restores the binary only.

### Offline and source upgrades

Both `vm-init update` and `scripts/install.sh` accept two local modes with no release
server required (`scripts/install.sh` does not require `curl` in either mode; both
modes are mutually exclusive with each other and with `--version`, and allow
reinstalling the same version):

- **`--from-file <path>`** — zero-network install or upgrade from a local binary. If an
  adjacent `<path>.sha256` exists, its digest is verified against the staged copy
  before activation (mismatch or corrupt sidecar aborts); otherwise the binary is
  validated directly via `--version` and `--help`.
- **`--from-repo <dir>`** — verifies `<dir>/Cargo.toml` defines `vm-init`, runs
  `cargo build --release --locked` (auto-adding `--offline` when `<dir>/vendor/`
  exists; set `CARGO_NET_OFFLINE=true` to use cached crates in `~/.cargo`), and
  installs the built binary. Under `sudo` on a non-root checkout, Cargo runs as the
  repository owner using their `~/.cargo/bin` toolchain so build scripts do not run as
  root and `<dir>/target/` stays user-owned.

```bash
# Build and upgrade directly on an Ubuntu host (requires Rust, cmake, build-essential)
git pull --ff-only
sudo vm-init update --from-repo .          # or: sudo bash scripts/install.sh --from-repo .

# Cross-compile static musl binaries on a workstation (requires zig + cargo-zigbuild)
task build-musl && task verify
scp dist/vm-init-linux-amd64 dist/vm-init-linux-amd64.sha256 user@vm:/tmp/
ssh user@vm 'sudo vm-init update --from-file /tmp/vm-init-linux-amd64'
```

For fully air-gapped source builds, run `cargo vendor` once on a connected machine and
copy the checkout together with `vendor/` and `.cargo/config.toml`.

### Upgrading from v1.x

Running `sudo vm-init --update` on an existing v1.x installation (or running
`scripts/install.sh`) upgrades in place:
- Releases include small `vm-init.tar.gz` (tarball) and `vm-init` (single-file bundle)
  compatibility bridges so v1.11–v1.12 tarball installs switch directly to the v2 static
  binary in one command, and v1.6–v1.12 single-file bundles (including `/opt/vm-init/app/vm-init`)
  as well as v1.6–v1.10 flat installs finish switching automatically on the next `sudo vm-init` run.
- Preserves `/opt/vm-init/{config,state,logs}` and converts two-line `.vm-init-managed`
  metadata to the v2 `key=value` format.
- Retires legacy `<prefix>/app/`, `<prefix>/.app-previous`, `<prefix>/bin/yq`, and
  legacy flat v1 scripts after the new binary validates.
- Migrates legacy `/etc/vm-init`, `/var/lib/vm-init`, and `vm-init-*.log` paths with
  compatibility symlinks on mutating runs unless a conflict or pending firewall
  confirmation exists.

## Terminal UI

On an interactive TTY with `--progress auto`, vm-init launches the responsive
three-pane TUI (**Wide** `>=110×20`, **Medium** `80..109`, **Compact** `<80` or `<18`).
Live Activity auto-collapses while idle and expands automatically when a run starts.

| Key | Action |
| --- | --- |
| `Tab` / `Shift+Tab` | Cycle focus (Modules, Inspector, Live Activity) |
| `Up`/`Down`, `j`/`k` | Navigate modules or scroll focused pane |
| `PgUp`/`PgDn`, `Home`/`End` | Scroll Live Activity or Inspector |
| `i` / `l` | Fold or expand Inspector / Live Activity |
| `m` | Toggle Modules Rail overlay (compact terminals) |
| `M` | Pause or resume mouse capture for terminal text selection |
| `/` | Filter Live Activity lines (`Esc` clears) |
| `f` | Toggle Live Activity follow mode |
| `Space` | Enable or disable selected module (setup / plan) |
| `u` | Cycle target accounts (setup) |
| `Left`/`Right`, `o`, `1`–`5` | Select or toggle quick module options (setup / plan) |
| `d` | Open drift diff in Inspector |
| `[` / `]` | Cycle drifted resources in selected module (when viewing drift) |
| `a` | Accept selected drift persistently (mutable runs and root `status` TUI) |
| `A` | Accept all acceptable drifts in module (mutable runs and root `status` TUI) |
| `k` | Keep selected drift for this session only (when viewing drift) |
| `r` | Restore drifted module to YAML (mutable modes; disabled in `status` and `plan`) |
| `R` | Retry failed modules (mutable modes) |
| `p` | Run dry-run plan |
| `Enter` | Save configuration and apply (setup) |
| `e` | Suspend TUI and edit YAML in `$EDITOR` |
| `Esc` / `q` | Close overlay/filter/drift view; quit when idle |
| `Ctrl+C` | Interrupt active run and run graceful cleanup |

Select a theme with `--theme midnight|catppuccin|nord|ansi`, `VM_INIT_THEME`, or
`ui.theme`. Truecolor terminals default to Midnight Cobalt and degrade cleanly to
ANSI-16 or `NO_COLOR`.

In a root `status` TUI, `a` and `A` take `run.lock`, persist `accepted_drift: true` on
the inspected baseline, and auto-re-verify the module without modifying host configs
(`r` remains disabled; `plan` and `setup` `p` previews stay strictly read-only). Removal
drift on disabled modules or dropped accounts cannot be accepted.

When a run finishes, the TUI plays a brief one-shot completion sweep, settles into a
persistent Finish Banner pinned at the top of the Inspector (with outcome-colored
header chrome, retitled `Run Log (finished)`, and `[ q Quit ]` pinned first in the
footer), and prints a concise post-exit shell recap (outcome, elapsed time, counts,
log path, and next command) after restoring the normal screen buffer.

### Mouse navigation

Mouse capture is enabled by default in the TUI: click panes to focus, click panel
headers to collapse/expand, click module rows to select, double-click or right-click
a module row to toggle it in setup mode, click inline account/option/action/footer
pills, click outside the compact Modules overlay to dismiss it, and hover-scroll
over Modules, Inspector, or Live Activity with the mouse wheel. Press `M` (or click
the footer `M Mouse` pill) to pause mouse capture for normal terminal click-drag
text selection, or start with `--no-mouse` / `VM_INIT_NO_MOUSE=1`. Mouse capture is
unconditionally disabled on normal exit, `Ctrl+C`, `$EDITOR` suspend, and panics.

## Automation and diagnostics

```bash
sudo vm-init --yes --user root,alice --features shell,docker
sudo vm-init --config /opt/vm-init/config/team.yml --user alice,bob --fail-fast
sudo vm-init status --json --config /opt/vm-init/config/team.yml > status.json
sudo vm-init repair failed
```

- First-run setup requires a TTY or `--yes`; an existing config applies without
  prompting. Config is saved before execution so `repair failed` resumes the exact
  config, accounts, and unfinished modules.
- Non-TTY streams and `--progress plain|off` emit plain line output without redraws;
  log files strip ANSI sequences and redact tokens.
- `status --json` writes schema v1 to stdout (`configuration_state`: `in_sync`,
  `pending`, `drifted`, `unknown`, `not_checked`) and diagnostics to stderr.
  Drifted entries may include additive optional `key` and `details` fields (field
  comparisons, unified file diffs, and notes). Pending removals for disabled managed
  modules emit `status: "pending_removal"` (`desired_state: "absent"`) and exit `1` on
  `status` (`plan` exits `0`); completed removals emit `status: "removed"`.
- If `<state_dir>/inventory.json` is unreadable (for example, running `status`
  without `sudo`) or corrupt, `apply` and `plan` fail with an error rather than
  guessing ownership, while `status --json` emits valid schema v1 JSON with
  `configuration_state: "unknown"` and exits `1`.

## Declarative clean removal

`vm-init` records per-module ownership in `<state_dir>/inventory.json` (mode `0600`,
saved incrementally after each module completes during `apply`). Whole-module removals
run first in reverse dependency order (`shell` -> ... -> `fail2ban` -> `ufw` -> `apt`)
before enabled modules converge forward; output stays in canonical module order.

```bash
sudo vm-init plan                    # preview removals (exit 0)
sudo vm-init apply                   # remove owned resources, keep /var/lib/docker
sudo vm-init apply --purge           # purge packages and delete managed data dirs
sudo vm-init status                  # exits 1 if pending removals remain
```

- `--only` and `--skip` exclude modules from removal as well as apply.
- Externally edited configs/rules are preserved as drift during removal unless
  `--restore-config` or `--force` is supplied.
- Clean removals that emit advisory warnings (`ufw` disabled) or required actions
  (`kernel` reboot required) stay `removed` while still displaying all notes.
- Hosts upgraded from v2.0.x without `inventory.json` bootstrap lazily from existing
  state and baselines; pre-inventory APT packages are never auto-uninstalled and emit
  a manual-cleanup warning if `apt` is disabled.
- `repair failed` resumes failed removal modules and preserves `last.purge` and
  `last.cli_users_explicit`.

## Interruption and recovery

- **Process cleanup:** independent modules keep running after a failure unless
  `--fail-fast` is set. `Ctrl+C` signals the active process group, waits
  `VM_INIT_STOP_GRACE`, and exits `130` (`SIGINT`), `143` (`SIGTERM`), or `129`
  (`SIGHUP`).
- **Interrupted APT:** wait for active APT tasks (never delete lock files), inspect
  `sudo dpkg --audit`, run `sudo dpkg --configure -a` if needed, then run
  `sudo vm-init repair failed`.
- **Firewall lockout protection:** remote UFW changes preserve the active SSH port
  (pass `sudo --preserve-env=SSH_CONNECTION` if SSH detection is unavailable) and
  schedule automatic rollback after 120s (`VM_INIT_FIREWALL_CONFIRM_SECONDS`). Confirm
  from a **new SSH session**:
  ```bash
  sudo vm-init confirm-firewall
  ```
  Only vm-init-tagged rules are removed when deleted from YAML.
- **Offline DNS recovery:** DNS changes snapshot files, resolver links, and per-link
  settings and roll back on failure. Built-in offline recovery:
  ```bash
  sudo vm-init repair dns
  sudo vm-init repair dns --with-fallback   # optional: --iface <name> --fallback "1.1.1.1 9.9.9.9"
  ```
  After recovery, set `dns.enabled: false` or restore with `--only dns --restore-config`.
- **Fail2ban:** supports `fail2ban.jails.sshd.enabled`; inspect with
  `systemctl status fail2ban` and `journalctl -u fail2ban`.

## Environment settings

| Variable | Default / behavior |
| --- | --- |
| `VM_INIT_PREFIX` | `/opt/vm-init` |
| `VM_INIT_BIN_DIR` | `/usr/local/bin` |
| `VM_INIT_STATE_DIR` / `VM_INIT_STATE_FILE` | `<prefix>/state` / `<state_dir>/state.env` |
| `VM_INIT_NO_SYMLINK` / `VM_INIT_NO_SELF_INSTALL` | `0`; set `1` to skip symlink / standalone self-install |
| `VM_INIT_REPO` | `wagga40/vm-init` |
| `VM_INIT_FROM_FILE` / `VM_INIT_FROM_REPO` | Local binary / source checkout for `scripts/install.sh` |
| `VM_INIT_UPDATE_CHECK` | `1`; `0` disables passive 4s update notices |
| `VM_INIT_THEME` | `midnight` (`catppuccin`, `nord`, `ansi`) |
| `VM_INIT_PROGRESS` / `VM_INIT_PROGRESS_INTERVAL` | `auto` (`plain`, `off`) / `15`s |
| `VM_INIT_MIN_DISK_MB` | `2048`; `0` disables disk preflight |
| `VM_INIT_APT_LOCK_TIMEOUT` | `1800`s |
| `VM_INIT_CMD_TIMEOUT` / `VM_INIT_STOP_GRACE` | `900`s (`0` unlimited) / `15`s |
| `VM_INIT_PROMPT_TIMEOUT` | `600`s |
| `VM_INIT_FIREWALL_CONFIRM_SECONDS` | `120`s |
| `VM_INIT_CURL_CONNECT_TIMEOUT` / `VM_INIT_CURL_MAX_TIME` | `15`s / `300`s |
| `VM_INIT_RETRIES` / `VM_INIT_RETRY_DELAY` | `3` (1–10) / `2`s (0–99) |
| `VM_INIT_FORCE` / `VM_INIT_NO_UPGRADE` / `VM_INIT_RESTORE_CONFIG` / `VM_INIT_PURGE` | `0`; set `1` as default for matching CLI flags |
| `VM_INIT_ACCEPT_DRIFT` | `0`; set `1` to accept enabled-module drift (`--accept-drift`; mutually exclusive with `--restore-config` and `--force`) |
| `GH_TOKEN` / `GITHUB_TOKEN` | Token for private GitHub repositories |
| `NO_COLOR` / `VM_INIT_NO_COLOR` / `VM_INIT_FORCE_COLOR` | Color overrides |
| `VM_INIT_NO_MOUSE` | `0`; set `1` to disable TUI mouse capture (same as `--no-mouse`) |
