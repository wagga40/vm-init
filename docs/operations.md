# Operations

## Installation and updates

The default layout is `/opt/vm-init/{app,bin,config,state,logs}`. `/usr/local/bin/vm-init`
links to its command entry point. Updates replace `app/`, preserving settings,
logs, retry history, and recovery snapshots. Configuration and saved run data
are private to root; use sudo to inspect the saved configuration.

The installer accepts `--prefix`, `--version`, and `--no-symlink`.
`VM_INIT_PREFIX`, `VM_INIT_BIN_DIR`, and `VM_INIT_NO_SYMLINK` also control bundle
installation. A managed installation remembers its prefix and command settings.
`VM_INIT_STATE_DIR` and `VM_INIT_STATE_FILE` remain available for isolated state.

A downloaded bundle installs itself on its first normal run. If a managed
installation already exists, it delegates to that command. Use the same
executable for update and rollback. Updating a downloaded copy changes that
copy only.

```bash
vm-init update --check
sudo vm-init update
sudo vm-init update --rollback
```

Normal runs can notify you of a newer stable release. They never install it
automatically. Set `VM_INIT_UPDATE_CHECK=0` to disable these notices. An explicit
`update --check` still works. Release discovery uses the public latest-release
redirect with a four-second deadline, without a GitHub API request.

The updater pins the artifact and checksum to one release tag, verifies SHA-256,
and checks Bash syntax, version, and help before and after activation. A failed
activation restores the previous copy. A successful update keeps one previous
version for offline rollback. A successful rollback consumes that backup.
Configuration, state, and logs stay in place. Rollback restores the program
only. It does not undo packages or system settings applied by a run.

The managed installer stores the previous tree under `.app-previous` in the
installation prefix. Single-file updates keep a private `.<filename>.rollback`
directory beside the resolved executable. Leave those directories in place.
If power loss interrupts activation, run `update` again. If the managed command
is missing, rerun the installer with the same prefix and command settings to
recover the pending copy.

For a source checkout, run `./vm-init.sh update --check` as its owner to compare
the current commit with the configured upstream. `./vm-init.sh update` requires
a clean branch and a fast-forward. Use Git history for checkout recovery.

Legacy `/etc/vm-init`, `/var/lib/vm-init`, and vm-init log files migrate into the
new layout during a mutating run. Compatibility links preserve old retry and
recovery paths. Conflicting old/new data stops migration without overwriting
either. Pending firewall confirmation must finish before state migration.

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
The wizard accepts account names separated by commas and feature numbers or
names. Use `:back` to edit choices or `:quit` to cancel. Declining confirmation,
closing input, or reaching the prompt deadline saves no configuration and
applies no modules. Application installation and prerequisite preparation may
already have completed.

## Progress, interruption, and retries

`--progress auto` keeps a single live row on capable terminals. Output wraps
under its label as the terminal width changes. The row shows elapsed time,
completed module count, APT activity, and download size and speed when available.
An estimated time requires a known download length. Redirected output and
`--progress plain` use periodic lines. `--progress off` suppresses periodic
updates. Logs omit redraws and color codes.

A failed module normally leaves independent work running. Blocked work appears
as **Not run** with a reason. Use `--fail-fast` to stop scheduling after the
first failure. Press Ctrl+C once to interrupt. vm-init stops scheduling,
requests termination of the current supervised command group, and allows a
cleanup window before forcing it to stop. Exit codes 130, 143, and 129 indicate
interrupt, termination, and hangup respectively.

After an interrupted package operation, wait for other APT tasks to finish.
Never remove lock files. Inspect `sudo dpkg --audit` and use
`sudo dpkg --configure -a` if package configuration is pending. Resolve the
reported problem, then run `sudo vm-init repair failed` before starting a new
apply. This uses the last saved run, including its accounts, configuration,
unfinished modules, and force, restore and upgrade settings. A cancellation
before the first checkpoint can be retried with the original command.

GitHub release metadata is reused within a run. A rate-limit response pauses
further GitHub API requests for that run. Wait for the limit to reset before
retrying. `--no-upgrade` avoids version checks for installed tools where
supported. It still permits downloads for missing prerequisites.

Apply exits nonzero for failures. Status also exits nonzero when requested
settings are unmet. Summaries distinguish ready modules, warnings, required
actions, failures, and unfinished work. Session reminders are informational.

`status --json` emits schema version 1 on stdout and diagnostics on stderr.
It includes run/configuration identifiers, module outcomes, configuration states,
differences, and classified messages. `configuration_state` is `in_sync`,
`pending`, `drifted`, `unknown`, or `not_checked`.

Mutations share one lock. Logs default to `/opt/vm-init/logs/vm-init-<run-id>.log`;
use `--log-file` or `--no-log`. Plans create no logs; status logs only on request.
Preview never installs prerequisites: if needed, normal execution prepares them,
or the optional `prepare` command can prepare tools without applying modules.
Both mikefarah yq v4 and compatible Python yq with jq are supported.

| Environment setting | Default |
| --- | --- |
| `VM_INIT_MIN_DISK_MB` | 2048; 0 disables the disk preflight |
| `VM_INIT_APT_LOCK_TIMEOUT` | 1800 seconds |
| `VM_INIT_CMD_TIMEOUT` | 900 seconds; 0 disables it |
| `VM_INIT_STOP_GRACE` | 15 seconds before forcing a supervised command group to stop |
| `VM_INIT_PROMPT_TIMEOUT` | 600 seconds per wizard prompt |
| `VM_INIT_PROGRESS_INTERVAL` | 15 seconds between plain progress lines |
| `VM_INIT_PROGRESS` | `auto`, also accepts `plain` or `off` |
| `VM_INIT_CURL_CONNECT_TIMEOUT` | 15 seconds |
| `VM_INIT_CURL_MAX_TIME` | 300 seconds per transfer |
| `VM_INIT_RETRIES` | 3 attempts for transient network failures, up to 10 |
| `VM_INIT_RETRY_DELAY` | 2 seconds before the first retry, doubled each time |
| `VM_INIT_UPDATE_CHECK` | 1; 0 disables release notices |
| `NO_COLOR` | Set to disable colors |

For example, `sudo env VM_INIT_PROMPT_TIMEOUT=900 vm-init setup` gives each
prompt 15 minutes. APT lock waiting has a separate budget. Service probes
remain bounded even if you disable the general command deadline.

## Firewall and DNS recovery

Remote firewall changes preserve the current SSH port and schedule rollback after
120 seconds. Confirm from a **new SSH session** while setup continues:

```bash
sudo vm-init confirm-firewall
```

Change the window with `VM_INIT_FIREWALL_CONFIRM_SECONDS`. Only vm-init-tagged
rules are removed when deleted from YAML; unrelated rules are preserved.
If SSH detection is unavailable, use `sudo --preserve-env=SSH_CONNECTION`.

DNS activation saves files, resolver links, service state, and per-link settings.
Failed activation rolls back automatically. Offline recovery is also embedded
in the single-file distribution and does not need configuration tools:

```bash
sudo vm-init repair dns
sudo vm-init repair dns --with-fallback
```

`--with-fallback` permits temporary public DNS if restoration is insufficient.
Use `--iface <name>` or `--fallback "1.1.1.1 9.9.9.9"` when needed.
The existing `vm-init-recover-dns` compatibility command remains usable.
After recovery, disable DNS management or explicitly restore the requested DNS
configuration with `--only dns --restore-config`.

Fail2ban supports `fail2ban.jails.sshd.enabled`. Inspect service failures with
`systemctl status fail2ban` and `journalctl -u fail2ban`.
