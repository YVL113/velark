#!/usr/bin/env bash
# Two clients on separate networks behind routers of the Linux kernel, and a server that
# both reach. Everything is in network namespaces of its own. Needs root and iptables:
#
#   cargo build -p velark-kit --example meet
#   sudo crates/velark-kit/tests/routers.sh target/debug/examples/meet [move]
#
# With `move` one of them also changes its address, or its network, while they talk.
set -euo pipefail
meet=$(realpath "$1")
move=${2:-}
logs=$(mktemp -d)
spaces="wan srv ra rb rc a b"
at() { ip netns exec "velark-$1" "${@:2}"; }

clean() {
  for one in $spaces; do
    ip netns pids "velark-$one" 2>/dev/null | xargs -r kill 2>/dev/null || true
    ip netns del "velark-$one" 2>/dev/null || true
  done
}
trap 'clean; rm -r "$logs"' EXIT

# A cable from eth-like $2 in $1 to $4 in $3.
cable() {
  ip link add "$2" netns "velark-$1" type veth peer name "$4" netns "velark-$3"
  at "$1" ip link set "$2" up
  at "$3" ip link set "$4" up
}
# A cable into the internet, which is one switch here.
online() {
  cable "$1" wan0 wan "to-$1"
  at wan ip link set "to-$1" master switch
  at "$1" ip addr add "$2" dev wan0
}
start() {
  clean
  for one in $spaces; do
    ip netns add "velark-$one"
    at "$one" ip link set lo up
  done
  at wan ip link add switch type bridge
  at wan ip link set switch up
  online srv 203.0.113.1/24
}
# A home: the router $1 at $2 with the network $3.0/24, translating with the options $4.
home() {
  online "$1" "$2/24"
  at "$1" sysctl -qw net.ipv4.ip_forward=1
  at "$1" iptables -t nat -A POSTROUTING -o wan0 -p udp -j MASQUERADE $4
  # As home routers do: nothing from outside that nobody asked for.
  at "$1" iptables -P FORWARD DROP
  at "$1" iptables -A FORWARD -i lan0 -j ACCEPT
  at "$1" iptables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  at "$1" iptables -A INPUT -i wan0 -j DROP
  at "$1" ip link add lan0 type bridge
  at "$1" ip link set lan0 up
  at "$1" ip addr add "$3.1/24" dev lan0
}
# The client $1 at $3 in the home of the router $2.
indoors() {
  cable "$1" eth0 "$2" "to-$1"
  at "$2" ip link set "to-$1" master lan0
  at "$1" ip addr add "$3/24" dev eth0
  at "$1" ip route add default via "${3%.*}.1"
}

# $1: name, $2: what both have to say in the end, $3: address of the server, $4: address that
# the guest moves to after two of six seconds, $5: router of another home that it moves to.
try() {
  at srv "$meet" server "$3" > "$logs/server" 2>&1 &
  for _ in $(seq 50); do
    grep -q "^key " "$logs/server" && break
    sleep 0.1
  done
  key=$(sed -n 's/^key //p' "$logs/server")
  at a timeout 60 "$meet" client "$3" "$key" ${4:+6} > "$logs/a" 2>&1 & first=$!
  if [ -n "${4:-}" ]; then
    # Whoever comes second is the guest.
    for _ in $(seq 50); do
      grep -q "^connected" "$logs/a" && break
      sleep 0.1
    done
  fi
  at b timeout 60 "$meet" client "$3" "$key" ${4:+6} > "$logs/b" 2>&1 & second=$!
  if [ -n "${4:-}" ]; then
    for _ in $(seq 100); do
      grep -q "^calling" "$logs/b" && break
      sleep 0.1
    done
    sleep 2
    if [ -n "${5:-}" ]; then
      at b ip link del eth0
      indoors b "$5" "$4"
    else
      at b ip addr flush dev eth0
      at b ip addr add "$4/24" dev eth0
      at b ip route add default via "${4%.*}.1"
    fi
  fi
  good=yes
  wait $first || good=no
  wait $second || good=no
  [ "$(tail -n 1 "$logs/a") $(tail -n 1 "$logs/b")" = "$2 $2" ] || good=no
  echo "== $1: $good, $(grep -h "found\|fastest\|slowest\|another way\|no direct" "$logs/a" "$logs/b" | paste -sd, -)"
  if [ $good = no ]; then
    head -n 20 "$logs/server" "$logs/a" "$logs/b"
    exit 1
  fi
}

start
home ra 203.0.113.11 10.1.0 ""
home rb 203.0.113.12 10.2.0 ""
indoors a ra 10.1.0.2
indoors b rb 10.2.0.2
try "two homes" DIRECT 203.0.113.1:7000

start
home ra 203.0.113.11 10.1.0 ""
indoors a ra 10.1.0.2
indoors b ra 10.1.0.3
try "one home" DIRECT 203.0.113.1:7000

if [ "$move" = move ]; then
  start
  home ra 203.0.113.11 10.1.0 ""
  indoors a ra 10.1.0.2
  indoors b ra 10.1.0.3
  try "one home, and one of them moves" DIRECT 203.0.113.1:7000 10.1.0.9

  start
  home ra 203.0.113.11 10.1.0 ""
  home rb 203.0.113.12 10.2.0 ""
  indoors a ra 10.1.0.2
  indoors b ra 10.1.0.3
  try "one home, and one of them leaves it" DIRECT 203.0.113.1:7000 10.2.0.2 rb

  start
  home ra 203.0.113.11 10.1.0 ""
  home rb 203.0.113.12 10.2.0 ""
  home rc 203.0.113.13 10.3.0 ""
  indoors a ra 10.1.0.2
  indoors b rb 10.2.0.2
  try "two homes, and one of them goes to a third" DIRECT 203.0.113.1:7000 10.3.0.2 rc
fi

start
home ra 203.0.113.11 10.1.0 --random-fully
indoors a ra 10.1.0.2
online b 203.0.113.12/24
try "a router that changes ports, and no router" DIRECT 203.0.113.1:7000

start
home ra 203.0.113.11 10.1.0 --random-fully
home rb 203.0.113.12 10.2.0 --random-fully
indoors a ra 10.1.0.2
indoors b rb 10.2.0.2
try "two routers that change ports" SERVER 203.0.113.1:7000

# No translation with IPv6, but the routers let only answers in.
start
for one in srv ra rb a b wan; do at $one sysctl -qw net.ipv6.conf.all.accept_dad=0 net.ipv6.conf.default.accept_dad=0; done
at srv ip addr add 2001:db8::1/64 dev wan0 nodad
for side in a:1 b:2; do
  one=${side%:*} n=${side#*:}
  cable "r$one" wan0 wan "to-r$one"
  at wan ip link set "to-r$one" master switch
  cable "$one" eth0 "r$one" lan0
  at "r$one" sysctl -qw net.ipv6.conf.all.forwarding=1
  at "r$one" ip addr add "2001:db8::1$n/64" dev wan0 nodad
  at "r$one" ip addr add "2001:db8:$n::1/64" dev lan0 nodad
  at "$one" ip addr add "2001:db8:$n::2/64" dev eth0 nodad
  at "$one" ip route add default via "2001:db8:$n::1"
  at "r$one" ip route add "2001:db8:$((3 - n))::/64" via "2001:db8::1$((3 - n))"
  at srv ip route add "2001:db8:$n::/64" via "2001:db8::1$n"
  at "r$one" ip6tables -P FORWARD DROP
  at "r$one" ip6tables -A FORWARD -i lan0 -j ACCEPT
  at "r$one" ip6tables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
done
try "two homes with IPv6" DIRECT "[2001:db8::1]:7000"
