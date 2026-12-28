#!/bin/sh
# Internet-ish links on every interface of this network namespace: delay with
# jitter, a little loss, and a rate cap. Applied to what leaves, so a path
# between two peers gets it twice.
for dev in $(ip -o link show | awk -F': ' '$2 ~ /^eth/ {sub(/@.*/, "", $2); print $2}'); do
  tc qdisc replace dev "$dev" root netem delay 25ms 10ms distribution normal loss 0.3% rate 40mbit
done
tc qdisc show | grep netem
