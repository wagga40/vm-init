#!/usr/bin/env bash
# Shared helpers for vm-init modules. Sourced by vm-init.sh before any module.

if ! declare -F init_layout >/dev/null; then
  # shellcheck source=modules/_layout.sh
  source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/_layout.sh"
fi
init_layout

# ---------- Colors, symbols & terminal detection ----------
#
# Color is enabled when stdout is a TTY and the terminal reports color
# support. Honors the NO_COLOR standard (https://no-color.org) and the
# VM_INIT_NO_COLOR escape hatch. Force-enable with VM_INIT_FORCE_COLOR=1
# (useful in CI logs where --verbose output is still nicer with colors).
# Unicode status symbols are used when the locale advertises UTF-8.

_vm_init_detect_ui() {
  local use_color=0 use_unicode=0
  if [[ "${VM_INIT_FORCE_COLOR:-0}" == "1" ]]; then
    use_color=1
  elif [[ -z "${NO_COLOR:-}" && "${VM_INIT_NO_COLOR:-0}" != "1" ]] \
       && [[ -t 1 ]] && tput colors &>/dev/null; then
    use_color=1
  fi

  case "${LC_ALL:-}${LC_CTYPE:-}${LANG:-}" in
    *UTF-8*|*UTF8*|*utf-8*|*utf8*) use_unicode=1 ;;
  esac

  if (( use_color )); then
    _C_RESET=$'\033[0m'
    _C_BOLD=$'\033[1m'
    _C_DIM=$'\033[2m'
    _C_UNDER=$'\033[4m'
    _C_GREEN=$'\033[32m'
    _C_CYAN=$'\033[36m'
    _C_YELLOW=$'\033[33m'
    _C_RED=$'\033[31m'
    _C_MAGENTA=$'\033[35m'
    _C_BLUE=$'\033[34m'
    _C_BRIGHT_GREEN=$'\033[92m'
    _C_BRIGHT_CYAN=$'\033[96m'
    _C_BRIGHT_YELLOW=$'\033[93m'
    _C_BRIGHT_RED=$'\033[91m'
  else
    _C_RESET="" _C_BOLD="" _C_DIM="" _C_UNDER=""
    _C_GREEN="" _C_CYAN="" _C_YELLOW="" _C_RED=""
    _C_MAGENTA="" _C_BLUE=""
    _C_BRIGHT_GREEN="" _C_BRIGHT_CYAN=""
    _C_BRIGHT_YELLOW="" _C_BRIGHT_RED=""
  fi

  if (( use_color && use_unicode )); then
    _SYM_ARROW="▶"
    _SYM_OK="✔"
    _SYM_SKIP="○"
    _SYM_WARN="▲"
    _SYM_FAIL="✘"
    _SYM_INFO="ℹ"
    _SYM_BULLET="•"
    _SYM_RULE="─"
    _SYM_SECTION="━━━"
    _SYM_UPGRADE="↑"
    _SYM_CURRENT="○"
  else
    _SYM_ARROW="==>"
    _SYM_OK="[OK]"
    _SYM_SKIP="[--]"
    _SYM_WARN="[!!]"
    _SYM_FAIL="[XX]"
    _SYM_INFO="[ii]"
    _SYM_BULLET="-"
    _SYM_RULE="-"
    _SYM_SECTION="---"
    _SYM_UPGRADE="[^^]"
    _SYM_CURRENT="[==]"
  fi

  _VM_INIT_USE_COLOR="$use_color"
  _VM_INIT_USE_UNICODE="$use_unicode"
  export _VM_INIT_USE_COLOR _VM_INIT_USE_UNICODE
}

_vm_init_detect_ui

: "${VM_INIT_WARN_COUNT:=0}"
: "${VM_INIT_CMD_TIMEOUT:=900}"
export VM_INIT_WARN_COUNT
export VM_INIT_CMD_TIMEOUT

# Make every child apt/dpkg invocation non-interactive. needrestart (default
# on Ubuntu Server 22.04+) ignores DEBIAN_FRONTEND and will pop an ncurses
# prompt asking which services to restart after libssl/libpam/etc. updates,
# hanging unattended provisioning. SUSPEND=1 skips needrestart entirely;
# MODE=a is a belt-and-braces fallback for older versions that ignore SUSPEND.
export DEBIAN_FRONTEND="${DEBIAN_FRONTEND:-noninteractive}"
export NEEDRESTART_MODE="${NEEDRESTART_MODE:-a}"
export NEEDRESTART_SUSPEND="${NEEDRESTART_SUSPEND:-1}"

# Wait until the apt/dpkg lock files are free. On Ubuntu cloud images the
# first-boot apt-daily-upgrade.service can hold these for many minutes; without
# this we'd either fail with "Could not get lock" or hang opaquely inside apt.
# Returns 0 when free, 124 on timeout.
# shellcheck disable=SC2120 # optional paths are used by POSIX-lock regression tests
wait_apt_lock() {
  require_commands python3 || return 1
  local timeout="${VM_INIT_APT_LOCK_TIMEOUT:-1800}"
  local interval=3 elapsed=0 announced=0 held=0
  local lock locks=(
    /var/lib/dpkg/lock-frontend
    /var/lib/dpkg/lock
    /var/lib/apt/lists/lock
    /var/cache/apt/archives/lock
  )
  if (( $# > 0 )); then locks=("$@"); fi
  while :; do
    held=0
    for lock in "${locks[@]}"; do
      [[ -e "$lock" ]] || continue
      # dpkg uses POSIX record locks, not flock(2). Never create, truncate,
      # remove, or retain a package-manager lock file.
      if ! python3 - "$lock" <<'PY'
import errno
import fcntl
import sys
try:
    with open(sys.argv[1], 'r+') as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
except FileNotFoundError:
    pass
except OSError as error:
    if error.errno not in (errno.EACCES, errno.EAGAIN):
        print(error, file=sys.stderr)
    sys.exit(1)
PY
      then
        held=1
        break
      fi
    done
    (( held )) || return 0
    if (( elapsed >= timeout )); then
      log_fail "apt/dpkg lock still held after ${timeout}s — giving up"
      return 124
    fi
    if (( ! announced )); then
      if [[ -n "${VM_INIT_JOB_DIR:-}" ]]; then
        printf '%s\n' 'Waiting for the APT lock' > "$VM_INIT_JOB_DIR/phase"
      else
        log_info 'Waiting for another apt/dpkg process to finish'
      fi
      announced=1
    fi
    if [[ -n "${VM_INIT_SESSION:-}" && -e "$VM_INIT_SESSION/cancel" ]]; then return 130; fi
    if (( timeout-elapsed < interval )); then interval=$((timeout-elapsed)); fi
    sleep "$interval"
    elapsed=$((elapsed + interval))
  done
}

# Wrapper around apt-get used by every module. Two reasons to never call
# apt-get directly:
#   1. Avoid -qq. On Ubuntu Server 24.04+, `apt-get -qq` (quiet=2) disables
#      PTY allocation for dpkg, which makes apt-listchanges (default
#      frontend=pager) and some postinst scripts block silently waiting on a
#      TTY they cannot see — exactly the "stuck install" symptom.
#   2. Wait for any concurrent dpkg holder (apt-daily-upgrade.service on
#      first boot) instead of failing or hanging inside apt.
# Also pins conffile prompts to "keep old" so a future config-modifying upgrade
# doesn't surprise us with a debconf dialog.
apt_get() {
  if [[ -z "${VM_INIT_JOB_DIR:-}" ]]; then
    # shellcheck disable=SC2119 # default system lock paths
    wait_apt_lock || return $?
  fi
  local options=()
  if [[ -n "${VM_INIT_JOB_DIR:-}" ]]; then
    rm -f "$VM_INIT_JOB_DIR/phase"
    exec {apt_fd}>"$VM_INIT_JOB_DIR/apt"
    # APT's private terminal puts dpkg and maintainer scripts in a new
    # session outside our cancellation group. No terminal is needed here.
    options+=(-o "APT::Status-Fd=$apt_fd" -o Dpkg::Use-Pty=0)
  fi
  apt-get "${options[@]}" \
    -o "DPkg::Lock::Timeout=${VM_INIT_APT_LOCK_TIMEOUT:-1800}" \
    -o Dpkg::Options::=--force-confdef \
    -o Dpkg::Options::=--force-confold \
    "$@"
}

# apt-cache rebuilds the policy map on each invocation. Batch the normal
# case and reserve showpkg queries for packages without a direct candidate.
apt_candidates() {
  local -n result="$1"
  shift
  (( $# )) || return 0
  local policy package version
  policy=$(LC_ALL=C vm_probe apt-cache policy -- "$@" 2>/dev/null) || return 1
  while read -r package version; do
    # shellcheck disable=SC2034 # assigned through a nameref to the caller
    [[ -z "$package" ]] || result["$package"]="$version"
  done < <(awk '/^[^[:space:]]+:$/ {pkg=$1; sub(/:$/, "", pkg)}
               /Candidate:/ && pkg!="" {print pkg, $2}' <<< "$policy")
}

# True when <pkg> has an installable candidate in the current apt index.
#
# apt.sh installs every configured package in a single apt-get call, so one name
# that is absent from the running release would otherwise fail the whole batch
# and leave nothing installed. Package availability legitimately differs across
# Ubuntu releases (btop, duf), so callers partition first and report the drops.
#
# Reads the cached index — callers that need fresh data run `apt_get update`
# themselves beforehand.
apt_available() {
  local pkg="$1" candidate="${2:-}"
  if (( $# == 1 )); then
    candidate=$(LC_ALL=C vm_probe apt-cache policy -- "$pkg" 2>/dev/null \
      | awk -F': *' '/^ *Candidate:/ {print $2; exit}')
  fi
  [[ -n "$candidate" && "$candidate" != "(none)" ]] && return 0

  # Purely virtual packages carry no candidate of their own but install fine
  # when a real package provides them.
  LC_ALL=C vm_probe apt-cache showpkg -- "$pkg" 2>/dev/null \
    | awk '
        /^Reverse Provides:/ { found = 1; next }
        found && NF         { provider = 1; exit }
        END                 { exit provider ? 0 : 1 }
      '
}

# ---------- Logging ----------

# Only style tokens may contain escapes. Paths, diagnostics and copyable
# commands must pass through printf literally.
vm_message() {
  printf '%b%s%b%s%b\n' "$1" "$2" "$_C_RESET" "$3" "$_C_RESET"
}
log_step() { vm_message "${_C_CYAN}${_C_BOLD}" "$_SYM_ARROW" " $1"; }
log_ok()   { vm_message "  ${_C_GREEN}" "$_SYM_OK" " $1"; }
log_skip() { vm_message "  ${_C_DIM}" "$_SYM_SKIP" " $1"; }
log_warn() {
  VM_INIT_WARN_COUNT=$((VM_INIT_WARN_COUNT + 1))
  vm_init_note "$1" warning
  vm_message "  ${_C_YELLOW}" "$_SYM_WARN" " $1"
}
log_fail() { vm_message "  ${_C_RED}" "$_SYM_FAIL" " $1" >&2; }
log_info() { vm_message "  ${_C_BLUE}" "$_SYM_INFO" " $1"; }
log_done() { vm_message "${_C_BRIGHT_GREEN}${_C_BOLD}" "$_SYM_OK" " $1"; }

# Tool-level outcome logging used by upgrade-aware modules. Each emits a
# distinct symbol/color and increments a tally (read by the orchestrator's
# summary block). Version arguments are optional so callers can stay terse
# when the source has no meaningful version (e.g., a refresh of fisher
# plugins).

_tally() {
  [[ -n "${VM_INIT_TALLY_FILE:-}" ]] || return 0
  printf '%s\n' "$1" >> "${VM_INIT_TALLY_FILE}" 2>/dev/null || true
}

# Record a message with its module and intent. Informational notes and session
# reminders do not imply a warning or unfinished setup. Only explicit actions
# affect readiness; their short summary is used in the module row.
# Usage: vm_init_note "message" [info|session|action|warning] [short summary]
# Modules run in subshells, so messages travel through an env-passed file.
vm_init_note() {
  [[ -n "${VM_INIT_NOTES_FILE:-}" ]] || return 0
  local message="$1" kind="${2:-info}" summary="${3:--}"
  # Keep each record on one line, even when command output contains whitespace.
  message="${message//$'\t'/ }"; message="${message//$'\n'/ }"
  summary="${summary//$'\t'/ }"; summary="${summary//$'\n'/ }"
  printf '%s\t%s\t%s\t%s\n' "$kind" "${VM_INIT_CURRENT_MODULE:-general}" "$summary" "$message" \
    >> "${VM_INIT_NOTES_FILE}" 2>/dev/null || true
}

# Deduplicate within each module/category, retaining the first occurrence.
# Firewall confirmation can finish while later modules are running; do not
# keep showing its action after confirmation or rollback has cleared it.
vm_init_notes() {
  [[ -s "${VM_INIT_NOTES_FILE:-}" ]] || return 0
  local firewall_pending=0
  [[ ! -f "${VM_INIT_STATE_DIR:-}/firewall-pending" ]] || firewall_pending=1
  awk -F '\t' -v pending="$firewall_pending" '
    $1 == "action" && $2 == "ufw" && !pending { next }
    !seen[$0]++
  ' "$VM_INIT_NOTES_FILE"
}

log_installed() {
  local tool="$1" ver="${2:-}"
  if [[ -n "$ver" ]]; then
    echo "  ${_C_BRIGHT_GREEN}${_SYM_OK}${_C_RESET} ${tool} installed ${_C_BOLD}${ver}${_C_RESET}"
  else
    echo "  ${_C_BRIGHT_GREEN}${_SYM_OK}${_C_RESET} ${tool} installed"
  fi
  _tally installed
}

log_upgraded() {
  local tool="$1" old="${2:-}" new="${3:-}"
  if [[ -n "$old" && -n "$new" ]]; then
    echo "  ${_C_BRIGHT_CYAN}${_SYM_UPGRADE}${_C_RESET} ${tool} upgraded ${_C_DIM}${old}${_C_RESET} → ${_C_BOLD}${new}${_C_RESET}"
  else
    echo "  ${_C_BRIGHT_CYAN}${_SYM_UPGRADE}${_C_RESET} ${tool} upgraded"
  fi
  _tally upgraded
}

log_current() {
  local tool="$1" ver="${2:-}"
  if [[ -n "$ver" ]]; then
    echo "  ${_C_GREEN}${_SYM_CURRENT}${_C_RESET} ${tool} ${_C_DIM}up to date (${ver})${_C_RESET}"
  else
    echo "  ${_C_GREEN}${_SYM_CURRENT}${_C_RESET} ${tool} ${_C_DIM}up to date${_C_RESET}"
  fi
  _tally current
}

# Module section header with an optional progress fragment rendered dim.
#   log_section "apt"            → ━━━ apt ━━━
#   log_section "apt" "1/9"      → ━━━ apt  1/9 ━━━
log_section() {
  local title="$1" progress="${2:-}"
  echo ""
  if [[ -n "$progress" ]]; then
    echo "${_C_MAGENTA}${_C_BOLD}${_SYM_SECTION} ${title}${_C_RESET}  ${_C_DIM}${progress}${_C_RESET}  ${_C_MAGENTA}${_C_BOLD}${_SYM_SECTION}${_C_RESET}"
  else
    echo "${_C_MAGENTA}${_C_BOLD}${_SYM_SECTION} ${title} ${_SYM_SECTION}${_C_RESET}"
  fi
}

# ---------- UI formatting helpers ----------

# Print a horizontal rule of WIDTH characters using the configured rule glyph.
#   print_rule           → 60 chars
#   print_rule 40        → 40 chars
print_rule() {
  local width="${1:-60}" i out=""
  for ((i = 0; i < width; i++)); do out+="${_SYM_RULE}"; done
  echo "${_C_DIM}${out}${_C_RESET}"
}

# Print a left-aligned label followed by a value. Label is dim, value plain.
#   print_kv "Config" "/opt/vm-init/config/vm-init.yml"
# Optional third arg overrides label column width (default: 14).
print_kv() {
  local label="$1" value="${2:-}" width="${3:-14}"
  printf "  ${_C_DIM}%-${width}s${_C_RESET} %s\n" "${label}" "${value}"
}

# Print a small, consistent help-text section header. Used by all CLI
# entry points (vm-init.sh, scripts/install.sh, recover-dns.sh) so their help
# output shares a common visual language.
#   print_help_section "Options"
print_help_section() {
  echo ""
  echo "${_C_BOLD}${_C_MAGENTA}$1${_C_RESET}"
}

# Print a short status legend mapping symbol → status → meaning. Used in
# --help output and anywhere a reader might wonder what [OK] etc. mean.
# Pads the symbol to 4 columns so ASCII "==>" and "[OK]" align in both modes.
print_status_legend() {
  printf "  ${_C_BRIGHT_GREEN}%-4s${_C_RESET} %-9s %s\n" "${_SYM_OK}"      "installed" "tool freshly installed"
  printf "  ${_C_BRIGHT_CYAN}%-4s${_C_RESET} %-9s %s\n"  "${_SYM_UPGRADE}" "upgraded"  "tool upgraded to latest"
  printf "  ${_C_GREEN}%-4s${_C_RESET} %-9s %s\n"        "${_SYM_CURRENT}" "current"   "tool already at latest"
  printf "  ${_C_GREEN}%-4s${_C_RESET} %-9s %s\n"        "${_SYM_OK}"      "ok"        "step completed"
  printf "  ${_C_DIM}%-4s %-9s %s${_C_RESET}\n"          "${_SYM_SKIP}"    "skip"      "skipped (filter, disabled, or --no-upgrade)"
  printf "  ${_C_YELLOW}%-4s${_C_RESET} %-9s %s\n"       "${_SYM_WARN}"    "warn"      "completed with warnings"
  printf "  ${_C_RED}%-4s${_C_RESET} %-9s %s\n"          "${_SYM_FAIL}"    "fail"      "module failed"
  printf "  ${_C_BLUE}%-4s${_C_RESET} %-9s %s\n"         "${_SYM_INFO}"    "info"      "informational message"
  printf "  ${_C_CYAN}%-4s${_C_RESET} %-9s %s\n"         "${_SYM_ARROW}"   "step"      "starting a step"
}

# Format a duration given in whole seconds as "Xm Ys" or "Xh Ym Zs".
#   format_duration 75     → "1m 15s"
format_duration() {
  local total="${1:-0}"
  local h=$((total / 3600))
  local m=$(( (total % 3600) / 60 ))
  local s=$((total % 60))
  if (( h > 0 )); then
    printf "%dh %dm %ds" "$h" "$m" "$s"
  elif (( m > 0 )); then
    printf "%dm %ds" "$m" "$s"
  else
    printf "%ds" "$s"
  fi
}

if ! declare -F vm_render >/dev/null; then
  # shellcheck source=modules/_display.sh
  source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/_display.sh"
fi
if ! declare -F run_quiet >/dev/null; then
  # shellcheck source=modules/_runtime.sh
  source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/_runtime.sh"
fi

# Run a module entry point with errexit active inside the wrapped function while
# still letting the orchestrator capture its exit code and print a summary.
#
# Callers that need to inspect the return code should disable errexit before
# invoking this helper; do not put the helper itself in an if/||/&& condition,
# because Bash disables errexit inside commands reached through those contexts.
run_with_errexit() {
  local _errexit_was_set=0 _rc=0 _warn_file _warn_count
  case "$-" in
    *e*) _errexit_was_set=1 ;;
  esac

  _warn_file=$(mktemp) || return 1

  set +e
  (
    set -e
    trap 'printf "%s\n" "${VM_INIT_WARN_COUNT:-0}" > "$_warn_file"' EXIT
    "$@"
  )
  _rc=$?

  if [[ -s "$_warn_file" ]]; then
    _warn_count=$(<"$_warn_file")
    if [[ "$_warn_count" =~ ^[0-9]+$ ]]; then
      VM_INIT_WARN_COUNT="$_warn_count"
      export VM_INIT_WARN_COUNT
    fi
  fi
  rm -f "$_warn_file"

  if (( _errexit_was_set )); then
    set -e
  else
    set +e
  fi
  return "$_rc"
}

is_installed() {
  command -v "$1" >/dev/null 2>&1
}

# Run a command with Debian/Ubuntu service auto-start suppressed via the
# standard policy-rc.d mechanism. Used to keep `apt-get install` from blocking
# on a Type=notify postinst service (e.g. fail2ban) before we've written its
# config and are ready to start it ourselves.
#
# Usage: apt_no_service_start apt_get install -y -q fail2ban
apt_no_service_start() (
  local policy=/usr/sbin/policy-rc.d
  if [[ ! -e "$policy" && ! -L "$policy" ]]; then
    (set -C; printf '#!/bin/sh\n# vm-init temporary policy\nexit 101\n' > "$policy") || return 1
    trap 'if grep -qx "# vm-init temporary policy" "$policy"; then rm -f "$policy"; fi' EXIT
    chmod +x "$policy" || return 1
  fi
  "$@"
)

require_commands() {
  local missing=()
  local cmd
  for cmd in "$@"; do
    command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
  done

  if (( ${#missing[@]} > 0 )); then
    log_fail "Missing required command(s): ${missing[*]}"
    log_info "Install them first, or run the apt module before this module."
    return 1
  fi
}

should_force() {
  [[ "${VM_INIT_FORCE:-0}" == "1" ]]
}

# Upgrade-aware mode is on by default; users opt out with --no-upgrade
# (env: VM_INIT_NO_UPGRADE=1) for fast no-op reruns that don't hit the
# network or apt index. --force always wins over --no-upgrade.
should_upgrade() {
  [[ "${VM_INIT_NO_UPGRADE:-0}" != "1" ]]
}

# Used before any API lookup, including bespoke release installers.
release_skip_installed() {
  local binary="$1" version
  if ! should_force && ! should_upgrade && is_installed "$binary"; then
    version=$(state_get "github_release.${binary}" 2>/dev/null || true)
    log_skip "${binary} installed${version:+ (${version})}; upgrade check disabled"
    return 0
  fi
  return 1
}

# Account selection is resolved once by the orchestrator and shared by shell,
# Docker, previews, verification, and saved retries.
target_users() {
  local user
  for user in ${VM_INIT_TARGET_USERS:-}; do
    vm_probe getent passwd "$user" | awk -F: '{ print $1 ":" $6 }'
  done
}

shell_command() {
  local arg sep=''
  for arg in "$@"; do printf '%s%q' "$sep" "$arg"; sep=' '; done
}

ensure_apt_packages() {
  local package needed=()
  for package in "$@"; do
    if should_force || should_upgrade || [[ "$(dpkg-query -W -f='${Status}' "$package" 2>/dev/null)" != 'install ok installed' ]]; then
      needed+=("$package")
    fi
  done
  if (( ${#needed[@]} == 0 )); then return 0; fi
  if should_force; then run_quiet apt_get install -y -q --reinstall "${needed[@]}"
  else run_quiet apt_get install -y -q "${needed[@]}"; fi
}

apt_installed_version() {
  dpkg-query -W -f='${Status}\t${Version}\n' "$1" 2>/dev/null | awk -F '\t' '$1 == "install ok installed" { print $2 }' || true
}

# Read a YAML value, substituting a default only when the key is absent (null).
# Unlike `yq -r '.x // default'` which also treats `false` as missing, this helper
# only falls back when yq returns the literal string "null".
#
# Usage: val=$(yq_get '.path.to.key' 'default' "$CONFIG")
yq_get() {
  local path="$1" default="$2" config="$3"
  local val
  val=$(yq -r "$path" "$config") || return 1
  if [[ "$val" == "null" ]]; then
    echo "$default"
  else
    echo "$val"
  fi
}

# Print "username:home_dir" lines for human users on the system (UID 1000-60000,
# shell is not nologin/false). More robust than iterating over /home/*.
# Callers can parse with: `while IFS=: read -r user home; do ...; done < <(human_users)`
human_users() {
  vm_probe getent passwd \
    | awk -F: -v min="${VM_INIT_UID_MIN:-1000}" -v max="${VM_INIT_UID_MAX:-60000}" '
        $3 >= min && $3 <= max && $7 !~ /(nologin|false)$/ { print $1 ":" $6 }
      '
}

# ---------- Retry + network helpers ----------

# Run a command with retries + exponential backoff.
# Env: VM_INIT_RETRIES (default 3), VM_INIT_RETRY_DELAY (default 2s)
with_retries() {
  local max="${VM_INIT_RETRIES:-3}"
  local delay="${VM_INIT_RETRY_DELAY:-2}"
  local attempt rc=0
  for (( attempt = 1; attempt <= max; attempt++ )); do
    rc=0
    "$@" && return 0 || rc=$?
    if (( rc == 130 || rc == 143 || rc == 124 )); then return "$rc"; fi
    # A refused request can mean a missing release or exhausted API quota.
    if [[ "$1" == curl && "$rc" == 22 ]]; then return "$rc"; fi
    if (( attempt < max )); then
      if [[ -n "${VM_INIT_JOB_DIR:-}" ]]; then
        printf 'Retry %s/%s in %ss\n' "$((attempt+1))" "$max" "$delay" > "$VM_INIT_JOB_DIR/phase"
      else
        log_info "Retry $((attempt+1))/$max in ${delay}s" >&2
      fi
      sleep "$delay"
      if [[ -n "${VM_INIT_JOB_DIR:-}" ]]; then rm -f "$VM_INIT_JOB_DIR/phase"; fi
      delay=$((delay * 2))
    fi
  done
  return "$rc"
}

# Bound the whole retry sequence and publish only a complete response.
curl_retry() (
  if [[ -z "${VM_INIT_JOB_DIR:-}" ]]; then
    local response url="${!#}" rc=0
    response=$(mktemp -d) || return 1
    trap 'rm -rf "$response"' EXIT
    if [[ "$url" == https://api.github.com/* && -n "${VM_INIT_SESSION:-}" ]]; then
      if [[ -e "$VM_INIT_SESSION/github-limited" ]]; then
        log_fail 'GitHub API rate limit reached. Retry after the limit resets.'
        return 22
      fi
      set -- -D "$response/headers" "$@"
    fi
    run_quiet curl_retry "$@" -o "$response/data" >&2 || rc=$?
    if (( rc )); then
      if [[ "$rc" == 22 && -f "$response/headers" ]] &&
          grep -Eqi '^(HTTP/[^ ]+ 429|x-ratelimit-remaining: *0|retry-after:)' "$response/headers"; then
        touch "$VM_INIT_SESSION/github-limited"
        log_fail 'GitHub API rate limit reached. Further API requests are paused for this run.'
      fi
      return "$rc"
    fi
    cat "$response/data"
    return
  fi
  with_retries curl -fsSL --connect-timeout "${VM_INIT_CURL_CONNECT_TIMEOUT:-15}" \
    --max-time "${VM_INIT_CURL_MAX_TIME:-300}" "$@"
)

download_file() {
  local url="$1" dest="$2"
  shift 2
  if [[ -z "${VM_INIT_JOB_DIR:-}" ]]; then
    run_quiet download_file "$url" "$dest" "$@" >&2
    return $?
  fi
  printf '%s\n' "$dest" > "$VM_INIT_JOB_DIR/file"
  curl_retry "$@" -D "$VM_INIT_JOB_DIR/headers" -o "$dest" "$url"
}

# Build the curl auth arguments for GitHub API if GH_TOKEN/GITHUB_TOKEN are set.
_github_auth_args() {
  if [[ -n "${GH_TOKEN:-}" ]]; then
    printf '%s\n' "-H" "Authorization: Bearer ${GH_TOKEN}"
  elif [[ -n "${GITHUB_TOKEN:-}" ]]; then
    printf '%s\n' "-H" "Authorization: Bearer ${GITHUB_TOKEN}"
  fi
}

# ---------- Checksum verification ----------

# Compute sha256 of a file. Prints hash to stdout.
# Works with GNU sha256sum or BSD shasum.
_sha256_of() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    return 127
  fi
}

# Verify a file's sha256.
#
# Usage:
#   verify_sha256 <file> <expected-hash>
#   verify_sha256 <file> --from <sha256_url>
#
# Exit codes:
#   0 = verified
#   1 = mismatch
#   2 = sha256 sidecar not available (url returned non-200)
#   3 = no sha256 tool installed
verify_sha256() {
  local file="$1"
  local expected="$2"
  local sha_url=""

  if [[ "$expected" == "--from" ]]; then
    sha_url="$3"
    local sha_tmp
    sha_tmp=$(mktemp)
    if ! download_file "$sha_url" "$sha_tmp" 2>/dev/null; then
      rm -f "$sha_tmp"
      return 2
    fi
    # Extract hash from "HASH  filename" format, or plain hash line, or
    # "HASH *filename" (BSD format).
    expected=$(awk 'NF>=1 {print $1; exit}' "$sha_tmp")
    rm -f "$sha_tmp"
    if [[ -z "$expected" ]]; then
      return 2
    fi
  fi

  local actual
  if ! actual=$(_sha256_of "$file"); then
    return 3
  fi

  if [[ "$actual" != "$expected" ]]; then
    log_fail "Checksum mismatch for $(basename "$file")"
    log_fail "  expected: $expected"
    log_fail "  actual:   $actual"
    return 1
  fi
  return 0
}

# Best-effort verification against a GitHub release's .sha256 sidecar. Logs OK
# on success, warns and returns 0 if no sidecar exists (so callers don't abort
# on projects that don't publish .sha256 files).
try_verify_github_asset() {
  local file="$1" sha_url="$2" rc
  if verify_sha256 "$file" --from "$sha_url"; then
    log_info "sha256 verified ($(basename "$file"))"
    return 0
  else
    rc=$?
  fi
  case "$rc" in
    2) log_warn "No .sha256 sidecar at ${sha_url} — checksum skipped" ;;
    3) log_warn "No sha256 tool available — checksum skipped" ;;
    *) return "$rc" ;;
  esac
  return 0
}

# ---------- GitHub helpers ----------

# Module entry points and command substitutions run in subshells. A file in
# the private run directory shares each successful lookup across those shells.
github_latest_version() {
  local repo="$1" cache=''
  require_commands jq || return 1
  if [[ -n "${VM_INIT_SESSION:-}" && "$repo" =~ ^[a-zA-Z0-9._-]+/[a-zA-Z0-9._-]+$ ]]; then
    cache="$VM_INIT_SESSION/tag-${repo/\//!}"
    if [[ -s "$cache" ]]; then cat "$cache"; return 0; fi
  fi
  local auth_args=() tag
  mapfile -t auth_args < <(_github_auth_args)
  if ! tag=$(curl_retry \
        "${auth_args[@]}" \
        -H "Accept: application/vnd.github+json" \
        "https://api.github.com/repos/${repo}/releases/latest" \
      | jq -r .tag_name); then
    log_fail "GitHub API request failed for ${repo}"
    return 1
  fi
  if [[ -z "$tag" || "$tag" == "null" ]]; then
    log_fail "No latest release found for ${repo}"
    return 1
  fi
  if [[ -n "$cache" ]]; then printf '%s\n' "$tag" > "$cache"; fi
  echo "$tag"
}

# ---------- State file (installed-version cache) ----------
#
# Used by GitHub-release modules to remember the tag last installed for each
# binary, so re-runs can decide install / upgrade / current without invoking
# every binary's --version. One key=value pair per line; keys are namespaced
# (e.g. "github_release.bandwhich") to avoid collisions.


state_get() {
  local key="$1" value
  [[ -f "${VM_INIT_STATE_FILE}" ]] || return 1
  value=$(awk -v key="$key" 'index($0, key "=") == 1 { value=substr($0, length(key)+2) } END { print value }' "${VM_INIT_STATE_FILE}")
  [[ -n "$value" ]] || return 1
  echo "$value"
}

state_set() { state_set_many "$1" "$2"; }

# Publish the complete retry context with a single rename on the same
# filesystem. Never expose a new config with another run's pending modules.
state_set_many() (
  local tmp key value keys=' '
  local values=("$@")
  mkdir -p "$VM_INIT_STATE_DIR" || return 1
  tmp=$(mktemp "${VM_INIT_STATE_FILE}.XXXXXX") || return 1
  trap 'rm -f "$tmp"' EXIT
  while (( $# )); do
    key=$1 value=$2
    [[ "$key" != *' '* && "$value" != *$'\n'* ]] || return 1
    keys+="$key "
    shift 2
  done
  if [[ -f "$VM_INIT_STATE_FILE" ]]; then
    awk -F= -v keys="$keys" '!index(keys," " $1 " ")' "$VM_INIT_STATE_FILE" > "$tmp" || return 1
  fi
  printf '%s=%s\n' "${values[@]}" >> "$tmp" || return 1
  mv -f "$tmp" "$VM_INIT_STATE_FILE"
)

# ---------- Version helpers ----------

# Returns 0 if $1 < $2 by Debian's version comparison rules.
version_lt() {
  dpkg --compare-versions "$1" lt "$2"
}

# NOTE: a generic `<bin> --version` probe is unsafe for vm-init's tool set:
# TUI binaries (systemd-manager-tui) ignore --version and launch the UI,
# which can swallow SIGTERM, write to /dev/tty bypassing redirected pipes,
# and leave the orchestrator hung. Rather than add per-binary heuristics,
# github_release_decide reinstalls an unmanaged binary at a known version
# when upgrades are enabled; --no-upgrade preserves it without probing.

# ---------- apt install/upgrade with reporting ----------
#
# Most apt-managed tools follow the same pattern: install if missing,
# upgrade if newer is in the cache (default), or just report current
# (when --no-upgrade). These two helpers centralize that logic and emit
# log_installed / log_upgraded / log_current consistently.

# Install or upgrade a single apt package and report.
# Args: <pkg> [<display name>]
apt_install_with_report() {
  local pkg="$1"
  local name="${2:-$pkg}"
  local pre post
  pre=$(apt_installed_version "$pkg")

  if [[ -z "$pre" ]]; then
    if ! run_quiet apt_get install -y -q "$pkg"; then
      log_fail "Failed to install ${pkg}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$pkg" 2>/dev/null || true)
    log_installed "$name" "${post:-?}"
    return 0
  fi

  if should_force; then
    if ! run_quiet apt_get install -y -q --reinstall "$pkg"; then
      log_fail "Failed to reinstall ${pkg}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$pkg" 2>/dev/null || true)
    log_installed "$name" "${post:-?}"
    return 0
  fi

  if should_upgrade; then
    if ! run_quiet apt_get install -y -q "$pkg"; then
      log_fail "Failed to upgrade ${pkg}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$pkg" 2>/dev/null || true)
    if [[ -n "$post" && "$pre" != "$post" ]]; then
      log_upgraded "$name" "$pre" "$post"
    else
      log_current "$name" "$pre"
    fi
    return 0
  fi

  log_current "$name" "$pre"
}

# Install or upgrade a group of apt packages, reporting against a primary
# package's version. Used for meta-installs like docker-ce + plugins.
# Args: <display_name> <primary_pkg> <pkg1> [<pkg2> ...]
apt_install_group_with_report() {
  local name="$1" primary="$2"
  shift 2
  local pkgs=("$@") pre post
  pre=$(apt_installed_version "$primary")

  if [[ -z "$pre" ]]; then
    if ! run_quiet apt_get install -y -q "${pkgs[@]}"; then
      log_fail "Failed to install ${name}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$primary" 2>/dev/null || true)
    log_installed "$name" "${post:-?}"
    return 0
  fi

  if should_force; then
    if ! run_quiet apt_get install -y -q --reinstall "${pkgs[@]}"; then
      log_fail "Failed to reinstall ${name}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$primary" 2>/dev/null || true)
    log_installed "$name" "${post:-?}"
    return 0
  fi

  if should_upgrade; then
    if ! run_quiet apt_get install -y -q "${pkgs[@]}"; then
      log_fail "Failed to upgrade ${name}"
      return 1
    fi
    post=$(dpkg-query -W -f='${Version}' "$primary" 2>/dev/null || true)
    if [[ -n "$post" && "$pre" != "$post" ]]; then
      log_upgraded "$name" "$pre" "$post"
    else
      log_current "$name" "$pre"
    fi
    return 0
  fi

  ensure_apt_packages "${pkgs[@]}" || return 1
  log_current "$name" "$pre"
}

# ---------- GitHub release binary installer ----------

# Decide whether a GitHub-release binary should be installed, upgraded,
# left alone, or treated as up-to-date (when --no-upgrade is set). The
# caller passes the latest tag (already fetched from the API) so this
# helper doesn't re-hit the network.
#
# Args: <key> <binary> <latest_tag>
#   <key>    — namespaced state key (typically the binary name itself)
#   <binary> — name on PATH; used for is_installed + binary_version fallback
#   <latest> — latest release tag (e.g., "v0.23.1")
#
# Echoes a single token followed by an optional version, separated by space:
#   install              → fresh install (binary missing)
#   upgrade <old_tag>    → installed version older than latest
#   current <tag>        → installed version equals latest, or --no-upgrade
github_release_decide() {
  local key="$1" binary="$2" latest="$3" installed

  if should_force; then
    echo "install"
    return 0
  fi

  if ! is_installed "$binary"; then
    echo "install"
    return 0
  fi

  installed=$(state_get "github_release.${key}" 2>/dev/null || true)

  # Do not invent an installed version for an unmanaged binary. In normal
  # upgrade mode install the requested release once to establish its origin.
  if [[ -z "$installed" ]]; then
    if should_upgrade; then echo install; else echo 'current unknown'; fi
    return 0
  fi

  if ! should_upgrade; then
    echo "current ${installed}"
    return 0
  fi

  if [[ "$installed" == "$latest" ]]; then
    echo "current ${installed}"
    return 0
  fi

  if version_lt "${installed#v}" "${latest#v}"; then
    echo "upgrade ${installed}"
    return 0
  fi

  echo "current ${installed}"
}

# Download a binary from a GitHub release tarball, verify its sha256 sidecar
# when available, install to /usr/local/bin, and report installed/upgraded/
# current state.
#
# Usage: download_github_release <repo> <asset_pattern> <binary> <arch_value>
#
# <asset_pattern> may contain:
#   {version}     — release tag with leading "v" stripped
#   {arch}        — replaced with <arch_value>
#   {arch_suffix} — replaced with <arch_value> (alias, same substitution)
download_github_release() {
  local repo="$1" pattern="$2" binary="$3" arch_value="$4"

  log_step "${binary} from ${repo}"

  if release_skip_installed "$binary"; then return 0; fi

  local tag
  if ! tag=$(github_latest_version "$repo"); then
    return 1
  fi

  local decision action old
  decision=$(github_release_decide "$binary" "$binary" "$tag")
  action="${decision%% *}"
  old="${decision#"${action}"}"
  old="${old# }"

  if [[ "$action" == "current" ]]; then
    log_current "$binary" "$old"
    return 0
  fi

  local version asset url sha_url
  version="${tag#v}"

  asset="$pattern"
  asset="${asset//\{version\}/$version}"
  asset="${asset//\{arch\}/$arch_value}"
  asset="${asset//\{arch_suffix\}/$arch_value}"
  url="https://github.com/${repo}/releases/download/${tag}/${asset}"
  sha_url="${url}.sha256"

  local tmp
  tmp=$(mktemp -d)
  # shellcheck disable=SC2064  # $tmp must expand now so cleanup knows the path
  trap "rm -rf -- '${tmp}'" RETURN

  if ! download_file "$url" "$tmp/$asset"; then
    log_fail "Failed to download ${url}"
    return 1
  fi

  if ! try_verify_github_asset "$tmp/$asset" "$sha_url"; then
    log_fail "Checksum failed for ${asset}"
    return 1
  fi

  if ! run_quiet tar xzf "$tmp/$asset" -C /usr/local/bin "$binary"; then
    log_fail "Failed to extract ${binary} from ${asset}"
    return 1
  fi
  chmod +x "/usr/local/bin/${binary}"

  state_set "github_release.${binary}" "$tag"

  if [[ "$action" == "upgrade" ]]; then
    log_upgraded "$binary" "$old" "$tag"
  else
    log_installed "$binary" "$tag"
  fi
}

# Standalone module consumers and unit harnesses use the same reconciliation
# helpers as the orchestrator. Bundles inline these immediately after common.
if [[ "${VM_INIT_BUNDLED:-0}" != 1 ]] && ! declare -F reconcile_decide >/dev/null; then
  # shellcheck source=modules/_reconcile.sh
  source "${BASH_SOURCE[0]%/*}/_reconcile.sh"
fi
