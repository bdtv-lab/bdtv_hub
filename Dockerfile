# syntax=docker/dockerfile:1

# ---- builder ----
# BuildKit 原生支持 HTTP_PROXY / HTTPS_PROXY / NO_PROXY（及小写）预定义构建参数，
# 会自动透传至所有阶段的 RUN 且不写入最终镜像 ENV、不破坏构建缓存
FROM rust:1-slim-bookworm AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# ---- runtime ----
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/bdtv_hub /usr/local/bin/

WORKDIR /app

EXPOSE 7497

CMD ["bdtv_hub"]