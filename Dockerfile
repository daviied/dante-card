# syntax=docker/dockerfile:1
# The Dante Card web app (dante-card-web). The audio services run natively: scripts/install.sh.
# Cross-compiles on the build machine, so the arm64 image builds fast without emulation.
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS build
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      arm64) echo aarch64-unknown-linux-gnu > /target && apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross ;; \
      amd64) echo x86_64-unknown-linux-gnu > /target ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac && rustup target add "$(cat /target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p dante-card-web --target "$(cat /target)" \
 && cp "target/$(cat /target)/release/dante-card-web" /dante-card-web

FROM debian:bookworm-slim
# util-linux (chrt, setpriv) is part of the base image.
COPY --from=build /dante-card-web /usr/local/bin/dante-card-web
COPY docker/entrypoint.sh /entrypoint.sh
RUN chmod 0755 /entrypoint.sh
ENV DANTE_CARD_DATA_DIR=/data
VOLUME /data
EXPOSE 8080/tcp 9000/udp
ENTRYPOINT ["/entrypoint.sh"]
