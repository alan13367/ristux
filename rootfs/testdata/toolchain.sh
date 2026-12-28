#!/bin/bash
# Checks that the compiler inside of Ristux is complete, and that what it makes works.
#
# usage: toolchain_check [files | direct | hosted | threads]...
passed=0 failed=0
ok() { if [ "$1" = 0 ]; then passed=$((passed + 1)); else
    failed=$((failed + 1)); printf 'FAILED: %s\n' "$2"; fi; }
has() { grep -qF -- "$3" <<<"$2"; ok $? "$1: no $3"; }

libraries=/usr/lib/rustlib/x86_64-unknown-ristux
manifest=/usr/lib/rustlib/ristux-rust-manifest.toml

files() {
    local version name text
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' $manifest)
    [ -n "$version" ]; ok $? "the version in $manifest"
    for name in rustc cargo rustdoc; do
        has "version" "$($name --version 2>&1)" "$name $version"
        grep -qF "$name = \"/bin/$name\"" $manifest; ok $? "$name in $manifest"
    done
    has "version" "$(ristux-ld --version)" "ristux-ld $(sed -n 's/^linker_version = "\(.*\)"$/\1/p' $manifest)"
    for name in $libraries/bin/ristux-ld /usr/lib/rustlib/src/ristux-overlays/README.md; do
        [ -s $name ]; ok $? "$name"
    done
    for name in core alloc compiler_builtins std panic_abort panic_unwind proc_macro test libc; do
        set -- $libraries/lib/lib$name-*.rlib
        [ -s "$1" ]; ok $? "the library $name"
    done
    text=$(cat $libraries/target.json)
    for name in '"os": "ristux"' '"target-family": "unix"' '"panic-strategy": "unwind"' \
        '"disable-redzone": true' '"linker": "ristux-ld"'; do
        has "target.json" "$text" "$name"
    done
    text=$(cat /usr/share/pkg/packages.json)
    for name in rustc cargo rust-std-libs; do
        has "packages" "$text" "\"name\":\"$name\",\"version\":\"$version\""
    done
    has "packages" "$text" '"name":"ristux-as"'
    has "packages" "$text" '"name":"ristux-ld"'
}

# Compiles what comes from the standard input to the file "out".
compile() {
    cat > in.rs
    rustc --edition 2024 --target x86_64-unknown-ristux --sysroot /usr "$@" in.rs -o out
    ok $? "rustc $*"
    [ -s out ]; ok $? "something was made by rustc $*"
}

direct() {
    # Without std, nobody could clean up while a panic goes up the stack.
    compile -Cpanic=abort <<'END'
#![no_std]
#![no_main]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! { loop {} }
#[unsafe(no_mangle)]
pub extern "C" fn main() -> i32 { 0 }
END
    [ "$(./out 2>&1; echo $?)" = 0 ]; ok $? "a program without std"
}

hosted() {
    compile <<<'fn main() { println!("hello from native Ristux std"); }'
    has "a program with std" "$(./out 2>&1)" "hello from native Ristux std"
}

threads() {
    compile --crate-type lib --emit obj <<'END'
pub fn value() -> usize { std::thread::spawn(|| 42).join().unwrap() }
END
}

cd "$(mktemp -d)" || exit 1
for part in "${@:-files}"; do
    case $part in
        files | direct | hosted | threads) $part ;;
        *) echo "usage: toolchain_check [files | direct | hosted | threads]..." >&2; exit 2 ;;
    esac
done
rm -rf "$PWD"
echo "toolchain.sh: $passed passed, $failed failed"
[ $failed = 0 ]
