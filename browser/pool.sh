#!/usr/bin/env bash
# pool.sh -- the browser pool: one supervisor, instances started on demand.
#
# The plugin's service is one Chromium on 127.0.0.1:8090 shared by every session.
# `eidolon-browser --pool` fixes that: a tool call naming `instance: n` (n >= 2)
# asks it for a browser on 8093+n, it starts one, and it refuses rather than let
# the pool eat the machine's memory.
#
#   instance 1 -> 8090     the plugin's own service; never the pool's business
#   instance n -> 8093+n   (2 -> 8095) own Chromium, profile, cookies, page
#
# All instances answer to ~/.config/eidolon/browser.token, so a new instance
# number needs no new token and no new grant. The supervisor has its own:
# ~/.config/eidolon/browser-pool.token. Both are made on first run.
#
#   ./pool.sh start             the supervisor on 8094; no instances until asked
#   ./pool.sh start --count 4   ... and instances 2..5 now, warm
#   ./pool.sh status            what the supervisor says, instance by instance
#   ./pool.sh stop              release every instance; the supervisor stays up
#   ./pool.sh stop --all        ... and stop the supervisor
#
# Limits are the supervisor's, all optional (README, "Optional cap"):
#   EIDOLON_POOL_MAX 0 |  EIDOLON_POOL_MEM_PCT 70 |  EIDOLON_POOL_RESERVE_MB 2048
#   EIDOLON_POOL_IDLE_S 900 |  EIDOLON_POOL_SPAWN_PER_MIN 6

set -uo pipefail

# Whatever the package installed: never a pinned store path, and the nix wrapper is
# what sets EIDOLON_BROWSER_CHROME, so an instance must go through it.
resolve_bin() {
  [ -n "${EIDOLON_BROWSER_BIN:-}" ] && { echo "$EIDOLON_BROWSER_BIN"; return; }
  command -v eidolon-browser 2>/dev/null && return
  [ -x "$HOME/.nix-profile/bin/eidolon-browser" ] && { echo "$HOME/.nix-profile/bin/eidolon-browser"; return; }
  # otherwise the exe of an instance already running: by definition the packaged one
  local pid exe
  for port in 8090 8094 8095 8096 8097 8098; do
    pid=$(ss -ltnp 2>/dev/null | grep ":$port " | grep -oE 'pid=[0-9]+' | head -1 | cut -d= -f2)
    [ -n "$pid" ] || continue
    exe=$(readlink -f "/proc/$pid/exe" 2>/dev/null)
    [ -n "$exe" ] && { echo "$exe"; return; }
  done
  return 1
}

LOGDIR=${EIDOLON_POOL_LOGDIR:-/tmp/ebpool}
POOL_PORT=${EIDOLON_POOL_PORT:-8094}
TOKEN=${EIDOLON_POOL_TOKEN_FILE:-$HOME/.config/eidolon/browser-pool.token}
cmd=${1:-status}; shift || true

count=0
all=0
while [ $# -gt 0 ]; do
  case "$1" in
    --count) count=${2:-0}; shift 2 ;;
    --all) all=1; shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

alive() { curl -s -m 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$1/health" 2>/dev/null | grep -q 200; }
pool_up() { alive "$POOL_PORT"; }

auth() { printf 'Authorization: Bearer %s' "$(cat "$TOKEN" 2>/dev/null)"; }

post() { curl -s -m 300 -H "$(auth)" -H 'content-type: application/json' -d "$2" "http://127.0.0.1:$POOL_PORT/$1"; }

ensure_supervisor() {
  if pool_up; then echo "supervisor already on $POOL_PORT"; return 0; fi
  local bin
  bin=$(resolve_bin) || { echo "no eidolon-browser found: set EIDOLON_BROWSER_BIN, or put it on PATH" >&2; return 1; }
  [ -x "$bin" ] || { echo "browser service binary not executable: $bin" >&2; return 1; }
  mkdir -p "$LOGDIR"
  setsid nohup "$bin" --pool >"$LOGDIR/pool.log" 2>&1 &
  local pid=$!
  echo "$pid" >"$LOGDIR/pool.pid"
  for _ in $(seq 1 40); do
    pool_up && { echo "supervisor started on $POOL_PORT (pid $pid, binary $bin)"; return 0; }
    sleep 0.25
  done
  echo "supervisor did not answer on $POOL_PORT -- see $LOGDIR/pool.log" >&2
  tail -5 "$LOGDIR/pool.log" >&2 2>/dev/null
  return 1
}

case "$cmd" in
  start)
    ensure_supervisor || exit 1
    if [ "$count" -gt 0 ]; then
      for i in $(seq 2 $((count + 1))); do
        out=$(post ensure "{\"instance\":$i}")
        echo "instance $i: $out"
      done
    fi
    ;;
  status)
    if ! pool_up; then
      echo "supervisor: dead on $POOL_PORT (start it with $0 start)"
      exit 1
    fi
    echo "supervisor: alive on $POOL_PORT"
    curl -s -H "$(auth)" "http://127.0.0.1:$POOL_PORT/usage" | python3 -m json.tool 2>/dev/null ||
      curl -s -H "$(auth)" "http://127.0.0.1:$POOL_PORT/usage"
    ;;
  stop)
    if pool_up; then
      for i in $(seq 2 64); do
        post release "{\"instance\":$i}" >/dev/null
      done
      echo "released every instance; the supervisor is still up on $POOL_PORT"
    else
      echo "supervisor: not running on $POOL_PORT"
    fi
    if [ "$all" = 1 ]; then
      pid=$(cat "$LOGDIR/pool.pid" 2>/dev/null || true)
      if [ -z "${pid:-}" ]; then
        pid=$(ss -ltnp 2>/dev/null | grep ":$POOL_PORT " | grep -oE 'pid=[0-9]+' | head -1 | cut -d= -f2)
      fi
      if [ -n "${pid:-}" ]; then kill "$pid" 2>/dev/null && echo "stopped supervisor (pid $pid)"; fi
    fi
    ;;
  *) echo "usage: $0 start [--count N] | status | stop [--all]" >&2; exit 2 ;;
esac
