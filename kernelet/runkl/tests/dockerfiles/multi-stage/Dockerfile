# SPDX-License-Identifier: MPL-2.0
FROM alpine:3.22.8 AS base

FROM base AS build
ARG VARIANT=release
RUN printf '%s\n' "$VARIANT" > /variant

FROM base
COPY --from=build /variant /variant
CMD ["/bin/cat", "/variant"]
