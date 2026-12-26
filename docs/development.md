# Development

## Local checks and builds

```bash
# Direct checks
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
bash -n scripts/install.sh && shellcheck scripts/install.sh

# Taskfile shortcuts (static musl build requires zig + cargo-zigbuild)
task lint
task test
task build-musl
task verify
```

Install or test changes directly from a local checkout:

```bash
sudo vm-init update --from-repo .              # upgrade an existing install
sudo bash scripts/install.sh --from-repo .     # fresh install from checkout
```

## Architecture

vm-init compiles into a single static musl binary for `x86_64-unknown-linux-musl`
(`vm-init-linux-amd64`) and `aarch64-unknown-linux-musl` (`vm-init-linux-arm64`):

- `src/cli.rs` — clap parser, action aliases, theme/update/purge/mouse flags, help rendering.
- `src/config/` — YAML validation, account resolution, `$EDITOR` handoff.
- `src/layout.rs` — canonical paths, `.vm-init-managed` (`key=value` + v1 parser), migration.
- `src/state.rs`, `src/inventory.rs`, `src/reconcile/` — run checkpoints (`last.accept_drift`), owned-resource inventory for clean removal, baselines with persistent drift acceptance (`accepted_drift`), `src/reconcile/diff.rs` (LCS unified file diffs and structured field comparisons), drift detection, `status --json`.
- `src/runtime/` — supervised process groups, timeouts, signals, file locks, secret redaction.
- `src/forge/` — release client, redirect discovery, SHA-256 verification, rate-limit handling.
- `src/update.rs` — online, `--from-file`, and `--from-repo` self-update, atomic swap, `.bin-previous` rollback, v1 retirement.
- `src/modules/` — 11 provisioning modules (`apt`, `shell`, `docker`, `python`, `github_tools`, `github_releases`, `yazi`, `ufw`, `fail2ban`, `dns`, `kernel`) with clean removal and offline DNS recovery.
- `src/orchestrator.rs`, `src/output/` — two-phase reverse-removal + forward-apply DAG execution, plain/auto progress, JSON output, log files.
- `src/tui/` — `ratatui` three-pane interface, finish animation/banner/recap, render-synced mouse hit-testing (`hit_map.rs`), themes, responsive layout, RAII terminal/mouse guard.

## Testing

The unit and integration suite (`tests/`) runs without root using temp directories
and local `tiny_http` mock servers:

- `tests/cli_and_config.rs` — CLI aliases, mutual exclusions, help rendering, YAML/account validation.
- `tests/inventory.rs` — ownership inventory persistence, legacy bootstrap, protected-package removal checks.
- `tests/reconcile_and_layout.rs` — checkpoints, drift detection, repository removal, layout migration, `.vm-init-managed`.
- `tests/runtime.rs` — supervised process groups, cancellation, locks, redaction.
- `tests/forge_and_update.rs` — release client, cross-origin auth stripping, online/offline/source updates, rollback.
- `tests/modules_*.rs` — all 11 modules (apply, plan, verify, and clean removal) via mock system executors.
- `tests/orchestrator_and_output.rs` — orchestration, reverse-order removal, error handling, JSON status schema, log sinks.
- `tests/tui_layout.rs` — responsive tiers, pane collapse, finish animation/banner/recap, mouse hit-testing/events, keybinds, themes, RAII terminal/mouse cleanup.
- `tests/installer.rs` — `scripts/install.sh` flags, mock downloads, `--from-file`, `--from-repo`, and atomic rollback.

Live firewall, DNS, and APT interruption tests live in `tests/services/` and must only
run inside disposable privileged Ubuntu systemd containers.

## CI and release workflows

`.github/workflows/{ci,release}.yml` runs `fmt`, `clippy`, `shellcheck`, `yamllint`,
`cargo test`, static musl builds (`cargo-zigbuild`), privileged systemd service tests
(Ubuntu 24.04 / 26.04), and real Ubuntu 22.04 / 24.04 install tests. Release runs
require a `vX.Y.Z` tag matching both `VERSION` and `Cargo.toml`, assert static linking
with `file`, and publish `vm-init-linux-{amd64,arm64}` with `.sha256` sidecars.
