# SPDX-License-Identifier: MPL-2.0
ARG DEPENDENCIES=dependencies
FROM alpine:3.22.8 AS packages
RUN mkdir /packages && apk --no-cache fetch --output /packages --recursive redis \
    && test -f /packages/redis-8.0.4-r0.apk

FROM scratch AS dependencies
COPY --from=packages /packages /packages

FROM ${DEPENDENCIES} AS inputs

FROM alpine:3.22.8
RUN --mount=type=bind,from=inputs,source=/packages,target=/packages \
    apk add --no-network /packages/*.apk
COPY redis-start /usr/local/bin/redis-start
COPY leaderboard.conf /etc/redis/leaderboard.conf
WORKDIR /data
ENV PS1="redis# "
ENTRYPOINT ["/bin/sh"]
