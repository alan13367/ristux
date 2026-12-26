#!/bin/bash
# Checks 'wget', 'dig', 'host', 'nslookup', 'ifconfig', 'route', 'arp', 'netstat', and 'ss -x'.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
wait_for() { for i in {1..100}; do "$@" > /dev/null 2>&1 && return; sleep 0.1; done; }
work=$(mktemp -d); cd "$work" || exit 1

# Servers for names and for files. The one for files closes the first connection to /cut early.
mkdir web web/sub web/above
printf 'hello\n' > web/a.txt
head -c 300000 /dev/urandom > web/big
echo '<a href="sub/b.html">b</a> <img src=big> <a href="/above/c.html">c</a> <a href="http://other.invalid/">o</a>' > web/index.html
echo '<a href="../index.html#x">back</a>' > web/sub/b.html
echo c > web/above/c.html
touch -d '2024-05-06 07:08:09 UTC' web/a.txt
cat > servers.py <<'END'
import http.server, os, socket, struct, threading
os.chdir("web")
cuts = [1]
class Handler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *rest): pass
    def answer(self, status, data, *fields):
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        for name, value in fields: self.send_header(name, value)
        self.end_headers()
        self.wfile.write(data)
    def do_POST(self):
        size = int(self.headers.get("Content-Length") or 0)
        self.answer(200, self.command.encode() + b" " + self.rfile.read(size) + b"\n")
    do_PUT = do_POST
    def do_GET(self):
        begin = self.headers.get("Range")
        if self.path == "/moved": return self.answer(302, b"", ("Location", "/a.txt"))
        if self.path == "/named": return self.answer(200, b"n\n", ("Content-Disposition", 'attachment; filename="../../x.bin"'))
        if self.path == "/secret":
            if self.headers.get("Authorization") != "Basic dTpw":
                return self.answer(401, b"no", ("WWW-Authenticate", 'Basic realm="x"'))
            return self.answer(200, b"in\n")
        if begin or self.path == "/cut":
            data = open("big", "rb").read()
            start = int(begin[6:].split("-")[0]) if begin else 0
            if start >= len(data): return self.answer(416, b"")
            if self.path == "/cut" and cuts:
                cuts.pop()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data[:100000])
                self.close_connection = True
                return
            return self.answer(206, data[start:], ("Content-Range", f"bytes {start}-{len(data) - 1}/{len(data)}"))
        super().do_GET()
web = http.server.ThreadingHTTPServer(("127.0.0.1", 8099), Handler)
threading.Thread(target=web.serve_forever, daemon=True).start()
names = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
names.bind(("127.0.0.1", 5353))
print("ready", flush=True)
known = {(b"\3one\4test\0", 1): [bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])],
         (b"\3one\4test\0", 28): [bytes([32, 1, 13, 184]) + bytes(11) + b"\5"],
         (b"\3one\4test\0", 15): [b"\0\12\4mail\xc0\x0c"],
         (b"\3one\4test\0", 16): [b"\5a \"b\"\3end"],
         (b"\0011\0012\0010\003192\7in-addr\4arpa\0", 12): [b"\3one\4test\0"]}
while True:
    question, client = names.recvfrom(1500)
    end = question.index(0, 12) + 1
    name, kind = question[12:end], struct.unpack(">H", question[end:end + 2])[0]
    found = known.get((name, kind), [])
    state = 0 if any(name == it[0] for it in known) else 3
    head = question[:2] + bytes([0x85, 0x80 | state]) + struct.pack(">HHHH", 1, len(found), 0, 0)
    records = b"".join(b"\xc0\x0c" + struct.pack(">HHIH", kind, 1, 300, len(it)) + it for it in found)
    names.sendto(head + question[12:end + 4] + records, client)
END
python3 servers.py > servers.log 2>&1 & server=$!
wait_for grep ready servers.log
U=http://127.0.0.1:8099

# Files
mkdir got; cd got
out=$(wget $U/a.txt 2>&1); is "a file" "$? $(cat a.txt)" "0 hello"
has "what it says" "$out" "Saving to: ‘a.txt’"; has "and at the end" "$out" "‘a.txt’ saved [6/6]"
is "the time of the server" "$(stat -c %Y a.txt)" 1714979289
wget -q $U/a.txt; is "a second one" "$(ls)" "a.txt
a.txt.1"
has "only if it is newer" "$(wget -N $U/a.txt 2>&1)" "not modified on server"
has "not again" "$(wget -nc $U/a.txt 2>&1)" "already there; not retrieving"
is "to the output" "$(wget -qO- $U/moved)" hello
is "into a directory" "$(wget -q -P x/y $U/a.txt; cat x/y/a.txt)" hello
wget -q --content-disposition $U/named; is "a given name stays here" "$(cat x.bin)" n
head -c 100000 ../web/big > big; wget -q -c $U/big; cmp big ../web/big; is "the rest of a file" $? 0
out=$(wget -c $U/big 2>&1); is "nothing is left" $? 0; has "and it says so" "$out" "already fully retrieved"
out=$(wget -O cut $U/cut 2>&1); cmp cut ../web/big; is "a connection that broke" $? 0
has "it was tried again" "$out" "(try: 2)"
out=$(wget $U/nothing 2>&1); is "a missing file" $? 8; has "its message" "$out" "ERROR 404: "
wget -q $U/secret; is "without a password" $? 6
is "with one" "$(wget -qO- --user u --password p $U/secret)" in
wget -q http://127.0.0.1:9/; is "nobody is there" $? 4
wget -q http://nobody.invalid/; is "no such name" $? 4
is "sent data" "$(wget -qO- --post-data 'a=1&b' $U/x)" "POST a=1&b"
is "another method" "$(wget -qO- --method=put --body-data=z $U/x)" "PUT z"
wget -q --spider $U/a.txt; is "only a look" $? 0
rm -rf ./*; wget -q -r -np -nH $U/sub/b.html; is "nothing above" "$(find . -type f)" ./sub/b.html
rm -rf ./*; wget -q -r -k -nH $U/; is "all pages" "$(find . -type f | sort | tr '\n' ' ')" "./above/c.html ./big ./index.html ./sub/b.html "
has "links to files" "$(cat index.html)" 'src="big"'; has "and the others" "$(cat sub/b.html)" "../index.html#x"
rm -rf ./*; wget -q -p -nH $U/; is "one page with its parts" "$(ls | tr '\n' ' ')" "big index.html "
has "in the background" "$(wget -b -o log $U/a.txt)" "Continuing in background, pid "
wait_for grep saved log; is "it comes, too" "$(cat a.txt)" hello
wget --nonsense 2> /dev/null; is "an unknown option" $? 2
cd ..

# Names
D="@127.0.0.1 -p 5353"
is "addresses" "$(dig $D +short one.test)" "192.0.2.1
192.0.2.2"
is "the whole answer" "$(dig $D +noall +answer one.test AAAA)" "one.test.		300	IN	AAAA	2001:db8::5"
is "the name of an address" "$(dig $D +short -x 192.0.2.1)" one.test.
is "a text" "$(dig $D +short one.test txt)" '"a \"b\"" "end"'
out=$(dig $D none.test); is "no such name is an answer" $? 0; has "and says so" "$out" "status: NXDOMAIN"
dig @127.0.0.1 -p 5454 +time=1 +tries=1 one.test > /dev/null; is "no server" $? 9
is "'host'" "$(host -p 5353 one.test 127.0.0.1 | tail -n 4)" "one.test has address 192.0.2.1
one.test has address 192.0.2.2
one.test has IPv6 address 2001:db8::5
one.test mail is handled by 10 mail.one.test."
has "'host' backwards" "$(host -p 5353 192.0.2.1 127.0.0.1)" "1.2.0.192.in-addr.arpa domain name pointer one.test."
host -p 5353 none.test 127.0.0.1 > /dev/null; is "'host' without a name" $? 1
has "'nslookup'" "$(nslookup -port=5353 one.test 127.0.0.1)" "Address: 192.0.2.2"

# Cards, routes, and sockets
has "'ifconfig'" "$(ifconfig lo)" "inet 127.0.0.1  netmask 255.0.0.0"
ifconfig nothing 2> /dev/null; is "no such card" $? 1
ifconfig eth0 add fd00:77::5/64; has "one more address" "$(ifconfig eth0)" "inet6 fd00:77::5  prefixlen 64"
ifconfig eth0 del fd00:77::5/64; is "and away" "$(ifconfig eth0 | grep -c fd00:77::5)" 0
gateway=$(route -n | awk '$1 == "0.0.0.0" { print $2; exit }')
is "the way out" "$gateway" 10.0.2.2
route add -net 10.77.0.0 netmask 255.255.0.0 gw "$gateway"
has "a new route" "$(route -n)" "10.77.0.0       10.0.2.2        255.255.0.0     UG"
route del -net 10.77.0.0/16; is "it is gone" "$(route -n | grep -c 10.77)" 0
route del -net 10.77.0.0/16 2> /dev/null; is "it was not there" $? 7
ping -c 1 "$gateway" > /dev/null; has "neighbors" "$(arp -n)" "10.0.2.2 "
has "who listens" "$(netstat -tlnp)" "127.0.0.1:8099          0.0.0.0:*               LISTEN      $server/python3"
before=$(netstat -s | awk '/active connection openings/ { print $1 }')
wget -qO- $U/a.txt > /dev/null
after=$(netstat -s | awk '/active connection openings/ { print $1 }')
is "one connection more" $((after - before)) 1
python3 -c '
import socket, time
one = socket.socket(socket.AF_UNIX); one.bind("local.sock"); one.listen(); time.sleep(60)' & local=$!
wait_for test -S local.sock; sleep 0.2
has "sockets with paths" "$(ss -xl)" "local.sock"
has "'netstat' has them, too" "$(netstat -xl)" "LISTENING"
kill $local $server; wait 2> /dev/null

cd /; rm -rf "$work"
echo "network-tools.sh: $passed passed, $failed failed"
