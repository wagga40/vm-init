#!/usr/bin/env bash
# One renderer owns the live line. Commands, pipes and JSON keep their
# original data streams. ASCII record and group separators mark transient
# updates and prompts inside this private pipe.
vm_display_start() {
  [[ -t 1 && ${VM_INIT_DISPLAY:-0} != 1 ]] || return 0
  local arg
  for arg in "$@"; do [[ "$arg" != --json ]] || return 0; done
  command -v python3 >/dev/null || return 0
  local dir
  dir=$(mktemp -d) || return 1
  mkfifo "$dir/display" || { rmdir "$dir"; return 1; }
  VM_INIT_DISPLAY=1
  vm_render < "$dir/display" &
  exec > "$dir/display" 2>&1
  rm -f "$dir/display"
  rmdir "$dir"
}

vm_progress_mode() {
  VM_INIT_LIVE=0
  if [[ ${VM_INIT_DISPLAY:-0} == 1 && ${VM_INIT_PROGRESS:-auto} == auto &&
        ${TERM:-dumb} != dumb && -z ${NO_COLOR:-} && ${VM_INIT_NO_COLOR:-0} != 1 ]]; then
    VM_INIT_LIVE=1
  fi
}

vm_render() {
  # Python is already a configuration prerequisite. Keep this inline so
  # release bundles can run without any sibling files or pip packages.
  python3 -u -c "$(cat <<'PY'
import os, re, signal, sys, unicodedata

signal.signal(signal.SIGINT, signal.SIG_IGN)
sgr = re.compile(r'\x1b\[[0-9;]*m')
tokens = re.compile(r'\x1b\[[0-9;]*m|.', re.S)
prefix = re.compile(r'^(\s*(?:(?:\[[^\]]{1,4}\]|==>|[▶✔○▲✘ℹ•↑✓✗]|[0-9]+\.|-)\s+)?)(.*)')
columns = re.compile(r'^(\S.+? {2,})(\S.*)')
write = sys.stdout.write

def cell(c):
    if len(c) > 1 or unicodedata.combining(c) or unicodedata.category(c) in ('Cf','Mn'):
        return 0
    return 2 if unicodedata.east_asian_width(c) in 'WF' else 1

def size(s):
    return sum(map(cell, tokens.findall(s)))

def cut(s, width, minimum=0):
    used = last = 0
    for m in tokens.finditer(s):
        c = m.group()
        if used + cell(c) > width:
            return last or m.start() or m.end()
        if c == ' ' and used > minimum:
            last = m.start()
        used += cell(c)
    return len(s)

def paragraph(s, width):
    if size(s) <= width:
        return s
    plain = sgr.sub('', s)
    if re.fullmatch(r'[-─]+',plain):
        return plain[:width]
    # Keep copyable shell commands intact even with long, escaped paths.
    if plain.lstrip().startswith("sudo ") and "$'" not in plain:
        out = []
        while size(plain) > width:
            n = cut(plain,width-1,len(plain)-len(plain.lstrip()))
            while n and plain[n-1] == '\\':
                n -= 1
            if n == 0:
                break
            if plain[n:n+1] == ' ' and size(plain[:n])+2 <= width:
                n += 1
            out.append(plain[:n]+'\\')
            plain = plain[n:]
        return '\n'.join(out+[plain])
    leader, body = prefix.match(plain).groups()
    indent = min(size(leader), max(0, width-12))
    cols = columns.match(body)
    if cols and len(cols[1]) >= 46 and len(leader) == 2:
        # Long action aliases get their own line on narrow screens.
        return paragraph(leader+cols[1].rstrip(),width)+'\n'+paragraph('    '+cols[2],width)
    if cols and len(cols[1]) > width//2:
        s = re.sub(r'(?<=\S) {2,}', '  ', s)
    if cols and size(cols[1])+indent <= width//2:
        indent += size(cols[1])
    elif body.startswith('-') or (cols and leader and len(cols[1]) > 25):
        indent += 2
    if len(leader) > indent:
        s = s.lstrip()
    out = []
    pad = ''
    while s:
        n = cut(s, width-len(pad), 0 if pad else indent)
        out.append(pad+s[:n].rstrip())
        s = s[n:].lstrip()
        pad = ' '*min(indent, max(0, width-8))
    return '\n'.join(out)

live = False
for raw in sys.stdin.buffer:
    line = raw.decode('utf-8','replace').rstrip('\n').expandtabs(4)
    line = re.sub(r'\x1b(?!\[[0-9;]*m)|[\x00-\x1a\x1c\x1f\x7f]', '', line)
    try:
        width = max(8, (os.get_terminal_size(1).columns or 80)-1)
    except OSError:
        width = 79
    if live:
        write('\r\x1b[2K')
        live = False
    if line.startswith('\x1e'):
        line = line[1:]
        if line:
            if size(line) > width:
                line = line[:cut(line,width-1)].rstrip()+'…'
            write(line)
            live = True
    elif line.startswith('\x1d'):
        write(paragraph(line[1:],width))
    else:
        write(paragraph(line,width)+'\n')
if live:
    write('\r\x1b[2K')
PY
)"
}

progress_clear() {
  if [[ ${VM_INIT_LIVE:-0} == 1 ]]; then printf '\036\n' >&2; fi
}

progress_tick() {
  local label="$1" elapsed="$2" dir="$3" phase='' percent='' file bytes total speed
  local module="${VM_INIT_CURRENT_MODULE:-}" elapsed_label
  elapsed_label=$(format_duration "$((elapsed/1000))")
  if [[ -s "$dir/phase" ]]; then
    label=$(<"$dir/phase")
  elif [[ -s "$dir/apt" ]]; then
    phase=$(tail -n 1 "$dir/apt")
    if [[ "$phase" =~ ^(pmstatus|dlstatus):([^:]*):([0-9]+)([.][0-9]+)?: ]]; then
      percent=${BASH_REMATCH[3]}
      if [[ ${BASH_REMATCH[1]} == dlstatus ]]; then label='Fetching packages'
      else label="Installing ${BASH_REMATCH[2]}"; fi
    fi
  elif [[ -s "$dir/file" ]]; then
    file=$(<"$dir/file")
    if [[ -f "$file" ]]; then
      bytes=$(wc -c < "$file")
      total=$(awk 'tolower($1)=="content-length:"{n=$2+0} /^HTTP\//{n=0} END{print n+0}' "$dir/headers" 2>/dev/null || echo 0)
      speed=$((bytes*1000/(elapsed+1)))
      label="$((bytes/1024)) KiB · $((speed/1024)) KiB/s"
      if (( total > 0 && bytes <= total )); then
        percent=$((100*bytes/total))
        label+=" · $((total/1024)) KiB total"
        if (( speed > 0 )); then label+=" · ETA $(format_duration "$(((total-bytes)/speed))")"; fi
      fi
    fi
  fi
  if [[ -n "$percent" && "$percent" -le 100 ]]; then
    local bar='##########----------' filled=$((percent/10))
    label="[${bar:10-filled:10}] $percent% $label"
  fi
  if [[ -f "${VM_INIT_STATE_DIR:-}/firewall-pending" && -f "${VM_INIT_STATE_DIR:-}/firewall-deadline" ]]; then
    local deadline
    deadline=$(<"$VM_INIT_STATE_DIR/firewall-deadline")
    if [[ "$deadline" =~ ^[0-9]+$ ]]; then
      local seconds=$((deadline-$(date +%s)))
      label="SSH confirmation $((seconds>0 ? seconds : 0))s · $label"
    fi
  fi
  if [[ ${VM_INIT_LIVE:-0} == 1 ]]; then
    local spinner="|/-\\" count=''
    if [[ -n "$module" && ${VM_INIT_TOTAL_MODULES:-0} -gt 0 ]]; then
      count="$((VM_INIT_MODULE_INDEX-1))/$VM_INIT_TOTAL_MODULES done · $module · "
    fi
    printf '\036  %s %s · %s%s\n' "${spinner:(elapsed/500)%4:1}" "$elapsed_label" "$count" "$label" >&2
  else
    log_info "Still working ($elapsed_label) · ${module:+$module · }$label" >&2
  fi
}

# Render progress only to the terminal. Store plain, unwrapped output in
# logs, independent of the screen width and color preferences.
vm_log_filter() {
  LC_ALL=C sed -E $'/^\036/d;s/^\035//;s/\033\\[[0-9;]*m//g;s/\r//g' | redact_output
}
