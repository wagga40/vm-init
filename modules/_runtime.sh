#!/usr/bin/env bash
# Execution and cancellation. The interactive shell keeps its terminal. Only
# unattended jobs with redirected streams get their own process group.

validate_runtime() {
  local name value
  : "${VM_INIT_STOP_GRACE:=15}" "${VM_INIT_PROMPT_TIMEOUT:=600}" "${VM_INIT_PROGRESS_INTERVAL:=15}"
  : "${VM_INIT_CURL_CONNECT_TIMEOUT:=15}" "${VM_INIT_CURL_MAX_TIME:=300}" "${VM_INIT_RETRIES:=3}"
  : "${VM_INIT_APT_LOCK_TIMEOUT:=1800}" "${VM_INIT_FIREWALL_CONFIRM_SECONDS:=120}"
  for name in VM_INIT_CMD_TIMEOUT VM_INIT_STOP_GRACE VM_INIT_PROMPT_TIMEOUT VM_INIT_PROGRESS_INTERVAL \
      VM_INIT_CURL_CONNECT_TIMEOUT VM_INIT_CURL_MAX_TIME; do
    value=${!name}
    if [[ ! "$value" =~ ^([0-9]{1,6}([.][0-9]{1,3})?|[.][0-9]{1,3})$ ]] ||
       [[ "$value" != *[1-9]* && ! ( "$name" == VM_INIT_CMD_TIMEOUT && "$value" == 0 ) ]]; then
      log_fail "$name must be a positive number of seconds (got '$value')"; return 1
    fi
  done
  if [[ ! ${VM_INIT_MIN_DISK_MB:-2048} =~ ^(0|[1-9][0-9]{0,8})$ ]]; then
    log_fail 'VM_INIT_MIN_DISK_MB must be a nonnegative integer'; return 1
  fi
  for name in VM_INIT_APT_LOCK_TIMEOUT VM_INIT_FIREWALL_CONFIRM_SECONDS VM_INIT_RETRIES; do
    [[ ${!name} =~ ^[1-9][0-9]{0,5}$ ]] || { log_fail "$name must be a positive integer"; return 1; }
  done
  [[ "$VM_INIT_RETRIES" -le 10 && ${VM_INIT_RETRY_DELAY:-2} =~ ^(0|[1-9][0-9]?)$ ]] ||
    { log_fail 'Use 1–10 network attempts and a retry delay of 0–99 seconds'; return 1; }
  case ${VM_INIT_PROGRESS:-auto} in
    auto|plain|off) ;;
    *) log_fail 'Choose --progress auto, plain or off'; return 1 ;;
  esac
}

# Waiting on an asynchronous shell lets the top-level process act on a
# signal even while a nested module is waiting on a command. Descendants
# see the cancellation marker; the module's EXIT transaction still runs.
vm_session() {
  local worker rc=0 interrupted=0 input_fd
  VM_INIT_SESSION=$(mktemp -d) || return 1
  export VM_INIT_SESSION
  exec {input_fd}<&0
  # shellcheck disable=SC2317,SC2329
  request_stop() {
    interrupted="$1"
    trap '' INT TERM HUP
    printf '%s\n' "$interrupted" > "$VM_INIT_SESSION/cancel"
    printf '\nStopping vm-init. Cleaning up active work…\n' >&2 || true
    if [[ -n "${worker:-}" ]]; then kill -TERM "$worker" 2>/dev/null || true; fi
  }
  trap 'request_stop 130' INT
  trap 'request_stop 143' TERM
  trap 'request_stop 129' HUP
  (
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    "$@"
  ) <&"$input_fd" &
  worker=$!
  exec {input_fd}<&-
  wait "$worker" || rc=$?
  if (( interrupted )); then
    wait "$worker" 2>/dev/null || true
    rc="$interrupted"
    if [[ -f "$VM_INIT_SESSION/checkpoint" ]]; then
      printf 'Interrupted. Resume unfinished work with\n  %s\n' "$(shell_command sudo "$VM_INIT_EXECUTABLE" repair failed)" >&2
    else
      printf 'Interrupted. Run the command again when ready.\n' >&2
    fi
    if [[ -f "$VM_INIT_SESSION/package" ]]; then package_recovery >&2; fi
  fi
  trap - INT TERM HUP
  rm -rf "$VM_INIT_SESSION"
  return "$rc"
}

package_recovery() {
  printf '%s\n' 'A package operation was interrupted. Wait for APT to release its locks.' \
    'Inspect with sudo dpkg --audit. If configuration is pending, run sudo dpkg --configure -a before retrying.'
}

_timeout_bin() {
  command -v timeout 2>/dev/null || command -v gtimeout 2>/dev/null
}

# For probes and interactive tools, preserve typed input, stdout and status.
run_maybe_timeout() {
  local limit="${VM_INIT_CMD_TIMEOUT:-900}" timer
  local rc=0 interactive=0
  local options=("--kill-after=${VM_INIT_STOP_GRACE:-15}")
  if declare -F "$1" >/dev/null; then
    "$@"
  elif [[ "$limit" == 0 ]]; then
    "$@"
  elif timer=$(_timeout_bin); then
    if [[ -t 0 || -t 1 || -t 2 ]]; then options+=(--foreground); interactive=1; fi
    "$timer" "${options[@]}" "$limit" "$@" || rc=$?
    if (( interactive && rc == 124 )); then return 143; fi
    return "$rc"
  else
    log_fail 'Install coreutils to enable command deadlines'; return 1
  fi
}

# Bound service, resolver and other noninteractive queries, including during
# recovery. Preserve stdout for callers that parse it.
vm_probe() {
  local limit=30
  if [[ ${VM_INIT_CMD_TIMEOUT:-900} != 0 && ${VM_INIT_CMD_TIMEOUT:-900} =~ ^([0-9]|[12][0-9])?([.][0-9]+)?$ ]]; then
    limit="$VM_INIT_CMD_TIMEOUT"
  fi
  VM_INIT_CMD_TIMEOUT="$limit" run_maybe_timeout "$@" </dev/null
}

# Decimal seconds -> integer milliseconds. EPOCHREALTIME is available on
# all supported Ubuntu images; SECONDS is the Bash 4 fallback.
_vm_milliseconds() {
  local s="$1" fraction=0
  if [[ "$s" == *.* ]]; then fraction="${s#*.}000"; s="${s%%.*}"; fi
  VM_MS=$((10#${s:-0} * 1000 + 10#${fraction:0:3}))
}

_vm_now() {
  _vm_milliseconds "${EPOCHREALTIME:-$SECONDS}"
}

# Only signal the private process group created by run_quiet, never the
# terminal's process group or unrelated package-manager processes.
_stop_job() {
  local group="$1" stop_at
  kill -TERM -- "-$group" 2>/dev/null || return 0
  _vm_milliseconds "${VM_INIT_STOP_GRACE:-15}"
  stop_at=$VM_MS
  _vm_now
  stop_at=$((stop_at+VM_MS))
  while kill -0 -- "-$group" 2>/dev/null; do
    _vm_now
    if (( VM_MS >= stop_at )); then
      kill -KILL -- "-$group" 2>/dev/null || true
      break
    fi
    sleep .05
  done
}

redact_output() {
  local line sed_options=(-E)
  if [[ "$OSTYPE" == linux* ]]; then sed_options+=(-u); fi
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ -n "${GH_TOKEN:-}" ]]; then line="${line//"$GH_TOKEN"/[redacted]}"; fi
    if [[ -n "${GITHUB_TOKEN:-}" ]]; then line="${line//"$GITHUB_TOKEN"/[redacted]}"; fi
    printf '%s\n' "$line"
  done | sed "${sed_options[@]}" 's/(Authorization: *[^ ]+ +)[^ ]+/\1[redacted]/Ig; s#(https?://)[^ /]+@#\1[redacted]@#g; s/([?&](token|key|access_token)=)[^& ]+/\1[redacted]/Ig'
}

command_problem() {
  local name="$1" rc="$2" output="$3"
  if [[ "$rc" == 124 ]]; then
    log_fail "$name timed out. Check the service or network and retry."
  else
    log_fail "$name failed (exit $rc)"
  fi
  if grep -qiE 'no space left|disk full' "$output"; then
    log_info 'Free disk space. Check available space with df -h.'
  elif grep -qiE 'permission denied|access denied' "$output"; then
    log_info 'Check the account and permissions on the reported path.'
  elif grep -qiE 'could not resolve|connection refused|failed to connect|network is unreachable' "$output"; then
    log_info 'Check network connectivity and DNS before retrying.'
  elif grep -Eq '(^|[^0-9])(403|429)([^0-9]|$)' "$output"; then
    log_info 'The server refused the request. Check access or wait for the rate limit to reset before retrying.'
  elif [[ "$name" == systemctl ]]; then
    log_info 'Inspect failed services with systemctl --failed and journalctl -xe.'
  fi
  if [[ ${VM_INIT_VERBOSE:-0} != 1 ]]; then
    tail -n 15 "$output" | redact_output >&2
  fi
}

run_quiet() (
  local capture child='' result_fd rc=0 start next interval limit VM_MS elapsed=0 label="$1"
  local cancelled=0 package=0 tick=.2
  if [[ -n "${VM_INIT_SESSION:-}" && -e "$VM_INIT_SESSION/cancel" ]]; then return 130; fi
  case "$1" in
    apt_get|apt-get|dpkg) package=1; label="APT ${2:-}" ;;
    wait_apt_lock) label='Waiting for the APT lock' ;;
    run_managed_installer) label='Installing vm-init' ;;
    download_file) label="Downloading ${3##*/}" ;;
    systemctl) label="Service ${2:-} ${3:-}" ;;
  esac
  if (( package )) && [[ -n "${VM_INIT_SESSION:-}" && -e "$VM_INIT_SESSION/apt-blocked" ]]; then
    log_fail 'Package manager unavailable. Resolve the earlier APT error before retrying.'
    return 1
  fi
  # The first boot lock wait and the package operation have separate budgets.
  # Track a possible dpkg interruption only once the lock check passes.
  if [[ "$1" == apt_get ]] && command -v python3 >/dev/null; then
    VM_INIT_CMD_TIMEOUT="$((${VM_INIT_APT_LOCK_TIMEOUT:-1800}+1))" run_quiet wait_apt_lock || {
      rc=$?
      if [[ -n "${VM_INIT_SESSION:-}" ]]; then touch "$VM_INIT_SESSION/apt-blocked"; fi
      log_info 'Wait for other APT tasks to finish. Do not delete lock files.' >&2
      return "$rc"
    }
  fi
  capture=$(mktemp -d) || return 1
  # shellcheck disable=SC2317,SC2329
  finish_job() {
    if [[ -n "$child" ]]; then _stop_job "$child"; wait "$child" 2>/dev/null || true; fi
    rm -rf "$capture"
  }
  trap finish_job EXIT
  trap 'cancelled=130' INT
  trap 'cancelled=143' TERM
  trap 'cancelled=129' HUP
  mkfifo "$capture/result" || return 1
  exec {result_fd}<>"$capture/result"
  _vm_milliseconds "${VM_INIT_CMD_TIMEOUT:-900}"; limit=$VM_MS
  _vm_milliseconds "${VM_INIT_PROGRESS_INTERVAL:-15}"; interval=$VM_MS
  if (( interval < 200 )); then tick="${VM_INIT_PROGRESS_INTERVAL:-15}"; fi
  if (( limit > 0 && limit < 200 )); then tick="${VM_INIT_CMD_TIMEOUT}"; fi
  if [[ ${VM_INIT_LIVE:-0} == 1 ]]; then interval=500; fi
  _vm_now; start=$VM_MS; next=$interval
  if (( package )) && [[ -n "${VM_INIT_SESSION:-}" ]]; then touch "$VM_INIT_SESSION/package"; fi
  # shellcheck disable=SC2034 # dynamic scope for APT and download helpers
  local VM_INIT_JOB_DIR="$capture"
  # Job control assigns a separate process group even for Bash functions.
  # Disable it again inside the job so descendants share that group.
  local verbose_fd
  exec {verbose_fd}>&1
  set -m
  (
    set +m
    trap - INT TERM HUP EXIT
    set -o pipefail
    if [[ "$1" != run_managed_installer && -n "${VM_INIT_LOCK_FD:-}" ]]; then exec {VM_INIT_LOCK_FD}>&-; fi
    if [[ ${VM_INIT_VERBOSE:-0} == 1 ]]; then
      "$@" 2>&1 | tee "$capture/output" | redact_output >&"$verbose_fd" || rc=$?
    else
      "$@" > "$capture/output" 2>&1 || rc=$?
    fi
    printf '.' >&"$result_fd"
    exit "$rc"
  ) </dev/null &
  child=$!
  set +m
  while ! read -r -N 1 -t "$tick" <&"$result_fd"; do
    if [[ -n "${VM_INIT_SESSION:-}" && -s "$VM_INIT_SESSION/cancel" ]]; then cancelled=130; fi
    _vm_now; elapsed=$((VM_MS-start))
    if (( cancelled || (limit > 0 && elapsed >= limit) )); then
      rc=${cancelled}
      if (( ! rc )); then rc=124; fi
      _stop_job "$child"
      break
    fi
    if ! kill -0 "$child" 2>/dev/null; then break; fi
    if (( elapsed >= next )) && [[ ${VM_INIT_PROGRESS:-auto} != off ]]; then
      progress_tick "$label" "$elapsed" "$capture"
      next=$((elapsed+interval))
    fi
  done
  local status=0
  wait "$child" 2>/dev/null || status=$?
  child=''
  exec {result_fd}>&-
  if (( rc == 0 )); then rc=$status; fi
  progress_clear
  if (( package )) && [[ -n "${VM_INIT_SESSION:-}" ]]; then
    if (( rc == 124 || cancelled )) || { (( rc )) && grep -Eqi 'dpkg was interrupted|dpkg --configure -a' "$capture/output"; }; then
      if [[ ! -e "$VM_INIT_SESSION/cancel" ]]; then package_recovery; fi
      touch "$VM_INIT_SESSION/apt-blocked"
    elif (( rc )) && grep -Eqi 'unable to acquire.*lock|could not get lock' "$capture/output"; then
      log_info 'Wait for other APT tasks to finish. Do not delete lock files.'
      touch "$VM_INIT_SESSION/apt-blocked"
    fi
    if [[ ! -e "$VM_INIT_SESSION/cancel" ]]; then rm -f "$VM_INIT_SESSION/package"; fi
  fi
  if (( rc != 0 && !cancelled )); then command_problem "$label" "$rc" "$capture/output" >&2; fi
  return "$rc"
)
