# SPDX-License-Identifier: MPL-2.0

# A normal build compiles the dependency stage below.
ARG DEPENDENCIES=dependencies
FROM ubuntu:24.04 AS inference
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl cmake g++ make
WORKDIR /src
# The pinned source distribution includes the corresponding llama.cpp source tree.
RUN curl -fL https://files.pythonhosted.org/packages/6c/50/e3eba8a25c3927659da15d80bdc3f5ce8692f4f7cda16eeabde5185e1164/llama_cpp_python-0.3.38.tar.gz -o llama.tar.gz \
    && echo "0570c9736b5e2a239b651da18687238eeba7fc2369dcdfd8cbb009dc1321e23f  llama.tar.gz" | sha256sum -c - \
    && tar -xzf llama.tar.gz --strip-components=2 llama_cpp_python-0.3.38/vendor/llama.cpp
RUN cmake -S llama.cpp -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
        -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DLLAMA_OPENSSL=OFF -DLLAMA_BUILD_UI=OFF \
        -DLLAMA_BUILD_SERVER=ON -DLLAMA_BUILD_EXAMPLES=OFF -DLLAMA_BUILD_TESTS=OFF \
    && cmake --build build --target llama-server -j4

FROM alpine:3.22.8 AS weights
ADD https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/9217f5db79a29953eb74d5343926648285ec7e67/qwen2.5-0.5b-instruct-q4_k_m.gguf /model.gguf
RUN echo "74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db  /model.gguf" | sha256sum -c -

FROM node:24.22.1-bookworm-slim AS agent
WORKDIR /src
# Install openclaw 2026.3.2 and its locked Linux dependencies.
COPY package.json package-lock.json ./
RUN npm ci --omit=optional --ignore-scripts --no-audit --no-fund
COPY runtime-files.txt ./
RUN tar --dereference -czf /openclaw.tgz -T runtime-files.txt node_modules/openclaw/dist/*.js

FROM scratch AS dependencies
COPY --from=inference /src/build/bin/llama-server /opt/llama-server
COPY --from=weights /model.gguf /opt/model.gguf
# The inference server and native modules use the GNU loader and runtime libraries.
COPY --from=inference /lib/x86_64-linux-gnu/libc.so.6 \
    /lib/x86_64-linux-gnu/libdl.so.2 \
    /lib/x86_64-linux-gnu/libgcc_s.so.1 \
    /lib/x86_64-linux-gnu/libm.so.6 \
    /lib/x86_64-linux-gnu/libpthread.so.0 \
    /lib/x86_64-linux-gnu/librt.so.1 \
    /lib/x86_64-linux-gnu/libstdc++.so.6 \
    /lib/x86_64-linux-gnu/
COPY --from=inference /lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 /lib/ld-linux-x86-64.so.2
COPY --from=agent /usr/local/bin/node /usr/local/bin/node
COPY --from=agent /openclaw.tgz /opt/openclaw.tgz

FROM ${DEPENDENCIES} AS inputs

# The Linux GNU Node addons detect their libc from the guest userspace.
FROM busybox:1.37.0-glibc AS guest
COPY --from=inputs / /
WORKDIR /work
COPY start.sh openclaw.json claw-chat SOUL.md IDENTITY.md /opt/demo/
ENV HOME=/work PATH=/opt/demo:/usr/local/bin:/usr/bin:/bin OPENCLAW_CONFIG_PATH=/opt/demo/openclaw.json
ENTRYPOINT ["/bin/sh", "/opt/demo/start.sh"]
