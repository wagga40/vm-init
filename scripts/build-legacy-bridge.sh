#!/usr/bin/env bash
# build-legacy-bridge.sh — Build the lightweight vm-init.tar.gz and single-file
# vm-init compatibility bridge assets so existing v1.x installations (both
# tarball and single-file bundle installs) can upgrade cleanly to v2 static
# binaries via `sudo vm-init --update`.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd -P)"

VERSION_ARG=""
OUTPUT_DIR="dist"

usage() {
  cat <<'EOF'
Usage: scripts/build-legacy-bridge.sh [--version <X.Y.Z>] [--output-dir <dir>]

Builds <output-dir>/vm-init.tar.gz, <output-dir>/vm-init, and their .sha256
sidecars so v1.x `vm-init --update` runs (tarball and single-file bundles)
transition cleanly to the v2 static binary.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      [[ -n "${2-}" && "${2-}" != -* ]] || { echo "Missing value for --version" >&2; exit 1; }
      VERSION_ARG="$2"
      shift 2
      ;;
    --output-dir)
      [[ -n "${2-}" && "${2-}" != -* ]] || { echo "Missing value for --output-dir" >&2; exit 1; }
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --help|-h)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ -z "$VERSION_ARG" ]]; then
  VERSION_ARG="$(tr -d '[:space:]' < "${REPO_ROOT}/VERSION")"
fi
VERSION_ARG="${VERSION_ARG#v}"
if [[ ! "$VERSION_ARG" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Expected X.Y.Z version, got '${VERSION_ARG}'" >&2
  exit 1
fi

INSTALLER_SRC="${REPO_ROOT}/scripts/install.sh"
if [[ ! -f "$INSTALLER_SRC" ]]; then
  echo "Missing v2 installer: ${INSTALLER_SRC}" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

PKG_ROOT="${TMP_DIR}/vm-init-${VERSION_ARG}"
mkdir -p "${PKG_ROOT}/scripts" "${PKG_ROOT}/modules"

printf '%s\n' "$VERSION_ARG" > "${PKG_ROOT}/VERSION"
cp "$INSTALLER_SRC" "${PKG_ROOT}/scripts/install.sh"
chmod 0755 "${PKG_ROOT}/scripts/install.sh"

cat > "${PKG_ROOT}/modules/_common.sh" <<'EOF'
#!/usr/bin/env bash
# Legacy v1.11/v1.12 upgrade bridge helpers sourced by the old install.sh.

validate_install_prefix() { return 0; }
migrate_layout() { return 0; }
preserve_legacy_config() { return 0; }
link_legacy_app() { return 0; }

_bridge_run_installer() {
  local installer="$1"
  shift
  bash "$installer" "$@"
}

install_app() {
  local stage="$1"
  local version="${3:-}"
  if [[ -z "$version" && -f "${stage}/VERSION" ]]; then
    version="$(tr -d '[:space:]' < "${stage}/VERSION")"
  fi

  local tag="latest"
  if [[ -n "$version" ]]; then
    tag="v${version#v}"
  elif [[ -n "${VM_INIT_VERSION:-}" && "${VM_INIT_VERSION}" != "latest" ]]; then
    tag="v${VM_INIT_VERSION#v}"
  fi

  local installer="${stage}/scripts/install.sh"
  if [[ ! -f "$installer" ]]; then
    echo "Missing v2 installer in upgrade bridge: ${installer}" >&2
    rm -rf "$stage"
    return 1
  fi

  local args=(--prefix "${VM_INIT_PREFIX}" --version "$tag")
  if [[ -n "${VM_INIT_REPO:-}" ]]; then
    args+=(--repo "${VM_INIT_REPO}")
  fi
  if [[ -n "${VM_INIT_FORGE_URL:-}" ]]; then
    args+=(--forge-url "${VM_INIT_FORGE_URL}")
  fi
  if [[ "${VM_INIT_NO_SYMLINK:-0}" == "1" ]]; then
    args+=(--no-symlink)
  fi

  local rc=0
  VM_INIT_BIN_DIR="${VM_INIT_BIN_DIR:-/usr/local/bin}" \
    VM_INIT_NO_SYMLINK="${VM_INIT_NO_SYMLINK:-0}" \
    _bridge_run_installer "$installer" "${args[@]}" || rc=$?
  rm -rf "$stage"
  return "$rc"
}
EOF

cat > "${PKG_ROOT}/modules/_layout.sh" <<'EOF'
#!/usr/bin/env bash
# Marker module required by v1.11/v1.12 install.sh archive checks.
EOF

cat > "${PKG_ROOT}/modules/_safety.sh" <<'EOF'
#!/usr/bin/env bash
# Legacy v1.11/v1.12 lock hook; v2 scripts/install.sh inherits or acquires run.lock.

acquire_run_lock() { return 0; }
EOF

cat > "${PKG_ROOT}/modules/_config.sh" <<'EOF'
#!/usr/bin/env bash
# Marker module so v1.9/v1.10 install.sh invokes `vm-init.sh prepare` cleanly.
EOF

cat > "${PKG_ROOT}/vm-init.sh" <<'EOF'
#!/usr/bin/env bash
# Legacy v1.6-v1.10 upgrade bridge entrypoint.
# Finishes switching flat v1 installations to the v2 static binary on first run.

set -euo pipefail

_bridge_resolve_prefix() {
  local target="$1" dir="" link=""
  while [[ -L "$target" ]]; do
    dir="$(cd "$(dirname "$target")" && pwd -P)"
    link="$(readlink "$target")"
    if [[ "$link" == /* ]]; then
      target="$link"
    else
      target="${dir}/${link}"
    fi
  done
  cd "$(dirname "$target")" && pwd -P
}

_bridge_require_root() {
  if [[ "$EUID" -ne 0 ]]; then
    echo "vm-init v2 upgrade bridge is staged; run 'sudo vm-init' once to activate the v2 binary." >&2
    return 1
  fi
}

_bridge_run_installer() {
  local installer="$1"
  shift
  bash "$installer" "$@"
}

_bridge_main() {
  local invoked="$1"
  shift

  local prefix=""
  prefix="$(_bridge_resolve_prefix "$invoked")"
  local version=""
  if [[ -f "${prefix}/VERSION" ]]; then
    version="$(tr -d '[:space:]' < "${prefix}/VERSION")"
  fi

  case "${1:-}" in
    --version)
      printf 'vm-init %s\n' "${version:-2.0.0}"
      return 0
      ;;
    --help|-h)
      printf 'vm-init %s upgrade bridge — run with sudo to complete installation of the v2 static binary.\n' "${version:-2.0.0}"
      return 0
      ;;
    prepare)
      return 0
      ;;
  esac

  _bridge_require_root || return 1

  local managed_bin="/usr/local/bin"
  local managed_no_symlink="0"
  if [[ -f "${prefix}/.vm-init-managed" ]]; then
    local line1="" line2=""
    {
      IFS= read -r line1 || true
      IFS= read -r line2 || true
    } < "${prefix}/.vm-init-managed"
    if [[ -n "$line1" && "$line1" != *=* ]]; then
      managed_bin="$line1"
      if [[ -n "$line2" ]]; then
        managed_no_symlink="$line2"
      fi
    fi
  fi

  local installer_src="${prefix}/scripts/install.sh"
  if [[ ! -f "$installer_src" ]]; then
    echo "Missing v2 installer in bridge directory: ${installer_src}" >&2
    return 1
  fi

  local tmp_dir=""
  tmp_dir="$(mktemp -d)"
  cp "$installer_src" "${tmp_dir}/install.sh"
  chmod 0755 "${tmp_dir}/install.sh"

  local tag="latest"
  if [[ -n "$version" ]]; then
    tag="v${version#v}"
  fi

  local args=(--prefix "$prefix" --version "$tag")
  if [[ -n "${VM_INIT_REPO:-}" ]]; then
    args+=(--repo "${VM_INIT_REPO}")
  fi
  if [[ -n "${VM_INIT_FORGE_URL:-}" ]]; then
    args+=(--forge-url "${VM_INIT_FORGE_URL}")
  fi
  if [[ "$managed_no_symlink" == "1" ]]; then
    args+=(--no-symlink)
  fi

  local rc=0
  VM_INIT_BIN_DIR="$managed_bin" \
    VM_INIT_NO_SYMLINK="$managed_no_symlink" \
    _bridge_run_installer "${tmp_dir}/install.sh" "${args[@]}" || rc=$?
  rm -rf "$tmp_dir"
  if (( rc != 0 )); then
    return "$rc"
  fi

  if (( $# > 0 )); then
    exec "${prefix}/bin/vm-init" "$@"
  else
    exec "${prefix}/bin/vm-init"
  fi
}

if [[ "${BASH_SOURCE[0]:-$0}" == "$0" ]]; then
  _bridge_main "$0" "$@"
fi
EOF
chmod 0755 "${PKG_ROOT}/vm-init.sh"

for sh_file in \
  "${PKG_ROOT}/vm-init.sh" \
  "${PKG_ROOT}/scripts/install.sh" \
  "${PKG_ROOT}/modules/_common.sh" \
  "${PKG_ROOT}/modules/_layout.sh" \
  "${PKG_ROOT}/modules/_safety.sh" \
  "${PKG_ROOT}/modules/_config.sh"; do
  bash -n "$sh_file"
done

mkdir -p "$OUTPUT_DIR"

# Build the standalone single-file `vm-init` compatibility bridge asset for v1.x
# bundled installs (e.g. /opt/vm-init/app/vm-init or /usr/local/bin/vm-init)
# whose `vm-init -u` downloads `releases/{latest/download,download/<tag>}/vm-init`
# and checks `bash -n`, `--version`, and `--help`.
SINGLE_BRIDGE="${OUTPUT_DIR}/vm-init"
{
  printf '#!/usr/bin/env bash\n'
  printf '# Legacy v1.x single-file bundle upgrade bridge for vm-init %s.\n' "$VERSION_ARG"
  printf '# Generated by scripts/build-legacy-bridge.sh — do not edit by hand.\n'
  printf 'VM_INIT_BRIDGE_VERSION=%q\n\n' "$VERSION_ARG"
} > "$SINGLE_BRIDGE"

if ! awk '
  NR == 1 && /^#!\/usr\/bin\/env bash$/ { next }
  /^if \[\[ "\$\{BASH_SOURCE\[0\]:-\$0\}" == "\$0" \]\]; then$/ { found = 1; exit 0 }
  { print }
  END { exit(found ? 0 : 1) }
' "$INSTALLER_SRC" >> "$SINGLE_BRIDGE"; then
  echo "Failed to extract installer helpers from ${INSTALLER_SRC}" >&2
  exit 1
fi

cat >> "$SINGLE_BRIDGE" <<'EOF'

_legacy_bundle_resolve_path() {
  local target="$1" dir="" link=""
  while [[ -L "$target" ]]; do
    dir="$(cd "$(dirname "$target")" && pwd -P)"
    link="$(readlink "$target")"
    if [[ "$link" == /* ]]; then
      target="$link"
    else
      target="${dir}/${link}"
    fi
  done
  dir="$(cd "$(dirname "$target")" && pwd -P)"
  printf '%s/%s\n' "$dir" "$(basename "$target")"
}

_legacy_bundle_require_root() {
  if [[ "$EUID" -ne 0 ]]; then
    echo "vm-init v2 upgrade bridge is staged; run 'sudo vm-init' once to activate the v2 binary." >&2
    return 1
  fi
}

_legacy_bundle_run_managed() {
  local bin_dir="$1"
  local no_symlink="$2"
  shift 2
  (
    VM_INIT_BIN_DIR="$bin_dir"
    VM_INIT_NO_SYMLINK="$no_symlink"
    VM_INIT_FROM_FILE=""
    VM_INIT_FROM_REPO=""
    main "$@"
  )
}

_legacy_bundle_upgrade_standalone() {
  local target="$1"
  local target_dir=""
  target_dir="$(dirname "$target")"

  if [[ "$EUID" -ne 0 && ! -w "$target_dir" ]]; then
    echo "vm-init v2 upgrade bridge is staged at ${target}; re-run with sudo to activate the v2 binary." >&2
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1; then
    err "Missing required tool: curl" || return 1
  fi
  if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
    err "Missing required tool: sha256sum" || return 1
  fi

  local forge_url="" repo="" arch="" asset="" tag="v${VM_INIT_BRIDGE_VERSION}"
  forge_url="$(normalize_forge_url "${VM_INIT_FORGE_URL}")" || return 1
  repo="$(validate_repo "${VM_INIT_REPO}")" || return 1
  validate_timeout "${VM_INIT_CURL_CONNECT_TIMEOUT}" || return 1
  validate_timeout "${VM_INIT_CURL_MAX_TIME}" || return 1
  arch="$(detect_arch "$(uname -m)")" || return 1
  asset="vm-init-linux-${arch}"

  local tmp_dir="" tmp_bin="" staged="" mode=""
  tmp_dir="$(mktemp -d)"
  tmp_bin="${tmp_dir}/${asset}"

  _install_detect_ui
  log_step "Completing v2 upgrade at ${target} (${tag})"
  if ! download_and_verify_asset "$forge_url" "$repo" "$tag" "$asset" "$tmp_bin"; then
    rm -rf "$tmp_dir"
    return 1
  fi
  log_ok "Checksum matches"

  if ! validate_binary "$tmp_bin" "$VM_INIT_BRIDGE_VERSION"; then
    rm -rf "$tmp_dir"
    return 1
  fi

  staged="$(mktemp "${target_dir}/.vm-init.stage.XXXXXX" 2>/dev/null || true)"
  if [[ -z "$staged" ]]; then
    rm -rf "$tmp_dir"
    err "Cannot create staging file in ${target_dir}" || return 1
  fi
  mode="$(stat -c '%a' "$target" 2>/dev/null || stat -f '%Lp' "$target" 2>/dev/null || echo 755)"
  [[ -n "$mode" ]] || mode="755"
  if ! cp "$tmp_bin" "$staged" || ! chmod "$mode" "$staged" || ! mv -f "$staged" "$target"; then
    rm -f "$staged"
    rm -rf "$tmp_dir"
    err "Failed to replace ${target}" || return 1
  fi
  rm -rf "$tmp_dir"
  log_ok "Activated vm-init ${VM_INIT_BRIDGE_VERSION} at ${target}"
}

_legacy_bundle_main() {
  local invoked="$1"
  shift

  case "${1:-}" in
    --version|-V)
      printf 'vm-init %s\n' "$VM_INIT_BRIDGE_VERSION"
      return 0
      ;;
    --help|-h)
      printf 'vm-init %s upgrade bridge — run with sudo to complete installation of the v2 static binary.\n' "$VM_INIT_BRIDGE_VERSION"
      return 0
      ;;
    prepare)
      return 0
      ;;
  esac

  local resolved="" resolved_dir="" resolved_base=""
  resolved="$(_legacy_bundle_resolve_path "$invoked")"
  resolved_dir="$(dirname "$resolved")"
  resolved_base="$(basename "$resolved")"

  local is_managed=0 prefix=""
  if [[ "$resolved_base" == "vm-init" && "$(basename "$resolved_dir")" == "app" ]]; then
    prefix="$(dirname "$resolved_dir")"
    if [[ -f "${resolved_dir}/.vm-init-managed" || -f "${prefix}/.vm-init-managed" || -L "${prefix}/bin/vm-init" || "$prefix" == "/opt/vm-init" ]]; then
      is_managed=1
    fi
  fi

  if (( is_managed )); then
    _legacy_bundle_require_root || return 1

    local managed_bin="/usr/local/bin"
    local managed_no_symlink="0"
    local meta_file=""
    if [[ -f "${resolved_dir}/.vm-init-managed" ]]; then
      meta_file="${resolved_dir}/.vm-init-managed"
    elif [[ -f "${prefix}/.vm-init-managed" ]]; then
      meta_file="${prefix}/.vm-init-managed"
    fi
    if [[ -n "$meta_file" ]]; then
      local line1="" line2=""
      {
        IFS= read -r line1 || true
        IFS= read -r line2 || true
      } < "$meta_file"
      if [[ -n "$line1" && "$line1" != *=* ]]; then
        managed_bin="$line1"
        if [[ -n "$line2" ]]; then
          managed_no_symlink="$line2"
        fi
      fi
    fi

    local -a args=(--prefix "$prefix" --version "v${VM_INIT_BRIDGE_VERSION}")
    if [[ -n "${VM_INIT_REPO:-}" ]]; then
      args+=(--repo "${VM_INIT_REPO}")
    fi
    if [[ -n "${VM_INIT_FORGE_URL:-}" ]]; then
      args+=(--forge-url "${VM_INIT_FORGE_URL}")
    fi
    if [[ "$managed_no_symlink" == "1" ]]; then
      args+=(--no-symlink)
    fi

    _legacy_bundle_run_managed "$managed_bin" "$managed_no_symlink" "${args[@]}" || return $?

    if (( $# > 0 )); then
      exec "${prefix}/bin/vm-init" "$@"
    else
      exec "${prefix}/bin/vm-init"
    fi
  fi

  _legacy_bundle_upgrade_standalone "$resolved" || return $?
  if (( $# > 0 )); then
    exec "$resolved" "$@"
  else
    exec "$resolved"
  fi
}

if [[ "${BASH_SOURCE[0]:-$0}" == "$0" ]]; then
  _legacy_bundle_main "$0" "$@"
fi
EOF
chmod 0755 "$SINGLE_BRIDGE"
bash -n "$SINGLE_BRIDGE"

COPYFILE_DISABLE=1 tar -czf "${OUTPUT_DIR}/vm-init.tar.gz" -C "$TMP_DIR" "vm-init-${VERSION_ARG}"

(
  cd "$OUTPUT_DIR"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum vm-init.tar.gz > vm-init.tar.gz.sha256
    sha256sum vm-init > vm-init.sha256
  else
    shasum -a 256 vm-init.tar.gz > vm-init.tar.gz.sha256
    shasum -a 256 vm-init > vm-init.sha256
  fi
)
