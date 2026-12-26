# Development

## Local checks and builds

Run from the checkout with Rust and cached dependencies. **Keep local tests
offline.** Use only local files and loopback fixtures. Never contact GitHub,
fetch releases, push changes or trigger workflows during testing.

```bash
export CARGO_NET_OFFLINE=true VM_INIT_UPDATE_CHECK=0
unset GH_TOKEN GITHUB_TOKEN FORGEJO_TOKEN
cargo test --locked --offline
```

With Task installed, use the [Taskfile](../Taskfile.yml) shortcuts.

| Command | What it checks or builds |
| --- | --- |
| `task test` | Rust suite without root. Use the offline environment above |
| `task lint` | Formatting, Clippy, Bash syntax and ShellCheck if installed |
| `task build` | Release binary for the host |
| `task build-musl` | Static Linux binaries and SHA-256 files in `dist/` |
| `task verify` | Both Linux binaries against their checksums |

Cross-compiling requires Zig, `cargo-zigbuild` and the Rust targets
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.

## Offline OrbStack tests

The OrbStack runner is **in development**. These instructions apply only
to checkouts that list `test-orbstack` in `task --list`. For v2.2.0, use
the [offline Rust suite](#local-checks-and-builds).

Run live service tests **only in disposable, privileged Ubuntu systemd
containers**. On macOS, start OrbStack and check these local prerequisites.

| Input | Required locally |
| --- | --- |
| Context | `orbstack` |
| Images | `rust:latest`, `vm-init-local-services:24.04`, `vm-init-local-services:26.04` |
| Cargo | Populated `vm-init-musl-cargo` volume and host registry cache |
| Tools | systemd, APT, UFW, systemd-resolved, dig, Fail2ban, Fish, jq and Python |

```text
task test-orbstack → copy sources without Git metadata
  ↓
Test Rust offline → build static glibc test binary
  ↓
Ubuntu 24.04 → Ubuntu 26.04 → retain logs and binary
```

The runner uses `--pull=never --network=none` and caches builds in
`vm-init-local-build`. [Service tests](../tests/services/run.sh) cover APT
interruption, retry, firewall confirmation and rollback, DNS recovery, drift
and removal. Logs and binaries stay in `target/orbstack/run.*/`.

## Architecture

```text
CLI
├─ update → release client or local source → swap or rollback
└─ configuration + accounts → orchestrator
   ├─ plan     → inspect and preview
   ├─ apply    → remove disabled modules, then apply enabled ones
   └─ status   → inspect and verify

Module events → terminal interface, plain output or logs
Status report → JSON with --json
```

The [orchestrator](../src/orchestrator.rs) removes whole modules in reverse
[module order](../src/config/mod.rs). It applies and reports in forward order.

| Question | Where to look |
| --- | --- |
| What can a retry resume? | [Run checkpoints](../src/state.rs) |
| What can vm-init remove? | [Ownership inventory](../src/inventory.rs) |
| What changed locally? | [Baselines and diffs](../src/reconcile/) |
| How do commands stop? | [Runtime](../src/runtime/) |

## Testing

The [Rust tests](../tests/) use temporary directories, mock commands and
local HTTP servers. To run one suite, use
`cargo test --locked --offline --test cli_and_config`.

## CI and release workflows

[GitHub](../.github/workflows/) and [Forgejo](../.forgejo/workflows/) check
Rust, shell scripts, YAML and static builds. GitHub also runs Ubuntu
24.04/26.04 service checks and 22.04/24.04 installation tests.

Release tags (`vX.Y.Z`) must match `VERSION` and `Cargo.toml`.
Both workflows publish `vm-init-linux-amd64`, `vm-init-linux-arm64` and the
[v1 upgrade bridges](operations.md#upgrading-from-v1x) with SHA-256 files.
