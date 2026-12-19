FROM rust:1-bookworm AS rust-builder

WORKDIR /app/server
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
RUN cargo build --release --locked

FROM node:22-bookworm-slim AS node-deps

WORKDIR /app
COPY package*.json ./
RUN npm ci --omit=dev

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=rust-builder /app/server/target/release/virtualtabletop-server /usr/local/bin/virtualtabletop-server
COPY --from=node-deps /app/node_modules ./node_modules
COPY assets ./assets
COPY client ./client
COPY library ./library
COPY validator ./validator
COPY config.template.json ./config.template.json

VOLUME ["/app/save"]
EXPOSE 8272

CMD ["virtualtabletop-server"]
