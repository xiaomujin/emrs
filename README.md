# EMRS

Emby 兼容媒体服务器（Rust 实现）。目标：让 Emby 客户端（Infuse 等）直接对接——登录、媒体库、条目、播放、收藏/进度、扫描入库、云盘直链 307 全走 Emby 线协议。

## Docker 用法

镜像内含 `emrs-server` 二进制与 ffmpeg，监听端口 **8086**。配置 `emrs.yml` 与数据库 `data/emrs.db` 默认都落在工作目录 `/emrs`，**挂载 `/emrs` 一个卷即可持久化全部状态**。

### 获取镜像

**方式一：从 DockerHub 拉取**（最简单，无需编译）

正式 Release 会自动推送到 DockerHub，`:latest` 始终指向最新版，也可按版本号拉取：

```bash
docker pull kuronekoko/emrs:latest
docker pull kuronekoko/emrs:0.1.4   # 指定版本（去掉 tag 的 v 前缀）
```

**方式二：从 Release 下载镜像包加载**（无需编译，无法访问 DockerHub 时用）

发布 Release 会附带 `emrs-<tag>-docker.tar.gz`，加载后即可运行：

```bash
docker load < emrs-v0.1.0-docker.tar.gz
docker images | grep emrs
```

**方式三：本地构建**

```bash
docker build -t emrs:local .
```

### 运行

```bash
# 用命名卷持久化
docker run -d \
  --name emrs \
  -p 8086:8086 \
  -v emrs-data:/emrs \
  --restart unless-stopped \
  kuronekoko/emrs:latest
```

挂载本地目录也可以（便于直接改配置）：

```bash
docker run -d \
  --name emrs \
  -p 8086:8086 \
  -v "$PWD/emrs-docker:/emrs" \
  --restart unless-stopped \
  kuronekoko/emrs:latest
```

挂载媒体库（扫描入库需要容器内可访问媒体路径）：

```bash
docker run -d \
  --name emrs \
  -p 8086:8086 \
  -v emrs-data:/emrs \
  -v /path/to/media:/media:ro \
  --restart unless-stopped \
  kuronekoko/emrs:latest
```

之后在后台管理接口创建媒体库时，路径填容器内的 `/media/...`。

### docker-compose

```yaml
services:
  emrs:
    image: kuronekoko/emrs:latest   # 或本地构建的 emrs:local / 加载后的 emrs:v0.1.0
    container_name: emrs
    ports:
      - "8086:8086"
    volumes:
      - emrs-data:/emrs
      - /path/to/media:/media:ro
    restart: unless-stopped

volumes:
  emrs-data:
```

```bash
docker compose up -d
```

### 首次启动注意事项

- **配置自动生成后会退出一次**：若 `/emrs` 下没有 `emrs.yml`，程序会写入默认配置并退出，日志提示「请修改配置后重新启动」。配合 `--restart unless-stopped`，容器会自动重启并以默认配置继续运行（默认管理员密码打印在日志中）。想避免这次重启，可先手动放一份 `emrs.yml` 到挂载目录。
- **密钥来自配置文件，不读环境变量**：`playback.signing_key`、`tmdb.api_key` 等必须写进 `emrs.yml`（见 `crates/emrs-core/resource/default.yml` 的字段说明）。生产环境务必改掉默认 `signing_key` 与管理员密码。
- **代理**：如需 TMDB 抓取/剧照下载走代理，在 `emrs.yml` 的 `http.proxy_url` 配置；容器内 `127.0.0.1` 指向容器自身，宿主机代理请用宿主机内网 IP 或 `host.docker.internal`。

### 常用运维命令

```bash
docker logs -f emrs          # 查看日志（含初始管理员密码）
docker exec -it emrs sh      # 进入容器
docker stop emrs && docker rm emrs   # 停止并移除（数据在卷中，不丢）
```

## 二进制运行（Release 产物）

每个 Release 附带三个产物：

| 产物 | 说明 |
|---|---|
| `emrs-<tag>-x86_64-unknown-linux-musl` | Linux x86_64 静态二进制（无 glibc 依赖，裸文件不压缩） |
| `emrs-<tag>-x86_64-pc-windows-msvc.exe` | Windows x86_64 可执行文件 |
| `emrs-<tag>-docker.tar.gz` | Docker 镜像包（`docker load` 用） |

SQLite 已内嵌编译、TLS 走纯 Rust（ring），二进制开箱即用。ffmpeg 由 `ffmpeg-sidecar` 首次运行时自动下载，也可自行安装 `ffmpeg`/`ffprobe` 到 `PATH`。

```bash
# Linux（下载即二进制，加执行权限运行）
chmod +x emrs-v0.1.0-x86_64-unknown-linux-musl
./emrs-v0.1.0-x86_64-unknown-linux-musl   # 在当前目录生成 emrs.yml 与 data/

# Windows（PowerShell，直接运行）
.\emrs-v0.1.0-x86_64-pc-windows-msvc.exe
```

首次运行若当前目录无 `emrs.yml`，程序会写入默认配置后退出并提示「请修改配置后重新启动」——按提示改完再启动即可。

## 配置与播放行为（`emrs.yml`）

默认配置见 `crates/emrs-core/resource/default.yml`，监听端口默认 **8086**。密钥类字段只从 `emrs.yml` 读取，不读环境变量。

- **播放票据** `playback.ticket_ttl_secs`：默认 **21600 秒（6 小时）**，作为有效期下限；已知媒体时长时取 max(本值, 时长 + 1 小时)，长片不会被截断；非正值回退默认 6 小时。它作用于条目详情与 PlaybackInfo 中 `MediaSources[].DirectStreamUrl` 的 `/s/{ticket}` 短票据。
- **直链缓存** `playback.redirect_cache_ttl_secs`：默认 10800 秒（3 小时）；设为 `0` 时既不读取也不写入缓存。远端/STRM 直链取流返回 **307** 到解析后的地址；本地源按 Range 返回 200/206。
- **图片** `http.image_proxy`：默认 `false` 时返回 **308** 到图片原始 URL（缩放参数不生效）；设为 `true` 时由本机下载并直接返回图片字节。
- **后台流水线**为三阶段：Scan（扫描落库）→ Probe（探测流信息）→ Scrape（刮削元数据）。
- **已移除且不再生效的旧字段**：`cache.default_ttl_secs`、`cloud.drivers`。旧 `emrs.yml` 中保留这些字段仍可正常加载（解析时忽略），无需手工删除，但修改它们不会产生任何效果。

## 开发、构建与测试

最低支持 **Rust 1.100**（由 `Cargo.toml` 的 `rust-version` 声明，CI 另用 1.100 全目标检查）。本地在仓库根目录执行，依赖锁文件已提交：

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

`.github/workflows/ci.yml` 对普通 push/PR 在 Ubuntu 和 Windows 上跑构建、全部测试和严格 Clippy，并验证最低工具链；它不发布产物，也不会触发 Release。实际发布由 tag 或手工触发的 `.github/workflows/release.yml` 负责。

## 数据库与删除保护

- 默认数据库为工作目录下的 SQLite（`sqlite://data/emrs.db?mode=rwc`），完整业务回归也以 SQLite 为准。
- MySQL / PostgreSQL 的驱动与三方言迁移仍保留，可在 `storage.dsn` 配置。它们需要**专用空测试库**才能做真实验收：

  ```powershell
  $env:EMRS_TEST_MYSQL_URL='mysql://user:pass@host:3306/专用的空测试库'
  cargo test -p emrs-infra --test db_migrate --locked -- --ignored mysql_migrate_and_smoke
  $env:EMRS_TEST_PG_URL='postgres://user:pass@host:5432/专用的空测试库'
  cargo test -p emrs-infra --test db_migrate --locked -- --ignored postgres_migrate_and_smoke
  ```

  普通 `cargo test` 不运行这两项，也不会把它们计为通过。当前自动化环境没有隔离的 MySQL/PostgreSQL 实例，因此两者仅完成了迁移与写入代码的静态复核，未做实库验收；另需注意 SQLx `Any` 不会替 PostgreSQL 重写 `?` 占位符，也不自动统一布尔和时间戳类型，非 SQLite 的完整业务路径仍需逐项验证，切勿把 SQLite 通过当作三方言通过。
- 删除保护：只为本轮扫描成功且无错误的库清理；挂载根必须仍可读并至少有一个可读常规文件作见证。候选缺失要经过两次独立确认并等待宽限期（`pipeline.delete_grace_secs`，默认 86400 秒）才清理；全挂载消失、读异常或文件变化会重新计时。最终删除使用条件事务，快照、来源、目标或归属变化会拒绝写入；仅最后一个来源删除后才清理条目，其它版本的来源和用户数据不受影响。
