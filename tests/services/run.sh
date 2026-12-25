#!/usr/bin/env bash
# Real package, firewall, resolver, fail2ban, and shell tests, restricted to a disposable container.
set -euo pipefail
provider_dns_pid=""
cleanup_service_test() {
  if [[ -n "$provider_dns_pid" ]]; then
    kill "$provider_dns_pid" 2>/dev/null || true
    wait "$provider_dns_pid" 2>/dev/null || true
  fi
}
service_test_failure() {
  local line="$1" failed_command="$2" log
  echo "Service check failed at line $line: $failed_command" >&2
  for log in drift.log rollback.log unchanged-dns.log fail2ban-drift.log shell-second-pass.log shell-symlink.log /tmp/provider-dns.log; do
    if [[ -s "$log" ]]; then cat "$log" >&2; fi
  done
}
trap cleanup_service_test EXIT
trap 'service_test_failure "$LINENO" "$BASH_COMMAND"' ERR
[[ -f /.dockerenv && "${VM_INIT_SERVICE_TEST:-}" == 1 ]] || {
  echo 'Run only in the dedicated service-test container.' >&2
  exit 1
}
export VM_INIT_UPDATE_CHECK=0
export VM_INIT_NO_SELF_INSTALL=1
export LC_ALL=C

# Prove v2.0.0 operates with zero yq dependency.
if command -v yq >/dev/null 2>&1; then
  echo 'yq must not be installed in the v2.0.0 service-test image' >&2
  exit 1
fi

VM_INIT_SRC="${VM_INIT_BIN:-/usr/local/bin/vm-init}"
[[ -f "$VM_INIT_SRC" ]] || {
  echo "Missing compiled vm-init binary at $VM_INIT_SRC" >&2
  exit 1
}

mkdir -p /work
chmod 0755 /work
cp "$VM_INIT_SRC" /work/vm-init
chmod 0755 /work/vm-init
cd /work

file_info=$(file /work/vm-init)
printf '%s\n' "$file_info"
grep -q 'statically linked' <<< "$file_info"
/work/vm-init --version

# 1. Exercise apt and dpkg cancellation without making a network request.
# APT must not detach maintainer scripts from the job group when the operator cancels.
(
  umask 022
  trap 'rm -f /etc/apt/sources.list.d/vm-init-local.list /tmp/vm-init-started /tmp/vm-init-done; rm -rf /tmp/local-repo' EXIT

  mkdir -p package-test/pkg/DEBIAN /tmp/local-repo
  cd package-test
  cat > pkg/DEBIAN/control <<'EOF'
Package: vm-init-interrupt-test
Version: 1.0
Maintainer: Test <test@example.invalid>
Description: Local cancellation test
Architecture: all
EOF
  cat > pkg/DEBIAN/postinst <<'EOF'
#!/bin/sh
touch /tmp/vm-init-started
sleep 2
touch /tmp/vm-init-done
EOF
  chmod 0755 pkg/DEBIAN/postinst
  dpkg-deb --build pkg /tmp/local-repo/vm-init-interrupt-test_1.0_all.deb
  (cd /tmp/local-repo && dpkg-scanpackages . /dev/null > Packages)
  printf 'deb [trusted=yes] file:/tmp/local-repo ./\n' > /etc/apt/sources.list.d/vm-init-local.list
  apt-get update -qq \
    -o Dir::Etc::sourcelist="sources.list.d/vm-init-local.list" \
    -o Dir::Etc::sourceparts="-" \
    -o APT::Get::List-Cleanup="0"

  cat > test.yml <<'YAML'
apt:
  enabled: true
  packages:
    extra: [vm-init-interrupt-test]
YAML

  export VM_INIT_PREFIX=/work/package-test/installation
  export VM_INIT_STOP_GRACE=.5
  export VM_INIT_PROGRESS_INTERVAL=.2
  python3 - <<'PY'
import os, signal, subprocess, time
p = subprocess.Popen(
    ['/work/vm-init', 'apply', '--config', 'test.yml', '--no-upgrade', '--no-log', '--progress', 'plain'],
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
    start_new_session=True,
)
for _ in range(600):
    if os.path.exists('/tmp/vm-init-started') or p.poll() is not None:
        break
    time.sleep(0.05)
assert os.path.exists('/tmp/vm-init-started'), 'postinst did not start'
p.send_signal(signal.SIGINT)
out = p.communicate(timeout=10)[0].decode()
print(out)
assert p.returncode == 130, f'expected exit 130, got {p.returncode}'
assert out.count('dpkg --audit') == 1, f'expected dpkg --audit once, got {out.count("dpkg --audit")}'
assert 'repair failed' in out, 'missing repair failed hint'
time.sleep(2)
assert not os.path.exists('/tmp/vm-init-done'), 'orphan package script completed after SIGINT'
PY
  dpkg --configure vm-init-interrupt-test
  test -f /tmp/vm-init-done
  dpkg --purge vm-init-interrupt-test
  printf 'Real dpkg Ctrl+C cancellation checks passed.\n'
)

# Use local loopback DNS responders so live service tests exercise real systemd,
# systemd-resolved drop-ins, per-link pinning, drift/rollback, and clean removal
# without making external network or GitHub API requests.
install -m 0755 /src/tests/services/mock-dns.py /usr/local/bin/dnsproxy
python3 /src/tests/services/mock-dns.py --listen=127.0.0.1 --port=5355 --answer=192.0.2.1 \
  </dev/null >/tmp/provider-dns.log 2>&1 &
provider_dns_pid=$!
for _ in {1..50}; do
  if grep -q . <<< "$(ss -lunH "sport = :5355" 2>/dev/null)"; then break; fi
  sleep 0.1
done
grep -q '127\.0\.0\.1:5355' <<< "$(ss -lunH "sport = :5355")"

# Docker bind-mounts resolv.conf. Give this container its own replaceable file
# pointing at systemd-resolved's stub listener, backed by the local provider DNS.
umount /etc/resolv.conf
printf 'nameserver 127.0.0.53\noptions edns0 trust-ad\n' > /etc/resolv.conf
# Seed an earlier DNS setting to exercise resolved's list accumulation.
mkdir -p /etc/systemd/resolved.conf.d
cat > /etc/systemd/resolved.conf.d/10-provider.conf <<'EOF'
[Resolve]
DNS=127.0.0.1:5355
FallbackDNS=
DNSStubListener=yes
EOF
systemctl restart systemd-resolved
grep -q '^192\.0\.2\.1 ' <<< "$(getent ahostsv4 example.com)"

cat > service-test.yml <<'YAML'
ufw:
  enabled: true
  ipv6: true
  defaults: {incoming: deny, outgoing: allow}
  allow: [OpenSSH, 51820/udp]
dns:
  enabled: true
  server: https://dns.invalid/dns-query
  listen_address: 127.0.0.1
  listen_port: 5353
  bootstrap: [127.0.0.1]
YAML

# 2. Real UFW Fail2ban preservation, SSH confirmation, and 5-second systemd rollback timer.
ufw allow OpenSSH
ufw allow 51820/udp
ufw insert 1 reject from 195.178.110.30 comment 'by Fail2Ban after 5 attempts against sshd'
ufw --force enable
ufw status verbose
/work/vm-init apply --config service-test.yml --only ufw --no-log
/work/vm-init status --config service-test.yml --only ufw
grep -q '195.178.110.30' <<< "$(ufw status)"

SSH_CONNECTION='198.51.100.1 4000 192.0.2.1 22' \
  /work/vm-init apply --config service-test.yml --only ufw --no-log
[[ ! -f /opt/vm-init/state/firewall-pending ]]
sed 's/51820\/udp]/51820\/udp, 8081\/tcp]/' service-test.yml > confirmation-test.yml
SSH_CONNECTION='198.51.100.1 4000 192.0.2.1 22' \
  /work/vm-init apply --config confirmation-test.yml --only ufw --no-log
[[ -f /opt/vm-init/state/firewall-pending ]]
SSH_CONNECTION='198.51.100.1 4001 192.0.2.1 22' /work/vm-init confirm-firewall
[[ ! -f /opt/vm-init/state/firewall-pending ]]
sed 's/51820\/udp]/51820\/udp, 8080\/tcp]/' service-test.yml > rollback-test.yml
SSH_CONNECTION='198.51.100.1 4002 192.0.2.1 22' VM_INIT_FIREWALL_CONFIRM_SECONDS=5 \
  /work/vm-init apply --config rollback-test.yml --only ufw --no-log
for _ in {1..20}; do
  [[ -f /opt/vm-init/state/firewall-pending ]] || break
  sleep 1
done
[[ ! -f /opt/vm-init/state/firewall-pending ]]
if grep -q '8080/tcp' <<< "$(ufw status)"; then echo 'Firewall timer did not restore previous rules' >&2; exit 1; fi
grep -q '195.178.110.30' <<< "$(ufw status)"

# Reconcile the temporary SSH-preservation rule from the simulated session.
/work/vm-init apply --config service-test.yml --only ufw --no-log

# 3. Real dnsproxy + systemd-resolved apply, status --json schema v1, drift preservation,
# automatic rollback on conflict, and unchanged second-pass inode/PID idempotency.
/work/vm-init apply --config service-test.yml --only dns --no-log
resolvectl dns
grep -q '^192\.0\.2\.53 ' <<< "$(getent ahostsv4 example.com)"
/work/vm-init status --config service-test.yml --only dns
/work/vm-init apply --config service-test.yml --only dns --no-log
/work/vm-init status --json --config service-test.yml > status.json
jq -e '.schema_version == 1 and all(.modules[]; .status != "failed")' status.json
jq -e '.modules[] | select(.name == "dns") | .status == "ok" and .configuration_state == "in_sync"' status.json

# Foreign DNS drift is preserved; explicit restoration still verifies and rolls back on conflict.
cp /etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf /tmp/expected-dns.conf
printf '[Resolve]\nDNS=127.0.0.1:5354\n' > /etc/systemd/resolved.conf.d/zz-foreign.conf
# Activate the foreign setting before testing runtime drift. An unchanged
# apply intentionally leaves resolved running with its current configuration.
systemctl restart systemd-resolved
/work/vm-init apply --config service-test.yml --only dns --no-log > drift.log 2>&1
grep -q 'configuration drift' drift.log
if /work/vm-init status --config service-test.yml --only dns --no-log; then
  echo 'DNS drift unexpectedly passed status' >&2; exit 1
fi
if /work/vm-init apply --restore-config --config service-test.yml --only dns --no-log > rollback.log 2>&1; then
  cat rollback.log
  echo 'Unexpected DNS server was accepted' >&2
  exit 1
fi
cat rollback.log
grep -q 'Effective global DNS differs' rollback.log
grep -q 'Previous DNS configuration restored' rollback.log
if grep -q 'DNS now goes through dnsproxy' rollback.log; then echo 'Rolled-back DNS reported as successful' >&2; exit 1; fi
cmp /etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf /tmp/expected-dns.conf
rm /etc/systemd/resolved.conf.d/zz-foreign.conf
systemctl restart systemd-resolved
/work/vm-init status --config service-test.yml --only ufw,dns
printf 'Real firewall, DNS, confirmation and rollback checks passed.\n'

# An unchanged DNS apply must leave file metadata and service processes alone.
dns_before=$(stat -c '%i:%Y:%Z' /etc/systemd/system/dnsproxy.service)
dns_pid=$(systemctl show dnsproxy -p MainPID --value)
resolved_pid=$(systemctl show systemd-resolved -p MainPID --value)
/work/vm-init apply --config service-test.yml --only dns --no-upgrade --no-log > unchanged-dns.log
[[ "$(stat -c '%i:%Y:%Z' /etc/systemd/system/dnsproxy.service)" == "$dns_before" ]]
[[ "$(systemctl show dnsproxy -p MainPID --value)" == "$dns_pid" ]]
[[ "$(systemctl show systemd-resolved -p MainPID --value)" == "$resolved_pid" ]]
grep -q 'DNS configuration unchanged' unchanged-dns.log

# 4. Real fail2ban apply, unchanged PID/inode idempotency, runtime drift, and restoration.
cat > fail2ban-test.yml <<'YAML'
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 5
  backend: systemd
  banaction: ufw
  ignoreip: [127.0.0.1/8, '::1']
  jails: {sshd: {enabled: true}}
YAML
/work/vm-init apply --config fail2ban-test.yml --only fail2ban --no-log
/work/vm-init status --config fail2ban-test.yml --only fail2ban --no-log
fail2ban_pid=$(systemctl show fail2ban -p MainPID --value)
fail2ban_before=$(stat -c '%i:%Y:%Z' /etc/fail2ban/jail.d/vm-init.local)
/work/vm-init apply --config fail2ban-test.yml --only fail2ban --no-upgrade --no-log
[[ "$(systemctl show fail2ban -p MainPID --value)" == "$fail2ban_pid" ]]
[[ "$(stat -c '%i:%Y:%Z' /etc/fail2ban/jail.d/vm-init.local)" == "$fail2ban_before" ]]
fail2ban-client set sshd maxretry 9
/work/vm-init apply --config fail2ban-test.yml --only fail2ban --no-log > fail2ban-drift.log
grep -q 'configuration drift' fail2ban-drift.log
[[ "$(fail2ban-client get sshd maxretry)" == 9 ]]
/work/vm-init apply --restore-config --config fail2ban-test.yml --only fail2ban --no-log
[[ "$(fail2ban-client get sshd maxretry)" == 5 ]]
printf 'Configuration reconciliation service checks passed.\n'

# 5. Real multi-user shell apply, repeat idempotency, and root privilege-drop symlink protection.
useradd --create-home --shell /bin/bash vm-init-svc-1
useradd --create-home --shell /bin/bash vm-init-svc-2
useradd --create-home --shell /bin/bash vm-init-svc-untouched

cat > shell-test.yml <<'YAML'
users: [vm-init-svc-1, vm-init-svc-2]
shell:
  enabled: true
  default_shell: fish
  fisher: false
  tide: false
  zoxide: true
  direnv: false
  aliases: {ll: "ls -l", cat: bat}
YAML

/work/vm-init apply --config shell-test.yml --only shell --no-upgrade --no-log
for account in vm-init-svc-1 vm-init-svc-2; do
  [[ "$(getent passwd "$account" | cut -d: -f7)" == /usr/bin/fish ]]
  [[ "$(stat -c %U "/home/$account/.config/fish/conf.d/90-vm-init.fish")" == "$account" ]]
  stat -c '%i:%Y:%Z' "/home/$account/.config/fish/conf.d/90-vm-init.fish"
done > shell-before.txt
[[ "$(getent passwd vm-init-svc-untouched | cut -d: -f7)" == /bin/bash ]]

/work/vm-init apply --config shell-test.yml --only shell --no-upgrade --no-log > shell-second-pass.log
for account in vm-init-svc-1 vm-init-svc-2; do
  stat -c '%i:%Y:%Z' "/home/$account/.config/fish/conf.d/90-vm-init.fish"
done > shell-after.txt
cmp shell-before.txt shell-after.txt
if grep -q 'Start a new session' shell-second-pass.log; then
  echo 'Unchanged shell setup repeated a session reminder' >&2
  exit 1
fi

/work/vm-init status --json --config shell-test.yml --only shell > shell-status.json
jq -e '.schema_version == 1 and all(.modules[]; .status != "failed")' shell-status.json
jq -e '.modules[] | select(.name == "shell") | .status == "ok" and .configuration_state == "in_sync" and .changed == false' shell-status.json

# Replace vm-init-svc-2's conf.d with a symlink pointing at a root-owned protected directory.
mkdir -m 0755 /var/tmp/vm-init-protected
rm -r /home/vm-init-svc-2/.config/fish/conf.d
su -s /bin/sh vm-init-svc-2 -c 'ln -s /var/tmp/vm-init-protected /home/vm-init-svc-2/.config/fish/conf.d'
if /work/vm-init apply --restore-config --config shell-test.yml --only shell --user vm-init-svc-2 --no-upgrade --no-log > shell-symlink.log 2>&1; then
  cat shell-symlink.log >&2
  echo 'Shell setup unexpectedly wrote through a user symlink to a protected directory' >&2
  exit 1
fi
[[ "$(stat -c %U /var/tmp/vm-init-protected)" == root ]]
[[ ! -e /var/tmp/vm-init-protected/90-vm-init.fish ]]
printf 'Multi-user shell and symlink privilege-drop checks passed.\n'

# 6. Real declarative clean removal for dns, fail2ban, and ufw on live systemd.
cat > remove-test.yml <<'YAML'
ufw:
  enabled: false
fail2ban:
  enabled: false
dns:
  enabled: false
YAML
/work/vm-init apply --config remove-test.yml --only ufw,fail2ban,dns --no-log
if systemctl is-active --quiet dnsproxy; then echo 'dnsproxy still active after removal' >&2; exit 1; fi
[[ ! -e /etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf ]]
[[ ! -L /etc/resolv.conf ]]
grep -q '^192\.0\.2\.1 ' <<< "$(getent ahostsv4 example.com)"
if systemctl is-active --quiet fail2ban; then echo 'fail2ban still active after removal' >&2; exit 1; fi
[[ ! -e /etc/fail2ban/jail.d/vm-init.local ]]
grep -q 'Status: inactive' <<< "$(ufw status)"
/work/vm-init status --config remove-test.yml --only ufw,fail2ban,dns --no-log
printf 'Declarative clean removal service checks passed.\n'
