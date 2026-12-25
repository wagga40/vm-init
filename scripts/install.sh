#!/usr/bin/env bash
# install.sh — Bootstrap vm-init from a GitHub or Forgejo static binary release.
#
# Standalone by design: runs before vm-init (and without yq/jq/python3).

set -euo pipefail

: "${VM_INIT_FORGE_URL:=https://github.com}"
: "${VM_INIT_REPO:=${VM_INIT_UPDATE_REPO:-wagga40/vm-init}}"
: "${VM_INIT_VERSION:=latest}"
: "${VM_INIT_FROM_FILE:=}"
: "${VM_INIT_FROM_REPO:=}"
: "${VM_INIT_PREFIX:=/opt/vm-init}"
: "${VM_INIT_BIN_DIR:=/usr/local/bin}"
: "${VM_INIT_NO_SYMLINK:=0}"
: "${VM_INIT_CURL_CONNECT_TIMEOUT:=15}"
: "${VM_INIT_CURL_MAX_TIME:=300}"

# Safe defaults so helper functions work when sourced without calling _install_detect_ui.
_C_RESET="" _C_BOLD="" _C_DIM=""
_C_GREEN="" _C_CYAN="" _C_YELLOW="" _C_RED=""
_C_MAGENTA="" _C_BLUE=""
_SYM_ARROW="==>" _SYM_OK="[OK]" _SYM_WARN="[!!]" _SYM_FAIL="[XX]" _SYM_INFO="[ii]"

# ---------- Minimal UI ----------
_install_detect_ui() {
  local use_color=0 use_unicode=0
  if [[ "${VM_INIT_FORCE_COLOR:-0}" == "1" ]]; then
    use_color=1
  elif [[ -z "${NO_COLOR:-}" && "${VM_INIT_NO_COLOR:-0}" != "1" ]] \
       && [[ -t 1 ]] && command -v tput >/dev/null 2>&1 && tput colors >/dev/null 2>&1; then
    use_color=1
  fi
  case "${LC_ALL:-}${LC_CTYPE:-}${LANG:-}" in
    *UTF-8*|*UTF8*|*utf-8*|*utf8*) use_unicode=1 ;;
  esac

  if (( use_color )); then
    _C_RESET=$'\033[0m' _C_BOLD=$'\033[1m' _C_DIM=$'\033[2m'
    _C_GREEN=$'\033[32m' _C_CYAN=$'\033[36m' _C_YELLOW=$'\033[33m'
    _C_RED=$'\033[31m' _C_MAGENTA=$'\033[35m' _C_BLUE=$'\033[34m'
  else
    _C_RESET="" _C_BOLD="" _C_DIM=""
    _C_GREEN="" _C_CYAN="" _C_YELLOW="" _C_RED=""
    _C_MAGENTA="" _C_BLUE=""
  fi

  if (( use_color && use_unicode )); then
    _SYM_ARROW="▶" _SYM_OK="✔" _SYM_WARN="▲" _SYM_FAIL="✘" _SYM_INFO="ℹ"
  else
    _SYM_ARROW="==>" _SYM_OK="[OK]" _SYM_WARN="[!!]" _SYM_FAIL="[XX]" _SYM_INFO="[ii]"
  fi
}

log_step() { echo "${_C_CYAN}${_C_BOLD}${_SYM_ARROW}${_C_RESET} ${_C_BOLD}$1${_C_RESET}"; }
log_ok()   { echo "  ${_C_GREEN}${_SYM_OK}${_C_RESET} $1"; }
log_info() { echo "  ${_C_BLUE}${_SYM_INFO}${_C_RESET} $1"; }
log_warn() { echo "  ${_C_YELLOW}${_SYM_WARN}${_C_RESET} $1" >&2; }
log_fail() { echo "  ${_C_RED}${_SYM_FAIL}${_C_RESET} $1" >&2; }
err()      { log_fail "$*"; return 1; }

_opt() { printf "    ${_C_BOLD}%-24s${_C_RESET} %s\n" "$1" "$2"; }
_env() { printf "    ${_C_BOLD}%-24s${_C_RESET} %s\n" "$1" "$2"; }
_section() { echo ""; echo "${_C_BOLD}${_C_MAGENTA}$1${_C_RESET}"; }

usage() {
  echo "${_C_BOLD}vm-init installer${_C_RESET} ${_C_DIM}—${_C_RESET} Bootstrap vm-init static binary from GitHub or Forgejo"

  _section "Usage:"
  echo "  curl -fsSL https://raw.githubusercontent.com/wagga40/vm-init/main/scripts/install.sh \\"
  echo "    | sudo bash"
  echo ""
  echo "  sudo bash scripts/install.sh [options]"

  _section "Options:"
  _opt "--forge-url <url>"      "Forge base URL (default: https://github.com)"
  _opt "--repo <owner/repo>"     "Repository path (default: wagga40/vm-init)"
  _opt "--version <tag>"         "Release tag to install (default: latest)"
  _opt "--from-file <path>"      "Install or upgrade offline from a local binary"
  _opt "--from-repo <dir>"       "Build and install or upgrade from a local source checkout"
  _opt "--prefix <dir>"          "Install directory (default: /opt/vm-init)"
  _opt "--no-symlink"            "Skip creating symlink under /usr/local/bin"
  _opt "--help, -h"              "Show this help"

  _section "Environment:"
  _env "VM_INIT_FORGE_URL"       "Forge base URL (default: https://github.com)"
  _env "VM_INIT_REPO"            "Repository path (default: wagga40/vm-init)"
  _env "VM_INIT_VERSION"         "Release tag (default: latest)"
  _env "VM_INIT_FROM_FILE"       "Local binary path for offline install"
  _env "VM_INIT_FROM_REPO"       "Local source checkout path to build from"
  _env "VM_INIT_PREFIX"          "Install directory (default: /opt/vm-init)"
  _env "VM_INIT_BIN_DIR"         "Symlink directory (default: /usr/local/bin)"
  _env "VM_INIT_NO_SYMLINK"      "Set to 1 to skip symlinks"
  _env "FORGEJO_TOKEN"           "Optional token for private Forgejo releases"
  _env "GH_TOKEN / GITHUB_TOKEN" "Optional token for private GitHub releases"

  _section "Examples:"
  echo "  ${_C_DIM}# Install the latest release from GitHub${_C_RESET}"
  echo "  ${_C_CYAN}curl -fsSL https://raw.githubusercontent.com/${VM_INIT_REPO}/main/scripts/install.sh | sudo bash${_C_RESET}"
  echo ""
  echo "  ${_C_DIM}# Install or upgrade offline from a local binary${_C_RESET}"
  echo "  ${_C_CYAN}sudo bash scripts/install.sh --from-file ./vm-init-linux-amd64${_C_RESET}"
  echo ""
  echo "  ${_C_DIM}# Build and install or upgrade from a local source checkout${_C_RESET}"
  echo "  ${_C_CYAN}sudo bash scripts/install.sh --from-repo .${_C_RESET}"
  echo ""
}

require_option_value() {
  local flag="$1"
  local value="${2-}"
  if [[ -z "$value" || "$value" == -* ]]; then
    log_fail "Missing value for ${flag}"
    echo "" >&2
    usage >&2
    exit 1
  fi
}

# ---------- Pure validation & URL helpers ----------
normalize_forge_url() {
  local raw="${1-}"
  if [[ -z "$raw" ]]; then
    err "Forge URL must not be empty" || return 1
  fi
  if [[ "$raw" == *$'\n'* || "$raw" == *$'\r'* || "$raw" == *$'\t'* || "$raw" == *' '* ]]; then
    err "Forge URL must not contain whitespace" || return 1
  fi
  if [[ "$raw" == *'?'* || "$raw" == *'#'* ]]; then
    err "Forge URL must not contain a query string or fragment" || return 1
  fi

  local scheme rest
  case "$raw" in
    https://*) scheme="https"; rest="${raw#https://}" ;;
    http://*)  scheme="http";  rest="${raw#http://}" ;;
    *) err "Forge URL must use http:// or https://: ${raw}" || return 1 ;;
  esac

  local authority path
  if [[ "$rest" == */* ]]; then
    authority="${rest%%/*}"
    path="/${rest#*/}"
  else
    authority="$rest"
    path=""
  fi
  if [[ -z "$authority" ]]; then
    err "Forge URL is missing a host: ${raw}" || return 1
  fi
  authority="$(printf '%s' "$authority" | tr '[:upper:]' '[:lower:]')"
  while [[ -n "$path" && "$path" == */ ]]; do
    path="${path%/}"
  done
  printf '%s://%s%s\n' "$scheme" "$authority" "$path"
}

validate_repo() {
  local repo="${1-}"
  if [[ -z "$repo" ]]; then
    err "Repository must not be empty" || return 1
  fi
  if [[ "$repo" == *$'\n'* || "$repo" == *$'\r'* || "$repo" == *$'\t'* || "$repo" == *' '* \
     || "$repo" == *'?'* || "$repo" == *'#'* || "$repo" == *"\\"* ]]; then
    err "Invalid repository path: ${repo}" || return 1
  fi
  local IFS='/'
  local -a segments
  read -r -a segments <<< "$repo"
  if [[ "${#segments[@]}" -lt 2 ]]; then
    err "Repository must be in owner/repo format: ${repo}" || return 1
  fi
  local seg
  for seg in "${segments[@]}"; do
    if [[ -z "$seg" || "$seg" == "." || "$seg" == ".." ]]; then
      err "Invalid repository path: ${repo}" || return 1
    fi
  done
  printf '%s\n' "$repo"
}

validate_prefix() {
  local p="${1-}"
  while [[ "$p" != "/" && "$p" == */ ]]; do
    p="${p%/}"
  done
  case "$p" in
    /|/etc|/usr|/usr/local|/opt|/root|/home|*..*)
      err "Choose a dedicated absolute installation directory" || return 1
      ;;
    /*) ;;
    *)
      err "--prefix must be an absolute path" || return 1
      ;;
  esac
  if [[ -L "$p" ]]; then
    err "The installation prefix must not be a symlink: ${p}" || return 1
  fi
  printf '%s\n' "$p"
}

validate_timeout() {
  local limit="${1-}"
  [[ "$limit" =~ ^([0-9]{1,6}([.][0-9]{1,3})?|[.][0-9]{1,3})$ && "$limit" == *[1-9]* ]] ||
    { err "Use a positive number of seconds for download timeouts" || return 1; }
}

detect_arch() {
  local raw="${1:-$(uname -m)}"
  case "$raw" in
    x86_64|amd64) printf 'amd64\n' ;;
    aarch64|arm64) printf 'arm64\n' ;;
    *) err "Unsupported architecture: ${raw}" || return 1 ;;
  esac
}

is_github_forge() {
  local base host
  base="$(normalize_forge_url "$1")" || return 1
  host="${base#*://}"
  host="${host%%/*}"
  host="${host%%:*}"
  [[ "$host" == "github.com" || "$host" == "api.github.com" ]]
}

forge_auth_header() {
  local forge_url="$1"
  local tok=""
  if is_github_forge "$forge_url"; then
    tok="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
    if [[ -n "$tok" ]]; then
      [[ "$tok" != *$'\n'* && "$tok" != *$'\r'* && "$tok" != *'"'* && "$tok" != *"\\"* ]] ||
        { err "Invalid characters in GitHub token" || return 1; }
      printf 'Bearer %s\n' "$tok"
    fi
  else
    tok="${FORGEJO_TOKEN:-}"
    if [[ -n "$tok" ]]; then
      [[ "$tok" != *$'\n'* && "$tok" != *$'\r'* && "$tok" != *'"'* && "$tok" != *"\\"* ]] ||
        { err "Invalid characters in Forgejo token" || return 1; }
      printf 'token %s\n' "$tok"
    fi
  fi
}

asset_download_url() {
  local forge_url repo tag asset
  forge_url="$(normalize_forge_url "$1")" || return 1
  repo="$(validate_repo "$2")" || return 1
  tag="$3"
  asset="$4"
  printf '%s/%s/releases/download/%s/%s\n' "$forge_url" "$repo" "$tag" "$asset"
}

release_api_latest_url() {
  local forge_url repo
  forge_url="$(normalize_forge_url "$1")" || return 1
  repo="$(validate_repo "$2")" || return 1
  if is_github_forge "$forge_url"; then
    printf 'https://api.github.com/repos/%s/releases/latest\n' "$repo"
  else
    printf '%s/api/v1/repos/%s/releases/latest\n' "$forge_url" "$repo"
  fi
}

release_api_tag_url() {
  local forge_url repo tag
  forge_url="$(normalize_forge_url "$1")" || return 1
  repo="$(validate_repo "$2")" || return 1
  tag="$3"
  if is_github_forge "$forge_url"; then
    printf 'https://api.github.com/repos/%s/releases/tags/%s\n' "$repo" "$tag"
  else
    printf '%s/api/v1/repos/%s/releases/tags/%s\n' "$forge_url" "$repo" "$tag"
  fi
}

# ---------- Network & checksum helpers ----------
install_curl() {
  curl -fsSL \
    --connect-timeout "${VM_INIT_CURL_CONNECT_TIMEOUT:-15}" \
    --max-time "${VM_INIT_CURL_MAX_TIME:-300}" \
    "$@"
}

install_curl_auth() {
  local auth="$1"
  shift
  printf 'header = "Authorization: %s"\n' "$auth" | install_curl -K - "$@"
}

extract_json_tag_name() {
  local json="$1"
  printf '%s' "$json" | sed -nE 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' | head -n 1
}

resolve_latest_tag() {
  local forge_url repo latest_page effective="" tag="" auth="" api_url="" api_body=""
  forge_url="$(normalize_forge_url "$1")" || return 1
  repo="$(validate_repo "$2")" || return 1
  latest_page="${forge_url}/${repo}/releases/latest"

  if effective="$(install_curl -I -o /dev/null -w '%{url_effective}' "$latest_page" 2>/dev/null)" \
     && [[ "$effective" == */releases/tag/* ]]; then
    tag="${effective##*/releases/tag/}"
    tag="${tag%%[?#]*}"
    tag="${tag%/}"
  elif effective="$(install_curl -o /dev/null -w '%{url_effective}' "$latest_page" 2>/dev/null)" \
       && [[ "$effective" == */releases/tag/* ]]; then
    tag="${effective##*/releases/tag/}"
    tag="${tag%%[?#]*}"
    tag="${tag%/}"
  fi

  if [[ -z "$tag" ]]; then
    auth="$(forge_auth_header "$forge_url")" || return 1
    if [[ -n "$auth" ]]; then
      api_url="$(release_api_latest_url "$forge_url" "$repo")" || return 1
      api_body="$(install_curl_auth "$auth" -H "Accept: application/json" "$api_url")" ||
        { err "Cannot resolve the latest release from ${api_url}" || return 1; }
      tag="$(extract_json_tag_name "$api_body")"
    fi
  fi

  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    { err "Cannot resolve a stable release tag (expected vX.Y.Z, got '${tag:-none}')" || return 1; }
  printf '%s\n' "$tag"
}

parse_expected_checksum() {
  local sha_file="$1"
  local asset_name="$2"
  local -a lines=()
  local raw=""
  while IFS= read -r raw || [[ -n "$raw" ]]; do
    raw="${raw%$'\r'}"
    if [[ -n "${raw//[[:space:]]/}" ]]; then
      lines+=("$raw")
    fi
  done < "$sha_file"

  if [[ "${#lines[@]}" -eq 0 ]]; then
    err "Checksum file is empty" || return 1
  fi

  local matched="" line="" hash="" name="" base_name=""
  for line in "${lines[@]}"; do
    read -r hash name _ <<< "$line"
    name="${name#\* }"
    name="${name#\*}"
    base_name="${name##*/}"
    if [[ -n "$name" ]]; then
      if [[ "$name" == "$asset_name" || "$base_name" == "$asset_name" ]]; then
        matched="$hash"
        break
      fi
    elif [[ "${#lines[@]}" -eq 1 ]]; then
      matched="$hash"
      break
    fi
  done

  if [[ -z "$matched" ]]; then
    err "Checksum file does not contain an entry for ${asset_name}" || return 1
  fi
  if [[ ! "$matched" =~ ^[a-fA-F0-9]{64}$ ]]; then
    err "Invalid SHA-256 digest in checksum file" || return 1
  fi
  printf '%s' "$matched" | tr '[:upper:]' '[:lower:]'
  printf '\n'
}

compute_sha256() {
  local file="$1"
  local out=""
  if command -v sha256sum >/dev/null 2>&1; then
    out="$(sha256sum "$file")"
  elif command -v shasum >/dev/null 2>&1; then
    out="$(shasum -a 256 "$file")"
  else
    err "Missing sha256sum or shasum" || return 1
  fi
  printf '%s' "${out%% *}" | tr '[:upper:]' '[:lower:]'
  printf '\n'
}

_extract_api_asset_url_awk() {
  local json="$1"
  local asset_name="$2"
  local field="$3"
  printf '%s\n' "$json" | awk -v target="$asset_name" -v field="$field" '
    function handle_str(s) {
      if (in_asset && obj_depth == asset_base_depth) {
        if (asset_key != "") {
          if (asset_key == "name") a_name = s
          else if (asset_key == field) a_val = s
          asset_key = ""
          last_str = ""
        } else {
          last_str = s
        }
      } else if (!in_assets && obj_depth == 1 && arr_depth == 0) {
        if (top_key == "assets") {
          top_key = ""
          last_str = ""
        } else {
          last_str = s
        }
      } else {
        last_str = ""
      }
    }
    {
      len = length($0)
      for (i = 1; i <= len; i++) {
        c = substr($0, i, 1)
        if (in_str) {
          if (esc) {
            if (c == "n") str_buf = str_buf "\n"
            else if (c == "r") str_buf = str_buf "\r"
            else if (c == "t") str_buf = str_buf "\t"
            else str_buf = str_buf c
            esc = 0
          } else if (c == "\\") {
            esc = 1
          } else if (c == "\"") {
            in_str = 0
            handle_str(str_buf)
            str_buf = ""
          } else {
            str_buf = str_buf c
          }
          continue
        }
        if (c == " " || c == "\t" || c == "\r") continue
        if (c == "\"") {
          in_str = 1
          str_buf = ""
          esc = 0
        } else if (c == ":") {
          if (in_asset && obj_depth == asset_base_depth && last_str != "") {
            asset_key = last_str
            last_str = ""
          } else if (!in_assets && obj_depth == 1 && arr_depth == 0 && last_str != "") {
            top_key = last_str
            last_str = ""
          }
        } else if (c == "{") {
          if (in_assets && !in_asset && arr_depth == assets_arr_depth) {
            obj_depth++
            in_asset = 1
            asset_base_depth = obj_depth
            a_name = ""
            a_val = ""
            asset_key = ""
            last_str = ""
          } else {
            obj_depth++
            asset_key = ""
            top_key = ""
            last_str = ""
          }
        } else if (c == "}") {
          if (in_asset && obj_depth == asset_base_depth) {
            if (a_name == target && a_val != "") {
              print a_val
              found = 1
              exit 0
            }
            in_asset = 0
            asset_key = ""
            last_str = ""
          }
          if (obj_depth > 0) obj_depth--
        } else if (c == "[") {
          arr_depth++
          if (!in_assets && obj_depth == 1 && top_key == "assets") {
            in_assets = 1
            assets_arr_depth = arr_depth
            top_key = ""
          } else {
            asset_key = ""
            top_key = ""
          }
          last_str = ""
        } else if (c == "]") {
          if (in_assets && !in_asset && arr_depth == assets_arr_depth) {
            in_assets = 0
          }
          if (arr_depth > 0) arr_depth--
          asset_key = ""
          top_key = ""
          last_str = ""
        } else if (c == ",") {
          asset_key = ""
          top_key = ""
          last_str = ""
        } else {
          if (in_asset && obj_depth == asset_base_depth) asset_key = ""
          if (!in_assets && obj_depth == 1) top_key = ""
          last_str = ""
        }
      }
    }
  '
}

extract_api_asset_url() {
  local json="$1"
  local asset_name="$2"
  local prefer_api_url="${3:-0}"
  local field
  if [[ "$prefer_api_url" == "1" ]]; then
    field="url"
  else
    field="browser_download_url"
  fi
  if command -v jq >/dev/null 2>&1; then
    printf '%s' "$json" | jq -r --arg name "$asset_name" --arg field "$field" \
      '.assets[]? | select(.name == $name) | .[$field] // empty' | head -n 1
  elif command -v python3 >/dev/null 2>&1; then
    printf '%s' "$json" | python3 -c '
import json, sys
name, field = sys.argv[1], sys.argv[2]
data = json.load(sys.stdin)
for asset in data.get("assets", []):
    if asset.get("name") == name:
        val = asset.get(field)
        if isinstance(val, str) and val:
            print(val)
            break
' "$asset_name" "$field"
  else
    _extract_api_asset_url_awk "$json" "$asset_name" "$field"
  fi
}

download_release_file() {
  local forge_url="$1" repo="$2" tag="$3" asset_name="$4" dest="$5"
  local direct_url="" auth="" api_url="" api_body="" fallback_url=""
  direct_url="$(asset_download_url "$forge_url" "$repo" "$tag" "$asset_name")" || return 1

  if install_curl "$direct_url" -o "$dest" 2>/dev/null; then
    return 0
  fi

  auth="$(forge_auth_header "$forge_url")" || return 1
  [[ -n "$auth" ]] || { err "Failed to download ${direct_url}" || return 1; }

  if install_curl_auth "$auth" "$direct_url" -o "$dest" 2>/dev/null; then
    return 0
  fi

  api_url="$(release_api_tag_url "$forge_url" "$repo" "$tag")" || return 1
  api_body="$(install_curl_auth "$auth" -H "Accept: application/json" "$api_url")" ||
    { err "Failed to query release metadata from ${api_url}" || return 1; }
  if is_github_forge "$forge_url"; then
    fallback_url="$(extract_api_asset_url "$api_body" "$asset_name" 1)"
    [[ -n "$fallback_url" ]] || { err "Asset '${asset_name}' not found in ${tag}" || return 1; }
    install_curl_auth "$auth" -H "Accept: application/octet-stream" "$fallback_url" -o "$dest" ||
      { err "Failed to download ${asset_name} via GitHub API" || return 1; }
  else
    fallback_url="$(extract_api_asset_url "$api_body" "$asset_name" 0)"
    [[ -n "$fallback_url" ]] || { err "Asset '${asset_name}' not found in ${tag}" || return 1; }
    install_curl_auth "$auth" "$fallback_url" -o "$dest" ||
      { err "Failed to download ${asset_name} via Forgejo API" || return 1; }
  fi
}

download_and_verify_asset() {
  local forge_url="$1" repo="$2" tag="$3" asset_name="$4" dest="$5"
  local tmp_dir="" tmp_bin="" tmp_sha="" expected="" actual=""
  tmp_dir="$(mktemp -d)"
  tmp_bin="${tmp_dir}/${asset_name}"
  tmp_sha="${tmp_dir}/${asset_name}.sha256"

  if ! (
    download_release_file "$forge_url" "$repo" "$tag" "$asset_name" "$tmp_bin" &&
    download_release_file "$forge_url" "$repo" "$tag" "${asset_name}.sha256" "$tmp_sha" &&
    expected="$(parse_expected_checksum "$tmp_sha" "$asset_name")" &&
    actual="$(compute_sha256 "$tmp_bin")" &&
    [[ "$actual" == "$expected" ]] &&
    chmod 0755 "$tmp_bin" &&
    mv -f "$tmp_bin" "$dest"
  ); then
    rm -rf "$tmp_dir"
    err "Download or checksum verification failed for ${asset_name}" || return 1
  fi
  rm -rf "$tmp_dir"
}

# ---------- Managed installation helpers ----------
write_managed_meta() {
  local tmp_meta=""
  tmp_meta="$(mktemp "${VM_INIT_PREFIX}/.vm-init-managed.XXXXXX")"
  printf 'bin_dir=%s\nno_symlink=%s\nforge_url=%s\nrepo=%s\n' \
    "$VM_INIT_BIN_DIR" \
    "$VM_INIT_NO_SYMLINK" \
    "$VM_INIT_FORGE_URL" \
    "$VM_INIT_REPO" > "$tmp_meta"
  chmod 0644 "$tmp_meta"
  mv -f "$tmp_meta" "${VM_INIT_PREFIX}/.vm-init-managed"
}

stage_local_binary() {
  local src="$1" dest="$2"
  if [[ -z "$src" || ! -f "$src" ]]; then
    err "Local binary not found or not a regular file: ${src}" || return 1
  fi
  cp "$src" "$dest" || { err "Failed to copy local binary: ${src}" || return 1; }
  chmod 0755 "$dest" || { err "Failed to set permissions on staged binary" || return 1; }

  local sha_file="${src}.sha256"
  if [[ -e "$sha_file" || -L "$sha_file" ]]; then
    if [[ ! -f "$sha_file" ]]; then
      rm -f "$dest"
      err "Checksum path is not a regular file: ${sha_file}" || return 1
    fi
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
      rm -f "$dest"
      err "Missing required tool: sha256sum" || return 1
    fi
    local src_name="" expected="" actual=""
    src_name="$(basename "$src")"
    if ! expected="$(parse_expected_checksum "$sha_file" "$src_name")" \
       || ! actual="$(compute_sha256 "$dest")"; then
      rm -f "$dest"
      return 1
    fi
    if [[ "$actual" != "$expected" ]]; then
      rm -f "$dest"
      err "Checksum mismatch for ${src_name}" || return 1
    fi
  fi
  return 0
}

build_from_repo() {
  local repo_dir="$1" dest="$2"
  if [[ -z "$repo_dir" || ! -d "$repo_dir" ]]; then
    err "Repository directory not found: ${repo_dir}" || return 1
  fi
  local manifest="${repo_dir}/Cargo.toml"
  if [[ ! -f "$manifest" ]]; then
    err "Missing Cargo.toml in repository: ${repo_dir}" || return 1
  fi
  if ! awk '
    /^[[:space:]]*\[/ {
      in_pkg = ($0 ~ /^[[:space:]]*\[package\][[:space:]]*(#.*)?$/)
      next
    }
    in_pkg && /^[[:space:]]*name[[:space:]]*=[[:space:]]*"vm-init"[[:space:]]*(#.*)?$/ {
      found = 1
      exit 0
    }
    END { exit(found ? 0 : 1) }
  ' "$manifest"; then
    err "Cargo.toml does not define package \"vm-init\": ${manifest}" || return 1
  fi

  local abs_repo=""
  abs_repo="$(cd "$repo_dir" && pwd -P)" || return 1

  local -a cargo_args=(build --release --locked)
  if [[ -d "${abs_repo}/vendor" ]]; then
    cargo_args+=(--offline)
  fi

  local owner_uid="" owner_user="" owner_home="" cargo_bin="" target_dir="" iso_target=""
  if [[ "$EUID" -eq 0 ]]; then
    owner_uid="$(stat -c '%u' "$abs_repo" 2>/dev/null || stat -f '%u' "$abs_repo" 2>/dev/null || echo 0)"
    if [[ -n "$owner_uid" && "$owner_uid" != "0" ]]; then
      owner_user="$(awk -F: -v u="$owner_uid" '$3 == u { print $1; exit }' /etc/passwd 2>/dev/null || true)"
      owner_home="$(awk -F: -v u="$owner_uid" '$3 == u { print $6; exit }' /etc/passwd 2>/dev/null || true)"
    fi
  fi

  if [[ -n "$owner_user" && -n "$owner_home" ]]; then
    if [[ -x "${owner_home}/.cargo/bin/cargo" ]]; then
      cargo_bin="${owner_home}/.cargo/bin/cargo"
    elif command -v cargo >/dev/null 2>&1; then
      cargo_bin="$(command -v cargo)"
    fi
  fi

  if [[ -n "$owner_user" && -n "$cargo_bin" ]]; then
    local build_path="${owner_home}/.cargo/bin:${PATH}"
    target_dir="${CARGO_TARGET_DIR:-${abs_repo}/target}"
    [[ "$target_dir" == /* ]] || target_dir="${abs_repo}/${target_dir}"
    if command -v runuser >/dev/null 2>&1; then
      (cd "$abs_repo" && runuser -u "$owner_user" -- env HOME="$owner_home" PATH="$build_path" "$cargo_bin" "${cargo_args[@]}") ||
        { err "cargo build failed in ${abs_repo}" || return 1; }
    else
      # shellcheck disable=SC2016
      (cd "$abs_repo" && su -s /bin/sh "$owner_user" -c 'cd "$1" && shift && h="$1" && p="$2" && shift 2 && exec env HOME="$h" PATH="$p" "$@"' -- _ "$abs_repo" "$owner_home" "$build_path" "$cargo_bin" "${cargo_args[@]}") ||
        { err "cargo build failed in ${abs_repo}" || return 1; }
    fi
  else
    if [[ -n "${HOME:-}" && -x "${HOME}/.cargo/bin/cargo" ]]; then
      cargo_bin="${HOME}/.cargo/bin/cargo"
    elif command -v cargo >/dev/null 2>&1; then
      cargo_bin="$(command -v cargo)"
    else
      err "cargo not found in PATH or ~/.cargo/bin; install Rust or use --from-file" || return 1
    fi
    local cargo_dir="" build_path="$PATH"
    cargo_dir="$(dirname "$cargo_bin")"
    build_path="${cargo_dir}:${build_path}"

    if [[ "$EUID" -eq 0 && -n "$owner_uid" && "$owner_uid" != "0" ]]; then
      iso_target="$(mktemp -d)"
      target_dir="$iso_target"
      if ! (cd "$abs_repo" && env PATH="$build_path" CARGO_TARGET_DIR="$target_dir" "$cargo_bin" "${cargo_args[@]}"); then
        rm -rf "$iso_target"
        err "cargo build failed in ${abs_repo}" || return 1
      fi
    else
      target_dir="${CARGO_TARGET_DIR:-${abs_repo}/target}"
      [[ "$target_dir" == /* ]] || target_dir="${abs_repo}/${target_dir}"
      (cd "$abs_repo" && env PATH="$build_path" "$cargo_bin" "${cargo_args[@]}") ||
        { err "cargo build failed in ${abs_repo}" || return 1; }
    fi
  fi

  local built="${target_dir}/release/vm-init"
  if [[ ! -f "$built" ]]; then
    [[ -z "$iso_target" ]] || rm -rf "$iso_target"
    err "Expected built binary at ${built}" || return 1
  fi
  if ! cp "$built" "$dest" || ! chmod 0755 "$dest"; then
    [[ -z "$iso_target" ]] || rm -rf "$iso_target"
    err "Failed to stage built binary from ${built}" || return 1
  fi
  [[ -z "$iso_target" ]] || rm -rf "$iso_target"
  return 0
}

probe_binary_version() {
  local bin="$1" version_out=""
  version_out="$(VM_INIT_UPDATE_CHECK=0 "$bin" --version)" ||
    { err "Binary failed --version check" || return 1; }
  if [[ "$version_out" =~ ^vm-init\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  else
    err "Unexpected binary version '${version_out}' (expected 'vm-init X.Y.Z')" || return 1
  fi
}

validate_binary() {
  local bin="$1" expected_version="$2" version_out=""
  version_out="$(VM_INIT_UPDATE_CHECK=0 "$bin" --version)" ||
    { err "Binary failed --version check" || return 1; }
  [[ "$version_out" == "vm-init ${expected_version}" ]] ||
    { err "Unexpected binary version '${version_out}' (expected 'vm-init ${expected_version}')" || return 1; }
  VM_INIT_UPDATE_CHECK=0 "$bin" --help >/dev/null ||
    { err "Binary failed --help check" || return 1; }
}

create_command_symlink() {
  local target="${VM_INIT_PREFIX}/bin/vm-init"
  local bin_root="${VM_INIT_PREFIX}/bin"
  if [[ "$VM_INIT_NO_SYMLINK" == "1" ]]; then
    return 0
  fi
  mkdir -p "$VM_INIT_BIN_DIR" || return 1
  local real_bin_dir="" real_internal_bin=""
  real_bin_dir="$(cd "$VM_INIT_BIN_DIR" && pwd -P)" || return 1
  real_internal_bin="$(cd "$bin_root" && pwd -P)" || return 1
  if [[ "$real_bin_dir" == "$real_internal_bin" ]]; then
    return 0
  fi
  local link_path="${VM_INIT_BIN_DIR}/vm-init"
  if [[ -e "$link_path" && ! -L "$link_path" ]]; then
    err "Refusing to overwrite unmanaged file: ${link_path}" || return 1
  fi
  local tmp_link="${VM_INIT_BIN_DIR}/.vm-init.link.$$"
  rm -f "$tmp_link"
  ln -s "$target" "$tmp_link" || return 1
  if ! mv -f "$tmp_link" "$link_path"; then
    rm -f "$tmp_link"
    return 1
  fi
}

retire_v1_artifacts() {
  local prefix="${1%/}"
  local entry=""
  for entry in app .app-previous bin/yq vm-init.sh modules scripts VERSION README.md LICENSE docs; do
    if [[ -e "${prefix}/${entry}" || -L "${prefix}/${entry}" ]]; then
      rm -rf "${prefix:?}/${entry}"
    fi
  done

  if [[ -n "${VM_INIT_BIN_DIR:-}" ]]; then
    local recover_link="${VM_INIT_BIN_DIR}/vm-init-recover-dns"
    if [[ -L "$recover_link" ]]; then
      local recover_target=""
      recover_target="$(readlink "$recover_link" 2>/dev/null || true)"
      if [[ "$recover_target" == "${prefix}/"* ]]; then
        rm -f "$recover_link"
      fi
    fi
  fi
}

require_root_and_ubuntu() {
  if [[ "$EUID" -ne 0 ]]; then
    err "This installer must run as root (use: curl ... | sudo bash)" || return 1
  fi
  if [[ ! -f /etc/os-release ]] || ! grep -qi ubuntu /etc/os-release; then
    err "This installer supports Ubuntu" || return 1
  fi
}

install_binary_atomically() {
  local staged="$1" expected_version="$2"
  local bin_root="${VM_INIT_PREFIX}/bin"
  local target="${bin_root}/vm-init"
  local pending="${VM_INIT_PREFIX}/.bin-pending"
  local previous="${VM_INIT_PREFIX}/.bin-previous"

  install -d -m 0755 "$VM_INIT_PREFIX" "$bin_root"
  install -d -m 0700 "${VM_INIT_PREFIX}/state"

  if command -v flock >/dev/null 2>&1; then
    local lock_file="${VM_INIT_PREFIX}/state/run.lock"
    local inherited_lock=0
    if [[ "${VM_INIT_LOCK_FD:-}" =~ ^[0-9]+$ ]] && (( VM_INIT_LOCK_FD >= 3 )); then
      if [[ -e "/proc/self/fd/${VM_INIT_LOCK_FD}" ]]; then
        if [[ "/proc/self/fd/${VM_INIT_LOCK_FD}" -ef "$lock_file" ]] \
           && flock -n "$VM_INIT_LOCK_FD" 2>/dev/null; then
          inherited_lock=1
        fi
      elif flock -n "$VM_INIT_LOCK_FD" 2>/dev/null; then
        inherited_lock=1
      fi
    fi
    if (( ! inherited_lock )); then
      exec 9>"$lock_file"
      flock -n 9 || { err "Another vm-init operation is running" || return 1; }
    fi
  fi

  if [[ -L "$pending" || ( -e "$pending" && ! -f "$pending" ) ]]; then
    err "Refusing to modify unmanaged path: ${pending}" || return 1
  fi
  if [[ -L "$previous" || ( -e "$previous" && ! -f "$previous" ) ]]; then
    err "Refusing to modify unmanaged path: ${previous}" || return 1
  fi
  if [[ -f "$pending" ]]; then
    mv -f "$pending" "$target"
    log_warn "Restored previous binary from an interrupted update."
  fi

  local local_stage=""
  local_stage="$(mktemp "${bin_root}/.vm-init.stage.XXXXXX")" ||
    { err "Failed to create staging file in ${bin_root}" || return 1; }
  if ! cp "$staged" "$local_stage" || ! chmod 0755 "$local_stage"; then
    rm -f "$local_stage"
    err "Failed to stage binary in ${bin_root}" || return 1
  fi
  if [[ "$EUID" -eq 0 ]]; then
    if ! chown 0:0 "$local_stage"; then
      rm -f "$local_stage"
      err "Failed to set ownership on staged binary" || return 1
    fi
  fi

  local had_previous=0
  if [[ -f "$target" && ! -L "$target" ]]; then
    local copy_tmp=""
    copy_tmp="$(mktemp "${VM_INIT_PREFIX}/.bin-old.XXXXXX")" || {
      rm -f "$local_stage"
      err "Failed to create backup staging file in ${VM_INIT_PREFIX}" || return 1
    }
    if ! cp -p "$target" "$copy_tmp" || ! mv -f "$copy_tmp" "$pending"; then
      rm -f "$copy_tmp" "$local_stage"
      err "Failed to back up existing binary" || return 1
    fi
    had_previous=1
  fi

  if ! mv -f "$local_stage" "$target"; then
    rm -f "$local_stage"
    if (( had_previous )); then
      mv -f "$pending" "$target"
    fi
    err "Failed to activate staged binary" || return 1
  fi

  if ! validate_binary "$target" "$expected_version"; then
    if (( had_previous )); then
      mv -f "$pending" "$target"
    else
      rm -f "$target"
    fi
    err "Validation failed after swap; previous installation restored" || return 1
  fi

  if (( had_previous )); then
    mv -f "$pending" "$previous"
  fi

  if ! create_command_symlink; then
    if (( had_previous )) && [[ -f "$previous" ]]; then
      local rollback_tmp=""
      if rollback_tmp="$(mktemp "${bin_root}/.vm-init.rollback.XXXXXX")" \
         && cp -p "$previous" "$rollback_tmp" \
         && mv -f "$rollback_tmp" "$target"; then
        :
      else
        [[ -z "$rollback_tmp" ]] || rm -f "$rollback_tmp"
        err "Failed to restore previous binary after symlink error" || return 1
      fi
    elif (( ! had_previous )); then
      rm -f "$target"
    fi
    err "Failed to create command symlink; previous installation restored" || return 1
  fi

  write_managed_meta
  retire_v1_artifacts "$VM_INIT_PREFIX"
}

main() {
  _install_detect_ui

  local explicit_version=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --forge-url)  require_option_value "$1" "${2-}"; VM_INIT_FORGE_URL="$2"; shift 2 ;;
      --repo)       require_option_value "$1" "${2-}"; VM_INIT_REPO="$2"; shift 2 ;;
      --version)    require_option_value "$1" "${2-}"; VM_INIT_VERSION="$2"; explicit_version=1; shift 2 ;;
      --from-file)  require_option_value "$1" "${2-}"; VM_INIT_FROM_FILE="$2"; shift 2 ;;
      --from-repo)  require_option_value "$1" "${2-}"; VM_INIT_FROM_REPO="$2"; shift 2 ;;
      --prefix)     require_option_value "$1" "${2-}"; VM_INIT_PREFIX="$2"; shift 2 ;;
      --no-symlink) VM_INIT_NO_SYMLINK=1; shift ;;
      --help|-h)    usage; exit 0 ;;
      *)            log_fail "Unknown option: ${_C_BOLD}$1${_C_RESET}"
                    echo "" >&2
                    usage >&2
                    exit 1 ;;
    esac
  done

  if [[ -n "$VM_INIT_FROM_FILE" && -n "$VM_INIT_FROM_REPO" ]]; then
    err "--from-file and --from-repo are mutually exclusive" || exit 1
  fi
  if [[ ( -n "$VM_INIT_FROM_FILE" || -n "$VM_INIT_FROM_REPO" ) && "$explicit_version" -eq 1 ]]; then
    err "--from-file and --from-repo cannot be combined with --version" || exit 1
  fi

  VM_INIT_FORGE_URL="$(normalize_forge_url "$VM_INIT_FORGE_URL")" || exit 1
  VM_INIT_REPO="$(validate_repo "$VM_INIT_REPO")" || exit 1
  VM_INIT_PREFIX="$(validate_prefix "$VM_INIT_PREFIX")" || exit 1
  validate_timeout "$VM_INIT_CURL_CONNECT_TIMEOUT" || exit 1
  validate_timeout "$VM_INIT_CURL_MAX_TIME" || exit 1
  if [[ "$VM_INIT_NO_SYMLINK" != "0" && "$VM_INIT_NO_SYMLINK" != "1" ]]; then
    err "VM_INIT_NO_SYMLINK must be 0 or 1" || exit 1
  fi

  require_root_and_ubuntu || exit 1

  local tmp_dir=""
  tmp_dir="$(mktemp -d)"
  # shellcheck disable=SC2064
  trap "rm -rf '$tmp_dir'" EXIT
  local staged="" expected_version=""

  if [[ -n "$VM_INIT_FROM_FILE" ]]; then
    echo ""
    echo "${_C_BOLD}${_C_CYAN}vm-init installer${_C_RESET}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Source:"  "${VM_INIT_FROM_FILE}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Prefix:"  "${VM_INIT_PREFIX}"
    echo ""

    staged="${tmp_dir}/vm-init"
    log_step "Staging local binary ${VM_INIT_FROM_FILE}"
    stage_local_binary "$VM_INIT_FROM_FILE" "$staged" || exit 1
    if [[ -f "${VM_INIT_FROM_FILE}.sha256" ]]; then
      log_ok "Checksum matches (${VM_INIT_FROM_FILE}.sha256)"
    else
      log_info "No adjacent .sha256 file found; validating binary directly"
    fi

    log_step "Validating binary"
    expected_version="$(probe_binary_version "$staged")" || exit 1
    validate_binary "$staged" "$expected_version" || exit 1
    log_ok "Validated vm-init ${expected_version}"
  elif [[ -n "$VM_INIT_FROM_REPO" ]]; then
    echo ""
    echo "${_C_BOLD}${_C_CYAN}vm-init installer${_C_RESET}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Source:"  "${VM_INIT_FROM_REPO}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Prefix:"  "${VM_INIT_PREFIX}"
    echo ""

    staged="${tmp_dir}/vm-init"
    log_step "Building vm-init from ${VM_INIT_FROM_REPO}"
    build_from_repo "$VM_INIT_FROM_REPO" "$staged" || exit 1
    log_ok "Built release binary"

    log_step "Validating binary"
    expected_version="$(probe_binary_version "$staged")" || exit 1
    validate_binary "$staged" "$expected_version" || exit 1
    log_ok "Validated vm-init ${expected_version}"
  else
    if ! command -v curl >/dev/null 2>&1; then
      err "Missing required tool: curl" || exit 1
    fi
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
      err "Missing required tool: sha256sum" || exit 1
    fi

    local arch="" asset_name=""
    arch="$(detect_arch "$(uname -m)")" || exit 1
    asset_name="vm-init-linux-${arch}"

    echo ""
    echo "${_C_BOLD}${_C_CYAN}vm-init installer${_C_RESET}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Forge:"   "${VM_INIT_FORGE_URL}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Repo:"    "${VM_INIT_REPO}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Version:" "${VM_INIT_VERSION}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Arch:"    "${arch}"
    printf "  ${_C_DIM}%-10s${_C_RESET} ${_C_BOLD}%s${_C_RESET}\n" "Prefix:"  "${VM_INIT_PREFIX}"
    echo ""

    if [[ "$VM_INIT_VERSION" == "latest" ]]; then
      log_step "Resolving latest stable release"
      VM_INIT_VERSION="$(resolve_latest_tag "$VM_INIT_FORGE_URL" "$VM_INIT_REPO")" || exit 1
    fi
    [[ "$VM_INIT_VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
      { err "Expected a stable tag such as v2.0.0" || exit 1; }

    expected_version="${VM_INIT_VERSION#v}"
    staged="${tmp_dir}/${asset_name}"

    log_step "Downloading and verifying ${asset_name} (${VM_INIT_VERSION})"
    download_and_verify_asset "$VM_INIT_FORGE_URL" "$VM_INIT_REPO" "$VM_INIT_VERSION" "$asset_name" "$staged" || exit 1
    log_ok "Checksum matches"

    log_step "Validating binary"
    validate_binary "$staged" "$expected_version" || exit 1
    log_ok "Validated vm-init ${expected_version}"
  fi

  log_step "Installing to ${VM_INIT_PREFIX}"
  install_binary_atomically "$staged" "$expected_version" || exit 1
  log_ok "vm-init installed at ${VM_INIT_PREFIX}/bin/vm-init"

  if [[ "$VM_INIT_NO_SYMLINK" == "1" ]]; then
    printf 'Run: sudo %q\n' "${VM_INIT_PREFIX}/bin/vm-init"
  else
    printf 'Run: sudo vm-init\n'
  fi
  printf 'The first run opens the guided configuration TUI and applies your selection.\n'
}

if [[ "${BASH_SOURCE[0]:-$0}" == "$0" ]]; then
  main "$@"
fi
