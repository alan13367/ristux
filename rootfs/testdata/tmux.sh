#!/bin/bash
# Checks 'tmux'. What a session looks like is checked by showing it inside of another server.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %q instead of %q\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %q in %q\n' "$1" "$3" "${2:0:600}" ;; esac }
# Waits until a command says something.
until_has() {
    local what=$1 wanted=$2 text; shift 2
    for _ in $(seq 60); do text=$("$@" 2>&1); case "$text" in *"$wanted"*) break ;; esac; sleep 0.1; done
    has "$what" "$text" "$wanted"
}
shows() { until_has "$1" "$2" tmux capture-pane -p -t "$3"; }
unset TMUX TMUX_PANE
export SHELL=/bin/bash TMUX_TMPDIR=/tmp/tmux-check
rm -rf $TMUX_TMPDIR; mkdir -p $TMUX_TMPDIR; cd /tmp || exit 1
socket=$TMUX_TMPDIR/tmux-0/default

# Without a server
is "no server" "$(tmux ls 2>&1; echo $?)" "error connecting to $socket (No such file or directory)
1"
is "the version" "$(tmux -V)" "tmux 3.5a"
is "nothing to attach to" "$(tmux attach 2>&1)" "error connecting to $socket (No such file or directory)"

# What coding agents do most
is "a session starts" "$(tmux new-session -d -s work -x 120 -y 40 2>&1; echo $?)" 0
is "it is there" "$(tmux has-session -t work; echo $?)" 0
is "another one is not" "$(tmux has-session -t other 2>&1; echo $?)" "can't find session: other
1"
is "no two with a name" "$(tmux new -d -s work 2>&1)" "duplicate session: work"
tmux send-keys -t work 'echo "sum $((20 + 22))"; tty; stty size' Enter
shows "a command runs" "sum 42" work
shows "with a terminal" "/dev/pts/" work
shows "of the right size" "40 120" work
tmux send-keys -t work 'cat' C-m; tmux send-keys -t work -l 'Enter ; $HOME'; tmux send-keys -t work Enter
shows "text without meaning" "Enter ; \$HOME
Enter ; \$HOME" work
until_has "the program in front" cat tmux display -p -t work '#{pane_current_command}'
tmux send-keys -t work C-c; tmux send-keys -t work 'clear; cd /usr/share; echo in-$PWD' Enter
shows "Ctrl+C ends it" "in-/usr/share" work
is "the directory" "$(tmux display-message -p -t work '#{pane_current_path}')" /usr/share
is "a format" "$(tmux display -p -t work '#S:#I.#P #{pane_width}x#{pane_height} #{?pane_dead,dead,alive}')" "work:0.0 120x40 alive"
has "the list" "$(tmux ls)" "work: 1 windows (created "
is "a list with a format" "$(tmux ls -F '#{session_name} #{session_attached}')" "work 0"

# A command by itself
tmux new -d -s short 'echo done > /tmp/tmux-check/result; exit 3'
until_has "it ran" "done" cat /tmp/tmux-check/result
until_has "it ends with its session" "can't find session" tmux has -t short
tmux set -g remain-on-exit on; tmux new -d -s kept 'seq 1 3; exit 3'
shows "what it said stays" "Pane is dead (status 3)" kept
is "the status" "$(tmux display -p -t kept '#{pane_dead} #{pane_dead_status}')" "1 3"
tmux respawn-pane -t kept 'echo again; sleep 100'; shows "it starts again" "again" kept
is "not twice" "$(tmux respawn-pane -t kept 2>&1)" "respawn pane failed: pane kept:0.0 still active"
tmux kill-session -t kept; tmux set -g remain-on-exit off
tmux new -d -s words sh -c 'echo "$1|$2"; sleep 100' x 'a b' 'c'
shows "words stay apart" "a b|c" words
tmux kill-session -t words

# What has scrolled away
tmux new -d -s long -x 40 -y 5 'seq 1 500; printf "%060d" 7; sleep 100'
shows "the end" "500" long
is "from before" "$(tmux capture-pane -p -S - -t long | head -n 3 | tr '\n' ' ')" "1 2 3 "
is "all lines" "$(tmux capture-pane -p -S - -t long | sed -n '$!p' | grep -c '^[0-9][0-9]*$')" 501
is "some lines" "$(tmux capture-pane -p -S -2 -E -1 -t long | wc -l)" 2
is "long lines whole" "$(tmux capture-pane -p -J -t long | grep -c '^0\{59\}7')" 1
tmux clear-history -t long; is "forgotten" "$(tmux display -p -t long '#{history_size}')" 0
tmux kill-session -t long
tmux new -d -s color 'printf "\033[1;31mred\033[0m plain"; sleep 100'
shows "text without colors" "red plain" color
has "text with colors" "$(tmux capture-pane -ep -t color)" "$(printf '\033[0;1;31mred\033[0m plain')"
tmux kill-session -t color

# Windows and panes
is "a new window" "$(tmux new-window -t work -n logs -P -F '#I:#W' 'sleep 100')" "1:logs"
is "windows" "$(tmux list-windows -t work -F '#I #{window_active} #{window_panes}' | tr '\n' ',')" "0 0 1,1 1 1,"
is "a split" "$(tmux split-window -h -t work:logs -P -F '#{pane_width}x#{pane_height}' 'sleep 100')" "59x40"
tmux split-window -v -l 10 -t work:logs.0 'sleep 100'
is "panes" "$(tmux list-panes -t work:logs -F '#P #{pane_left},#{pane_top} #{pane_width}x#{pane_height}' | tr '\n' ';')" \
    "0 0,0 60x29;1 0,30 60x10;2 61,0 59x40;"
tmux resize-pane -t work:logs.1 -y 20
is "another size" "$(tmux display -p -t work:logs.0 '#{pane_height}')" 19
tmux select-layout -t work:logs even-horizontal
is "an arrangement" "$(tmux list-panes -t work:logs -F '#{pane_height}' | uniq)" 40
tmux select-pane -t work:logs.0; tmux select-pane -t work:logs -R
is "the next pane" "$(tmux display -p -t work:logs '#P')" 1
tmux kill-pane -t work:logs.2; tmux kill-pane -t work:logs.1
is "one is left" "$(tmux list-panes -t work:logs | wc -l)" 1
tmux break-pane -s work:logs.0 2>&1 | grep -q "only one" || is "a single pane" broken fine
tmux rename-window -t work:logs other; tmux select-window -t work:0
is "names" "$(tmux lsw -t work -F '#W#F' | sed -n 2p)" "other-"
tmux move-window -s work:other -t work:7; is "moved" "$(tmux lsw -t work -F '#I' | tr '\n' ' ')" "0 7 "
tmux kill-window -t work:7
is "no such window" "$(tmux select-window -t work:7 2>&1)" "can't find window: 7"
is "no such pane" "$(tmux send-keys -t work:0.9 x 2>&1)" "can't find pane: 9"

# Buffers, options, and waiting
printf 'one\ntwo' | tmux load-buffer -; is "a buffer" "$(tmux show-buffer)" "$(printf 'one\ntwo')"
tmux set-buffer -b named 'echo pasted'; tmux paste-buffer -b named -t work; tmux send-keys -t work Enter
shows "pasted" "
pasted" work
tmux save-buffer -b named /tmp/tmux-check/saved; is "saved" "$(cat /tmp/tmux-check/saved)" "echo pasted"
is "no such buffer" "$(tmux show-buffer -b nothing 2>&1)" "no buffer nothing"
is "an option" "$(tmux set -g history-limit 5000; tmux show -gv history-limit)" 5000
is "no such option" "$(tmux set -g nonsense 1 2>&1)" "invalid option: nonsense"
(tmux wait-for ready; echo woken > /tmp/tmux-check/woken) &
tmux send-keys -t work 'tmux wait-for -S ready' Enter
until_has "waiting" woken cat /tmp/tmux-check/woken
is "a condition" "$(tmux if-shell 'test 1 = 2' 'display -p yes' 'display -p no')" no
is "a program" "$(tmux run-shell 'echo "in #S"; exit 4' 2>&1; echo $?)" "in work
4"
tmux pipe-pane -t work 'cat > /tmp/tmux-check/piped'; tmux send-keys -t work 'echo for-the-pipe' Enter
until_has "a copy of everything" for-the-pipe cat /tmp/tmux-check/piped
is "no such command" "$(tmux nonsense 2>&1; echo $?)" "unknown command: nonsense
1"
is "several commands" "$(tmux display -p one \; display -p two | tr '\n' ' ')" "one two "
is "its place" "$(tmux run-shell 'echo $TMUX' | cut -d, -f1)" "$socket"

# Somebody looks at it
export -n TMUX_PANE
is "not without a terminal" "$(tmux attach -t work < /dev/null 2>&1)" "open terminal failed: not a terminal"
outer() { tmux -L outer "$@"; }
sees() { until_has "$1" "$2" outer capture-pane -p; }
tmux send-keys -t work 'clear; echo visible' Enter; shows "ready" visible work
outer new -d -s view -x 80 -y 24 "env -u TMUX tmux attach -t work; echo status-\$?; sleep 100"
sees "the session" visible
sees "the line at the bottom" "[work] 0:bash*"
is "somebody is there" "$(tmux ls -F '#{session_attached}')" 1
is "its size" "$(tmux display -p -t work '#{pane_width}x#{pane_height}')" 80x23
outer send-keys 'echo typed-$((1 + 1))' Enter; sees "typing" typed-2
outer send-keys C-b %; until_has "a key splits" 2 tmux display -p -t work '#{window_panes}'
sees "a line between" "│"
outer send-keys C-b x; sees "a question" "kill-pane 1? (y/n)"
outer send-keys y; until_has "the answer" 1 tmux display -p -t work '#{window_panes}'
outer send-keys C-b ,; sees "asks for a name" "(rename-window) bash"
outer send-keys C-u 'renamed' Enter; sees "the new name" "0:renamed*"
outer send-keys C-b c; sees "a new window" "0:renamed- 1:bash*"
outer send-keys C-b p; sees "the one before" "0:renamed* 1:bash-"
tmux display-message -t work "a message"; sees "a message" "a message"
outer send-keys 'seq 1 200' Enter; sees "numbers" 200
outer send-keys C-b PageUp; sees "looking back" "[22/"
outer send-keys g; sees "to the start" visible
outer send-keys q C-b ?; sees "the keys" "bind-key -T prefix"
outer send-keys q; tmux set -g prefix C-a; outer send-keys C-a d
sees "leaving" "[detached (from session work)]"
sees "without a mistake" status-0
is "the session stays" "$(tmux ls -F '#S #{session_attached}')" "work 0"
outer kill-server

# Work goes on without a terminal, also when that of its start is gone
script='sleep 1; echo finished > /tmp/tmux-check/after'
tmux -L first new -d -s login "tmux -L second new -d \"$script\"; sleep 0.3"
until_has "work goes on" finished cat /tmp/tmux-check/after
is "the server ended" "$(sleep 0.3; tmux -L second ls 2>&1)" "no server running on $TMUX_TMPDIR/tmux-0/second"

# Others cannot get in
is "only the user" "$(stat -c '%a %U' $TMUX_TMPDIR/tmux-0)" "700 root"
has "nobody else" "$(su alice -c "tmux -S $socket ls" 2>&1)" "Permission denied"
mkdir -p /tmp/tmux-check/tmux-1000; chmod 777 /tmp/tmux-check /tmp/tmux-check/tmux-1000
has "no strange directory" "$(su alice -c 'TMUX_TMPDIR=/tmp/tmux-check tmux new -d' 2>&1)" "unsafe permissions"

# A configuration
cat > /tmp/tmux-check/conf <<'END'
# a comment
set -g base-index 1 ; set -g status-left "<#S>"
bind r source-file ~/.tmux.conf \; display "again"
set -g mouse on
nonsense
END
is "mistakes are told" "$(tmux -L conf -f /tmp/tmux-check/conf new -d -s c 2>&1)" "/tmp/tmux-check/conf: unknown command: nonsense"
is "the rest counts" "$(tmux -L conf lsw -F '#I')" 1
has "a key" "$(tmux -L conf list-keys r)" 'source-file ~/.tmux.conf \; display again'
tmux -L conf kill-server

tmux new-session -d -s last 'sleep 4321'; until pgrep -f '^sleep 432[1]' > /dev/null; do sleep 0.1; done
tmux kill-server; is "the end" "$(tmux ls 2>&1)" "no server running on $socket"
is "nothing is left" "$(pgrep -f 'tmux: server')" ""
is "programs end with their terminal" "$(sleep 0.3; pgrep -a -f '^sleep 432[1]')" ""
rm -rf /tmp/tmux-check
echo "tmux.sh: $passed passed, $failed failed"
