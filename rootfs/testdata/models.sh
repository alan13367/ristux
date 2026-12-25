#!/bin/bash
# Checks the model service. A stand-in for a provider has to be at 10.0.2.100.
passed=0 failed=0
is() {
    if [ "$2" = "$3" ]; then passed=$((passed + 1)); else
        failed=$((failed + 1)); printf 'FAILED: %s: %s instead of %s\n' "$1" "$2" "$3"; fi
}
has() { case "$2" in *"$3"*) passed=$((passed + 1)) ;; *)
    failed=$((failed + 1)); printf 'FAILED: %s: no %s in %s\n' "$1" "$3" "${2:0:300}" ;; esac }
lacks() { case "$2" in *"$3"*) failed=$((failed + 1)); printf 'FAILED: %s: %s in it\n' "$1" "$3" ;;
    *) passed=$((passed + 1)) ;; esac; }

here=http://127.0.0.1:4141
key=the-secret-key
for i in 1 2 3 4 5 6 7 8 9 10; do [ -S /run/models/all.sock ] && break; sleep 0.5; done
useradd -m asker; useradd -m other
as() { su "$1" -c "$2" 2>&1; }

is "whose service" "$(ps -eo user,args | grep '[m]odels serve' | cut -d' ' -f1)" models
has "nothing yet" "$(models 2>&1)" "no models yet"
has "asking nobody" "$(models ask x 2>&1 </dev/null)" "no models yet"

# Providers
has "a wrong key" "$(echo wrong-key | models add strict http://10.0.2.100/strict/v1 2>&1)" "refuses the key"
lacks "a wrong key is not repeated" "$(echo wrong-key | models add strict http://10.0.2.100/strict/v1 2>&1)" wrong-key
is "add" "$(echo $key | models add strict http://10.0.2.100/strict/v1 2>/dev/null)" "strict: 2 models"
is "add without a key" "$(models add --no-key free http://10.0.2.100/v1 test)" "free: 1 models"
is "a key is not sent elsewhere" "$(models add strict http://10.0.2.100/v1 test </dev/null >/dev/null 2>&1; models ask -m strict/test x </dev/null)" "test heard: x (with no key)"
echo $key | models add strict http://10.0.2.100/strict/v1 2>/dev/null >&2
is "the key stays" "$(models add strict http://10.0.2.100/strict/v1 </dev/null >/dev/null 2>&1; models ask -m strict/test x </dev/null)" "test heard: x (with the key)"
is "list" "$(models | tr -s ' ')" "test free default
strict/test strict
other strict"
models default other
is "default" "$(models ask what is this </dev/null)" "other heard: what is this (with the key)"
is "standard input" "$(echo text | models ask)" "other heard: text (with the key)"
has "an unknown model" "$(models ask -m none x 2>&1 </dev/null)" "no model 'none'"
has "an address without a server" "$(models add --no-key x http://127.0.0.1:1/v1 2>&1)" "does not answer"
has "a wrong address" "$(models add --no-key x ftp://a/ 2>&1)" "http://"

# Users
is "a user asks" "$(as asker 'models ask hi </dev/null')" "other heard: hi (with the key)"
has "a user cannot add" "$(as asker 'models add --no-key x http://10.0.2.100/v1')" "only root"
has "a user cannot set a budget" "$(as asker 'models budget default none')" "only root"
has "nobody can read the keys" "$(as asker 'cat /var/lib/models/config.json')" "Permission denied"
has "HTTP" "$(as asker "curl -s $here/v1/chat/completions -d '{\"messages\":[{\"role\":\"user\",\"content\":\"net\"}]}'")" "other heard: net (with the key)"
has "root by HTTP" "$(curl -s $here/admin -d '{"do":"remove","name":"free"}')" "only root"
has "a page" "$(curl -s -H 'Origin: http://x' $here/v1/models)" "pages cannot"
has "a stream" "$(curl -sN $here/v1/chat/completions -d '{"stream":true,"messages":[{"role":"user","content":"x"}]}')" "data: [DONE]"
has "another API" "$(curl -s $here/v1/messages -d '{"messages":[]}')" "/v1/chat/completions"
is "usage" "$(as asker 'models usage' | tail -1 | awk '{print $2, $3, $4, $5, $6}')" "asker 2 200 40 strict/other"
lacks "usage of others" "$(as asker 'models usage')" root
has "root sees all" "$(models usage)" asker

# Budgets
models budget asker 300
has "the budget" "$(as asker 'models usage')" "240 of 300"
is "the last one" "$(as asker 'models ask hi </dev/null')" "other heard: hi (with the key)"
has "too much" "$(as asker 'models ask hi </dev/null')" "used up"
is "another user" "$(as other 'models ask hi </dev/null')" "other heard: hi (with the key)"
models budget asker none
is "no budget again" "$(as asker 'models ask hi </dev/null')" "other heard: hi (with the key)"
models budget default 1
has "for all others" "$(as asker 'models ask hi </dev/null')" "used up"
models budget default none

# Sandboxes
cd "$(mktemp -d)" || exit 1
ask="curl -s \$OPENAI_BASE_URL/chat/completions -H \"Authorization: Bearer \$OPENAI_API_KEY\" -d '{\"messages\":[{\"role\":\"user\",\"content\":\"in\"}]}'"
has "in a sandbox" "$(sandbox run --model=strict/test -- sh -c "$ask")" "test heard: in (with the key)"
has "with a network" "$(sandbox run -n all --model=strict/test -- sh -c "$ask")" "test heard: in (with the key)"
has "without a pass" "$(sandbox run --model=test -- curl -s $here/v1/models)" "needs a pass"
is "without a model" "$(sandbox run -- curl -s $here/v1/models; echo $?)" 7
is "still no network" "$(sandbox run --model=test -- curl -s http://10.0.2.100/v1/models; echo $?)" 7
has "another model" "$(sandbox run --model=test -- sh -c 'curl -s $OPENAI_BASE_URL/chat/completions -H "x-api-key: $OPENAI_API_KEY" -d "{\"model\":\"strict/test\"}"')" "may not use"
is "its list" "$(sandbox run --model=test -- sh -c 'curl -s $OPENAI_BASE_URL/models -H "x-api-key: $OPENAI_API_KEY"' | jq -r '.data[].id')" test
has "no settings" "$(sandbox run --model=test -- sh -c 'curl -s http://127.0.0.1:4141/admin -H "x-api-key: $OPENAI_API_KEY" -d {}')" "only root"
is "its budget" "$(sandbox run --model=test --tokens=200 -- sh -c "for i in 1 2 3; do $ask; echo; done" | grep -c heard)" 2
has "a pass ends" "$(curl -s $here/v1/models -H "x-api-key: $(sandbox run --model=test -- sh -c 'echo $OPENAI_API_KEY')" | jq -r '.data[].id')" other
has "an unknown model there" "$(sandbox run --model=none -- true 2>&1)" "no model 'none'"
# What an agent could look at, as root and with everything of the disk that a user can give.
is "the key in a sandbox" "$(sandbox run --read / --model=test -- sh -c 'env; cat /proc/*/environ /proc/*/cmdline /var/lib/models/* /run/models.log; ls /run/models' 2>/dev/null | grep -ac $key)" 0
is "the key in memory" "$(as asker 'cat /proc/$(pgrep -x models)/mem /proc/$(pgrep -x models)/environ' | grep -ac $key)" 0

# Yawl
mkdir -p ~/.yawl; cp /usr/share/testdata/yawl-models.json ~/.yawl/config.json
sandbox run --model=test --write . --write ~/.yawl -- yawl --json --no-stdin -m ristux:test Go > ../yawl.out
is "Yawl in a sandbox" "$(jq -r '.status, .tool_calls' ../yawl.out | tr '\n' ' ')" "completed 7 "
has "what Yawl did" "$(jq -r .text ../yawl.out)" "hello from an agent"

# A model on this computer
mkdir -p /srv; curl -s -o /srv/tiny.gguf http://10.0.2.100/tiny.gguf
engine() { pgrep -x nibble | wc -l; }
is "add a file" "$(cd /srv && models add local tiny.gguf)" "local: 1 models"
has "its name" "$(models)" "tiny "
is "it runs" "$(engine)" 1
local="{\"model\":\"tiny\",\"max_tokens\":5,\"temperature\":0,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}"
tokens() { jq -r '.usage.prompt_tokens, .usage.completion_tokens, .error.message' | tr '\n' ' '; }
is "it answers" "$(curl -s $here/v1/chat/completions -d "$local" | tokens)" "21 5 null "
is "in a sandbox without a network" "$(sandbox run --model=tiny -- sh -c "curl -s \$OPENAI_BASE_URL/chat/completions -H \"x-api-key: \$OPENAI_API_KEY\" -d '$local'" | tokens)" "21 5 null "
is "it counts" "$(models usage --json | jq '[.days[]["0"]["local/tiny"].output] | add')" 10
is "whose engine" "$(ps -eo user,comm | awk '$2 == "nibble" { print $1 }')" models
port=$(ss -Htln | grep -o '127.0.0.1:[0-9]*' | grep -v ':4141' | head -1)
has "nobody gets around the service" "$(as asker "curl -s http://$port/v1/models")" "invalid or missing API key"
is "its key is secret" "$(as asker 'cat /proc/$(pgrep -x nibble)/environ' 2>&1 | grep -ac NIBBLE)" 0
kill -9 "$(pgrep -x nibble)"; sleep 0.5
is "after a crash" "$(curl -s $here/v1/chat/completions -d "$local" | tokens)" "21 5 null "
curl -s $here/v1/chat/completions -d "$local" > ../a & curl -s $here/v1/chat/completions -d "$local" > ../b & wait %1 %2
is "two at once" "$(cat ../a ../b | tokens)" "21 5 null 21 5 null "
models add --context=100 local /srv/tiny.gguf > /dev/null; is "another context" "$(ps -eo comm,args | grep -c '^nibble .*--ctx 100')" 1
has "a file that is no model" "$(models add bad /etc/passwd.gguf 2>&1; cp /etc/passwd /srv/bad.gguf; models add bad /srv/bad.gguf 2>&1)" "does not start: "
is "one that nobody else can read" "$(install -m 600 /srv/tiny.gguf /srv/own.gguf; models add own /srv/own.gguf 2>&1 | grep -c "Permission denied; the user 'models'")" 1
has "a file with a key" "$(curl -s --unix-socket /run/models/all.sock http://x/admin -d '{"do":"add","name":"x","address":"file:/srv/tiny.gguf","key":"k"}')" "neither a key"
models remove local; is "it ends" "$(engine)" 0
is "it is gone" "$(models | grep -c tiny)" 0
mkdir -p /etc/systemd/system/models.service.d; printf '[Service]\nEnvironment=MODELS_IDLE=2\n' > /etc/systemd/system/models.service.d/idle.conf
systemctl daemon-reload; systemctl restart models; sleep 1
models add local /srv/tiny.gguf > /dev/null; is "it waits for more" "$(engine)" 1
sleep 3; is "it ends when nobody asks" "$(engine)" 0
is "it starts again" "$(curl -s $here/v1/chat/completions -d "$local" | tokens)" "21 5 null "
systemctl stop models; is "it ends with the service" "$(engine)" 0
rm -r /etc/systemd/system/models.service.d /srv/tiny.gguf /srv/own.gguf /srv/bad.gguf; systemctl daemon-reload; systemctl start models; sleep 1
models remove local

models remove free
lacks "remove" "$(models)" free
kill "$(pgrep -x models)"; sleep 3
has "it comes back" "$(models)" "default"
is "usage is kept" "$(models usage | grep -c asker)" 1
models remove strict; userdel -r asker; userdel -r other
echo "models.sh: $passed passed, $failed failed"
[ $failed = 0 ]
