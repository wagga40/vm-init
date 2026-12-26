# Configuration

## Precedence and schema

vm-init reads one configuration, in this order.

```text
1  --config <path>              explicit choice
2  <prefix>/config/vm-init.yml  saved by setup
3  /etc/vm-init/vm-init.yml     legacy layout
4  <prefix>/vm-init.yml         legacy managed install
5  ./vm-init.yml                current directory
6  Built-in defaults            guided setup on first apply
```

The default `<prefix>` is `/opt/vm-init`. To edit an existing file
in place, run `sudo vm-init setup --config ./team.yml`. A missing explicit
file or unreadable selection stops the run.

## Start with YAML

Run `vm-init write-default-config` to export the [defaults](../vm-init.yml)
to `./vm-init.yml` without overwriting an existing file.

**Omitted modules are disabled.** Replacing an existing file with a shorter
example can schedule [removals](operations.md#declarative-clean-removal).
Use `--only` to limit a run without changing your file.

For a new machine, save this example as `team.yml` to select Git, jq and Fish.

```yaml
users: []
apt:
  enabled: true
  packages:
    extra: [git, jq]
shell:
  enabled: true
  default_shell: fish
  aliases:
    ll: ls -ahlF
```

Check the selection and preview changes.

```bash
vm-init list-modules --config ./team.yml
sudo vm-init plan --config ./team.yml
```

Unknown top-level keys produce a warning and survive setup saves.

## Accounts

```text
--user or --all-users → YAML users → sudo user → current user
```

Use `--user alice,bob` or repeated `-U` for existing accounts. Alternatively,
`--all-users` selects root and eligible login accounts. Docker excludes root
from group membership.

Changing `users: [alice, bob]` to `users: [alice]` removes Bob's managed shell
settings and Docker membership on apply. Bob's account stays. `users: []`
or a command-line account selection skips this cleanup.

## Modules

Defaults below apply to the bundled configuration.

| Module | Default | What it manages |
| --- | --- | --- |
| `apt` | On | Packages across all `apt.packages` groups |
| `shell` | On | Fish or Bash, aliases, zoxide, direnv, Fisher and Tide |
| `docker` | Off | Engine, Buildx, Compose and group membership |
| `python` | Off | Shared pipx tools |
| `github_tools` | Off | GitHub CLI (`gh`) and `act` |
| `github_releases` | Off | Tools from release archives and custom installers |
| `yazi` | Off | Yazi and its APT repository |
| `ufw` | Off | Firewall defaults and tagged rules |
| `fail2ban` | Off | Fail2ban and the `sshd` jail |
| `dns` | Off | Encrypted DNS via `dnsproxy` and resolver settings |
| `kernel` | Off | Optional `mitigations=off` in GRUB, effective after reboot |

### Select features or limit a run

Setup accepts `shell`, `docker`, `python` and `tools`.
**`tools` selects only `github_releases`.**
Configure `github_tools` separately in YAML or the terminal interface.

| Option | Effect |
| --- | --- |
| `--features shell,docker` | Enables `shell` and `docker`, disables `python` and `tools` |
| `--only shell,docker` | Limits this run, including removals, to those modules |
| `--skip ufw,dns` | Leaves both modules untouched this run |

### Shell files

Fish reads `~/.config/fish/conf.d/90-vm-init.fish`. Bash sources
`~/.config/vm-init/bash.sh` from `.bashrc`. Fisher requires Fish, and Tide
requires Fisher. Aliases using `bat` fall back to Ubuntu's `batcat`.

## GitHub release binaries

This **YAML fragment** shows one archive. Add the entry to your existing
`generic` list, replace the sample names and enable the module.

```yaml
github_releases:
  enabled: true
  generic:
    - repo: owner/tool
      asset_pattern: "tool_{version}_linux_{arch}.tar.gz"
      binary: tool
      arch_map: {amd64: x86_64, arm64: aarch64}
```

The gzip-compressed tar archive must contain a file named `tool`.
`{version}` drops the tag's leading `v`. Both `{arch}` and `{arch_suffix}`
use the mapped architecture. For Forgejo, set `forge_url` on the entry.
A missing `.sha256` file triggers a warning. A mismatch stops installation.

## Repeat runs and drift

vm-init compares your YAML and the machine's current settings with the last
verified state (the **baseline**). It preserves unexpected local edits and
reports them as **drift**. Inspect the differences with `sudo vm-init status`.

```text
Local edit to a managed setting
├─ Keep for this session   k
├─ Keep across runs        --accept-drift
└─ Restore from YAML       --restore-config
```

To preview either command, replace `apply` with `plan`.

| Goal | Example for the shell module |
| --- | --- |
| Restore from YAML | `sudo vm-init apply --only shell --restore-config --no-upgrade` |
| Accept local edits | `sudo vm-init apply --only shell --accept-drift --no-upgrade` |

Acceptance updates the baseline and leaves YAML unchanged. A new difference
on either side brings drift back. `--restore-config` and `--force` override
acceptance. Neither combines with `--accept-drift`. `--force` also reinstalls software.

**Removal drift cannot be accepted.** Re-enable the module or restore the
account to keep its settings. To remove them, preview `--restore-config`
on the affected module first. See [interactive drift controls](operations.md#inspect-local-changes).
