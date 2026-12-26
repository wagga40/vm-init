# Operations

[Install](#installation-and-updates) · [Shortcuts](#terminal-ui) ·
[Automation](#automation-and-diagnostics) · [Removal](#declarative-clean-removal) ·
[Recovery](#interruption-and-recovery) · [Settings](#environment-settings)

## Installation and updates

The [Ubuntu installer](../README.md#install) detects `amd64` or `arm64` and
verifies the release's SHA-256 checksum.

```text
/usr/local/bin/vm-init → /opt/vm-init/bin/vm-init

/opt/vm-init/
├── config/vm-init.yml   saved settings
├── state/               checkpoints, inventory and baselines
└── logs/                run logs
```

Use `sudo` for `plan` and `status` to read private configuration and state.

### Installer options

| Option | Environment variable | Default |
| --- | --- | --- |
| `--forge-url <url>` | `VM_INIT_FORGE_URL` | `https://github.com` |
| `--repo <owner/repo>` | `VM_INIT_REPO` | `wagga40/vm-init` |
| `--version <tag>` | `VM_INIT_VERSION` | `latest` |
| `--from-file <path>` | `VM_INIT_FROM_FILE` | Unset |
| `--from-repo <dir>` | `VM_INIT_FROM_REPO` | Unset |
| `--prefix <dir>` | `VM_INIT_PREFIX` | `/opt/vm-init` |
| `--no-symlink` | `VM_INIT_NO_SYMLINK` | `0` |

For Forgejo, set `--forge-url` and `--repo`. The installer saves both in
`<prefix>/.vm-init-managed` for updates. Private releases use `GH_TOKEN` or
`GITHUB_TOKEN` on GitHub and `FORGEJO_TOKEN` on Forgejo.

### Manual static binary download

Run in Bash on Ubuntu to verify a download and open guided setup.

```bash
(
  set -e
  asset="vm-init-linux-$(dpkg --print-architecture)"
  base="https://github.com/wagga40/vm-init/releases/latest/download"
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  cd "$dir"
  curl -fsSLO "$base/$asset"
  curl -fsSLO "$base/$asset.sha256"
  sha256sum -c "$asset.sha256"
  chmod +x "$asset"
  sudo "./$asset" setup
)
```

On confirmation, the binary installs itself unless a managed binary already
exists or `VM_INIT_NO_SELF_INSTALL=1` is set.

### Self-update and rollback

| Task | Command |
| --- | --- |
| Check for a newer release | `vm-init update --check` |
| Install the latest release | `sudo vm-init update` |
| Restore the previous binary offline | `sudo vm-init update --rollback` |

Set `VM_INIT_UPDATE_CHECK=0` to skip the four-second update check during
normal runs. Explicit checks still work.

Online updates require a matching checksum from the same release tag.
vm-init checks `--version` and `--help` before and after the atomic swap.
The next update or rollback recovers interrupted swaps. Rollback restores
only the executable.

### Offline and source upgrades

Both local sources work without `curl`. Run the installer from a checkout
and omit `--version` for local installs.

| Task | Command |
| --- | --- |
| Install binary | `sudo bash scripts/install.sh --from-file ./vm-init-linux-amd64` |
| Update binary | `sudo vm-init update --from-file ./vm-init-linux-amd64` |
| Install from source | `sudo bash scripts/install.sh --from-repo .` |
| Update from source | `sudo vm-init update --from-repo .` |

Copy the correct **binary** and its `.sha256` file together. A bad checksum
stops installation. Without that file, only version and help checks run.

**Source builds** require a trusted checkout, Rust, Cargo, CMake and
`build-essential`. vm-init runs `cargo build --release --locked` as the
checkout owner when possible.
It can run as root if the owner or toolchain cannot be resolved.

For **offline builds**, use cached crates with `CARGO_NET_OFFLINE=true`
or copy `vendor/` and the `.cargo/config.toml` settings from `cargo vendor`.
The presence of `vendor/` adds `--offline`.

### Upgrading from v1.x

Run `sudo vm-init --update` or rerun the installer. Tarball installs
(v1.11–v1.12) switch immediately. Single-file (v1.6–v1.12) and flat
(v1.6–v1.10) installs finish on the next `sudo vm-init` run.

Upgrades preserve configuration, state and logs. Apply migrates legacy paths
unless a conflict or pending firewall confirmation blocks migration.

## Terminal UI

Interactive `setup`, `apply`, `plan`, `status` and `repair failed` use this
layout by default. Redirecting input or output skips the interface, as do
`--yes`, `--json`, `--progress plain` and `--progress off`.

```text
┌──────────────────────────┬──────────────┐
│ Inspector                │ Modules      │
│ Options, preview, edits  │ Selection    │
├──────────────────────────┤ and progress │
│ Live Activity → Run Log  │              │
└──────────────────────────┴──────────────┘
```

| Keys | Action |
| --- | --- |
| `Esc` | Dismiss an overlay, filter or drift view |
| `Tab` / `Shift+Tab` | Move between panes |
| `↑` `↓` or `j` `k` | Select a module or scroll |
| `PgUp` `PgDn` `Home` `End` | Scroll details or logs |
| `i` / `l` | Fold the Inspector / activity log |
| `m` | Show modules on compact screens (under 80 columns or 18 rows) |
| `/` and `f` | Filter activity and toggle follow mode |
| `Space` | Toggle a module in setup or plan |
| `←` `→` then `o`, or `1`–`5` | Toggle a quick option in setup or plan |
| `u` / `e` | In setup, cycle accounts / edit YAML in `$EDITOR` |
| `p` | Preview changes without applying them |
| `Enter` | Save and apply in setup. Review removals with `p` first |
| `R` | Retry failures after apply or repair |
| `Ctrl+C` / `q` | Interrupt and clean up / quit when idle |

Press `q` after completion for a shell summary.

**In development**, `?` opens help and setup asks for a second `Enter`
to confirm removals. In a preview after a completed run, `Esc` returns
to the result and `q` preserves its exit code.

### Inspect local changes

Press `d` for [drift](configuration.md#repeat-runs-and-drift), `[` or `]`
to browse differences, and `k` to acknowledge one for this session.

| After a run | Apply or repair | Root status | Plan or preview |
| --- | --- | --- | --- |
| Accept one change | `a` | `a` | — |
| Accept all eligible module edits | `A` | `A` | — |
| Restore the module from YAML | `r` | — | — |

In `sudo vm-init status`, acceptance updates only the baseline under
`run.lock`. The module is rechecked after the last eligible edit.
Removal drift cannot be accepted.

### Mouse navigation

Click a pane to focus, its header to fold, or an option to change it.
Double-click or right-click a module in setup to toggle it. Press `M`
to pause capture for text selection, or start with `--no-mouse`.

## Automation and diagnostics

For unattended setup, pass `--yes` with an existing account and the
[features to enable](configuration.md#select-features-or-limit-a-run).

```bash
sudo vm-init --yes --user alice --features shell,docker
```

For [existing YAML](configuration.md#start-with-yaml), review the plan
first. Apply runs without prompting.

```bash
sudo vm-init plan --config ./team.yml
sudo vm-init apply --config ./team.yml --fail-fast
sudo vm-init status --config ./team.yml --json
```

| Command | Exit `0` | Exit `1` |
| --- | --- | --- |
| `plan` | Preview finished. Check warnings | Could not run the preview |
| `apply` | Completed, possibly with warnings | Failed or blocked work |
| `status` | Selected checks passed | Drift, pending work or failed checks |

Pending changes and removals alone leave `plan` at `0`. **In v2.2.0,
inspection errors can also return `0`.** Check for `inspection skipped`
and `plan error` before applying.

`status --json` sends schema v1 to stdout and diagnostics to stderr.

| Field | Meaning |
| --- | --- |
| `configuration_state` | `in_sync`, `pending`, `drifted`, `unknown` or `not_checked` |
| `differences[]` | Expected and observed values, reason, optional `key` and `details` |
| `observed_state` | Result of verification. Read `detail` for diagnostics |
| `status` | `pending_removal` for incomplete removal (`desired_state: absent`) |

An unreadable or corrupt inventory stops `plan` and `apply`.
If configuration loads, `status --json` reports `unknown` and exits `1`.

Use `--verbose` for command output, `--log-file <path>` to redirect logs
or `--no-log` to skip them. Logs redact tokens and strip colors.

**In development**, incomplete previews exit `1`, failed probes report
`observed_state: unknown`, and commands fail above 8 MiB per output stream.

### Command aliases

| Command | Aliases |
| --- | --- |
| `apply` | `run`, `--run`, `--apply`, `-a` |
| `plan` | `--plan`, `--dry-run`, `-p` |
| `status` | `--status`, `--verify`, `-s` |
| `setup` | `--setup`, `-S` |
| `update` | `--update`, `-u` |
| `repair` | `--repair`, `-r` |

## Declarative clean removal

> **Before removing modules on v2.2.0**, check the preview and back up shared
> data. `--purge` can delete Docker and containerd data, `/etc/docker`,
> `/opt/pipx` and the GRUB backup. It can also reset UFW rules. Removing
> UFW can disable filtering even without `--purge`.

After disabling a module or option, or dropping a package, tool or
[account](configuration.md#accounts), choose one path.

```text
sudo vm-init plan          →  sudo vm-init apply
sudo vm-init plan --purge  →  sudo vm-init apply --purge
```

vm-init tracks ownership in `<state_dir>/inventory.json`.
[Local edits](configuration.md#repeat-runs-and-drift) can block removal.
Check which safeguards your build includes before using `--purge`.

| Resource | v2.2.0 release | In development |
| --- | --- | --- |
| APT purge | Requests `--auto-remove` | Blocks additional removals |
| GRUB backup | Can delete an existing backup | Requires a matching checksum |
| Docker and pipx | Can delete shared directories | Keeps shared data |
| Shared UFW | Purge resets and disables UFW | Removes only tagged rules |
| UFW (vm-init only) | Can disable UFW | Can disable UFW |

On v2.0.x upgrades without inventory, pre-existing APT packages need manual
cleanup. Read notes even after `removed` for firewall changes or a reboot.

## Interruption and recovery

### Firewall over SSH

When vm-init detects SSH during UFW setup, it preserves the active port
and starts a 120-second timer by default. **Keep the original connection open.**

```text
Firewall changes begin
├─ New SSH session → sudo vm-init confirm-firewall → keep changes
└─ Timer expires without confirmation             → roll back
```

If detection fails, invoke vm-init with `sudo --preserve-env=SSH_CONNECTION`.

### Retry a failed run

After fixing the cause, run `sudo vm-init repair failed`. It reuses the saved
configuration, accounts, purge and drift choices.

Wait for any active APT process to finish. Never delete its lock files.

| Problem | Next step |
| --- | --- |
| APT interrupted | Run `sudo dpkg --audit`, then `sudo dpkg --configure -a` if needed |
| DNS broken | Run `sudo vm-init repair dns` |
| DNS still fails | Retry with `sudo vm-init repair dns --with-fallback` |
| Fail2ban | Inspect `systemctl status fail2ban` and `journalctl -u fail2ban` |

DNS repair uses the saved snapshot when available, without YAML or downloads.
Options include `--iface <name>` and `--fallback "1.1.1.1 9.9.9.9"`.
**Set `dns.enabled: false` before applying again.**

Independent modules continue unless you pass `--fail-fast`. Interruption returns
`130` for Ctrl+C, `143` for SIGTERM or `129` for SIGHUP.

**In development**, checkpoint or inventory write failures stop further
changes. Targeted retries retain unrelated failures and include UFW after
a late rollback.

## Environment settings

Times are in seconds. Pass settings through `sudo` where needed.
See also [installer options](#installer-options).

| Variable | Default or effect |
| --- | --- |
| `VM_INIT_BIN_DIR` | `/usr/local/bin` |
| `VM_INIT_STATE_DIR` | `<prefix>/state` |
| `VM_INIT_STATE_FILE` | `<state_dir>/state` |
| `VM_INIT_THEME` | `midnight`, `catppuccin`, `nord`, `ansi` |
| `VM_INIT_NO_MOUSE` | `1` disables mouse capture |
| `VM_INIT_PROGRESS` / `VM_INIT_PROGRESS_INTERVAL` | `auto` (also `plain`, `off`) / `15` |
| `VM_INIT_MIN_DISK_MB` | `2048` MiB, `0` skips the check |
| `VM_INIT_APT_LOCK_TIMEOUT` | `1800` |
| `VM_INIT_CMD_TIMEOUT` / `VM_INIT_STOP_GRACE` | `900` (`0` unlimited) / `15` |
| `VM_INIT_PROMPT_TIMEOUT` | `600` |
| `VM_INIT_FIREWALL_CONFIRM_SECONDS` | `120` |
| `VM_INIT_CURL_CONNECT_TIMEOUT` | `15` |
| `VM_INIT_CURL_MAX_TIME` | `300` |
| `VM_INIT_RETRIES` / `VM_INIT_RETRY_DELAY` | `3` attempts (1–10) / `2` (0–99) |

Theme priority is `--theme` → `VM_INIT_THEME` → `ui.theme` → `midnight`.
`NO_COLOR` or `VM_INIT_NO_COLOR=1` disables color unless `VM_INIT_FORCE_COLOR=1`.

Set `VM_INIT_FORCE`, `VM_INIT_NO_UPGRADE`, `VM_INIT_RESTORE_CONFIG`,
`VM_INIT_ACCEPT_DRIFT` or `VM_INIT_PURGE` to `1` to enable the corresponding
flag. `--no-upgrade` skips upgrades but still installs missing tools.
Restore, acceptance and purge apply to `apply`, `setup`, `repair failed`
and read-only `plan` previews.
