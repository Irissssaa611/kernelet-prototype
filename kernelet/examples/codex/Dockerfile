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
ADD https://huggingface.co/ggml-org/Qwen3-0.6B-GGUF/resolve/afe8ad3577aa22500b3cd1c880f153b3b0e1cae8/Qwen3-0.6B-Q4_0.gguf /model.gguf
RUN echo "da2572f16c06133561ce56accaa822216f2391ef4d37fba427801cd6736417d4  /model.gguf" | sha256sum -c -

FROM alpine:3.22.8 AS agent
WORKDIR /src
ADD https://registry.npmjs.org/@openai/codex/-/codex-0.169.0-linux-x64.tgz codex.tgz
RUN echo "89801b4b97faba562eb80fe0a833159ac79399be674022f4b1a0ccab1d153faa  codex.tgz" | sha256sum -c - \
    && tar -xzf codex.tgz --strip-components=4 package/vendor/x86_64-unknown-linux-musl/bin/codex \
        package/vendor/x86_64-unknown-linux-musl/codex-resources/bwrap \
    && gzip -n codex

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
COPY --from=agent /src/bwrap /src/codex.gz /usr/local/bin/

FROM ${DEPENDENCIES} AS inputs

FROM alpine:3.22.8 AS guest
COPY --from=inputs / /
WORKDIR /work
COPY start.sh config.toml instructions.md /opt/demo/
ENV HOME=/work TERM=xterm-256color
ENTRYPOINT ["/bin/sh", "/opt/demo/start.sh"]
