#!/usr/bin/env bash
# A client and a server on separate networks with a router of the Linux kernel between them:
# smaller MTUs, IPv6, a full bottleneck, TCP next to it and a rate that changes. Everything is in network namespaces
# of its own. Needs root, iptables, ethtool and the sch_netem and sch_tbf modules:
#
#   cargo build --release -p velark-native --example path
#   sudo crates/velark-native/tests/paths.sh target/release/examples/path
set -euo pipefail
path=$(realpath "$1")
only=${2:-}
logs=$(mktemp -d)
bad=0
at() { ip netns exec "velark-$1" "${@:2}"; }
clean() {
  # Bash would announce every server that ends here.
  jobs -p | xargs -r kill 2>/dev/null || true
  wait 2>/dev/null || true
  for one in c r s; do
    ip netns pids "velark-$one" 2>/dev/null | xargs -r kill 2>/dev/null || true
    ip netns del "velark-$one" 2>/dev/null || true
  done
}
trap 'clean; rm -r "$logs"' EXIT

# The MTU of the way between router and server is $1.
start() {
  clean
  for one in c r s; do
    ip netns add "velark-$one"
    at $one sysctl -qw net.ipv6.conf.all.accept_dad=0 net.ipv6.conf.default.accept_dad=0
    at $one ip link set lo up
  done
  ip link add out netns velark-c type veth peer name left netns velark-r
  ip link add out netns velark-s type veth peer name right netns velark-r
  for end in "c out 10.9.1.2/24 fd09:1::2/64" "r left 10.9.1.1/24 fd09:1::1/64" \
    "r right 10.9.2.1/24 fd09:2::1/64" "s out 10.9.2.2/24 fd09:2::2/64"; do
    read -r one dev v4 v6 <<<"$end"
    # As on a cable: one packet at a time, none larger than the MTU.
    at $one ethtool -K $dev tso off gso off gro off tx off rx off >/dev/null 2>&1 || true
    at $one ip addr add $v4 dev $dev
    at $one ip addr add $v6 dev $dev nodad
    at $one ip link set $dev up
  done
  at r sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
  at c ip route add default via 10.9.1.1
  at c ip route add default via fd09:1::1
  at s ip route add default via 10.9.2.1
  at s ip route add default via fd09:2::1
  mtu "$1"
}
mtu() {
  at r ip link set right mtu "$1"
  at s ip link set out mtu "$1"
}
# The router says nothing about packets that are too large.
mute() {
  at r iptables -A OUTPUT -p icmp -j DROP
  at r ip6tables -A OUTPUT -p icmpv6 --icmpv6-type packet-too-big -j DROP
}
# Rate in Mbit/s, queue in ms, round trip in ms, loss in %.
bottleneck() {
  at r tc qdisc add dev right root handle 1: tbf rate "$1mbit" burst 5kb latency "$2ms"
  at c tc qdisc add dev out root netem delay "$(($3 / 2))ms" loss "$4%" limit 100000
  at s tc qdisc add dev out root netem delay "$(($3 / 2))ms" limit 100000
}
listen() {
  at s "$path" server "$1" > "$logs/server" 2>&1 &
  for _ in $(seq 50); do
    grep -q "^key " "$logs/server" && break
    sleep 0.1
  done
  key=$(sed -n 's/^key //p' "$logs/server")
}
# Mean of column $2 of log $1, from second $3 to $4.
mean() { awk -v c="$2" -v a="$3" -v b="$4" '$1+0>=a && $1+0<=b {s+=$c; n++} END {printf "%.1f", n ? s/n : 0}' "$logs/$1"; }
# $1 what, $2 value, $3 least, $4 most
expect() {
  if awk -v v="$2" -v a="$3" -v b="$4" 'BEGIN {exit !(v>=a && v<=b)}'; then
    echo "   $1: $2"
  else
    echo "   $1: $2, NOT in $3 to $4"; bad=1
  fi
}
wanted() { [ -z "$only" ] || [[ $1 == *"$only"* ]] && echo "== $1"; }

for case in "1500 10.9.2.2 1421 1452" "1400 10.9.2.2 1341 1372" "1280 [fd09:2::2] 1201 1232" "1500 [fd09:2::2] 1421 1452"; do
  read -r size host least most <<<"$case"
  for icmp in told silent; do
    if wanted "size: MTU $size to $host, router $icmp"; then
      start "$size"; [ $icmp = silent ] && mute
      bottleneck 100 50 20 0
      listen "$host:7000"
      at c "$path" client "$host:7000" "$key" 6 > "$logs/c" || { bad=1; cat "$logs/c"; }
      expect "datagram" "$(mean c 3 6 6)" "$least" "$most"
      expect "Mbit/s" "$(mean c 2 3 6)" 70 100
    fi
  done
done

for icmp in told silent; do
  if wanted "change: MTU 1500, 1300 after 5 s, 1500 after 12 s, router $icmp"; then
    start 1500; [ $icmp = silent ] && mute
    bottleneck 100 50 20 0
    listen 10.9.2.2:7000
    (sleep 5; mtu 1300; sleep 7; mtu 1500) &
    at c "$path" client 10.9.2.2:7000 "$key" 18 > "$logs/c" || bad=1
    cat "$logs/c"
    expect "datagram before" "$(mean c 3 4 4)" 1421 1452
    expect "Mbit/s from 2 s after it shrank" "$(mean c 2 8 11)" 60 100
    expect "Mbit/s in the end" "$(mean c 2 15 18)" 60 100
  fi
done

for case in "20 100 40 0" "20 100 40 1" "100 20 40 0" "50 200 100 0" "50 200 100 2" "10 30 150 0"; do
  read -r rate queue rtt loss <<<"$case"
  if wanted "alone: $rate Mbit/s, queue $queue ms, round trip $rtt ms, loss $loss %"; then
    start 1500; bottleneck $rate $queue $rtt $loss
    listen 10.9.2.2:7000
    at c "$path" client 10.9.2.2:7000 "$key" 15 > "$logs/c" || bad=1
    at s "$path" tcp-server 10.9.2.2:7001 &
    sleep 0.5
    at c "$path" tcp-client 10.9.2.2:7001 15 > "$logs/t" || true
    echo "   Velark $(mean c 2 5 15) Mbit/s, small messages p50 $(mean c 9 5 15) worst $(mean c 10 5 15) ms, answered $(mean c 8 5 15) of 50; TCP ($(at c sysctl -n net.ipv4.tcp_congestion_control)) $(mean t 2 5 14) Mbit/s"
  fi
  [ "$loss" = 0 ] || continue
  if wanted "shared: the same with TCP next to it, $case"; then
    start 1500; bottleneck $rate $queue $rtt $loss
    listen 10.9.2.2:7000
    at s "$path" tcp-server 10.9.2.2:7001 &
    sleep 0.5
    at c "$path" tcp-client 10.9.2.2:7001 40 > "$logs/t" 2>/dev/null & other=$!
    sleep 3
    at c "$path" client 10.9.2.2:7000 "$key" 35 > "$logs/c" || bad=1
    wait $other || true
    echo "   Velark $(mean c 2 10 35) Mbit/s, small messages p50 $(mean c 9 10 35) worst $(mean c 10 10 35) ms; TCP $(mean t 2 13 37) Mbit/s"
    # What a second TCP connection would get in our place.
    start 1500; bottleneck $rate $queue $rtt $loss
    at s "$path" tcp-server 10.9.2.2:7001 &
    at s "$path" tcp-server 10.9.2.2:7002 &
    sleep 0.5
    at c "$path" tcp-client 10.9.2.2:7001 40 > "$logs/t" 2>/dev/null & other=$!
    sleep 3
    at c "$path" tcp-client 10.9.2.2:7002 35 > "$logs/c" || true
    wait $other || true
    echo "   A second TCP $(mean c 2 10 35) Mbit/s next to $(mean t 2 13 37) Mbit/s"
  fi
done
# Rates in Mbit/s one after the other, seconds for each, queue in ms, round trip in ms, loss in %.
for case in "5,50 5 300 40 0" "50,25,50,75 1 300 40 0" "5,50 5 100 150 0" "5,50 5 300 40 1" "12,50 3 30 40 0"; do
  read -r rates every queue rtt loss <<<"$case"
  if wanted "changing: $rates Mbit/s for $every s each, queue $queue ms, round trip $rtt ms, loss $loss %"; then
    list=(${rates//,/ })
    for who in Velark TCP; do
      start 1500; bottleneck ${list[0]} $queue $rtt $loss
      limit=$((50 * 1000 / 8 * queue))
      at r tc qdisc change dev right root handle 1: tbf rate "${list[0]}mbit" burst 10kb limit $limit
      if [ $who = Velark ]; then listen 10.9.2.2:7000; else at s "$path" tcp-server 10.9.2.2:7001 & sleep 0.5; fi
      (for i in $(seq 0 60); do at r tc qdisc change dev right root handle 1: tbf rate "${list[$((i % ${#list[@]}))]}mbit" burst 10kb limit $limit; sleep $every; done) & changer=$!
      if [ $who = Velark ]; then at c "$path" client 10.9.2.2:7000 "$key" 40 > "$logs/c" || bad=1
      else at c "$path" tcp-client 10.9.2.2:7001 40 > "$logs/c" 2>/dev/null || true; fi
      kill $changer 2>/dev/null || true; wait $changer 2>/dev/null || true
      echo "   $who $(mean c 2 11 40) Mbit/s of $(IFS=+; echo "scale=1; (${list[*]})/${#list[@]}" | bc)$([ $who = Velark ] && echo ", small messages p50 $(mean c 9 11 40) ms")"
    done
  fi
done
exit $bad
