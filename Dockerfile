# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

WORKDIR /app

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        pkg-config \
        libssl-dev && \
    rm -rf /var/lib/apt/lists/*

COPY . .

RUN cargo build --release

FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        libssl3 && \
    rm -rf /var/lib/apt/lists/*

RUN useradd --system --create-home app

WORKDIR /home/app

COPY --from=builder /app/target/release/clairity /usr/local/bin/clairity
COPY --from=builder /app/robots.txt /home/app/robots.txt

USER app

EXPOSE 3000

CMD ["clairity"]
