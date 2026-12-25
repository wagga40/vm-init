#!/usr/bin/env bash
# Paths and installation lifecycle shared by the CLI, installer, and bundle.
# shellcheck disable=SC2034 # exports shared shell state to the orchestrator

uses_legacy_layout() {
  [[ "$VM_INIT_PREFIX" == /opt/vm-init || -n "${VM_INIT_LEGACY_ROOT:-}" \
    || -f "$VM_INIT_PREFIX/.vm-init-managed" ]]
}

init_layout() {
  local executable directory
  executable=$(readlink -f "$0" 2>/dev/null || printf '%s' "$0")
  directory=$(cd "$(dirname "$executable")" && pwd)
  # The pre-1.11 installer invokes a staged prepare child without exporting its
  # --prefix argument. Recover that argument before preserving the old config.
  if [[ -z "${VM_INIT_PREFIX:-}" && "${directory##*/}" == .vm-init.stage.* && -r "/proc/$PPID/cmdline" ]]; then
    local argument previous=''
    while IFS= read -r -d '' argument; do
      if [[ "$previous" == --prefix ]]; then VM_INIT_PREFIX="$argument"; break; fi
      previous="$argument"
    done < "/proc/$PPID/cmdline"
  fi
  if [[ "${directory##*/}" == modules && -f "${directory%/modules}/.vm-init-managed" ]]; then directory=${directory%/modules}; fi
  if [[ -f "$directory/.vm-init-managed" ]]; then
    local managed_bin managed_no_symlink
    { read -r managed_bin; read -r managed_no_symlink; } < "$directory/.vm-init-managed" || return 1
    : "${VM_INIT_BIN_DIR:=$managed_bin}" "${VM_INIT_NO_SYMLINK:=$managed_no_symlink}"
  fi
  if [[ -z "${VM_INIT_PREFIX:-}" && -f "$directory/.vm-init-managed" ]]; then
    if [[ "${directory##*/}" == app ]]; then VM_INIT_PREFIX=${directory%/app}
    else VM_INIT_PREFIX=$directory; fi
  fi
  : "${VM_INIT_PREFIX:=/opt/vm-init}"
  while [[ "$VM_INIT_PREFIX" != / && "$VM_INIT_PREFIX" == */ ]]; do VM_INIT_PREFIX=${VM_INIT_PREFIX%/}; done
  : "${VM_INIT_BIN_DIR:=/usr/local/bin}"
  : "${VM_INIT_NO_SYMLINK:=0}"
  : "${VM_INIT_LEGACY_ROOT:=}"
  VM_INIT_CONFIG_DIR="$VM_INIT_PREFIX/config"
  VM_INIT_LOG_DIR="$VM_INIT_PREFIX/logs"
  VM_INIT_CANONICAL_STATE_DIR="${VM_INIT_STATE_DIR:-$VM_INIT_PREFIX/state}"
  VM_INIT_STATE_DIR="$VM_INIT_CANONICAL_STATE_DIR"
  # Read-only commands and offline recovery can use unmigrated installations.
  if uses_legacy_layout \
      && [[ "$VM_INIT_CANONICAL_STATE_DIR" == "$VM_INIT_PREFIX/state" ]] \
      && [[ ! -e "$VM_INIT_STATE_DIR" && -d "$VM_INIT_LEGACY_ROOT/var/lib/vm-init" && ! -L "$VM_INIT_LEGACY_ROOT/var/lib/vm-init" ]]; then
    VM_INIT_STATE_DIR="$VM_INIT_LEGACY_ROOT/var/lib/vm-init"
  fi
  : "${VM_INIT_STATE_FILE:=$VM_INIT_STATE_DIR/state}"
  PATH="$VM_INIT_PREFIX/bin:$PATH"
  export VM_INIT_PREFIX VM_INIT_BIN_DIR VM_INIT_NO_SYMLINK PATH
}

validate_install_prefix() {
  case "$VM_INIT_PREFIX" in
    ''|/|/etc|/usr|/usr/local|/opt|/root|/home|*..*)
      log_fail 'Choose a dedicated absolute installation directory'; return 1 ;;
    /*) ;;
    *) log_fail 'The installation prefix must be an absolute path'; return 1 ;;
  esac
  if [[ -L "$VM_INIT_PREFIX" ]]; then log_fail 'The installation prefix must not be a symlink'; return 1; fi
}

select_config() {
  [[ "${CONFIG_EXPLICIT:-0}" != 1 ]] || return 0
  VM_INIT_CONFIG_ORIGIN='shipped default'
  CONFIG="$SCRIPT_DIR/vm-init.yml"
  if [[ -d "$VM_INIT_CONFIG_DIR" && ! -x "$VM_INIT_CONFIG_DIR" ]]; then
    log_fail "Cannot read configuration directory: $VM_INIT_CONFIG_DIR"; return 1
  fi
  if [[ -e "$VM_INIT_CONFIG_DIR/vm-init.yml" || -L "$VM_INIT_CONFIG_DIR/vm-init.yml" ]]; then
    CONFIG="$VM_INIT_CONFIG_DIR/vm-init.yml"; VM_INIT_CONFIG_ORIGIN='saved configuration'
  elif uses_legacy_layout \
      && [[ -e "$VM_INIT_LEGACY_ROOT/etc/vm-init/vm-init.yml" ]]; then
    CONFIG="$VM_INIT_LEGACY_ROOT/etc/vm-init/vm-init.yml"; VM_INIT_CONFIG_ORIGIN='legacy configuration'
  elif [[ -f "$VM_INIT_PREFIX/.vm-init-managed" && -f "$VM_INIT_PREFIX/vm-init.yml" ]]; then
    CONFIG="$VM_INIT_PREFIX/vm-init.yml"; VM_INIT_CONFIG_ORIGIN='legacy configuration'
  elif [[ -f "$PWD/vm-init.yml" && ! "$PWD/vm-init.yml" -ef "$SCRIPT_DIR/vm-init.yml" ]]; then
    CONFIG="$PWD/vm-init.yml"; VM_INIT_CONFIG_ORIGIN='current directory'
  fi
  if [[ ( -e "$CONFIG" || -L "$CONFIG" ) && ! -r "$CONFIG" ]]; then log_fail "Cannot read configuration: $CONFIG"; return 1; fi
}

layout_conflict() {
  log_fail "Both $1 and $2 contain installation data. Resolve the conflicting paths before retrying."
  return 1
}

# Keep old absolute paths valid for saved retries and recovery scripts.
layout_move_and_link() {
  local old="$1" destination="$2"
  [[ -e "$old" && ! "$old" -ef "$destination" ]] || return 0
  mkdir -p "$(dirname "$destination")" || return 1
  mv "$old" "$destination" || return 1
  if ! ln -s "$destination" "$old"; then
    mv "$destination" "$old" || log_fail "Restore $destination to $old before retrying migration"
    return 1
  fi
}

# Stage and lock the destination before exposing it. /opt and /var may be on
# different filesystems, so moving the original run.lock would change its inode.
migrate_state() {
  local old="$1" destination="$2" stage backup
  [[ -d "$old" && ! "$old" -ef "$destination" ]] || return 0
  install -d -m 0755 "$VM_INIT_PREFIX" || return 1
  stage=$(mktemp -d "$VM_INIT_PREFIX/.state-migration.XXXXXX") || return 1
  if ! cp -a "$old/." "$stage/"; then rm -rf "$stage"; return 1; fi
  exec {VM_INIT_NEW_LOCK_FD}>"$stage/run.lock"
  if ! flock -n "$VM_INIT_NEW_LOCK_FD"; then rm -rf "$stage"; return 1; fi
  backup=$(mktemp -d "${old}.migration.XXXXXX") || { rm -rf "$stage"; return 1; }
  rmdir "$backup" || return 1
  mv "$old" "$backup" || { rm -rf "$stage"; return 1; }
  if ! mv "$stage" "$destination"; then
    mv "$backup" "$old"; rm -rf "$stage"; return 1
  fi
  if ! ln -s "$destination" "$old"; then
    rm -rf "$destination"
    mv "$backup" "$old" || log_fail "Original state is preserved at $backup"
    return 1
  fi
  # Keep the old open description until exit; children inherit the new lock.
  VM_INIT_LOCK_FD="$VM_INIT_NEW_LOCK_FD"
  export VM_INIT_LOCK_FD
  rm -rf "$backup"
}

migrate_layout() {
  validate_install_prefix || return 1
  local legacy_state="$VM_INIT_LEGACY_ROOT/var/lib/vm-init" legacy_config="$VM_INIT_LEGACY_ROOT/etc/vm-init"
  local legacy_logs="$VM_INIT_LEGACY_ROOT/var/log" path destination old_state="$VM_INIT_STATE_DIR"
  if ! uses_legacy_layout; then return 0; fi
  # Preflight every collision before moving anything. Locks are kept open while
  # moving directories, so old and new commands serialize on the same inode.
  if [[ "$VM_INIT_CANONICAL_STATE_DIR" == "$VM_INIT_PREFIX/state" && -d "$legacy_state" && ! "$legacy_state" -ef "$VM_INIT_CANONICAL_STATE_DIR" ]]; then
    if [[ "$legacy_state" != "$VM_INIT_STATE_DIR" ]]; then
      exec {VM_INIT_LEGACY_LOCK_FD}>"$legacy_state/run.lock"
      flock -n "$VM_INIT_LEGACY_LOCK_FD" || { log_fail 'Another legacy vm-init change is running'; return 1; }
    fi
    exec {VM_INIT_MIGRATION_FIREWALL_FD}>"$legacy_state/firewall.lock"
    flock -n "$VM_INIT_MIGRATION_FIREWALL_FD" || { log_fail 'Firewall rollback is running; retry after it finishes'; return 1; }
    if [[ -f "$legacy_state/firewall-pending" ]]; then
      log_fail 'Confirm the pending firewall change or wait for rollback before migrating vm-init'; return 1
    fi
    if [[ -e "$VM_INIT_CANONICAL_STATE_DIR" ]]; then layout_conflict "$legacy_state" "$VM_INIT_CANONICAL_STATE_DIR"; return 1; fi
  fi
  if [[ -d "$legacy_config" && ! "$legacy_config" -ef "$VM_INIT_CONFIG_DIR" && -e "$VM_INIT_CONFIG_DIR" ]]; then
    layout_conflict "$legacy_config" "$VM_INIT_CONFIG_DIR"; return 1
  fi
  for path in "$legacy_logs"/vm-init-*.log; do
    [[ -e "$path" ]] || continue
    destination="$VM_INIT_LOG_DIR/${path##*/}"
    if [[ -e "$destination" && ! "$path" -ef "$destination" ]]; then layout_conflict "$path" "$destination"; return 1; fi
  done
  if [[ "$VM_INIT_CANONICAL_STATE_DIR" == "$VM_INIT_PREFIX/state" ]]; then
    migrate_state "$legacy_state" "$VM_INIT_CANONICAL_STATE_DIR" || return 1
    VM_INIT_STATE_DIR="$VM_INIT_CANONICAL_STATE_DIR"
    if [[ "$VM_INIT_STATE_FILE" == "$old_state/state" ]]; then VM_INIT_STATE_FILE="$VM_INIT_STATE_DIR/state"; fi
  fi
  layout_move_and_link "$legacy_config" "$VM_INIT_CONFIG_DIR" || return 1
  for path in "$legacy_logs"/vm-init-*.log; do
    [[ -e "$path" ]] || continue
    layout_move_and_link "$path" "$VM_INIT_LOG_DIR/${path##*/}" || return 1
  done
  if [[ -n "${VM_INIT_MIGRATION_FIREWALL_FD:-}" ]]; then exec {VM_INIT_MIGRATION_FIREWALL_FD}>&-; fi
  if [[ -d "$VM_INIT_CONFIG_DIR" ]]; then chmod 0700 "$VM_INIT_CONFIG_DIR" || return 1; fi
  if [[ -d "$VM_INIT_LOG_DIR" ]]; then chmod 0700 "$VM_INIT_LOG_DIR" || return 1; fi
  if [[ -d "$VM_INIT_STATE_DIR" ]]; then chmod 0700 "$VM_INIT_STATE_DIR" || return 1; fi
  export VM_INIT_STATE_DIR VM_INIT_STATE_FILE
}

preserve_legacy_config() {
  local saved="$VM_INIT_STATE_DIR/legacy-install-config"
  if [[ ! -e "$VM_INIT_CONFIG_DIR/vm-init.yml" && -f "$saved/config.yml" \
      && -f "$saved/VERSION" && -f "$VM_INIT_PREFIX/VERSION" ]] \
      && cmp -s "$saved/VERSION" "$VM_INIT_PREFIX/VERSION"; then
    install -d -m 0700 "$VM_INIT_CONFIG_DIR" || return 1
    install -m 0600 "$saved/config.yml" "$VM_INIT_CONFIG_DIR/vm-init.yml" || return 1
  fi
  if [[ -f "$VM_INIT_PREFIX/vm-init.sh" && ! -L "$VM_INIT_PREFIX/vm-init.sh" \
      && -f "$VM_INIT_PREFIX/vm-init.yml" && ! -e "$VM_INIT_CONFIG_DIR/vm-init.yml" ]]; then
    install -d -m 0700 "$VM_INIT_CONFIG_DIR" || return 1
    install -m 0600 "$VM_INIT_PREFIX/vm-init.yml" "$VM_INIT_CONFIG_DIR/vm-init.yml" || return 1
  fi
}

preserve_staged_upgrade_config() {
  [[ "${SCRIPT_DIR##*/}" == .vm-init.stage.* ]] || return 0
  [[ -f "$VM_INIT_PREFIX/vm-init.sh" && -f "$VM_INIT_PREFIX/vm-init.yml" ]] || return 0
  # The older installer replaces the entire prefix after prepare returns.
  # Its inherited state directory lives outside that prefix and survives.
  case "$VM_INIT_STATE_DIR/" in "$VM_INIT_PREFIX/"*)
    log_fail 'This older installer would replace its state. Upgrade with the current scripts/install.sh instead.'; return 1 ;;
  esac
  local saved="$VM_INIT_STATE_DIR/legacy-install-config"
  install -d -m 0700 "$saved" || return 1
  install -m 0600 "$VM_INIT_PREFIX/vm-init.yml" "$saved/config.yml" || return 1
  install -m 0600 "$SCRIPT_DIR/VERSION" "$saved/VERSION"
}

# Probe only our own verified distribution, in a clean version environment.
release_version() {
  local actual
  actual=$(VM_INIT_CMD_TIMEOUT=10 run_maybe_timeout env -u VM_INIT_BUNDLED -u VM_INIT_BUNDLED_VERSION \
    -u VM_INIT_VERSION VM_INIT_UPDATE_CHECK=0 "$1" --version) || return 1
  [[ "$actual" =~ ^vm-init\ [0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
  printf '%s\n' "${actual#vm-init }"
}

validate_release() {
  local entry="$1" expected="$2" found script root
  root=$(dirname "$entry")
  if [[ "$entry" == */vm-init.sh ]]; then
    for script in apt dns docker fail2ban github-releases github-tools kernel python recover-dns shell ufw yazi; do
      [[ -s "$root/modules/$script.sh" ]] || { log_fail "Missing release module $script"; return 1; }
    done
    for script in "$root"/modules/*.sh "$root"/scripts/*.sh; do
      bash -n "$script" || return 1
    done
    [[ -s "$root/vm-init.yml" && -f "$root/scripts/install.sh" ]] || { log_fail 'Release archive is incomplete'; return 1; }
  fi
  if ! bash -n "$entry" || ! found=$(release_version "$entry") || [[ "$found" != "$expected" ]] ||
      ! VM_INIT_CMD_TIMEOUT=10 run_maybe_timeout env -u VM_INIT_BUNDLED -u VM_INIT_BUNDLED_VERSION \
        -u VM_INIT_VERSION VM_INIT_UPDATE_CHECK=0 "$entry" --help >/dev/null; then
    log_fail "Validation failed for vm-init $expected at $entry"
    return 1
  fi
  if [[ -n "${VM_INIT_SESSION:-}" && -e "$VM_INIT_SESSION/cancel" ]]; then return 1; fi
}

rollback_app() (
  local previous="$VM_INIT_PREFIX/.app-previous" stage version
  [[ -f "$previous/.vm-init-managed" && -f "$previous/VERSION" ]] ||
    { log_fail 'No previous managed release available'; return 1; }
  version=$(<"$previous/VERSION")
  stage=$(mktemp -d "$VM_INIT_PREFIX/.app-stage.XXXXXX") || return 1
  trap 'rm -rf "$stage"' EXIT
  cp -a "$previous/." "$stage/" || return 1
  install_app "$stage" vm-init.sh "$version" rollback || return 1
  log_done "Restored vm-init $version"
)

# Call with the installation lock held. An uncommitted swap can survive
# a power loss between the two renames, even when the command is missing.
recover_app_swap() {
  local pending="$VM_INIT_PREFIX/.app-pending" app="$VM_INIT_PREFIX/app" entry=vm-init.sh failed
  [[ -e "$pending" || -L "$pending" ]] || return 0
  if [[ -L "$pending" || ! -f "$pending/.vm-init-managed" || -L "$app" ||
        ( -e "$app" && ! -f "$app/.vm-init-managed" ) ]]; then
    log_fail "Cannot recover an unmanaged application. Inspect $pending and $app."
    return 1
  fi
  if [[ ! -x "$pending/$entry" ]]; then entry=vm-init; fi
  [[ -x "$pending/$entry" ]] || { log_fail "Missing recovery executable in $pending"; return 1; }
  if [[ -d "$app" ]]; then
    failed=$(mktemp -d "$VM_INIT_PREFIX/.interrupted.XXXXXX") || return 1
    mv "$app" "$failed/app" || return 1
  fi
  mv "$pending" "$app" || return 1
  mkdir -p "$VM_INIT_PREFIX/bin" && ln -sfn "../app/$entry" "$VM_INIT_PREFIX/bin/vm-init" || return 1
  if [[ -n "${failed:-}" ]]; then rm -rf "$failed"; fi
  log_warn 'Restored the previous installation after an interrupted update.'
}

# Commit already validated code. Persistent data is never part of this swap.
install_app() (
  local stage="$1" entry="$2" backup='' committed=0 link old_target='' old_command='' command_path old_entry=''
  local expected="${3:-}" mode="${4:-install}" previous="$VM_INIT_PREFIX/.app-previous"
  command_path="$VM_INIT_BIN_DIR/vm-init"
  # The 1.11 installer sources this helper from the incoming release and
  # passes only the stage and entry point. Keep rollback on that first upgrade.
  if [[ -z "$expected" && "$entry" == vm-init.sh && ${stage##*/} == .app-stage.* ]]; then
    [[ -s "$stage/VERSION" ]] || { log_fail 'Missing release version'; return 1; }
    expected=$(<"$stage/VERSION")
    if [[ ${VM_INIT_VERSION:-} == v[0-9]* ]]; then expected="${VM_INIT_VERSION#v}"; fi
    [[ -n "$expected" ]] || { log_fail 'Empty release version'; return 1; }
  fi
  if [[ -n "$expected" ]]; then
    validate_release "$stage/$entry" "$expected" || return 1
    if [[ -L "$previous" || ( -e "$previous" && ! -f "$previous/.vm-init-managed" ) ]]; then
      log_fail "Refusing to overwrite an unmanaged backup at $previous"; return 1
    fi
  fi
  recover_app_swap || return 1
  if [[ -L "$VM_INIT_PREFIX/bin/vm-init" ]]; then old_entry=$(readlink "$VM_INIT_PREFIX/bin/vm-init"); fi
  if [[ -e "$VM_INIT_PREFIX/app" && ! -f "$VM_INIT_PREFIX/app/.vm-init-managed" ]]; then
    log_fail "Refusing to replace an unmanaged application directory: $VM_INIT_PREFIX/app"; return 1
  fi
  if [[ "$VM_INIT_NO_SYMLINK" != 1 && -e "$command_path" && ! -L "$command_path" ]]; then
    # A previous standalone distribution was installed as a regular file.
    if ! head -n 15 "$command_path" | grep -q 'vm-init.*single-file'; then
      log_fail "Refusing to replace an unrelated command: $command_path"; return 1
    fi
    old_command=$(mktemp "$VM_INIT_PREFIX/.old-command.XXXXXX") || return 1
    cp -p "$command_path" "$old_command" || return 1
  elif [[ -L "$command_path" ]]; then old_target=$(readlink "$command_path"); fi
  # shellcheck disable=SC2317,SC2329 # called by the EXIT trap
  cleanup_install_app() {
    local rc=$?
    if (( rc != 0 )) && { [[ -n "$backup" && -d "$backup" ]] || [[ -z "$backup" && "$committed" == 1 ]]; }; then
      log_warn 'Activation failed. Restoring previous installation.'
      rm -rf "$VM_INIT_PREFIX/app"
      [[ -z "$backup" ]] || mv "$backup" "$VM_INIT_PREFIX/app"
      if [[ -n "$old_entry" ]]; then ln -sfn "$old_entry" "$VM_INIT_PREFIX/bin/vm-init"
      else rm -f "$VM_INIT_PREFIX/bin/vm-init"; fi
      if [[ "$VM_INIT_NO_SYMLINK" != 1 ]]; then
        if [[ -n "$old_command" ]]; then cp -p "$old_command" "$command_path"
        elif [[ -n "$old_target" ]]; then ln -sfn "$old_target" "$command_path"
        elif [[ -L "$command_path" ]]; then rm -f "$command_path"; fi
      fi
    fi
    [[ -z "$old_command" ]] || rm -f "$old_command"
    return "$rc"
  }
  trap cleanup_install_app EXIT
  trap 'exit 143' TERM
  trap 'exit 130' INT
  trap 'exit 129' HUP
  printf '%s\n%s\n' "$VM_INIT_BIN_DIR" "$VM_INIT_NO_SYMLINK" > "$stage/.vm-init-managed"
  chmod 0755 "$stage" "$stage/$entry" || return 1
  chown -R root:root "$stage" || return 1
  mkdir -p "$VM_INIT_PREFIX/bin" || return 1
  if [[ -d "$VM_INIT_PREFIX/app" ]]; then
    backup="$VM_INIT_PREFIX/.app-pending"
    mv "$VM_INIT_PREFIX/app" "$backup" || return 1
  fi
  committed=1
  mv "$stage" "$VM_INIT_PREFIX/app" || return 1
  link=$(mktemp "$VM_INIT_PREFIX/bin/.command.XXXXXX") || return 1
  rm -f "$link"
  ln -s "../app/$entry" "$link" && mv -f "$link" "$VM_INIT_PREFIX/bin/vm-init" || return 1
  if [[ "$VM_INIT_NO_SYMLINK" != 1 && ! "$VM_INIT_BIN_DIR" -ef "$VM_INIT_PREFIX/bin" ]]; then
    mkdir -p "$VM_INIT_BIN_DIR" || return 1
    ln -sfn "$VM_INIT_PREFIX/bin/vm-init" "$command_path" || return 1
  fi
  if [[ -n "$expected" ]]; then
    validate_release "$VM_INIT_PREFIX/app/$entry" "$expected" || return 1
    [[ "$VM_INIT_PREFIX/bin/vm-init" -ef "$VM_INIT_PREFIX/app/$entry" ]] || return 1
    log_ok "Verified installed vm-init $expected"
  fi
  if [[ -n "$backup" && -n "$expected" && "$mode" != rollback ]]; then
    if [[ -e "$previous" ]]; then rm -rf "$previous" || return 1; fi
    mv "$backup" "$previous" || return 1
    committed=0
  else
    committed=0
    [[ -z "$backup" ]] || rm -rf "$backup"
    if [[ "$mode" == rollback ]]; then rm -rf "$previous"; fi
  fi
  return 0
)

install_running_bundle() {
  [[ ! "$VM_INIT_RESOLVED_EXECUTABLE" -ef "$VM_INIT_PREFIX/app/vm-init" ]] || return 0
  local stage
  install -d -m 0755 "$VM_INIT_PREFIX" || return 1
  stage=$(mktemp -d "$VM_INIT_PREFIX/.bundle.XXXXXX") || return 1
  if ! { cp "$VM_INIT_RESOLVED_EXECUTABLE" "$stage/vm-init" \
    && cmp -s "$VM_INIT_RESOLVED_EXECUTABLE" "$stage/vm-init" \
    && bash -n "$stage/vm-init" \
    && install_app "$stage" vm-init; }; then rm -rf "$stage"; return 1; fi
  SCRIPT_NAME=vm-init
  VM_INIT_EXECUTABLE="$VM_INIT_PREFIX/bin/vm-init"
  VM_INIT_RESOLVED_EXECUTABLE="$VM_INIT_PREFIX/app/vm-init"
  log_ok "Installed vm-init at $VM_INIT_PREFIX"
}

# Old entry points remain usable after moving flat tarball installations.
link_legacy_app() {
  [[ -f "$VM_INIT_PREFIX/vm-init.sh" && ! -L "$VM_INIT_PREFIX/vm-init.sh" ]] || return 0
  local item
  for item in vm-init.sh modules scripts VERSION vm-init.yml README.md LICENSE docs .vm-init-managed; do
    [[ -e "$VM_INIT_PREFIX/$item" ]] || continue
    [[ -e "$VM_INIT_PREFIX/app/$item" ]] || continue
    rm -rf "${VM_INIT_PREFIX:?}/$item" || return 1
    if [[ "$item" == vm-init.yml ]]; then
      ln -s config/vm-init.yml "$VM_INIT_PREFIX/$item" || return 1
    else
      ln -s "app/$item" "$VM_INIT_PREFIX/$item" || return 1
    fi
  done
}

migrate_flat_app() {
  [[ -f "$VM_INIT_PREFIX/vm-init.sh" && ! -L "$VM_INIT_PREFIX/vm-init.sh" && ! -e "$VM_INIT_PREFIX/app" ]] || return 0
  local stage item
  stage=$(mktemp -d "$VM_INIT_PREFIX/.legacy-app.XXXXXX") || return 1
  for item in vm-init.sh modules scripts VERSION vm-init.yml README.md LICENSE docs; do
    [[ -e "$VM_INIT_PREFIX/$item" ]] || continue
    cp -a "$VM_INIT_PREFIX/$item" "$stage/" || { rm -rf "$stage"; return 1; }
  done
  if ! install_app "$stage" vm-init.sh; then rm -rf "$stage"; return 1; fi
  link_legacy_app
}
