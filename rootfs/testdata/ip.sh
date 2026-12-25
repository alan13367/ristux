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
is "a second address" "$(ip a add 10.0.2.20/24 dev eth0 2>/dev/null; echo $?)" 2
is "the same address" "$(ip a add 10.0.2.15/24 dev eth0 2>&1)" "Error: ipv4: Address already assigned."
is "a wrong address" "$(ip a add 10.0.2/24 dev eth0 2>&1; echo $?)" 'Error: any valid prefix is expected rather than "10.0.2/24".
1'

# By hand
ip addr flush dev eth0; is "nothing left" "$(ip r)" ""
is "no way out" "$(ip r get 8.8.8.8 2>&1; echo $?)" "RTNETLINK answers: Network is unreachable
2"
ip addr add 10.0.2.30/24 dev eth0; ip route add default via 10.0.2.2
is "both are there" "$(ip r)" "default via 10.0.2.2 dev eth0 proto static src 10.0.2.30 
10.0.2.0/24 dev eth0 proto kernel scope link src 10.0.2.30 "
is "it works" "$(ping -c 1 10.0.2.2 > /dev/null; echo $?)" 0
is "a second router" "$(ip route add default via 10.0.2.3 2>&1)" "RTNETLINK answers: File exists"
ip route replace default via 10.0.2.3; has "another router" "$(ip r)" "via 10.0.2.3"
is "one far away" "$(ip route replace default via 10.9.9.9 dev eth0 2>&1)" "RTNETLINK answers: Network is unreachable"
has "the old one stays" "$(ip r)" "via 10.0.2.3"
ip route del default; is "no router" "$(ip route del default 2>&1)" "RTNETLINK answers: No such process"
ip link set eth0 down; has "off" "$(ip link show eth0)" "<BROADCAST,MULTICAST> mtu 1500 qdisc fifo state DOWN"
ip link set dev eth0 up; has "on" "$(ip -br link)" "UP             "
ip addr del 10.0.2.30/24 dev eth0; is "removed" "$(ip -j a show eth0 | jq -c '.[0].addr_info')" "[]"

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
END
is "ifup" "$(ifup -a 2>&1; echo $?)" 0
is "the settings" "$(ip -br a show eth0 | awk '{print $3}') $(ip r | head -n 1)" "10.0.2.40/24 default via 10.0.2.2 dev eth0 proto static src 10.0.2.40 "
is "who looks up names" "$(grep nameserver /etc/resolv.conf)" "nameserver 10.0.2.3"
is "commands" "$(cat /tmp/up)" "eth0 static"
is "ifdown" "$(ifdown eth0 2>&1; ip -br a show eth0 | awk '{print $2, $3}')" "DOWN "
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
