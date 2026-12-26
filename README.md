# vm-init

[![CI](https://github.com/wagga40/vm-init/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/wagga40/vm-init/actions/workflows/ci.yml)

Set up an Ubuntu development machine in your terminal. Choose what to install,
preview the changes, and reuse the saved YAML configuration on future runs.

The default setup installs command-line tools and makes Fish your login shell.
Docker, Python apps, the firewall and encrypted DNS are optional.

![vm-init 2.0.0 showing module selection, progress, SSH confirmation and a local shell edit](docs/assets/tui-demo.gif)

## Install

On Ubuntu (`amd64` or `arm64`), open a terminal with `sudo` access.
You'll need Bash, `curl` and either `sha256sum` or `shasum`.

```bash
curl -fsSL https://raw.githubusercontent.com/wagga40/vm-init/main/scripts/install.sh | sudo bash
sudo vm-init setup
```

The installer verifies the static binary's checksum. For local files or
source builds, see [offline installation](docs/operations.md#offline-and-source-upgrades).

## Choose and preview

```text
Choose modules  →  Preview  →  Save and apply  →  Verify
    Space             p            Enter           status
```

1. Check the selected accounts. Press `u` to change them. Use the arrow keys
   to select a module and `Space` to switch it on or off.
2. Press `p` to preview. [Check removals](docs/operations.md#declarative-clean-removal)
   before continuing. Change your choices or press `q` to quit.
3. Press `Enter` to save and apply. **The v2.2.0 release starts immediately**,
   even when the preview lists removals.
4. When the run finishes, press `q` and run `sudo vm-init status` to verify.
   Your new shell takes effect at the next login.

**Using SSH?** If the firewall countdown appears, keep your session open.
[Confirm from a new SSH session](docs/operations.md#firewall-over-ssh) before
the timer expires or vm-init rolls back the firewall changes.

## Everyday commands

Setup saves `/opt/vm-init/config/vm-init.yml` by default. **`sudo vm-init`
applies an existing configuration without prompting.** It checks the saved
file before `./vm-init.yml`. If it finds no configuration, it opens setup
in an interactive terminal.

| Command | Purpose |
| --- | --- |
| `sudo vm-init setup` | Change accounts or modules |
| `sudo vm-init plan` | Preview changes and removals |
| `sudo vm-init apply` | Apply the selected configuration |
| `sudo vm-init status` | Check for failures or local edits |
| `sudo vm-init repair failed` | Retry unfinished work |

Run `vm-init help` for more commands.

## Guides

- [Configuration](docs/configuration.md) covers YAML, all 11 modules and how to keep or restore local edits.
- [Operations](docs/operations.md) covers updates, shortcuts, automation and recovery.
- [Development](docs/development.md) covers offline tests, builds and architecture.
