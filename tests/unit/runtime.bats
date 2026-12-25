#!/usr/bin/env bats

setup() {
  load '../test_helper.bash'
  make_test_tmpdir
  load_common
}

teardown() { cleanup_test_tmpdir; }

@test "a shell function cannot outlive its deadline or write after timeout" {
  slow() { sleep .7; touch "$TEST_TMPDIR/late"; }
  VM_INIT_CMD_TIMEOUT=.1 VM_INIT_STOP_GRACE=.1 run run_quiet slow
  [ "$status" -ne 0 ]
  [[ "$output" == *'timed out'* ]]
  sleep .8
  [ ! -e "$TEST_TMPDIR/late" ]
}

@test "deadline terminates descendants even when TERM is ignored" {
  VM_INIT_CMD_TIMEOUT=.2 VM_INIT_STOP_GRACE=.1 run run_quiet bash -c \
    'trap "" TERM; (sleep 1; touch "$TEST_TMPDIR/late") & wait'
  [ "$status" -ne 0 ]
  sleep 1
  [ ! -e "$TEST_TMPDIR/late" ]
}

@test "command diagnostics hide sensitive arguments and redact captured credentials" {
  GH_TOKEN=private-example run run_quiet bash -c 'echo "Authorization: Bearer private-example" >&2; exit 42' example-secret-arg
  [ "$status" -eq 42 ]
  [[ "$output" != *private-example* && "$output" != *example-secret-arg* ]]
}

@test "invalid deadlines fail before executing work" {
  VM_INIT_CMD_TIMEOUT=oops run "$VM_INIT_SH" plan --config "$VM_INIT_DEFAULT_CONFIG"
  [ "$status" -ne 0 ]
  [[ "$output" == *VM_INIT_CMD_TIMEOUT* ]]
}

@test "human messages never interpolate backslashes in paths" {
  run log_info 'config\new\test'
  [[ "$output" == *'config\new\test'* ]]
}

@test "invalid wizard input can be corrected, numbered selections can be reviewed and edited" {
  source "$VM_INIT_REPO_ROOT/modules/_actions.sh"
  CONFIG="$VM_INIT_DEFAULT_CONFIG" CONFIG_EXPLICIT=0 VM_INIT_CONFIG_ORIGIN='shipped default'
  VM_INIT_MODULES=()
  stub_bin getent 0
  setup_wizard <<< $'invalid.account\nroot\ninvalid-feature\n1,2'
  jq -e '.users==["root"] and .shell.enabled and .docker.enabled' "$CONFIG"
  rm -f "$CONFIG"
}

@test "wizard timeout never overwrites an existing configuration" {
  source "$VM_INIT_REPO_ROOT/modules/_actions.sh"
  CONFIG="$VM_INIT_DEFAULT_CONFIG" VM_INIT_SETUP=1 VM_INIT_DRY_RUN=0 VM_INIT_MODULES=()
  stub_bin getent 0
  VM_INIT_SETUP_DEST="$TEST_TMPDIR/original"
  echo untouched > "$VM_INIT_SETUP_DEST"
  VM_INIT_PROMPT_TIMEOUT=.1 run confirm_setup_plan < <(sleep .4; echo y)
  [ "$status" -ne 0 ]
  [[ "$output" == *'timed out'* ]]
  [ "$(cat "$VM_INIT_SETUP_DEST")" = untouched ]
}

@test "saving run context publishes flags and pending work together" {
  VM_INIT_RUN_ID=run-one VM_INIT_PENDING_MODULES=apt,python VM_INIT_NO_UPGRADE=1
  VM_INIT_CONFIG_JSON='{"apt":{"enabled":true}}'
  save_run_context
  [ "$(state_get last.failed)" = apt,python ]
  [ "$(state_get last.no_upgrade)" = 1 ]
  [ "$(state_get last.config)" = "$VM_INIT_RETRY_CONFIG" ]
}

@test "no progress mode suppresses periodic lines without hiding failures" {
  VM_INIT_PROGRESS=off VM_INIT_PROGRESS_INTERVAL=.05 run run_quiet bash -c 'sleep .2; echo failed-step; exit 3'
  [ "$status" -eq 3 ]
  [[ "$output" == *failed-step* && "$output" != *'Still working'* ]]
}

@test "a late success after the probe deadline is still a timeout" {
  VM_INIT_CMD_TIMEOUT=.1 VM_INIT_STOP_GRACE=.4 run run_maybe_timeout bash -c 'trap "" TERM; sleep .25'
  [ "$status" -ne 0 ]
}

@test "package preview reads the candidate cache once per list and reports every version" {
  source "$VM_INIT_REPO_ROOT/modules/_actions.sh"
  apt_installed_version() { echo 1; }
  apt-cache() {
    echo call >> "$TEST_TMPDIR/queries"
    printf 'first:\n  Candidate: 2\nsecond:\n  Candidate: 3\n'
  }
  dpkg-query() { :; }
  run plan_apt_packages first second
  [ "$status" -eq 0 ]
  [ "$(wc -l < "$TEST_TMPDIR/queries" | tr -d ' ')" = 1 ]
  [[ "$output" == *'candidate: 2'*'candidate: 3'* ]]
}

@test "HTTP status errors do not multiply GitHub requests" {
  curl() { echo called >> "$TEST_TMPDIR/requests"; return 22; }
  VM_INIT_RETRY_DELAY=0 run curl_retry https://example.invalid
  [ "$status" -eq 22 ]
  [ "$(cat "$TEST_TMPDIR/requests")" = called ]
}

@test "an APT status stream drives a real package percentage" {
  echo 'pmstatus:vim:60.000:Configuring vim' > "$TEST_TMPDIR/apt"
  run progress_tick 'APT' 3000 "$TEST_TMPDIR"
  [[ "$output" == *'60%'*'vim'* ]]
}

@test "download metrics use bytes and the final response length" {
  printf 'HTTP/2 302\ncontent-length: 1\nHTTP/2 200\ncontent-length: 4096\n' > "$TEST_TMPDIR/headers"
  echo "$TEST_TMPDIR/artifact" > "$TEST_TMPDIR/file"
  dd if=/dev/zero of="$TEST_TMPDIR/artifact" bs=1024 count=2 2>/dev/null
  run progress_tick Download 1000 "$TEST_TMPDIR"
  [[ "$output" == *'50%'*'KiB/s'*'ETA'* ]]
}

@test "a dpkg interrupted error prevents more package operations in the same run" {
  VM_INIT_SESSION="$TEST_TMPDIR/session"
  mkdir "$VM_INIT_SESSION"
  apt_get() {
    echo 'dpkg was interrupted' >&2
    echo call >> "$TEST_TMPDIR/calls"
    return 100
  }
  run run_quiet apt_get install
  [ "$status" = 100 ]
  [[ "$output" == *'dpkg --audit'* ]]
  [ -f "$VM_INIT_SESSION/apt-blocked" ]
  run run_quiet apt_get install
  [ "$status" != 0 ]
  [ "$(cat "$TEST_TMPDIR/calls")" = call ]
}

@test "an APT lock wait has a separate deadline and does not imply a broken dpkg" {
  VM_INIT_SESSION="$TEST_TMPDIR/session"
  mkdir "$VM_INIT_SESSION"
  wait_apt_lock() { sleep .4; return 124; }
  VM_INIT_CMD_TIMEOUT=.1 VM_INIT_APT_LOCK_TIMEOUT=2 run run_quiet apt_get install
  [ "$status" = 124 ]
  [[ "$output" == *'lock'* && "$output" != *'dpkg --configure'* ]]
  [ ! -e "$VM_INIT_SESSION/package" ]
}

@test "logs preserve literal paths and final messages without transient UI or tokens" {
  run bash -c '
    source "$VM_INIT_COMMON_SH"
    GH_TOKEN=secret-word
    printf "\036processing\n\033[1mFinished\033[0m secret-word\npath\\\\new\n" | vm_log_filter
  '
  [ "$status" -eq 0 ]
  [ "$output" = $'Finished [redacted]\npath\\new' ]
}

@test "GitHub metadata is shared across module subshells and stops at a rate limit" {
  VM_INIT_SESSION="$TEST_TMPDIR/session"
  mkdir "$VM_INIT_SESSION"
  curl() {
    local output headers
    echo request >> "$TEST_TMPDIR/requests"
    while (( $# )); do
      case "$1" in
        -o) shift; output=$1 ;;
        -D) shift; headers=$1 ;;
      esac
      shift
    done
    if [[ -e "$TEST_TMPDIR/limited" ]]; then
      printf 'HTTP/2 429\r\nretry-after: 60\r\n' > "$headers"
      return 22
    fi
    echo '{"tag_name":"v3.2.1"}' > "$output"
  }
  [ "$(github_latest_version sample/tool)" = v3.2.1 ]
  [ "$(github_latest_version sample/tool)" = v3.2.1 ]
  touch "$TEST_TMPDIR/limited"
  run github_latest_version sample/another
  [ "$status" -ne 0 ]
  run github_latest_version sample/other
  [ "$status" -ne 0 ]
  [[ "$output" == *'rate limit'* ]]
  [ "$(wc -l < "$TEST_TMPDIR/requests" | tr -d ' ')" = 2 ]
}

@test "applying an APT list checks candidates in one call while retaining virtual packages" {
  source "$VM_INIT_REPO_ROOT/modules/apt.sh"
  CONFIG="$VM_INIT_DEFAULT_CONFIG"
  VM_INIT_NO_UPGRADE=1
  yq() { printf 'pkg1\npkg2\nvirtual-pkg\n'; }
  apt-cache() {
    echo "$1" >> "$TEST_TMPDIR/queries"
    if [[ "$1" == policy ]]; then
      printf 'pkg1:\n  Candidate: 2\npkg2:\n  Candidate: 3\nvirtual-pkg:\n  Candidate: (none)\n'
    else printf 'Reverse Provides:\nprovider 3.0\n'; fi
  }
  apt-get() { return 1; }
  dpkg-query() { echo 2; }
  apt_installed_version() { echo 2; }
  run install_apt
  [ "$status" -eq 0 ]
  [ "$(cat "$TEST_TMPDIR/queries")" = $'policy\nshowpkg' ]
  [[ "$output" == *'3 current'* ]]
}
