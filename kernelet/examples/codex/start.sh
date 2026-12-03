#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Prepare the Codex guest environment and open a shell."
    exit 0
fi

set -eu

cd "$HOME"
mkdir -p .codex
cp /opt/demo/config.toml .codex/config.toml
# Store the CLI compressed in the boot image to keep the initial guest grant small.
gzip -d /usr/local/bin/codex.gz
chmod +x /usr/local/bin/codex
/opt/llama-server -m /opt/model.gguf -a qwen3 --host 127.0.0.1 --port 8176 \
    --parallel 1 -t 1 -tb 1 -c 4096 -ctk q8_0 -ctv q8_0 -b 128 -ub 32 \
    --cache-ram 0 --ctx-checkpoints 0 --no-warmup --no-repack --reasoning off \
    --temp 0 -n 128 > /tmp/model.log 2>&1 &
export PS1='codex# '
exec /bin/sh
