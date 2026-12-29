#!/bin/bash
# Two networks, a and b, with a router between them, which only this script knows.
#   net.sh RATE WIREGUARD BUFFER
# RATE: of the line from a to the router, or none. WIREGUARD: kernel, go or none,
# between a and b. BUFFER: bytes that wait in the router for a line of 100 Mbit/s
# to b, or none for one that is as fast as it goes.
set -e
rate=$1 wireguard=$2 buffer=$3
for n in a r b; do ip netns del $n 2>/dev/null || true; done
pkill -x wireguard-go || true
sleep .5
for n in a r b; do ip netns add $n; ip -n $n link set lo up; done
ip link add va netns a type veth peer name ra netns r
ip link add vb netns b type veth peer name rb netns r
ip -n a addr add 192.0.2.1/26 dev va; ip -n r addr add 192.0.2.2/26 dev ra
ip -n b addr add 192.0.2.65/26 dev vb; ip -n r addr add 192.0.2.66/26 dev rb
ip -n a link set va up; ip -n b link set vb up; ip -n r link set ra up; ip -n r link set rb up
ip -n a route add default via 192.0.2.2; ip -n b route add default via 192.0.2.66
ip netns exec r sysctl -qw net.ipv4.ip_forward=1
# A card gets the packets of UDP cut by the system: the slower of the two ways.
ip netns exec a ethtool -K va tx-udp-segmentation off gso off > /dev/null
# With so small a burst, tbf cuts what comes in one call before it lets it go, and
# the packets follow each other as on a line.
[ "$rate" = none ] || ip netns exec a tc qdisc add dev va root tbf rate $rate burst 3000 limit 10000000
[ "$buffer" = none ] || ip netns exec r tc qdisc add dev rb root tbf rate 100mbit burst 3000 limit $buffer
if [ "$wireguard" != none ]; then
  umask 77; wg genkey > /tmp/ka; wg genkey > /tmp/kb
  for n in a b; do
    if [ "$wireguard" = kernel ]; then ip -n $n link add wg$n type wireguard
    else ip netns exec $n env LOG_LEVEL=error "$WIREGUARD_GO" wg$n > /dev/null 2>&1; sleep .5; fi
  done
  ip netns exec a wg set wga listen-port 4001 private-key /tmp/ka peer "$(wg pubkey < /tmp/kb)" allowed-ips 192.0.2.128/25 endpoint 192.0.2.65:4001
  ip netns exec b wg set wgb listen-port 4001 private-key /tmp/kb peer "$(wg pubkey < /tmp/ka)" allowed-ips 192.0.2.128/25 endpoint 192.0.2.1:4001
  ip -n a addr add 192.0.2.129/25 dev wga; ip -n b addr add 192.0.2.130/25 dev wgb
  for n in a b; do ip -n $n link set wg$n mtu 1280 up; done
  ip netns exec a ping -c 3 -i 0.2 -q 192.0.2.130 > /dev/null
  # The end of a was started first.
  pgrep -o -x wireguard-go > /tmp/wireguard-of-a || true
fi
ip netns exec a ping -c 3 -i 0.2 -q 192.0.2.65 > /dev/null
