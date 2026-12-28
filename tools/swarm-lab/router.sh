#!/bin/sh
# A home router: the lan gets out to the wan under the router's address, and
# nothing from the wan gets in unless it answers something from inside.
set -e
WAN=$(ip -o -4 addr show | awk '$4 ~ /^10\.77\.0\./ {print $2}')
LAN=$(ip -o -4 addr show | awk '$4 ~ /^10\.77\.1\./ {print $2}')
iptables -t nat -A POSTROUTING -s 10.77.1.0/24 -o "$WAN" -j MASQUERADE
iptables -A FORWARD -i "$WAN" -o "$LAN" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
iptables -A FORWARD -i "$WAN" -o "$LAN" -j DROP
iptables -A FORWARD -i "$LAN" -o "$WAN" -j ACCEPT
# IPv6: no NAT - every lan host has its own address - but the same firewall.
ip6tables -A FORWARD -i "$WAN" -o "$LAN" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
ip6tables -A FORWARD -i "$WAN" -o "$LAN" -j DROP
ip6tables -A FORWARD -i "$LAN" -o "$WAN" -j ACCEPT
echo "router: lan $LAN -> wan $WAN"
/lab/netem.sh
# A port-mapping gateway on the lan side (UPnP, NAT-PMP or PCP), as on most
# home routers. It opens only what a client asks it to; the NanoTorrents here
# keep the switch off until U.
python3 -u /lab/igd.py &
exec sleep infinity
