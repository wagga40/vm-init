#!/usr/bin/env bats

setup() {
  load '../test_helper.bash'
  make_test_tmpdir
  export VM_INIT_UPDATE_LATEST_OVERRIDE=v9.8.7 VM_INIT_UPDATE_CHECK=0
  mkdir -p "$TEST_TMPDIR/bin" "$TEST_TMPDIR/release"
  export PATH="$TEST_TMPDIR/bin:$PATH"
  cat > "$TEST_TMPDIR/bin/curl" <<'SH'
#!/usr/bin/env bash
while (( $# )); do
  case "$1" in
    https://*) url="$1" ;;
    -o) shift; dest="$1" ;;
  esac
  shift
done
echo "$url" >> "$TEST_TMPDIR/urls"
cp "$TEST_TMPDIR/release/${url##*/}" "$dest"
SH
  chmod +x "$TEST_TMPDIR/bin/curl"
  bash "$VM_INIT_REPO_ROOT/scripts/build-single.sh" "$TEST_TMPDIR/build" >/dev/null
  bundle="$TEST_TMPDIR/vm-init"
  cp "$TEST_TMPDIR/build/vm-init-$(cat "$VM_INIT_REPO_ROOT/VERSION")" "$bundle"
  cp "$bundle" "$TEST_TMPDIR/original"
  sed 's/^export VM_INIT_BUNDLED_VERSION=.*/export VM_INIT_BUNDLED_VERSION="9.8.7"/' "$bundle" > "$TEST_TMPDIR/release/vm-init"
  checksums
  cd "$TEST_TMPDIR"
}

checksums() {
  (
    cd "$TEST_TMPDIR/release"
    if command -v sha256sum >/dev/null; then sha256sum vm-init
    else shasum -a 256 vm-init; fi > vm-init.sha256
  )
}

teardown() { cleanup_test_tmpdir; }

@test "explicit checks work with notices disabled and leave files untouched" {
  run "$bundle" update --check
  [ "$status" -eq 0 ]
  [[ "$output" == *9.8.7* ]]
  [ ! -e "$VM_INIT_STATE_DIR" ]
  [ ! -e "$TEST_TMPDIR/urls" ]
  cmp "$bundle" "$TEST_TMPDIR/original"
}

@test "bundle and digest are pinned to one tag, rollback restores the original offline" {
  "$bundle" update
  [ "$("$bundle" version)" = 'vm-init 9.8.7' ]
  grep -q '/download/v9.8.7/vm-init$' urls
  grep -q '/download/v9.8.7/vm-init.sha256$' urls
  rm -f urls
  "$bundle" update --rollback
  cmp "$bundle" original
  [ ! -e urls ]
}

@test "valid checksum with wrong embedded version never replaces the running bundle" {
  cp original release/vm-init
  checksums
  run "$bundle" update
  [ "$status" -ne 0 ]
  cmp "$bundle" original
}

@test "failed post-activation check puts the old executable back" {
  cat > release/vm-init <<'SH'
#!/usr/bin/env bash
[[ ! "$0" -ef "$TEST_TMPDIR/vm-init" ]] || exit 9
echo 'vm-init 9.8.7'
SH
  checksums
  run "$bundle" update
  [ "$status" -ne 0 ]
  cmp "$bundle" original
}

@test "a bad checksum or malformed release never activates" {
  echo corrupt >> release/vm-init
  run "$bundle" update
  [ "$status" -ne 0 ]
  cmp "$bundle" original
  VM_INIT_UPDATE_LATEST_OVERRIDE=bad run "$bundle" update
  [ "$status" -ne 0 ]
  cmp "$bundle" original
}

@test "check and rollback flags require update and cannot be combined" {
  run "$bundle" update --check --rollback
  [ "$status" -ne 0 ]
  run "$bundle" plan --rollback
  [ "$status" -ne 0 ]
  [ ! -e urls ]
}

@test "an incomplete bundle activation is recovered locally before checking for updates" {
  mkdir .vm-init.rollback
  touch .vm-init.rollback/managed
  cp -p original .vm-init.rollback/pending
  cp release/vm-init "$bundle"
  chmod +x "$bundle"
  "$bundle" update
  cmp "$bundle" original
  [ ! -e urls ]
  [ ! -e .vm-init.rollback/pending ]
}
