# Chat with OpenClaw

Chat offline with OpenClaw and its local Qwen2.5-0.5B model inside a Kernelet guest.

From `kernelet/` in the [development container](../../book/src/runkl/developer-guide.md#quick-start), start the guest.

```sh
make run-runkl DOCKERFILE=./examples/openclaw/Dockerfile
```

Allow about a minute on the first launch to start the manager VM and build the image. Later launches reuse the image. At `openclaw#`, start a conversation.

```sh
claw-chat
```

You can now chat with OpenClaw.

Type `/exit` to return to the shell, then `exit` to leave the guest.
