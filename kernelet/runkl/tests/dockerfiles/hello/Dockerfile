# SPDX-License-Identifier: MPL-2.0
FROM alpine:3.22.8

WORKDIR /app
COPY hello.sh .
ENV GREETING=hello
ENTRYPOINT ["/bin/sh", "/app/hello.sh"]
CMD ["from image"]
