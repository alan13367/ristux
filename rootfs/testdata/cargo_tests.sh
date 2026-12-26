#!/bin/bash
# Checks `cargo test`, `rustdoc`, and what happens when a test or a macro panics.

passed=0
failed=0

check() {
    if [ "$2" = "$3" ]; then
        passed=$((passed + 1))
    else
        failed=$((failed + 1))
        echo "cargo_tests.sh: $1: '$2' instead of '$3'"
    fi
}

# Whether a file has a line that fits.
has() {
    grep -qE -- "$2" "$1" && echo yes || { echo "--- $1" >&2; tail -40 "$1" >&2; echo no; }
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -r /usr/share/testdata/cargo-tests "$work/project" && cd "$work/project" || exit 1
export CARGO_TERM_COLOR=never CARGO_TARGET_DIR=$work/target

cargo test > "$work/all" 2>&1
check "status of the tests" $? 0
check "tests in the library" "$(has "$work/all" '^test result: ok\. 2 passed; 0 failed; 1 ignored')" yes
check "a test that has to panic" "$(has "$work/all" '^test tests::panics - should panic \.\.\. ok$')" yes
check "tests in a directory" "$(has "$work/all" '^test outside \.\.\. ok$')" yes
check "an example" "$(has "$work/all" 'seven \(line [0-9]+\) \.\.\. ok$')" yes
check "an example that has to panic" "$(has "$work/all" 'seven \(line [0-9]+\) - should panic \.\.\. ok$')" yes
check "an example with an error" "$(has "$work/all" 'seven \(line [0-9]+\) - compile fail \.\.\. ok$')" yes
check "all examples" "$(grep -c '^test app/src/lib.rs - seven (line .* ok$' "$work/all")" 3

cargo test --lib -- --ignored > "$work/wrong" 2>&1
check "status with a wrong test" $? 101
check "where a test fails" "$(has "$work/wrong" "^thread 'tests::wrong'.* panicked at app/src/lib.rs:[0-9]+:9:\$")" yes
check "what a test compares" "$(has "$work/wrong" '^  left: 7$')" yes
check "failed tests" "$(has "$work/wrong" '^test result: FAILED\. 0 passed; 1 failed')" yes

cargo build --features app/broken > "$work/macro" 2>&1
check "status with a broken macro" $? 101
check "a macro that panics" "$(has "$work/macro" '^error: proc macro panicked$')" yes
check "what the macro says" "$(has "$work/macro" 'help: message: this macro is meant to fail$')" yes

cargo doc --no-deps > "$work/doc" 2>&1
check "status of the documentation" $? 0
check "a page of the documentation" "$(has "$work/target/doc/app/fn.seven.html" 'Returns seven\.')" yes

# The same checks as `std_check`, which was compiled elsewhere, with another code generator.
rustc --edition 2024 /usr/share/testdata/std_check.rs -o "$work/std_check" > "$work/std" 2>&1
check "compiling std_check" $? 0
"$work/std_check" >> "$work/std" 2>&1
check "std_check" "$(has "$work/std" '^std_check: [0-9]+ passed, 0 failed$')" yes

cp /usr/share/testdata/unwind_check.rs "$work"
for options in "-C opt-level=0" "-C opt-level=2 -C debuginfo=1"; do
    rustc --edition 2024 $options "$work/unwind_check.rs" -o "$work/unwind_check" > "$work/unwind" 2>&1
    check "compiling with $options" $? 0
    "$work/unwind_check" >> "$work/unwind" 2>&1
    check "status with $options" $? 0
    check "unwinding with $options" "$(has "$work/unwind" '^unwind_check: [0-9]+ checks, 0 failed$')" yes
done

# Assembly: `asm!`, `global_asm!`, and files that `as` translates.
cp /usr/share/testdata/asm_check.rs /usr/share/testdata/asm_check.s "$work"
as -o "$work/asm_check.o" "$work/asm_check.s" > "$work/asm" 2>&1
check "status of as" $? 0
for options in "-C opt-level=0" "-C opt-level=2"; do
    rustc --edition 2024 $options -C link-arg="$work/asm_check.o" "$work/asm_check.rs" \
        -o "$work/asm_check" >> "$work/asm" 2>&1
    check "assembly with $options" $? 0
    "$work/asm_check" >> "$work/asm" 2>&1
    check "running assembly with $options" $? 0
done
echo 'mov %eax, %rbx' | as -o "$work/wrong.o" - 2> "$work/as"
check "status of as with a mistake" $? 1
check "what as says" "$(has "$work/as" "1: Error: 'mov' does not exist with these operands")" yes

echo "cargo_tests.sh: $passed passed, $failed failed"
[ "$failed" = 0 ]
