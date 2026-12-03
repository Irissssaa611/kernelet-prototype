#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# The image installs this script as dsh. The entry point passes --guest-shell
# to start the local model in the background and open a guest shell.
#
# DeepSeek Harness's headless profile handles one task per process. For a
# conversation, this wrapper reads the session ID from the first turn's final
# JSON event and passes it to subsequent processes with --session-id. Harness
# stores the conversation history. Arguments or piped input select a single turn.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 [--guest-shell | HARNESS_ARGS...]" \
        "Open the guest shell or pass the arguments to the DeepSeek harness."
    exit 0
fi

set -eu

# At guest startup, load the model while the user gets a shell.
if [ "$#" -eq 1 ] && [ "$1" = "--guest-shell" ]; then
    cd /work
    (
        tar xzf /opt/dsh.tgz -C /work
        exec /opt/llama-server -m /opt/model.gguf -a demo --host 127.0.0.1 --port 8176 \
            --jinja --reasoning-budget 0 --chat-template-kwargs "$CHAT_OPTIONS" \
            --no-repack --no-warmup -c 1536 -ctk q8_0 -t 1 -tb 1 -b 64 -ub 16 --temp 0 -n 128
    ) </dev/null >/tmp/inference.log 2>&1 &
    MODEL_PID=$!
    export MODEL_PID
    export PS1='deepseek# '
    if [ -t 0 ]; then
        echo 'Guest shell ready. Type dsh to ask the local agent a question.'
    fi
    exec /bin/sh
fi

harness() {
    node --max-old-space-size=128 /work/node_modules/@deepseek-ai/dsh/lib/bin.js \
        headless --patch /opt/readonly.yml --permission-mode read-only "$@"
}

for i in $(seq 1 120); do
    wget -qO /dev/null http://127.0.0.1:8176/health 2>/dev/null && break
    kill -0 "$MODEL_PID" 2>/dev/null || break
    sleep 1
done
if ! wget -qO /dev/null http://127.0.0.1:8176/health 2>/dev/null; then
    echo 'Local model unavailable. See /tmp/inference.log.' >&2
    exit 1
fi

if [ "$#" -gt 0 ] || [ ! -t 0 ]; then
    harness "$@"
    exit
fi

echo 'Chat started. Type /exit or press Ctrl-D to return to the shell.' >&2
chat=$(mktemp -d)
trap 'rm -rf -- "$chat"' EXIT

while true; do
    printf 'Task> ' >&2
    IFS= read -r task || { printf '\n' >&2; break; }
    # The guest PTY echoes Enter as LF, leaving the cursor in the input column.
    if [ -t 2 ]; then printf '\r' >&2; fi
    case "$task" in
        /exit) break ;;
        '') continue ;;
    esac

    # Each headless process handles one turn. Resume the session created by the first.
    if [ -s "$chat/id" ]; then
        harness --session-id "$(cat "$chat/id")" -- "$task" || continue
    elif harness --json -- "$task" > "$chat/events"; then
        node - "$chat" <<'JS' || continue
const fs = require('node:fs');
const dir = process.argv[2];
const events = fs.readFileSync(dir + '/events', 'utf8').trimEnd().split('\n');
const final = JSON.parse(events.at(-1));
if (final.type !== 'final' || final.reason?.kind !== 'completed' || !final.sessionId) {
    throw new Error('Harness did not complete the first turn');
}
fs.writeFileSync(dir + '/id', final.sessionId);
console.log(final.text);
JS
    fi
done
