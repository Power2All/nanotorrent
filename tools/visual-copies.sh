#!/usr/bin/env bash
# Two copies of NanoTorrent on one profile, for the Visual check workflow
# (.github/workflows/visual.yml). Headless, so no display is needed; the web
# interface is how it looks inside. Checks:
#
# * a second launch hands its magnet link to the running copy and exits,
#   rather than starting a second session on the same profile;
# * a copy started the way "Restart now" starts one (NANOTORRENT_RESTARTED)
#   waits while the old copy is still running, and takes over once it is gone.
#
# Expects the profile's web interface on: WEB_URL, WEB_USER, WEB_PASS. G is
# the program. Logs go to copies/. Exits 1 if any check failed.

set -u
G=${G:-./target/release/nanotorrent-gui}
failed=0
check() {
  if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; failed=1; fi
}
up() { curl -s -f -o /dev/null -u "$WEB_USER:$WEB_PASS" "${WEB_URL}api/session"; }
wait_up() { for _ in $(seq "$1"); do up && return 0; sleep 1; done; return 1; }
alive() { kill -0 "$1" 2>/dev/null; }
# One copy, by its pid: on Windows the pid bash has is its own, and taskkill
# wants the Windows one.
stop() {
  if [ -e "/proc/$1/winpid" ]; then
    taskkill //F //PID "$(cat "/proc/$1/winpid")" > /dev/null
  else
    kill "$1"
  fi
}
gone_within() { for _ in $(seq "$2"); do alive "$1" || return 0; sleep 1; done; return 1; }

# The step before stops its copy with a signal, and a copy takes a few
# seconds to shut down: until it has, this profile is still taken and a new
# copy would refuse to start. Its local port (src/ipc) is the profile's lock.
taken() { (exec 3<>/dev/tcp/127.0.0.1/37549) 2>/dev/null; }
for _ in $(seq 60); do taken || break; sleep 1; done
# Still taken a minute on: the copy the browser step stopped - with its window
# and web interface - did not stop when asked. That is a bug (a logout sends
# the same signal): fail, say which, and clear it so these checks still run.
if taken; then
  check 1 "the previous step's copy stopped when asked"
  ps -A -o pid,ppid,stat,etime,command 2>/dev/null | grep -i '[n]anotorrent' || tasklist 2>/dev/null | grep -i nanotorrent
  if [ "$(uname -s)" = Linux ]; then ss -ltnp 2>/dev/null | grep 37549; fi
  if command -v lsof > /dev/null; then lsof -nP -iTCP:37549 -sTCP:LISTEN 2>/dev/null; fi
  pkill -9 -f nanotorrent-gui 2>/dev/null || taskkill //F //IM nanotorrent-gui.exe > /dev/null 2>&1 || true
  for _ in $(seq 10); do taken || break; sleep 1; done
fi

mkdir -p copies
"$G" --headless > copies/first.log 2>&1 &
first=$!
wait_up 60
check $? "the first copy is up"

# --- a second launch hands over ---
hash=0123456789abcdef0123456789abcdef01234567
"$G" "magnet:?xt=urn:btih:$hash&dn=handoff-check" > copies/second.log 2>&1 &
second=$!
gone_within "$second" 30
check $? "a second launch exits"
got=1
for _ in $(seq 20); do
  if curl -s -u "$WEB_USER:$WEB_PASS" "${WEB_URL}api/torrents" | grep -qi "$hash"; then got=0; break; fi
  sleep 1
done
check $got "the running copy got the second launch's magnet link"

# --- a restart waits for the old copy, then takes over ---
NANOTORRENT_RESTARTED=1 "$G" --headless > copies/restarted.log 2>&1 &
restarted=$!
sleep 5
alive "$restarted"
check $? "a restarted copy waits while the old one runs"
stop "$first"
gone_within "$first" 60
check $? "the old copy stops"
wait_up 90 && alive "$restarted"
check $? "the restarted copy takes over"
stop "$restarted" || true
gone_within "$restarted" 60 || true

if grep -l "panicked at" copies/*.log; then
  check 1 "no copy panicked"
fi
exit $failed
