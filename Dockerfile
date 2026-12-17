# SPDX-License-Identifier: GPL-3.0-or-later
# Ondaero Hub as one static binary (musl), in an image with nothing else in it.
FROM docker.io/library/rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && mkdir /data

FROM scratch
COPY --from=build /src/target/release/ondaero-hub /ondaero-hub
COPY --from=build --chown=10001:10001 /data /data
USER 10001:10001
ENV ONDAERO_HUB_DB=/data/sync.db
VOLUME /data
# 47801: devices (TLS). 47802/udp: found on the local network.
EXPOSE 47801 47802/udp
ENTRYPOINT ["/ondaero-hub"]
