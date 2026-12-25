#!/usr/bin/env bash
# Explicit updates always resolve exactly one release. Notices may be disabled
# independently and never delay offline recovery or machine-readable status.

update_bundled_single_file() (
  local tag="$1" target="$VM_INIT_RESOLVED_EXECUTABLE" directory history staged='' url expected
  local switched=0 temp='' rollback=0
  directory=$(dirname "$target")
  history="$directory/.$(basename "$target").rollback"
  [[ -f "$target" && -w "$directory" ]] || { log_fail "No write access to $target. Retry with sudo."; return 1; }
  if [[ -L "$history" || ( -e "$history" && ! -f "$history/managed" ) ]]; then
    log_fail "Cannot use rollback directory $history"; return 1
  fi
  if [[ ! -d "$history" ]]; then
    mkdir -m 700 "$history" && touch "$history/managed" || return 1
  fi
  if command -v flock >/dev/null; then
    exec {bundle_lock}>"$history/lock"
    flock -n "$bundle_lock" || { log_fail 'Another bundle update is in progress'; return 1; }
  fi
  # The pending copy is made by rename, so it is always complete.
  if [[ -f "$history/pending" ]]; then
    mv -f "$history/pending" "$target" || return 1
    log_warn 'Restored an interrupted bundle update. Run update again.'
    return 0
  fi
  if [[ "$tag" == recover ]]; then return 0; fi
  temp=$(mktemp -d "$history/stage.XXXXXX") || return 1
  staged="$temp/vm-init"
  # shellcheck disable=SC2317,SC2329
  cleanup_bundle() {
    local rc=$?
    if (( switched )) && [[ -f "$history/pending" ]]; then
      if mv -f "$history/pending" "$target"; then log_warn 'Previous bundle restored.'
      else log_fail "Restore $history/pending to $target before continuing."; fi
    fi
    rm -rf "$temp"
    return "$rc"
  }
  trap cleanup_bundle EXIT
  trap 'exit 143' TERM
  trap 'exit 130' INT
  trap 'exit 129' HUP
  if [[ "$tag" == rollback ]]; then
    rollback=1
    [[ -f "$history/previous" ]] || { log_fail 'No previous bundle available'; return 1; }
    cp -p "$history/previous" "$staged" || return 1
    expected=$(release_version "$staged") || return 1
  else
    expected="${tag#v}"
    url="https://github.com/$VM_INIT_UPDATE_REPO/releases/download/$tag/vm-init"
    log_step "Downloading $tag"
    download_file "$url" "$staged" || return 1
    log_step 'Verifying checksum'
    verify_sha256 "$staged" --from "$url.sha256" || { log_fail 'Checksum missing or invalid. Existing version retained.'; return 1; }
    chmod "$(stat -c '%a' "$target" 2>/dev/null || stat -f '%Lp' "$target")" "$staged" || return 1
  fi
  validate_release "$staged" "$expected" || return 1
  cp -p "$target" "$temp/old" || return 1
  mv "$temp/old" "$history/pending" || return 1
  switched=1
  mv -f "$staged" "$target" || return 1
  validate_release "$target" "$expected" || return 1
  if [[ -e "$VM_INIT_SESSION/cancel" ]]; then return 1; fi
  if (( rollback )); then
    rm -f "$history/pending" "$history/previous" || return 1
  else
    mv -f "$history/pending" "$history/previous" || return 1
  fi
  switched=0
  log_done "Verified vm-init $expected at $target"
)

update_local_checkout() {
  local repo="$SCRIPT_DIR" branch upstream before after remote ref advertised
  export GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND='ssh -o BatchMode=yes -o ConnectTimeout=15'
  require_commands git || return 1
  git -C "$repo" rev-parse --is-inside-work-tree >/dev/null 2>&1 ||
    { log_fail "Not a git repository: $repo"; return 1; }
  branch=$(git -C "$repo" symbolic-ref --short HEAD) || { log_fail 'Detached HEAD. Check out a branch first.'; return 1; }
  upstream=$(git -C "$repo" rev-parse --abbrev-ref '@{upstream}' 2>/dev/null) ||
    { log_fail "Branch $branch has no tracking upstream. Configure tracking and retry."; return 1; }
  before=$(git -C "$repo" rev-parse HEAD) || return 1
  remote=$(git -C "$repo" config --get "branch.$branch.remote") || return 1
  ref=$(git -C "$repo" config --get "branch.$branch.merge") || return 1
  if [[ "$VM_INIT_UPDATE_ACTION" == check ]]; then
    advertised=$(vm_probe git -C "$repo" ls-remote --exit-code "$remote" "$ref") ||
      { log_fail "Cannot read $upstream. Check connectivity and Git credentials."; return 1; }
    if [[ "${advertised%%[[:space:]]*}" == "$before" ]]; then log_ok 'Already up to date'
    else log_info "Local ${before:0:7} differs from $upstream (${advertised:0:7})"; fi
    return 0
  fi
  log_step "Updating local checkout at $repo"
  local changes
  changes=$(git -C "$repo" status --porcelain) || return 1
  [[ -z "$changes" ]] || { log_fail 'Working tree has uncommitted changes. Commit or stash and retry.'; return 1; }
  run_quiet git -C "$repo" fetch --quiet "$remote" || { log_fail 'Git fetch failed. Check connectivity and credentials.'; return 1; }
  run_quiet git -C "$repo" merge --ff-only --quiet "$upstream" ||
    { log_fail "Cannot fast-forward $branch. Resolve divergence manually."; return 1; }
  after=$(git -C "$repo" rev-parse HEAD) || return 1
  if [[ "$before" == "$after" ]]; then log_ok "Already up to date (${before:0:7})"
  else log_done "Local checkout updated from ${before:0:7} to ${after:0:7}"; fi
}

# Run the pinned installer in a supervised group, inheriting the existing
# mutation lock. The installer publishes download sizes to the same live row.
run_managed_installer() {
  env -u VM_INIT_VERSION VM_INIT_BIN_DIR="$1" VM_INIT_NO_SYMLINK="$2" \
    VM_INIT_INSTALL_JOB="$VM_INIT_JOB_DIR" bash "$3" --prefix "$VM_INIT_PREFIX" --version "$4"
}

run_update_cmd() {
  local latest installer managed_bin="$VM_INIT_BIN_DIR" managed_no_symlink="$VM_INIT_NO_SYMLINK"
  if [[ "$VM_INIT_RUN_MODE" == local_checkout ]]; then
    if [[ "$VM_INIT_UPDATE_ACTION" == rollback ]]; then log_fail 'Use Git history to restore a checkout.'; return 1; fi
    update_local_checkout
    return $?
  fi
  if [[ "$VM_INIT_UPDATE_ACTION" != check ]]; then
    if [[ "$VM_INIT_RUN_MODE" == bundled_single_file ]]; then
      local dir="${VM_INIT_RESOLVED_EXECUTABLE%/*}" name="${VM_INIT_RESOLVED_EXECUTABLE##*/}"
      if [[ -f "$dir/.$name.rollback/pending" ]]; then
        update_bundled_single_file recover
        return $?
      fi
    elif [[ -e "$VM_INIT_PREFIX/.app-pending" ]]; then
      validate_install_prefix && acquire_run_lock && recover_app_swap || return 1
      log_info 'Recovery complete. Run the command again with the restored version.'
      return 0
    fi
  fi
  if [[ "$VM_INIT_UPDATE_ACTION" == rollback ]]; then
    latest=rollback
  else
    log_step "Checking for updates to vm-init $VM_INIT_VERSION"
    latest=$(latest_release_version) || { log_fail 'Cannot determine the latest release. Check connectivity or GitHub rate limits and retry later.'; return 1; }
    normalize_semver "$latest" >/dev/null || { log_fail 'Invalid release tag. Update cancelled.'; return 1; }
    latest="v${latest#v}"
    if [[ "$VM_INIT_RUN_MODE" == bundled_single_file && "$VM_INIT_UPDATE_ACTION" != check ]]; then log_info "Updating vm-init bundle at $VM_INIT_RESOLVED_EXECUTABLE"; fi
    log_info "Latest available release: ${latest#v}"
    if ! is_version_newer "$latest" "$VM_INIT_VERSION"; then
      log_ok "Already up to date ($VM_INIT_VERSION)"
      return 0
    fi
    if [[ "$VM_INIT_UPDATE_ACTION" == check ]]; then log_info "Run $(shell_command sudo "$VM_INIT_EXECUTABLE" update)"; return 0; fi
  fi
  if [[ "$VM_INIT_RUN_MODE" == installed_tarball && $EUID -ne 0 ]]; then
    log_fail 'Run sudo vm-init update to modify a managed installation.'; return 1
  fi
  if [[ $EUID -eq 0 && -f "$SCRIPT_DIR/.vm-init-managed" ]]; then
    validate_install_prefix && acquire_run_lock && migrate_layout || return 1
  fi
  if [[ "$VM_INIT_RUN_MODE" == bundled_single_file ]]; then
    update_bundled_single_file "$latest" || return 1
  elif [[ "$latest" == rollback ]]; then
    rollback_app || return 1
  else
    installer="$SCRIPT_DIR/scripts/install.sh"
    [[ -f "$installer" ]] || { log_fail "Missing installer $installer"; return 1; }
    if [[ -f "$SCRIPT_DIR/.vm-init-managed" ]]; then
      { read -r managed_bin; read -r managed_no_symlink; } < "$SCRIPT_DIR/.vm-init-managed" || return 1
    fi
    log_step "Updating vm-init installation under $SCRIPT_DIR"
    VM_INIT_VERBOSE=1 run_quiet run_managed_installer "$managed_bin" "$managed_no_symlink" \
      "$installer" "$latest" || return 1
  fi
  if [[ "$latest" != rollback ]]; then log_info "Roll back with $(shell_command sudo "$VM_INIT_EXECUTABLE" update --rollback)"; fi
}
