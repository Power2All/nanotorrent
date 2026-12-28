#!/bin/sh
# NanoTorrent --headless, portable, from the staged binary in /ntsrc.
set -e
/lab/netem.sh
if [ -n "$ROUTE_VIA" ]; then
  ip route replace default via "$ROUTE_VIA"
fi
if [ -n "$ROUTE_VIA6" ]; then
  ip -6 route replace default via "$ROUTE_VIA6"
fi
rm -rf /nt && cp -a /ntsrc /nt && touch /nt/portable.txt && mkdir -p /data
N=/nt/nanotorrent
for kv in "dht off" "lsd off" "pex on" "check-updates off" "geoip off" \
          "listen-port 6881" "save-path /data" "skip-add-dialog true" \
          "web-enabled true" "web-bind 0.0.0.0" "web-port 8080" "web-username lab" \
          "web-qbittorrent-api true" "web-tls-mode self-signed" "web-auth-max-failures 0" \
          "active-limit 0" "active-downloads 0" "active-seeds 0" "upnp off"; do
  # No queue limits, as the lab's qBittorrent: with them the sixth seed of a
  # run is queued, and a scenario's only source stops serving.
  # shellcheck disable=SC2086
  $N --set $kv >/dev/null
done
printf lab-password | $N --set-web-password >/dev/null
exec $N --headless --log-level "${NT_LOG:-info}"
