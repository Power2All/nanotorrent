#!/bin/sh
# The swarm lab: two headless NanoTorrents - one behind a NAT router - in a
# swarm with qBittorrent (libtorrent 2.1), Transmission 4 and two scripted
# libtorrent 2.0.11 peers, on Docker networks with no way out, every link
# given delay, jitter, loss and a rate cap.
#
#   tools/swarm-lab/lab.sh up            build NanoTorrent (debug), stage it,
#                                        start the lab; the first time it
#                                        pulls ~700 MB of images
#   tools/swarm-lab/lab.sh run [A..H,U]  from an empty swarm, run scenarios
#                                        (all by default); exit 1 on a FAIL
#   tools/swarm-lab/lab.sh down          stop it, delete everything it wrote,
#                                        remove the images `up` pulled
#
# A hybrid magnet in a mixed swarm with NAT and churn (A), v2-only (B), v1
# with the seed leaving (C), a corrupt peer found with v2 block hashes (D),
# required encryption applied live (E), uTP (F), PEX both ways (G), and DHT
# with no tracker (H), and UPnP (IGDv1 and IGDv2), NAT-PMP and PCP opening the
# router to the NATed NanoTorrent, over IPv4 and IPv6 (U). run.py says what
# each one checks.
#
# Needs Linux, Docker with Compose, patchelf, strip and curl. Everything is
# staged in target/swarm-lab.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
WORK=$ROOT/target/swarm-lab
IMAGES="ntlab-tools:latest qbittorrentofficial/qbittorrent-nox:latest lscr.io/linuxserver/transmission:latest python:3.12-slim-bookworm"

compose() { docker compose --project-directory "$WORK" -f "$WORK/compose.yaml" "$@"; }

# What the clients wrote, emptied from inside a container: some of it is root's.
wipe() {
  docker run --rm -v "$WORK:/w" ntlab-tools:latest sh -c \
    'rm -rf /w/share/* /w/qbt-dl/* /w/trans-dl/* /w/trans-config/* /w/qbt-config/qBittorrent/data /w/qbt-config/qBittorrent/cache'
  cp "$HERE/qBittorrent.conf" "$WORK/qbt-config/qBittorrent/config/qBittorrent.conf"
}

scripts() {
  cp "$HERE/tracker.py" "$HERE/ltd.py" "$HERE/igd.py" "$HERE/netem.sh" "$HERE/router.sh" "$HERE/nt.sh" "$WORK/lab/"
  cp "$HERE/compose.yaml" "$HERE/run.py" "$WORK/"
}

start() {
  compose up -d >/dev/null
  i=0
  until compose exec -T ctl sh -c 'curl -sf -o /dev/null http://10.77.0.30:8080/api/v2/app/version &&
      curl -sk -o /dev/null https://10.77.0.40:8080/ && curl -sk -o /dev/null https://10.77.1.40:8080/ &&
      curl -s -o /dev/null http://10.77.0.31:9091/transmission/rpc' 2>/dev/null; do
    i=$((i + 1))
    [ "$i" -lt 60 ] || { echo "the lab did not come up"; compose ps; exit 1; }
    sleep 2
  done
}

case "${1:-}" in
up)
  (cd "$ROOT" && cargo build --bin nanotorrent-gui)
  mkdir -p "$WORK/lab" "$WORK/share" "$WORK/qbt-dl" "$WORK/trans-dl" "$WORK/trans-config" \
    "$WORK/qbt-config/qBittorrent/config" "$WORK/nt/lib"
  if [ ! -f "$WORK/had-images" ]; then
    for i in $IMAGES; do
      if docker image inspect "$i" >/dev/null 2>&1; then echo "$i"; fi
    done > "$WORK/had-images"
  fi
  scripts
  cp "$HERE/qBittorrent.conf" "$WORK/qbt-config/qBittorrent/config/qBittorrent.conf"

  # NanoTorrent runs in a Debian container, so it brings the host's libraries
  # and loader along rather than depending on Debian's.
  cp "$ROOT/target/debug/nanotorrent-gui" "$WORK/nt/nanotorrent"
  strip --strip-debug "$WORK/nt/nanotorrent"
  for lib in $(ldd "$WORK/nt/nanotorrent" | awk '/=>/ {print $3} /ld-linux/ {print $1}'); do
    cp -L "$lib" "$WORK/nt/lib/"
  done
  patchelf --set-interpreter /nt/lib/ld-linux-x86-64.so.2 --force-rpath --set-rpath /nt/lib "$WORK/nt/nanotorrent"

  docker build -q -t ntlab-tools:latest - < "$HERE/Dockerfile" >/dev/null
  compose pull -q qbt trans
  start
  echo "lab up"
  ;;
run)
  shift
  [ -f "$WORK/nt/nanotorrent" ] || { echo "run 'lab.sh up' first"; exit 1; }
  compose down -t 5 >/dev/null 2>&1
  scripts
  wipe
  start
  # A guard on the whole run, over run.py's own per-wait limits and stall
  # check: every scenario together takes ~35 minutes.
  timeout --foreground "${LAB_TIMEOUT:-4800}" python3 -I -u "$WORK/run.py" "$@" ||
    { s=$?; [ "$s" -ne 124 ] || echo "the run went past ${LAB_TIMEOUT:-4800}s and was stopped"; exit "$s"; }
  ;;
down)
  [ -d "$WORK" ] || { echo "no lab"; exit 0; }
  compose down -v -t 5 >/dev/null 2>&1 || true
  had=$(cat "$WORK/had-images" 2>/dev/null || true)
  if docker image inspect ntlab-tools:latest >/dev/null 2>&1; then
    docker run --rm -v "$WORK:/w" ntlab-tools:latest sh -c 'rm -rf /w/* /w/.[!.]*' || true
  fi
  for i in $IMAGES; do
    if ! printf '%s\n' "$had" | grep -qx "$i"; then docker image rm "$i" >/dev/null 2>&1 || true; fi
  done
  rm -rf "$WORK"
  echo "lab down"
  ;;
*)
  sed -n '2,21p' "$0" | cut -c3-
  exit 2
  ;;
esac
