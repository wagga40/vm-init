# Configuration

## Precedence and schema

Configuration loads from the first available source:

1. `--config <path>`
2. `/opt/vm-init/config/vm-init.yml`
3. `./vm-init.yml`
4. Embedded defaults (seeds first-run setup; legacy `/etc/vm-init/vm-init.yml` and
   `<prefix>/vm-init.yml` remain readable until migrated)

Export the full commented defaults with `vm-init write-default-config` (`-w`), which
writes `./vm-init.yml` without overwriting an existing file. See [vm-init.yml](../vm-init.yml)
for every supported key.

```yaml
ui:
  theme: midnight   # midnight | catppuccin | nord | ansi

users: [root, alice, bob]
apt:
  enabled: true
  packages:
    extra: [jq, git, curl]
shell:
  enabled: true
  default_shell: fish   # fish | bash
  fisher: false
  tide: false
  zoxide: true
  aliases:
    ll: ls -ahlF --group-directories-first
docker:
  enabled: true
```

- **Theme precedence:** `--theme <name>` > `VM_INIT_THEME` > `ui.theme` > `midnight`.
  `NO_COLOR` and `VM_INIT_NO_COLOR=1` force monochrome unless `VM_INIT_FORCE_COLOR=1`.
- **Accounts:** `--user root,alice` (or repeated `-U`) overrides `users: [...]`;
  `--all-users` selects root and every human account with a login shell (mutually
  exclusive with `--user`). Otherwise vm-init targets the invoking sudo user or
  current account. Accounts must already exist; Docker group membership excludes root.
- **Opt-in modules and declarative removal:** omitted or unmanaged modules with
  `enabled: false` are untouched. Once `vm-init` manages a module, sub-option
  (`github_tools.gh`, `github_tools.act`, `github_releases.custom.*`, `shell.fisher`,
  `shell.tide`, `shell.direnv`, `shell.zoxide`), or list item (`apt.packages`,
  `python.tools`, `github_releases.generic`, `users`), flipping it to `false` or
  removing it schedules clean removal of only what `vm-init` recorded in
  `<state_dir>/inventory.json`. Unknown root YAML keys are preserved across saves.
  - Default removal uses `apt-get remove` and preserves service data such as
    `/var/lib/docker`. Pass `--purge` (or set `VM_INIT_PURGE=1`) on `apply`, `setup`,
    `plan`, or `repair failed` to run `apt-get purge --auto-remove` and delete managed
    service data directories (`/var/lib/docker`, `/var/lib/containerd`, `/etc/docker`,
    `/opt/pipx`, `/etc/default/grub.vm-init.bak`).
  - Cross-module dependencies and essential OS packages are protected; reverse-dependency
    cascades are blocked with a warning.
  - **Legacy v2.0.x hosts:** when `inventory.json` is absent, existing state and
    baselines bootstrap lazily in memory; pre-inventory `apt` packages are marked
    `legacy_untracked` and are never auto-uninstalled.

## Modules

| Module | Default | Manages |
| --- | --- | --- |
| `apt` | on | APT packages and dependencies |
| `shell` | on | Fish or Bash, aliases, zoxide/direnv, Fisher/Tide |
| `docker` | off | Engine, Buildx, Compose, group membership |
| `python` | off | Shared pipx tools |
| `github_tools` | off | GitHub CLI (`gh`) and `act` |
| `github_releases` | off | Configured GitHub release binaries |
| `yazi` | off | Yazi and its APT repository |
| `ufw` | off | Firewall defaults and vm-init-owned rules |
| `fail2ban` | off | Fail2ban and the `sshd` jail |
| `dns` | off | Encrypted DNS (`dnsproxy`) and resolver routing |
| `kernel` | off | `mitigations=off` GRUB boot parameter |

`--features` accepts `shell`, `docker`, `python`, and `tools` (`github_tools` /
`github_releases`). Reopening with `setup` or `--features` preserves unrelated settings;
YAML and the TUI expose all 11 modules.

Shell files live per account — Fish at `~/.config/fish/conf.d/90-vm-init.fish` and
Bash at `~/.config/vm-init/bash.sh` (sourced from `.bashrc`) — leaving other startup
files intact. Ubuntu's `batcat` is aliased automatically when `bat` is absent.

## GitHub release binaries

`github_releases.generic` installs declarative tarball or binary releases from GitHub:

```yaml
github_releases:
  enabled: true
  generic:
    - repo: owner/tool
      asset_pattern: "tool_{version}_linux_{arch}.tar.gz"
      binary: tool
      arch_map: {amd64: amd64, arm64: arm64}
```

Available checksum sidecars must match before installation; upstreams without checksums
emit a warning. Set `GH_TOKEN` or `GITHUB_TOKEN` for private repositories. Pass
`--no-upgrade` to skip updates for already-installed tools while still installing
missing ones.

## Repeat runs and drift

vm-init performs three-way reconciliation across YAML, live state, and the last
verified baseline. Unchanged settings are skipped, safe changes apply automatically,
and external edits are preserved and reported as drift with readable field comparisons
and unified file diffs (in the TUI Inspector, plain CLI output, logs, and optional
`key`/`details` fields in `status --json`):

```bash
sudo vm-init plan --only shell,ufw --restore-config --no-upgrade
sudo vm-init --only shell,ufw --restore-config --no-upgrade
sudo vm-init --only shell,ufw --accept-drift --no-upgrade
sudo vm-init status --only shell,ufw
```

- **Restoring drift:** `--restore-config` scopes restoration to the selected modules
  and accounts without touching unrelated settings; `--force` also permits restoration
  and reinstalls software.
- **Accepting drift persistently:** pass `--accept-drift` (or set
  `VM_INIT_ACCEPT_DRIFT=1`, valid on `apply`, `setup`, `plan` preview, and
  `repair failed`; mutually exclusive with `--restore-config` and `--force`, and
  persisted as `last.accept_drift` for `repair failed`) or press `a` / `A` in the TUI
  Inspector (available in mutable runs and root `status` TUI sessions; `plan` and
  `setup` `p` previews remain strictly read-only). Accepting drift sets
  `accepted_drift: true` on `<state_dir>/baselines/<key>.json`:
  - Subsequent `apply`, `plan`, and `status` runs stay quiet (`ok` / `in_sync`) while
    both the host state and the YAML setting remain unchanged.
  - Further local host edits or future changes to the YAML setting automatically
    re-trigger drift.
  - `--restore-config` or `--force` overrides accepted drift, restores YAML state, and
    clears `accepted_drift`.
- **Enabled-module scope and removals:** drift protection applies during removal as
  well — externally modified managed configs or firewall rules are preserved and
  reported with full diffs unless `--restore-config` or `--force` is passed. Removal
  drift on disabled modules or dropped accounts cannot be accepted;
  re-enable the module/account to keep it or pass `--restore-config` to remove it.
  `plan` and `status` CLI runs never advance baselines or write `inventory.json` (except
  explicit interactive `a`/`A` acceptance in a root `status` TUI, which acquires
  `run.lock` while updating the baseline and re-verifies the module).

When `config.users` is non-empty and accounts are targeted from YAML (without explicit
CLI `--user` / `--all-users`), removing a user from `users:` removes its managed Docker
group membership and shell configuration on the next `apply`. When `users: []` (the
default), dynamic `SUDO_USER` targeting never drops previously configured accounts.
