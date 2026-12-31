FROM rust:bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release --bin streamforge

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 ffmpeg curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 streamforge \
    && useradd --no-log-init -u 10001 -g streamforge -M -s /usr/sbin/nologin streamforge \
    && install -d -m 0700 -o streamforge -g streamforge /data
COPY --from=build /src/target/release/streamforge /usr/local/bin/streamforge
COPY config/docker.toml /etc/streamforge.toml
USER 10001:10001
EXPOSE 8080
VOLUME ["/data"]
HEALTHCHECK --interval=20s --timeout=4s --start-period=10s \
    CMD curl -fsS http://127.0.0.1:8080/readyz || exit 1
ENTRYPOINT ["/usr/local/bin/streamforge", "--config", "/etc/streamforge.toml"]
CMD ["serve"]
