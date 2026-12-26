#!/bin/bash
# Checks 'ip', 'ifup', and 'ifdown' with the first network card.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
wait_for() { for i in {1..50}; do [ "$(ip -br a show eth0 | awk '{print $3}')" = "$1" ] && return; sleep 0.2; done; }

wait_for 10.0.2.15/24
has "lo" "$(ip a)" "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN group default qlen 1000
    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00
    inet 127.0.0.1/8 scope host lo
       valid_lft forever preferred_lft forever
    inet6 ::1/128 scope host 
       valid_lft forever preferred_lft forever
2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500"
has "eth0" "$(ip addr show dev eth0)" "inet 10.0.2.15/24 brd 10.0.2.255 scope global dynamic eth0"
is "usual scripts" "$(ip -4 -o addr show eth0 | awk '{print $4}')" 10.0.2.15/24
is "the router" "$(ip route | awk '/default/ {print $3}')" 10.0.2.2
is "JSON" "$(ip -j addr | jq -r '.[1].addr_info[0].local, .[0].ifname')" "10.0.2.15
lo"
is "routes as JSON" "$(ip -j r | jq -r '.[].dst' | tr '\n' ' ')" "default 10.0.2.0/24 "
is "the way out" "$(ip r get 8.8.8.8 | head -n 1)" "8.8.8.8 via 10.0.2.2 dev eth0 src 10.0.2.15 uid 0 "
ping -c 1 10.0.2.2 > /dev/null
has "neighbours" "$(ip neigh)" "10.0.2.2 dev eth0 lladdr "
is "no such card" "$(ip a show nosuch 2>&1; echo $?)" 'Device "nosuch" does not exist.
1'
is "nothing for users" "$(su alice -c 'ip link set eth0 down; echo $?' 2>&1)" "RTNETLINK answers: Operation not permitted
2"
is "a second address" "$(ip a add 10.0.2.20/24 dev eth0 2>&1; echo $?)" 0
is "both are there" "$(ip -4 -o a show dev eth0 | awk '{print $4}' | tr '\n' ' ')" "10.0.2.15/24 10.0.2.20/24 "
is "it answers" "$(ping -c 1 10.0.2.20 > /dev/null; echo $?)" 0
is "without it" "$(ip a del 10.0.2.20 dev eth0 2>&1; ip a del 10.0.2.20/24 dev eth0 2>&1; echo $?)" "Error: ipv4: Address not found.
2"
is "the same address" "$(ip a add 10.0.2.15/24 dev eth0 2>&1)" "Error: ipv4: Address already assigned."
is "a wrong address" "$(ip a add 10.0.2/24 dev eth0 2>&1; echo $?)" 'Error: any valid prefix is expected rather than "10.0.2/24".
1'

# By hand
ip addr flush dev eth0; is "nothing left" "$(ip r)" ""
is "no way out" "$(ip r get 8.8.8.8 2>&1; echo $?)" "RTNETLINK answers: Network is unreachable
2"
ip addr add 10.0.2.30/24 dev eth0; ip route add default via 10.0.2.2
is "both are there" "$(ip r)" "default via 10.0.2.2 dev eth0 
10.0.2.0/24 dev eth0 proto kernel scope link src 10.0.2.30 "
is "it works" "$(ping -c 1 10.0.2.2 > /dev/null; echo $?)" 0
is "a second router" "$(ip route add default via 10.0.2.3 2>&1)" "RTNETLINK answers: File exists"
ip route replace default via 10.0.2.3; has "another router" "$(ip r)" "via 10.0.2.3"
is "one far away" "$(ip route replace default via 10.9.9.9 dev eth0 2>&1)" "Error: Nexthop has invalid gateway."
has "the old one stays" "$(ip r)" "via 10.0.2.3"
ip route add 10.55.0.0/16 via 10.0.2.2 metric 7; is "a network" "$(ip r show 10.55.0.0/16)" "10.55.0.0/16 via 10.0.2.2 dev eth0 metric 7 "
is "the way there" "$(ip r get 10.55.1.1 | head -n 1)" "10.55.1.1 via 10.0.2.2 dev eth0 src 10.0.2.30 uid 0 "
is "bits after it" "$(ip route add 10.55.0.1/16 via 10.0.2.2 2>&1; echo $?)" "RTNETLINK answers: Invalid argument
2"
ip route add 10.56.0.1 dev eth0; is "one computer" "$(ip r show 10.56.0.1)" "10.56.0.1 dev eth0 scope link "
ip route flush 10.56.0.1; ip route del 10.55.0.0/16; is "without them" "$(ip r | grep -c '^10\.5')" 0
ip route del default; is "no router" "$(ip route del default 2>&1)" "RTNETLINK answers: No such process"
ip link set eth0 down; has "off" "$(ip link show eth0)" "<BROADCAST,MULTICAST> mtu 1500 qdisc fifo state DOWN"
ip link set dev eth0 up; has "on" "$(ip -br link)" "UP             "
ip addr del 10.0.2.30/24 dev eth0; is "removed" "$(ip -4 -j a show eth0)" "[]"

# IPv6
wait_v6() { for i in {1..50}; do case "$(ip -6 -o a show dev eth0 scope global)" in *tentative*|"") sleep 0.2 ;; *) return ;; esac; done; }
wait_v6
has "from the router" "$(ip -6 a show dev eth0 scope global)" "/64 scope global dynamic "
has "nearby" "$(ip -6 -br a show dev eth0)" " fe80::"
has "its router" "$(ip -6 r)" "default via fe80::2 dev eth0 proto ra "
has "its network" "$(ip -6 r)" "fec0::/64 dev eth0 proto kernel "
is "it answers, too" "$(ping -c 1 fec0::2 > /dev/null; echo $?)" 0
has "neighbours, too" "$(ip -6 neigh)" "fec0::2 dev eth0 lladdr "
has "the way to all others" "$(ip r get 2001:db8::1)" "2001:db8::1 from :: via fe80::2 dev eth0 src fec0::"
ip a add 2001:db8::5/64 dev eth0
is "the same again" "$(ip a add 2001:db8::5/64 dev eth0 2>&1; echo $?)" "Error: ipv6: address already assigned.
2"
wait_v6; is "our own" "$(ip r get 2001:db8::5)" "local 2001:db8::5 from :: dev lo src 2001:db8::5 pref medium"
ip -6 route add 2001:db8:1::/48 via 2001:db8::1 metric 9
is "a network" "$(ip -6 r show 2001:db8:1::/48)" "2001:db8:1::/48 via 2001:db8::1 dev eth0 metric 9 pref medium"
is "both kinds" "$(ip r add 10.1.0.0/16 via fe80::1 dev eth0 2>&1; echo $?)" "RTNETLINK answers: Invalid argument
2"
ip a del 2001:db8::5/64 dev eth0; is "nothing of it" "$(ip -6 r | grep -c 2001)" 0
is "as JSON" "$(ip -6 -j a show lo | jq -c '.[0].addr_info[0] | [.family, .local, .prefixlen, .scope]')" '["inet6","::1",128,"host"]'

# Settings that stay
[ -e /etc/network/interfaces ] && mv /etc/network/interfaces /tmp/interfaces.old
mkdir -p /etc/network/interfaces.d
echo "source /etc/network/interfaces.d/*" > /etc/network/interfaces
cat > /etc/network/interfaces.d/eth0 <<'END'
auto eth0
iface eth0 inet static
    address 10.0.2.40
    netmask 255.255.255.0
    gateway 10.0.2.2
    dns-nameservers 10.0.2.3
    up echo $IFACE $METHOD > /tmp/up
iface eth0 inet6 static
    address 2001:db8::7
    gateway fe80::2
    dns-nameservers fec0::3
END
is "ifup" "$(ifup -a 2>&1; echo $?)" 0
is "the settings" "$(ip -br a show eth0 | awk '{print $3}') $(ip r | head -n 1)" "10.0.2.40/24 default via 10.0.2.2 dev eth0 "
is "who looks up names" "$(grep nameserver /etc/resolv.conf)" "nameserver 10.0.2.3
nameserver fec0::3"
has "with IPv6" "$(ip -6 a show dev eth0)" "inet6 2001:db8::7/64 scope global "
has "and its router" "$(ip -6 r)" "default via fe80::2 dev eth0 pref medium"
is "commands" "$(cat /tmp/up)" "eth0 static"
is "ifdown" "$(ifdown eth0 2>&1; ip -br l show eth0 | awk '{print $2}'; ip -br a show eth0 | grep -c 2001)" "DOWN
0"
is "ifquery" "$(ifquery -l)" eth0
is "not in the file" "$(ifup eth9 2>&1; echo $?)" "ifup: unknown interface eth9
1"
printf 'auto eth0\niface eth0 inet dhcp\n' > /etc/network/interfaces.d/eth0
ifup eth0; wait_for 10.0.2.15/24
has "DHCP again" "$(ip a show eth0)" "inet 10.0.2.15/24 brd 10.0.2.255 scope global dynamic eth0"

rm -r /etc/network /tmp/up
[ -e /tmp/interfaces.old ] && mkdir /etc/network && mv /tmp/interfaces.old /etc/network/interfaces
echo "ip.sh: $passed passed, $failed failed"
[ $failed = 0 ]
