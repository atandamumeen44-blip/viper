FROM rust:1.83-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml ./
RUN mkdir -p src && echo 'fn main(){}' > src/main.rs \
    && cargo build --release || true \
    && rm -rf src target/release/deps/sharklet* target/release/sharklet* || true
COPY . .
RUN cargo build --release 2>&1 | tee /tmp/build.log \
    && test -f target/release/sharklet || (cat /tmp/build.log && exit 1)

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 sharklet
WORKDIR /app
COPY --from=builder /app/target/release/sharklet ./sharklet
COPY --from=builder /app/config ./config
RUN chown -R sharklet:sharklet /app
USER sharklet
ENV RUST_LOG=sharklet=info
ENV PORT=8080
EXPOSE 8080
CMD ["./sharklet"]
