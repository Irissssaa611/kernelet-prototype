# Chat with DeepSeek Harness

Chat with DeepSeek Harness offline. The agent and its Qwen3-0.6B model run together inside the guest.

Start the guest from `kernelet/` in the [development container](../../book/src/runkl/developer-guide.md#quick-start).

```sh
make run-runkl DOCKERFILE=./examples/deepseek-harness/Dockerfile
```

The first launch can take about a minute to start the manager VM and build the image. Later launches reuse the cached image.

At the guest’s `deepseek#` prompt, start the agent.

```sh
dsh
```

Ask anything at `Task>`. Try these one at a time.

```text
Tell me a joke.
Now tell me one about penguins.
```

Type `/exit` to leave the chat, then `exit` to leave the guest.
