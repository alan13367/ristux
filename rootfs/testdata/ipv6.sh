#!/bin/bash
# Checks how programs use IPv6. What the kernel does is in 'ipv6_check', and 'ip' in 'ip.sh'.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
wait_for() { for i in {1..50}; do "$@" > /dev/null 2>&1 && return; sleep 0.1; done; }
work=$(mktemp -d); cd "$work" || exit 1

# Names
is "an address as a name" "$(getent ahosts ::1 | awk '{print $1}' | sort -u)" ::1
is "localhost" "$(getent ahosts localhost | head -n 1 | awk '{print $1}')" ::1
is "in the list" "$(getent hosts ip6-localhost | awk '{print $1}')" ::1
is "this computer" "$(getent hosts "$(hostname)" | awk '{print $1}')" 127.0.1.1
old=$(hostname)
hostnamectl set-hostname other
is "after its name has changed" "$(getent hosts other | awk '{print $1}'; getent hosts "$old")" 127.0.1.1
hostnamectl set-hostname "$old"
cp /etc/hosts hosts.old
echo "2001:db8::77 far.test
127.0.0.1 far.test" >> /etc/hosts

# A server for names: 'both' has two addresses, 'six' and 'four' have one, 'late' never says
# anything about IPv6, and nobody else is there.
cat > names.py <<'END'
import socket
server = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
server.bind(("::1", 53))
print("ready", flush=True)
known = {("both", 1): bytes([127, 0, 0, 1]), ("both", 28): bytes(15) + b"\1",
         ("six", 28): bytes(15) + b"\1", ("four", 1): bytes([127, 0, 0, 1]),
         ("late", 1): bytes([127, 0, 0, 1])}
while True:
    question, client = server.recvfrom(512)
    size = question[12]
    name = question[13:13 + size].decode()
    kind = question[-3]
    if (name, kind) == ("late", 28):
        continue
    names = [it for it, _ in known]
    data = known.get((name, kind))
    head = question[:2] + bytes([0x81, 0x80 if name in names else 0x83, 0, 1])
    head += bytes([0, 1 if data else 0, 0, 0, 0, 0]) + question[12:]
    if data:
        head += bytes([0xc0, 12, 0, kind, 0, 1, 0, 0, 0, 9, 0, len(data)]) + data
    server.sendto(head, client)
END
[ -e /etc/network/interfaces ] && mv /etc/network/interfaces interfaces.old
mkdir -p /etc/network
printf 'iface eth0 inet manual\n  dns-nameserver ::1\n' > /etc/network/interfaces
ifup eth0; has "who looks up names" "$(cat /etc/resolv.conf)" "nameserver ::1"
python3 names.py > names.log & server=$!
wait_for grep ready names.log
all() { getent ahosts "$1" | awk '{print $1}' | sort -u | tr '\n' ' '; }
is "both kinds" "$(all both.test)" "127.0.0.1 ::1 "
is "IPv6 comes first" "$(curl -sv http://both.test:9/ 2>&1 | grep Trying | head -n 1)" "*   Trying [::1]:9..."
is "only IPv6" "$(all six.test)" "::1 "
is "only IPv4" "$(all four.test)" "127.0.0.1 "
is "without an answer for IPv6" "$(all late.test)" "127.0.0.1 "
is "nobody" "$(all nobody.test; getent ahosts nobody.test > /dev/null; echo $?)" 2
kill $server
echo "iface eth0 inet dhcp" > /etc/network/interfaces; ifup eth0
rm /etc/network/interfaces; [ -e interfaces.old ] && mv interfaces.old /etc/network/interfaces

# Connections
printf 'HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nsix' > answer
nc -N -l ::1 8001 < answer > question & wait_for ss -Hltn "src [::1]:8001"; sleep 0.2
is "curl" "$(curl -s http://[::1]:8001/)" six
has "it says the host" "$(cat question)" "Host: [::1]:8001"
nc -N -l -6 8002 < answer > /dev/null &
sleep 0.3; has "a server for both kinds" "$(ss -Hltn | tr -s " ")" "[::]:8002 [::]:*"
is "reached with IPv4" "$(curl -s http://127.0.0.1:8002/)" six
nc -N -l 127.0.0.1 8003 < answer > /dev/null & sleep 0.3
is "the second address" "$(curl -s http://far.test:8003/)" six
nc -u -l ::1 8004 > message & sleep 0.3
echo hello > /dev/udp/::1/8004; sleep 0.3; kill %% 2> /dev/null
is "a message from the shell" "$(cat message)" hello
is "ping" "$(ping -c 1 ::1 | head -n 2 | sed 's/ time=.*//')" "PING ::1 (::1) 56 data bytes
64 bytes from ::1: icmp_seq=1 ttl=64"
is "ping by name" "$(ping -6 -c 1 localhost | head -n 1)" "PING localhost (::1) 56 data bytes"
is "ping with IPv4" "$(ping -4 -c 1 localhost | head -n 1)" "PING localhost (127.0.0.1) 56(84) bytes of data."
if ip -6 route | grep -q '^default via fe80::'; then
    router=$(ip -6 route | awk '/^default via fe80/ {print $3; exit}')
    has "the router" "$(ping -c 1 "$router%eth0" | sed -n 2p)" "64 bytes from $router%eth0: icmp_seq=1"
    has "without its card" "$(ping -c 1 "$router" | sed -n 2p)" "icmp_seq=1"
fi

# The firewall
cp /etc/ufw/user.rules rules.old 2> /dev/null
is "a rule" "$(ufw deny from 2001:db8::/32 to any port 80 proto tcp)" "Rule added"
has "it is listed" "$(ufw status)" "2001:db8::/32"
has "the kernel has it" "$(cat /proc/net/firewall)" "deny tcp 80 from 2001:db8::/32"
ufw delete deny from 2001:db8::/32 to any port 80 proto tcp > /dev/null
is "it is gone" "$(grep -c 2001 /proc/net/firewall)" 0

cp hosts.old /etc/hosts
cd /; rm -r "$work"
echo "ipv6.sh: $passed passed, $failed failed"
[ $failed = 0 ]
