# 码札云空间自部署指南（C7）

> 适用范围：**免费自部署** 与 **官方收费托管** 使用同一镜像、同一数据格式、同一套代码。
> 本文只讲自部署（C7）；托管的计费 / SLA / 区域 / 隐私（Q9）在 C8 单独制定，不影响本文契约。
> 契约来源：`SPEC.md` D137、`docs/CLOUD-SPEC.md` §7。

## 0. 先决条件与安全边界

- 服务端默认 `MAZHA_CLOUD_STORE=postgres`，数据库不可用时**直接退出**，不静默降级到内存后端。
- 服务端只提供明文 HTTP；**公网访问必须经 TLS 反向代理**（§3），不要把 `8788` 直接暴露到公网。
- 注册默认关闭（`MAZHA_CLOUD_REGISTRATION_ENABLED=false`）；首个管理员由引导流程或显式开启注册后创建。
- 密码 / token / 分享密钥绝不写进备份清单、日志或设置文件；数据库密码只经 `PGPASSWORD` 传给 `pg_dump` / `pg_restore`。
- 桌面端 Local-only 模式（未配置 `cloud_server_url`）**零云请求**，本文所有部署操作与本地编辑器无关。

## 1. 全新机器：docker-compose 一条命令启动

```bash
git clone <仓库地址> mazha-notes && cd mazha-notes
cp .env.example .env
# 编辑 .env，填入两个强随机值（openssl rand -hex 24）
docker compose up -d --build
docker compose logs -f server      # 看到「已启动」即成功
curl http://127.0.0.1:8788/healthz  # 应返回 200
```

compose 已包含：

- `db`：`postgres:16-alpine`，数据落在命名卷 `pgdata`；不映射宿主端口，仅同网络内可达，带 `pg_isready` 健康检查。
- `server`：本仓库 `Dockerfile` 构建的多阶段镜像，只绑定 `127.0.0.1:8788`，资产落在命名卷 `assdata`。
- 服务端启动时会**自动幂等执行全部只增迁移**（001–004），无需手动 init；需要手动诊断时用 `mzctl`（§5）。

> 网络受限或 CPU / 内存受限的机器上，`--build` 可能遇到镜像拉取失败或 Rust 编译卡死；这类环境的实测排障见 §9。

也可以用单二进制部署（不走 Docker）：安装 PostgreSQL 15+，然后：

```bash
cargo build --release -p mazha-cloud-server   # 产出 target/release/mazha-cloud-server 与 mzctl
export MAZHA_CLOUD_DATABASE_URL='postgres://mazha:<密码>@127.0.0.1:5432/mazha'
export MAZHA_CLOUD_BIND='127.0.0.1:8788'
export MAZHA_CLOUD_DATA_DIR='./data'
./target/release/mazha-cloud-server
```

完整环境变量见 `docs/CLOUD-SPEC.md` §7 与 `crates/mazha-cloud-server/src/config.rs`；`MAZHA_CLOUD_HOSTED` 只影响实例发现展示字段，不改变功能或数据格式。

## 2. 迁移与升级（只增不删）

- 迁移脚本位于 `crates/mazha-cloud-server/migrations/`（001–004），全部 `IF NOT EXISTS` + `ON CONFLICT`，重复执行幂等；**只增表/索引/列，不删列、不改既有数据**。
- 升级步骤：备份（§4）→ 拉取新代码 → `docker compose up -d --build`（或替换二进制并重启）。服务端启动自动迁移；也可先手动确认：

```bash
docker compose exec server mzctl migrate     # 幂等；init 为同义别名
docker compose exec server mzctl check       # 打印已登记版本、各表行数、资产目录
```

- 旧客户端至少兼容两个 API 版本；实例发现 `/api/v1/instance` 声明 `version` / `content_protocol` / `capabilities`，客户端据此判断兼容性。

## 3. TLS 反向代理（必须）

服务端不内置 TLS。以下两例把公网 HTTPS 终结在反代，再回源到 `127.0.0.1:8788`。

**Caddy（自动申请 Let's Encrypt 证书）**：

```
cloud.example.com {
    reverse_proxy 127.0.0.1:8788
}
```

**Nginx**：

```nginx
server {
    listen 443 ssl http2;
    server_name cloud.example.com;
    ssl_certificate     /etc/letsencrypt/live/cloud.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/cloud.example.com/privkey.pem;
    client_max_body_size 40m;   # 略大于 MAZHA_CLOUD_MAX_UPLOAD_BYTES（默认 32 MiB）
    location / {
        proxy_pass http://127.0.0.1:8788;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

反代需透传 `X-Forwarded-For` / `X-Real-IP`（限流在缺认证时按客户端 IP 分桶）；把 compose 的 `ports` 保持回环绑定，只让反代进程访问该端口。

## 4. 备份与恢复

备份 = Postgres 自定义格式转储 + 资产目录逐字节副本 + 带 SHA-256 的清单。凭据只经环境变量传递，清单不含任何密码 / 连接串。

```bash
# 备份到新目录（已存在且非空会拒绝覆盖，避免混入旧文件）
docker compose exec server mzctl backup /app/data/backups/2026-11-26

# 纯校验，不需要数据库
docker compose exec server mzctl verify /app/data/backups/2026-11-26

# 恢复到目标实例：先校验清单，再 pg_restore 并复制资产
docker compose exec server mzctl restore /app/data/backups/2026-11-26
docker compose exec server mzctl check
```

备份目录布局：

```
backup-manifest.json   # 版本、创建时间、dump 摘要、资产相对路径→SHA-256、工具版本
database.dump          # pg_dump --format=custom
assets/<hash[0..2]>/<hash>   # 内容寻址资产副本
```

- `verify` 逐字节比对 dump 与清单列出的每个资产；清单格式版本高于工具支持范围时拒绝恢复。
- 备份目录里多出的资产文件不影响校验（允许运行中备份后新增写），但清单列出的文件缺失或篡改一定失败。
- 建议定时把备份目录 `tar` 后异地留存；文档与附件需一起备份，缺一不可。

## 5. 运维命令一览

| 命令 | 作用 | 是否连库 |
| --- | --- | --- |
| `mzctl init` / `mzctl migrate` | 幂等执行只增迁移并打印已登记版本 | 是 |
| `mzctl check` | 只读诊断：迁移版本、核心表行数、资产目录 | 是 |
| `mzctl backup <目录>` | 导出 dump + 资产副本 + 清单，随后自校验 | 是 |
| `mzctl verify <目录>` | 纯校验备份完整性 | 否 |
| `mzctl restore <目录>` | 校验后恢复数据库与资产 | 是 |

依赖外部 `pg_dump` / `pg_restore`（镜像运行阶段默认不含；可 `apt-get install postgresql-client` 或用宿主工具对挂载卷操作）。无真实 Postgres 的环境中，`ops` 模块的清单 / 摘要 / 脱敏逻辑有纯 Rust 单测覆盖，不依赖数据库。

## 6. 回滚

1. 停写：暂停客户端推送（或在反代层暂时拒绝写请求）。
2. 恢复旧版本代码（镜像 tag 或二进制），保持数据卷不变。
3. 如需回退数据，用目标时间点的备份执行 `mzctl restore`，再 `mzctl check` 核对行数。
4. 由于迁移只增不删，旧代码读取新版本库通常安全；若版本跨度大，先在预发环境验证。

## 7. 健康检查与监控

- `GET /healthz`：存活探针（200）。
- `GET /metrics`：纯文本 `mazha_cloud_up 1`，**不含任何凭据或业务数据**。
- 限流：写请求按认证用户（否则 IP）进程内令牌桶，超限 429 + `Retry-After`；多实例部署应在反代层做统一限流（进程内桶不跨实例共享）。
- 并发安全：限流桶由 `Mutex` 保护，压测验证突发额度在多线程争抢下不被突破。

## 8. 迁出（为 C8 托管对等准备）

- 文档与正文可通过导出接口按 `doc_uuid` 逐篇导出（HTML / PDF / DOCX / EPUB），整库可导出带 manifest 的 ZIP（含附件）。
- 附件按内容寻址，导入时改写链接为 `/assets/<hash>`；`doc_uuid` 稳定，恢复 / 回滚不漂移。
- 用 `mzctl backup` 得到的转储 + 资产副本可在全新机器 `mzctl restore`，实现完整迁出，不锁数据、不锁功能。

## 9. 受限环境实测排障（低配 / 内网机器）

本节来自一台 16 GB 内存、4 CPU、Docker VM 仅 2 CPU / 8 GB 的 macOS 机器上的真实部署记录。默认按 §1 构建即可；只有遇到下述现象才需要应用这些适配。

### 9.1 构建报找不到 `vendor/jetscii`

`Cargo.toml` 的 `[patch.crates-io]` 指向仓库内 `vendor/jetscii-0.4.4`，若 Dockerfile 只 `COPY crates/` 而漏了 `COPY vendor/ vendor/`，容器内 `cargo build --release --locked` 必然失败。确认构建上下文含 `vendor/`，且 Dockerfile 在 `cargo build` 之前有以下一行（该修复已进入 `main`，commit `3af1f14`）：

```dockerfile
COPY vendor/ vendor/
```

用 `git archive` 等导出干净快照部署时，同样要确保 `vendor/` 被打进归档。

### 9.2 镜像拉取失败（`failed to fetch anonymous token`）

从该网络拉 Docker Hub 官方镜像反复报 `read: connection reset by peer`（`rust:1-slim`、`debian:bookworm-slim` 均失败）。可行做法是从镜像加速站拉取后重打 tag：

```bash
docker pull m.daocloud.io/docker.io/library/rust:1-slim
docker tag  m.daocloud.io/docker.io/library/rust:1-slim rust:1-slim
docker pull m.daocloud.io/docker.io/library/postgres:16-alpine
docker tag  m.daocloud.io/docker.io/library/postgres:16-alpine postgres:16-alpine
```

- 修改 `~/.docker/daemon.json` 的 `registry-mirrors` 未必生效（实测仍走匿名 token 失败），改动前先备份、失败后恢复。
- 运行阶段若 `debian:bookworm-slim` 一直拉不下来，可临时改用 `rust:1-slim` 作为运行镜像（基于 Debian、自带 CA 证书）。这属于**临时适配**，正式镜像仍以仓库 `Dockerfile` 为准。

### 9.3 编译卡死 / 大量 swap

默认并行编译 Typst 相关依赖时会把 Docker VM 的 swap 打满、长时间停在同一个 crate。降为单作业后一次构建成功（约 53 分钟，日志时间戳持续增长即健康，不要中断）：

```dockerfile
ENV CARGO_BUILD_JOBS=1
```

判断“卡死”还是“慢”：`tail -f` 构建日志，只要出现新的 `Compiling xxx` 时间戳就在推进；`cargo build` 阶段的 manifest warning（如 `unused_workspace_package_fields`、`missing_lints_inheritance`）是警告，不是错误。

### 9.4 数据库初始化慢导致健康检查 starting

`postgres:16-alpine` 首次初始化 `initdb` 在 post-bootstrap 阶段可能耗时约 1 分钟，期间 `docker compose up` 停在各容器 `Waiting`，`pg_isready` 报 `no response`。日志里 `WARNING: no usable system locales were found` 非致命。等待到 `docker inspect` 显示 `healthy` 后，`server` 会自动启动，无需干预。宿主机上另一个已停止的旧 `postgres` 容器占用 `5432` 宿主端口不冲突——compose 的 `db` 只绑定容器网络、`server` 只绑回环 `127.0.0.1:8788`。

### 9.5 验收要点

部署完成后可用以下请求快速核对（详细用例可复用验收脚本 `acceptance.sh`）：

```bash
curl http://127.0.0.1:8788/healthz     # {"status":"ok","version":"..."} → HTTP 200
curl http://127.0.0.1:8788/metrics     # mazha_cloud_up 1（无需 token）
curl http://127.0.0.1:8788/api/v1/instance   # hosted=false、content_protocol、capabilities
```

注意：**所有写请求（POST / PATCH / DELETE）必须带 `Idempotency-Key` 请求头**，包括 `auth/register`、`auth/login`。重复运行验收脚本时要用时间戳生成唯一的 key 与 slug，否则会命中幂等缓存或触发 `conflict`。本次实测 23 项检查全部通过（健康 / 实例 / 指标、登录、知识库与多级文件夹、中文导入与 dry-run、中文搜索、导出 roundtrip、文档级分享的 CSP 与 `noindex`、用量、历史 / 回收站、4xx 诊断）。

### 9.6 备份 / 恢复：pg 客户端大版本必须匹配服务端

`mzctl backup/restore` 直接调用系统 PATH 里的 `pg_dump` / `pg_restore`，而镜像运行阶段**默认不含**这些工具（见 §5）。在容器内安装时务必让客户端大版本与数据库服务端匹配（本例服务端为 `postgres:16-alpine`）：

- 在 Debian 13（如临时用的 `rust:1-slim`）上 `apt-get install postgresql-client` 默认装 **PG17**。PG17 的 `pg_dump` 会把 `SET transaction_timeout = 0;`（PG17 新增参数）写进 dump，PG16 服务端 `pg_restore` 时报 `unrecognized configuration parameter "transaction_timeout"` 并以退出码 1 中止，`mzctl` 随即判恢复失败（此时库可能已被部分改写）。
- 正解是从 pgdg 源装匹配版本并把二进制链到 PATH（容器内需 `root` 执行）：

```bash
# 前提：已 curl 官方 key 到 /usr/share/keyrings/postgresql.gpg，并加入 trixie-pgdg 源
apt-get install -y postgresql-client-16
ln -sf /usr/lib/postgresql/16/bin/pg_dump  /usr/local/bin/pg_dump
ln -sf /usr/lib/postgresql/16/bin/pg_restore /usr/local/bin/pg_restore
```

- 正式 `debian:bookworm-slim` 运行阶段默认 PG15 客户端，对 PG16 服务端无此问题；本坑仅在临时改用 `rust:1-slim`（trixie）时出现。
- 判定"版本错配"而非项目 bug：`pg_restore -f - <dump> | grep transaction_timeout` 命中即证。

### 9.7 运维验收实测结果（同一台远程机器）

在真实 Postgres 上完成 C7 运维项，`mzctl` 全部通过：

| 项 | 结果 |
| --- | --- |
| `mzctl migrate` 连跑两次 | 幂等，均登记版本 1–4 |
| `mzctl check` | 打印 1–4 与 14 张表行数，连接串脱敏 `***` |
| `backup` → `verify` | 清单 version 1 + dump SHA-256 + 资产副本，`verify` 通过 |
| 清单泄露检查 | 无密码 / 连接串 / 凭据 |
| 篡改 `database.dump` 一字节后 `verify` | 报「摘要不匹配」并退出码 1 |
| 备份目录非空时重跑 `backup` | 拒绝覆盖 |
| 归档一个空间（spaces 3→2）后 `restore` | 精确恢复到 3/3，退出码 0 |
| `mzctl bill self-hosted\|starter\|pro\|auto` | 只读中文用量，`auto` 推荐最小档（starter） |
| `GET /metrics` / `/healthz` | `mazha_cloud_up 1`（无凭据）/ `{"status":"ok"}` |
| 限流压测单测 | `rate_limiter_never_oversells_under_contention` 通过（本地纯逻辑） |
