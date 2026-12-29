#!/bin/bash
# All that is compared on Linux: all.sh SEND_TRIAL SECONDS, with WIREGUARD_GO set.
set -e
here=$(dirname "$0") trial=$1 seconds=$2
sysctl -qw net.core.rmem_max=8388608 net.core.wmem_max=8388608
run() {
  echo; echo "=== $1"; shift
  rm -f /tmp/wireguard-of-a
  bash "$here/net.sh" $1 $2 $3
  export WIREGUARD=$(cat /tmp/wireguard-of-a 2>/dev/null)
  if [ $2 = none ]; then from=192.0.2.1 to=192.0.2.65; else from=192.0.2.129 to=192.0.2.130; fi
  ip netns exec a "$trial" $from:0 $to:7000 $seconds b
}
run "local network, 1 Gbit/s" 1gbit none none
run "Tailscale's WireGuard over 1 Gbit/s" 1gbit go none
run "Tailscale's WireGuard over 2.5 Gbit/s" 2500mbit go none
run "Tailscale's WireGuard, as fast as it goes" none go none
run "local network, as fast as it goes" none none none
run "the kernel's WireGuard over 1 Gbit/s" 1gbit kernel none
run "1 Gbit/s, then a router with 64 kB in front of 100 Mbit/s" 1gbit none 65536
run "the same through Tailscale's WireGuard" 1gbit go 65536
run "1 Gbit/s, then a router with 32 kB in front of 100 Mbit/s" 1gbit none 32768
run "the same through Tailscale's WireGuard" 1gbit go 32768
echo finished
