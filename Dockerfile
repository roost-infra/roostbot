# roostbot-server 的运行镜像。
#
# 构建需要 cmake + clang：TLS 走 rustls + aws-lc-rs（见根 Cargo.toml 的 reqwest 配置），
# aws-lc 的 C 依赖在 builder 里编译，运行镜像只需要 ca-certificates。
FROM rust:1.92-bookworm AS builder

RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libclang-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src
# 先复制清单，让依赖层可缓存；再复制源码。
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY apps ./apps
COPY contract ./contract
COPY models.json ./models.json

RUN cargo build --release --locked -p roostbot-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --create-home --uid 10001 roostbot

WORKDIR /app
COPY --from=builder /src/target/release/roostbot-server /usr/local/bin/roostbot-server
COPY models.json /app/models.json

# 数据目录（workspace / artifacts / memory / avatars 都在它下面）
RUN mkdir -p /app/data && chown -R roostbot:roostbot /app
USER roostbot

ENV ROOSTBOT_ENV=prod \
    ROOSTBOT_ADDR=0.0.0.0:8080 \
    ROOSTBOT_DATA_DIR=/app/data \
    ROOSTBOT_MODELS_PATH=/app/models.json

EXPOSE 8080
# 健康检查由编排层做 HTTP 探针（`GET /health/live` 轻量、`/health/ready` 探库）；
# 镜像里不带 curl，也不给二进制加一个只有容器用的 flag。
ENTRYPOINT ["/usr/local/bin/roostbot-server"]
