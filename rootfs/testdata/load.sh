#!/bin/bash
# Keeps the system busy for some time (load_check SECONDS), and checks that nothing goes wrong and
# that nothing stays: builds with several jobs, many small files, big files, connections, programs,
# and one that takes much of the memory, all at the same time.
length=${1:-60}
work=${LOAD_DIR:-/tmp/load}
failed=0
mkdir -p "$work" && cd "$work" || exit 1
rm -f errors; : > errors; : > rounds
wrong() { echo "$1" >> errors; }
end=$((SECONDS + length))
goes_on() { [ $SECONDS -lt $end ]; }
done_with() { echo "$1" >> rounds; }

builds() {
    mkdir -p build$1/src
    printf '[package]\nname = "load%s"\nversion = "0.1.0"\nedition = "2024"\n' $1 > build$1/Cargo.toml
    for i in 1 2 3 4 5 6; do echo "pub fn f(x: u64) -> u64 { (0..x).map(|i| i ^ $i).sum() }" > build$1/src/m$i.rs; done
    while goes_on; do
        { for i in 1 2 3 4 5 6; do echo "mod m$i;"; done
          echo "fn main() { println!(\"{}\", m1::f(9) + m2::f(9) + m3::f(9) + m4::f(9) + m5::f(9) + m6::f(9)); }"; } > build$1/src/main.rs
        out=$(cd build$1 && cargo run --offline -q 2>&1)
        [ "$out" = 237 ] || wrong "build: $out"
        rm -rf build$1/target; done_with build
    done
}
small_files() {
    while goes_on; do
        mkdir -p small$1/a/b
        for i in $(seq 300); do echo "$i" > small$1/a/b/$i; done
        [ "$(cat small$1/a/b/* | awk '{s += $1} END {print s}')" = 45150 ] || wrong "small files"
        mv small$1/a small$1/c && ln small$1/c/b/1 small$1/link || wrong "names"
        rm -r small$1 || wrong "remove"; done_with files
    done
}
big_files() {
    while goes_on; do
        head -c 32M /dev/urandom > big$1
        first=$(sha256sum < big$1); cp big$1 copy$1; sync
        [ "$(sha256sum < copy$1)" = "$first" ] || wrong "a copy differs"
        gzip -1 < copy$1 | gunzip | cmp - big$1 || wrong "gzip"
        rm -f big$1 copy$1; done_with big
    done
}
connections() {
    head -c 3M /dev/urandom > page$1; port=$((8400 + $1))
    python3 -m http.server -b 127.0.0.1 -d "$work" $port > /dev/null 2>&1 &
    server=$!
    for i in $(seq 60); do curl -sf http://127.0.0.1:$port/page$1 > /dev/null && break; sleep 0.5; done
    while goes_on; do
        for i in 1 2 3 4; do curl -sf http://127.0.0.1:$port/page$1 | cmp - page$1 || echo x; done > curls$1 2>&1 
        [ -s curls$1 ] && wrong "a page: $(head -1 curls$1)"; done_with pages
    done
    kill $server; wait $server 2> /dev/null; rm -f page$1 curls$1
}
programs() {
    while goes_on; do
        n=0; for i in $(seq 40); do n=$((n + $(echo $i | cat | sort | wc -l))); done
        [ $n = 40 ] || wrong "pipes: $n"; done_with programs
    done
}
memory() {
    while goes_on; do
        python3 -c "
free = int([l for l in open('/proc/meminfo') if l.startswith('MemAvailable')][0].split()[1]) * 1024
data = [bytearray(1 << 20) for _ in range(min(free // 2, 3 << 30) >> 20)]
for i, d in enumerate(data): d[::4096] = bytes([i % 251]) * 256
assert all(d[4096] == i % 251 for i, d in enumerate(data))" || wrong "memory"
        done_with memory; sleep 1
    done
}
value() { awk -v name="$1:" '$1 == name { print $2 }' /proc/meminfo; }
state() {
    sync; sleep 2
    echo "$(value MemAvailable) $(value HeapUsed) $(ps ax | wc -l) $(ls /proc/*/fd 2> /dev/null | wc -l)"
}

# What the first use leaves in memory, such as programs, is not a leak.
if [ "$length" -gt 30 ]; then LOAD_DIR=$work/warm "$0" 15 > /dev/null; rm -rf "$work/warm"; fi
end=$((SECONDS + length)); before=$(state)
builds 1 & builds 2 & small_files 1 & small_files 2 & big_files 1 & connections 1 & programs & memory &
wait
# The kernel remembers closed connections for a minute, and the memory of some things comes back later.
for try in $(seq 30); do
    after=$(state)
    [ $(($(echo "$after" | cut -d' ' -f2) - $(echo "$before" | cut -d' ' -f2))) -lt 4096 ] && break
    sleep 2
done
sort rounds | uniq -c | tr -s ' \n' ' '; echo
echo "before: $before"; echo "after:  $after"
read -r memory1 heap1 programs1 files1 <<< "$before"; read -r memory2 heap2 programs2 files2 <<< "$after"
[ $((memory1 - memory2)) -lt 24576 ] || wrong "$((memory1 - memory2)) KiB of memory are gone"
[ $((heap2 - heap1)) -lt 4096 ] || wrong "$((heap2 - heap1)) KiB of the kernel's heap are gone"
[ $((programs2 - programs1)) -le 2 ] || wrong "$((programs2 - programs1)) programs stay"
[ $((files2 - files1)) -le 8 ] || wrong "$((files2 - files1)) files stay open"
for kind in build files big pages programs memory; do grep -q $kind rounds || wrong "no round of $kind"; done
sort errors | uniq -c | head -20
failed=$(wc -l < errors); cd /; rm -rf "$work"
echo "load.sh: $length s, $failed failed"
[ "$failed" = 0 ]
