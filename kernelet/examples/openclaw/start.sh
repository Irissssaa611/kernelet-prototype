#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Prepare the OpenClaw guest environment and open a shell."
    exit 0
fi

set -eu

cd "$HOME"
cp /opt/demo/SOUL.md /opt/demo/IDENTITY.md .
# Keep the npm tree in one archive until boot so rootfs creation needs few watches.
tar xzf /opt/openclaw.tgz -C /opt
rm /opt/openclaw.tgz
ln -s /opt/node_modules/openclaw/openclaw.mjs /usr/local/bin/openclaw
/opt/llama-server -m /opt/model.gguf -a qwen2.5 --host 127.0.0.1 --port 8176 \
    --parallel 1 -t 1 -tb 1 -c 16384 -ctk q8_0 -ctv q8_0 -b 128 -ub 32 \
    --cache-ram 0 --ctx-checkpoints 0 --no-warmup --no-repack --temp 0 \
    -n 128 >/tmp/model.log 2>&1 &
export OPENCLAW_NO_RESPAWN=1 OPENCLAW_DISABLE_BONJOUR=1 NODE_OPTIONS=--max-old-space-size=220
export PS1='openclaw# '
exec /bin/sh
