# SPDX-License-Identifier: MPL-2.0
ARG DEPENDENCIES=dependencies
FROM alpine:3.22.8 AS packages
RUN mkdir /packages && apk --no-cache fetch --output /packages --recursive sqlite \
    && test -f /packages/sqlite-3.49.2-r1.apk

FROM scratch AS dependencies
COPY --from=packages /packages /packages

FROM ${DEPENDENCIES} AS inputs

FROM alpine:3.22.8
RUN --mount=type=bind,from=inputs,source=/packages,target=/packages \
    apk add --no-network /packages/*.apk
WORKDIR /cafe
RUN --mount=type=bind,source=menu.sql,target=/tmp/menu.sql \
    sqlite3 cafe.db < /tmp/menu.sql
ENV PS1="sqlite# "
ENTRYPOINT ["/bin/sh"]
