# 构建阶段：静态链接的 Rust 二进制
FROM rust:1-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# 运行阶段：只需 Chromium + FFmpeg
FROM debian:bookworm-slim
ENV DEBIAN_FRONTEND=noninteractive \
    MUSE2API_HOST=0.0.0.0 \
    MUSE2API_PORT=18610 \
    MUSE2API_CHROMIUM=/usr/bin/chromium \
    MUSE2API_CDP_PORT=19210

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      chromium ffmpeg ca-certificates fonts-wqy-zenhei tini \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /src/target/release/muse2api /usr/local/bin/muse2api
COPY admin.html /app/admin.html

VOLUME ["/app/data"]
EXPOSE 18610

# tini 负责收割 Chromium 的僵尸子进程
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["muse2api"]
