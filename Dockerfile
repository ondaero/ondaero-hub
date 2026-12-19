# SPDX-License-Identifier: GPL-3.0-or-later
# Include the allowlisted Cargo manifests in the SBOM for the static musl binary.
ARG BUILDKIT_SBOM_SCAN_CONTEXT=true
FROM docker.io/library/rust:1-alpine@sha256:68c96a48cf7f805dc474b7f73379b03b79753d9894bf35d2fbdfa5c59b06e8b0 AS build
RUN apk add --no-cache musl-dev ca-certificates
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked && mkdir -m 0700 /data

FROM scratch
LABEL org.opencontainers.image.licenses="GPL-3.0-or-later"
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/target/release/ondaero-hub /ondaero-hub
COPY --from=build --chown=10001:10001 /data /data
USER 10001:10001
ENV ONDAERO_HUB_DB=/data/sync.db
VOLUME /data
# 47801: devices (TLS). 47802/udp: found on the local network.
EXPOSE 47801 47802/udp 8080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/ondaero-hub"]
