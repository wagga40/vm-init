# Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
bash -n scripts/install.sh
shellcheck scripts/install.sh
task lint
task test
task build-musl
task verify
```

## Architecture

vm-init v2.0.0 is a Rust crate compiling into a single static musl binary for
`x86_64-unknown-linux-musl` (`vm-init-linux-amd64`) and
`aarch64-unknown-linux-musl` (`vm-init-linux-arm64`).

- `src/cli.rs` — clap parser, action aliases, theme/forge flags, help rendering.
- `src/config/` — YAML schema validation, account resolution, `$EDITOR` handoff.
- `src/layout.rs` — canonical layout, `.vm-init-managed` (`key=value` + v1 legacy parser), migration.
- `src/state.rs`, `src/reconcile/` — run checkpoints, baseline tracking, drift detection.
- `src/runtime/` — supervised process execution, timeouts, signal handling, locking, redaction.
- `src/forge/` — GitHub and Forgejo release client, redirect discovery, SHA-256 verification, rate-limit handling.
- `src/update.rs` — managed and standalone self-update, atomic swap, `.bin-previous` rollback, v1 artifact retirement.
- `src/modules/` — 11 provisioning modules (`apt`, `shell`, `docker`, `python`, `github_tools`, `github_releases`, `yazi`, `ufw`, `fail2ban`, `dns`, `kernel`) and offline DNS recovery.
- `src/orchestrator.rs`, `src/output/` — DAG execution, plain/auto progress, JSON status output, log files.
- `src/tui/` — `ratatui` Flipped Mission Control interface, themes, responsive layout, RAII terminal guard.

## Testing

The Rust test suite (`tests/`) runs without root and uses isolated temp directories
and local `tiny_http` mock servers:

- `tests/cli_and_config.rs` — CLI aliases, mutual exclusions, help output, YAML validation, account resolution.
- `tests/reconcile_and_layout.rs` — state checkpoints, drift detection, layout migration, `.vm-init-managed`.
- `tests/runtime.rs` — supervised commands, cancellation, locking, secret redaction.
- `tests/forge_and_update.rs` — GitHub/Forgejo client, cross-origin auth stripping, self-update, rollback.
- `tests/modules_*.rs` — unit/integration coverage for all 11 modules using mock system executors.
- `tests/orchestrator_and_output.rs` — orchestration, error handling, JSON status schema, logging.
- `tests/tui_layout.rs` — responsive tiers, pane collapse, keybinds, theme degradation, RAII cleanup.
- `tests/installer.rs` — `scripts/install.sh` flags, validation, mock Forgejo redirect/API fallback, multi-entry checksum verification, and `ManagedMeta` round-trip.

Live firewall, DNS, and APT interruption tests live in `tests/services/` and run
only inside isolated disposable Ubuntu systemd containers. Never run live service
tests on a working machine.

## Dual CI and release workflows

- **GitHub Actions** (`.github/workflows/{ci,release}.yml`): runs `fmt`, `clippy`,
  `shellcheck scripts/install.sh`, `yamllint`, `cargo test`, static musl builds via
  `cargo-zigbuild`, privileged systemd service tests (Ubuntu 24.04/26.04), real
  Ubuntu 22.04/24.04 install tests, and publishes GitHub Releases.
- **Forgejo Actions** (`.forgejo/workflows/{ci,release}.yml`): runs container-safe
  checks (`fmt`, `clippy`, `shellcheck`, `yamllint`, `cargo test`, static musl
  builds) without privileged Docker or `sudo`, and publishes releases via the
  Forgejo REST API using `FORGEJO_TOKEN` or `GITHUB_TOKEN`.

Release workflows require a `vX.Y.Z` tag matching both `VERSION` and `Cargo.toml`,
verify static linking with `file`, and publish `vm-init-linux-amd64`,
`vm-init-linux-arm64`, and their `.sha256` sidecars.
