#!/bin/bash
# Checks how programs see and use the desktop. The scenario `screen-use` runs it in a terminal of
# the desktop. Whenever it says what it wants the user to do, QEMU does that with the real keyboard.
exec >> /tmp/said 2>&1
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "${2:0:300}" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:6000}" ;; esac }
lacks() { case "$2" in *"$3"*) failed=$((failed + 1)); printf 'FAILED: %s: %s in it\n' "$1" "$3" ;;
    *) passed=$((passed + 1)) ;; esac; }
# The middle of the first thing that has this text.
place() { grep -m1 -F -- "$1" <<< "$2" | awk '{ print int($1 + $3 / 2), int($2 + $4 / 2) }'; }
socket=$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY-control

is "whose socket" "$(stat -c '%a %U' "$socket")" "600 $(id -un)"
has "without a desktop" "$(WAYLAND_DISPLAY= screen show 2>&1)" "desktop"
has "another program of this name" "$(screen -dmS build true 2>&1)" "use 'tmux'"
is "a wrong key" "$(screen key hyper+x 2>&1)" "screen: 'hyper' cannot be held"

# Nobody may do anything before the user agrees.
# One request, without asking the user first as `screen` does.
raw() {
    python3 -c 'import socket, sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); f = s.makefile("rw")
f.write(sys.argv[2] + "\n"); f.flush(); print(f.readline().strip())' "$socket" "$1"
}
for request in windows describe picture "click 5 5 0 1" "key 28 0" "type x" nonsense "click 1"; do
    echo "before: $request: $(raw "$request")"
done
is "all is refused" "$(grep -c '^before: .*error the user has not allowed' /tmp/said)" 6
is "nonsense is refused" "$(grep -c '^before: .*not understood' /tmp/said)" 2

(sleep 1; echo "user: refuse") &
is "the user refuses" "$(screen windows 2>&1)" "screen: the user has not allowed to look at the screen"
(sleep 1; echo "user: look") &
windows=$(screen windows)
has "the user lets it look" "$windows" "terminal"
(sleep 1; echo "user: refuse again") &
is "looking is not using" "$(screen click 5 5 2>&1)" "screen: the user has not allowed to use the screen"
is "it can still look" "$(screen windows 2>&1 | head -c 6)" window
(sleep 1; echo "user: use") &
screen allow use; is "the user lets it work" "$?" 0

# A sandbox has no way to the desktop unless it is given one.
is "a sandbox cannot see it" "$(sandbox run -- screen windows > /dev/null 2>&1; echo $?)" 1
is "a sandbox with a way" "$(sandbox run --screen -- screen windows 2>&1 | head -c 6)" window

calculator & sleep 2
shown=$(screen show)
has "the terminal says its text" "$shown" "screen_check"
has "the active window" "$(grep '^window' <<< "$shown" | head -1)" active
has "the size" "$(head -1 <<< "$shown")" "screen "
screen click $(place 'button "7"' "$shown"); screen click $(place 'button "×"' "$shown")
screen type '6\n'
has "it calculates" "$(screen show)" 'field "42"'
screen key ctrl+a; screen type '(1+2)%~\n'
has "keys with Shift" "$(screen show)" '(1+2)%~'
is "a place outside" "$(screen click 99999 5 2>&1)" "screen: this place is not on the screen"
has "it cannot end the session" "$(screen key ctrl+alt+backspace 2>&1)" "only the user"
has "no key" "$(screen type '→' 2>&1)" "no key for →"
screen picture /tmp/screen.png; has "a picture" "$(file /tmp/screen.png)" "PNG image data"
settings windows & sleep 2
shown=$(screen show)
has "what is chosen" "$shown" 'button "Right" chosen'
has "what is on" "$shown" "switch that is on"
screen click $(place 'button "Left"' "$shown"); sleep 0.5
has "a setting changes" "$(screen show)" 'button "Left" chosen'
is "the file has it" "$(grep buttons ~/.config/ristux/desktop.conf)" "buttons = left"
screen close "$(screen windows | awk '/ settings / { print $2 }')"
number=$(screen windows | awk '/ calculator / { print $2 }')
screen close "$number"; sleep 0.5; lacks "a window closes" "$(screen windows)" " calculator "
has "no such window" "$(screen activate "$number" 2>&1)" "no such window"

# A model does a task, with a stand-in for the model.
is "a model works" "$(screen do 'What is 7 times 6?' 2>/dev/null)" "It is 42."
# That gave the right back, so the user is asked again.
(sleep 1; echo "user: refuse at last") &
is "it ends after the task" "$(screen windows 2>&1)" "screen: the user has not allowed to look at the screen"

(sleep 1; echo "user: allow again") &
screen allow use
(sleep 1; echo "user: stop") &
stopped=
for i in $(seq 100); do
    stopped=$(raw windows)
    [ "${stopped:0:5}" = error ] && break
    sleep 0.1
done
is "the user stops it" "$stopped" "error the user has not allowed to look at the screen"
echo "screen.sh: $passed passed, $failed failed"
