#!/usr/bin/env bash
# build-legacy-bridge.sh — Build the lightweight vm-init.tar.gz compatibility
# bridge archive so existing v1.x installations can upgrade cleanly to v2 static
# binaries via `sudo vm-init --update`.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd -P)"

VERSION_ARG=""
OUTPUT_DIR="dist"

usage() {
  cat <<'EOF'
Usage: scripts/build-legacy-bridge.sh [--version <X.Y.Z>] [--output-dir <dir>]

Builds <output-dir>/vm-init.tar.gz and <output-dir>/vm-init.tar.gz.sha256 so
v1.x `vm-init --update` runs transition directly to the v2 static binary.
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
COPYFILE_DISABLE=1 tar -czf "${OUTPUT_DIR}/vm-init.tar.gz" -C "$TMP_DIR" "vm-init-${VERSION_ARG}"

(
  cd "$OUTPUT_DIR"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum vm-init.tar.gz > vm-init.tar.gz.sha256
  else
    shasum -a 256 vm-init.tar.gz > vm-init.tar.gz.sha256
  fi
)
