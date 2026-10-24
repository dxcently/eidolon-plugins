#!/usr/bin/env bash
# pool.sh — run a pool of eidolon-browser instances so browser_* work in parallel.
#
# The browser plugin's service is one Chromium on 127.0.0.1:8090 shared by every session:
# one page for the whole machine. The service itself is already per-instance configurable
# (EIDOLON_SERVICE_PORT, EIDOLON_BROWSER_TOKEN_FILE), so a pool needs no rebuild -- and the
# patched tools in ~/.config/eidolon/plugins/browser/tools take an `instance` argument that
# maps to these ports:
#
#   instance 1 -> 8090  ~/.config/eidolon/browser.token      (the shared harness browser)
#   instance 2 -> 8095  ~/.config/eidolon/browser-2.token
#   instance 3 -> 8096  ~/.config/eidolon/browser-3.token
#   instance 4 -> 8097  ~/.config/eidolon/browser-4.token
#   instance 5 -> 8098  ~/.config/eidolon/browser-5.token
#
# Usage
#   ./pool.sh start            # instances 2..5
#   ./pool.sh start --count 3  # instances 2..3
#   ./pool.sh status
#   ./pool.sh stop
#
# Each instance has its own Chromium profile, cookie jar and page, which is what makes two
# agents able to look at two sites at once. 8091-8093 are left alone: other plugin services
# (coordinator et al) already hold them.
set -uo pipefail

# Which binary? Whatever the package actually installed -- never a pinned store path, which
# changes on every plugin update. The nix wrapper is what sets EIDOLON_BROWSER_CHROME to the
# chromium the package ships, so an instance must be launched through it, not around it.
resolve_bin() {
  [ -n "${EIDOLON_BROWSER_BIN:-}" ] && { echo "$EIDOLON_BROWSER_BIN"; return; }
  command -v eidolon-browser 2>/dev/null && return
  [ -x "$HOME/.nix-profile/bin/eidolon-browser" ] && { echo "$HOME/.nix-profile/bin/eidolon-browser"; return; }
  # fall back to the exe of an instance already running: that is, by definition, the
  # packaged one this machine is using
  local pid exe
  for port in 8090 8095 8096 8097 8098; do
    pid=$(ss -ltnp 2>/dev/null | grep ":$port " | grep -oE 'pid=[0-9]+' | head -1 | cut -d= -f2)
    [ -n "$pid" ] || continue
    exe=$(readlink -f "/proc/$pid/exe" 2>/dev/null)
    [ -n "$exe" ] && { echo "$exe"; return; }
  done
  return 1
}
BIN=$(resolve_bin) || { echo "no eidolon-browser found: set EIDOLON_BROWSER_BIN, or put it on PATH" >&2; exit 1; }
LOGDIR=/tmp/ebpool
count=4
cmd=${1:-status}; shift || true
while [ $# -gt 0 ]; do
  case "$1" in
    --count) count=${2:-4}; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

port_for(){ echo $((8093 + $1)); }         # instance 2 -> 8095
tok_for(){  echo "$HOME/.config/eidolon/browser-$1.token"; }

alive(){ curl -s -m 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$1/health" 2>/dev/null | grep -q 200; }

case "$cmd" in
  start)
    [ -x "$BIN" ] || { echo "browser service binary not executable: $BIN" >&2; exit 1; }
    echo "binary: $BIN"
    mkdir -p "$LOGDIR"
    for i in $(seq 2 $((count + 1))); do
      p=$(port_for "$i"); t=$(tok_for "$i")
      if alive "$p"; then echo "instance $i on $p already alive"; continue; fi
      EIDOLON_SERVICE_PORT="$p" EIDOLON_BROWSER_TOKEN_FILE="$t" \
        setsid nohup "$BIN" >"$LOGDIR/instance-$i.log" 2>&1 &
      sleep 3
      if alive "$p"; then echo "instance $i started on $p (token $t)"; else echo "instance $i FAILED on $p — see $LOGDIR/instance-$i.log"; fi
    done
    ;;
  status)
    for i in 1 2 3 4 5; do
      p=$(port_for "$i"); [ "$i" = 1 ] && p=8090
      t=$(tok_for "$i"); [ "$i" = 1 ] && t="$HOME/.config/eidolon/browser.token"
      printf 'instance %s  port %-5s %-8s token %s\n' "$i" "$p" "$(alive "$p" && echo alive || echo dead)" "$([ -f "$t" ] && echo present || echo missing)"
    done
    ;;
  stop)
    n=0
    for i in 2 3 4 5; do
      p=$(port_for "$i")
      pid=$(ss -ltnp 2>/dev/null | grep ":$p " | grep -oE 'pid=[0-9]+' | head -1 | cut -d= -f2)
      if [ -n "$pid" ]; then kill "$pid" 2>/dev/null && { echo "stopped instance $i (pid $pid)"; n=$((n+1)); }; fi
    done
    echo "stopped $n instance(s); instance 1 (the harness browser) is left running"
    ;;
  *) echo "usage: $0 start [--count N] | status | stop" >&2; exit 2 ;;
esac
