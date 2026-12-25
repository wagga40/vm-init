#!/usr/bin/env bats

setup() {
  load '../test_helper.bash'
  make_test_tmpdir
}

teardown() { cleanup_test_tmpdir; }

@test "help and long warnings fit narrow terminals with hanging indents" {
  python3 - <<'PY'
import os, pty, subprocess, re, fcntl, termios, struct, unicodedata
for width in (40,60,80,120,160):
    for cmd in ([os.environ["VM_INIT_SH"], "help"],
                ["bash","scripts/install.sh","--help"],
                [os.environ["VM_INIT_SH"],"repair","dns","--help"]):
        master,slave=pty.openpty()
        fcntl.ioctl(slave,termios.TIOCSWINSZ,struct.pack("HHHH",24,width,0,0))
        proc=subprocess.Popen(cmd,cwd=os.environ["VM_INIT_REPO_ROOT"],stdout=slave,stderr=slave,
                              env=dict(os.environ,TERM='xterm-256color',LANG='C.UTF-8'))
        os.close(slave)
        data=b""
        while True:
            try: block=os.read(master,65536)
            except OSError: break
            if not block: break
            data+=block
        os.close(master)
        assert proc.wait(timeout=5)==0
        lines=re.sub(r"\x1b\[[\d;]*m","",data.decode()).splitlines()
        assert 'Usage:' in '\n'.join(lines)
        for line in lines:
            assert sum(2 if unicodedata.east_asian_width(c) in 'WF' else 1 for c in line)<=width,(width,line)
PY
}

@test "plain progress is pipe-safe and preserves preview results" {
  echo 'apt: {enabled: true, packages: {}}' > "$TEST_TMPDIR/test.yml"
  run "$VM_INIT_SH" plan --config "$TEST_TMPDIR/test.yml" --progress plain
  [ "$status" -eq 0 ]
  [[ "$output" == *'planned: 1'* && "$output" != *$'\033'* && "$output" != *$'\r'* ]]
}

@test "invalid progress mode is diagnosed" {
  run "$VM_INIT_SH" plan --progress invalid
  [ "$status" -ne 0 ]
  [[ "$output" == *auto*plain*off* ]]
}

@test "a resized SSH terminal keeps warning text aligned and clears a live row before the next message" {
  python3 - <<'PY'
import os, pty, subprocess, re, fcntl, termios, struct, select
master, slave = pty.openpty()
def resize(cols):
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH',24,cols,0,0))
resize(100)
cmd = r'''
source "$VM_INIT_COMMON_SH"
vm_display_start
VM_INIT_LIVE=1
log_warn "Initial width allows this warning to fit on one line."
read -r -t 4 answer || exit 1
log_warn "The very long warning should stay aligned on a narrow terminal window."
run_quiet sleep .8
log_ok "Done"
print_kv 'Path' 'config\new\test'
'''
p = subprocess.Popen(['bash','-c',cmd], stdin=subprocess.PIPE, stdout=slave, stderr=slave,
                     env=dict(os.environ,TERM='xterm-256color',LANG='C.UTF-8',VM_INIT_FORCE_COLOR='1'))
assert select.select([master],[],[],5)[0]
data=os.read(master,65536)
resize(34)
os.close(slave)
p.stdin.write(b"ok\n")
p.stdin.close()
while True:
    assert select.select([master],[],[],5)[0]
    try: block=os.read(master,65536)
    except OSError: break
    if not block: break
    data+=block
os.close(master)
assert p.wait(timeout=5)==0, data
text=re.sub(r'\x1b\[[\d;]*m','',data.decode()).replace('\r\n','\n')
assert 'one line.\n' in text and 'sleep\r\x1b[2K' in text, text
assert '\n    ' in text.split('warning should')[1].split('window.')[0], text
assert r'config\new\test' in text, text
PY
}
