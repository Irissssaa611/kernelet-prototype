# Kernelet examples

Each demo opens a guest shell. The three chat demos run their models locally. Redis and SQLite give you a private database to experiment with.

| Demo | Try it |
|---|---|
| [DeepSeek Harness with Qwen3-0.6B](deepseek-harness/README.md) | Start `dsh` and ask for a joke. |
| [OpenClaw with Qwen2.5-0.5B](openclaw/README.md) | Start `claw-chat` for a conversation with the embedded agent. |
| [Codex CLI with Qwen3-0.6B](codex/README.md) | Open the Codex terminal interface and chat with the local model. |
| [Redis leaderboard](redis/README.md) | Give a racer a boost and watch the rankings change. |
| [SQLite café](sqlite/README.md) | Query a café menu and add your own drink. |

## Writing an example

Start each example Dockerfile from an identifiable public base, such as Alpine or an image published by the application’s maintainers. Show how to install the application and its dependencies and, for a local agent, how to add the inference server and model weights. A reader should be able to reproduce or adapt the image from that recipe. A locally tagged, preassembled demo image or a root filesystem tarball hides those steps and does not meet this requirement. Offline caches may supply the same pinned build inputs.

With network access, build any example directly from its directory using `docker build --platform=linux/amd64 .`. Use the Dockerfile to select the entry point. Keep long shell scripts and application configuration files in the example directory, in their native formats, and install them with `COPY`. If a Dockerfile uses a heredoc or a series of `RUN printf` or `echo` commands to write a script or configuration file, move that content into its own file.

List every local file used by `COPY`, `ADD` or a build bind mount in `IMAGE_INPUTS` in the example Makefile. Include `../../runkl/workflow/image.mk` to share the image build recipe. Run `make image` in the example directory to build its image. The shared rule also tracks the Dockerfile, Makefiles and applicable Docker ignore files.

Use the repository’s `make run-runkl DOCKERFILE=./examples/<name>/Dockerfile` command to run the demo. Explain a wrapper’s purpose and implementation in comments in the script itself.

Write each example’s English README for someone trying the app for the first time. Say what the demo does, show how to start it, and give one or two things to try. For an interactive app, show how to exit. Chat prompts can be playful and open-ended. Keep test procedures and expected results with the tests, and record validation runs in the development goal.

### Offline inputs and disposable build state

Ship the pinned inputs needed for an offline build in the Kernelet development image and keep required settings, such as manager VM memory, in version-controlled configuration. Treat `kernelet/.build/` as disposable. A fresh checkout with an empty build directory must run the example offline with the standard make command. The workflow must restore any needed caches automatically, including the manager’s local copy of each base image.
