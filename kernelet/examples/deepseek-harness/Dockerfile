# SPDX-License-Identifier: MPL-2.0

# A normal build compiles the dependency stage below.
ARG DEPENDENCIES=dependencies
FROM ubuntu:24.04 AS inference
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl cmake g++ make
WORKDIR /src
# The pinned source distribution includes the corresponding llama.cpp source tree.
RUN curl -fL https://files.pythonhosted.org/packages/e4/b4/c8cd17629ced0b9644a71d399a91145aedef109c0333443bef015e45b704/llama_cpp_python-0.3.16.tar.gz -o llama.tar.gz \
    && echo "34ed0f9bd9431af045bb63d9324ae620ad0536653740e9bb163a2e1fcb973be6  llama.tar.gz" | sha256sum -c - \
    && tar -xzf llama.tar.gz --strip-components=2 llama_cpp_python-0.3.16/vendor/llama.cpp
RUN cmake -S llama.cpp -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
        -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DLLAMA_CURL=OFF \
        -DLLAMA_BUILD_SERVER=ON -DLLAMA_BUILD_EXAMPLES=OFF -DLLAMA_BUILD_TESTS=OFF \
    && cmake --build build --target llama-server -j4

FROM alpine:3.22.8 AS weights
ADD https://huggingface.co/ggml-org/Qwen3-0.6B-GGUF/resolve/afe8ad3577aa22500b3cd1c880f153b3b0e1cae8/Qwen3-0.6B-Q4_0.gguf /model.gguf
RUN echo "da2572f16c06133561ce56accaa822216f2391ef4d37fba427801cd6736417d4  /model.gguf" | sha256sum -c -

FROM node:24.15.0-bookworm-slim AS agent
WORKDIR /src
# Install @deepseek-ai/dsh 0.2.2-rc.5 and its locked Linux dependencies.
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY runtime-files.txt ./
RUN tar --dereference -czf /dsh.tgz -T runtime-files.txt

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
COPY --from=inference /lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 /lib64/ld-linux-x86-64.so.2
COPY --from=agent /usr/local/bin/node /work/bin/node
COPY --from=agent /dsh.tgz /opt/dsh.tgz

FROM ${DEPENDENCIES} AS inputs

FROM alpine:3.22.8 AS guest
COPY --from=inputs / /
WORKDIR /work
COPY headless.yml /opt/readonly.yml
ENV PATH=/work/bin:$PATH HOME=/work DSH_HOME=/work/config LOCAL_MODEL_KEY=local
ENV CHAT_OPTIONS='{"enable_thinking":false}'
COPY dsh.sh /usr/local/bin/dsh
ENTRYPOINT ["/usr/local/bin/dsh", "--guest-shell"]
