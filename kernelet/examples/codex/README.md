# Chat with Codex CLI

Run the Codex terminal interface with a local Qwen3-0.6B model. Both run inside the guest.

From `kernelet/` in the [development container](../../book/src/runkl/developer-guide.md#quick-start), start the guest.

```sh
make run-runkl DOCKERFILE=./examples/codex/Dockerfile
```

Allow about a minute on the first launch to start the manager VM and build the image. Later launches reuse the image. At `codex#`, open Codex in the current terminal.

```sh
codex --no-daemon
```

You can now chat with Codex.

Type `/quit` to return to the shell, then `exit` to leave the guest.
