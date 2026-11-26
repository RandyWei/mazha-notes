# 码札云空间服务端镜像（C7 自部署加固）。
# 多阶段构建：编译阶段用官方 Rust 镜像，运行阶段只带可执行文件与 CA 证书，
# 避免把编译器、源码与构建缓存带进生产镜像。

# ---------- 阶段一：编译 ----------
FROM rust:1-slim AS builder

# Debian 编译依赖：protobuf/openssl 等 crate 在部分平台需要 C 工具链与 SSL 头文件。
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# 先只复制清单文件并生成依赖骨架，让 Docker 缓存命中「依赖编译」层：
# 只有依赖变化时这一层才失效，源码改动无需重编全部第三方 crate。
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
# 根 Cargo.toml 的 [patch.crates-io] 把 jetscii 指向本地 vendor 补丁，
# 必须一并复制，否则容器内解析依赖时找不到补丁路径而构建失败。
COPY vendor/ vendor/
# platforms/ 是独立 workspace，不参与根构建；显式排除无需复制。
RUN cargo build --release --locked -p mazha-cloud-server --bin mazha-cloud-server \
    && cargo build --release --locked -p mazha-cloud-server --bin mzctl

# ---------- 阶段二：运行 ----------
FROM debian:bookworm-slim AS runtime

# 运行阶段需要 CA 证书（客户端校验 TLS 反代/外部依赖时用）与 tzdata（日志时间）。
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home mazha

WORKDIR /app

# 只拷贝编译产物：镜像内不含源码、编译器与 Cargo 缓存。
COPY --from=builder /build/target/release/mazha-cloud-server /usr/local/bin/mazha-cloud-server
COPY --from=builder /build/target/release/mzctl /usr/local/bin/mzctl

# 资产目录由挂载卷提供，容器内先建好并交给非 root 用户。
RUN mkdir -p /app/data/assets && chown -R mazha:mazha /app/data

USER mazha

# 默认监听 0.0.0.0 以便容器端口映射；公网必须经 TLS 反代（见 docs/DEPLOY.md）。
ENV MAZHA_CLOUD_BIND=0.0.0.0:8788 \
    MAZHA_CLOUD_DATA_DIR=/app/data \
    MAZHA_CLOUD_STORE=postgres

EXPOSE 8788

ENTRYPOINT ["/usr/local/bin/mazha-cloud-server"]
