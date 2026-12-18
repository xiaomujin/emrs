# EMRS 开发指南

EMRS 是 Rust 编写的自托管 Emby 兼容媒体服务器（edition 2024，最低 Rust **1.100**，由 Cargo `rust-version` 声明）。

## 构建与检查

构建、测试与 Clippy 一律 `--locked`（`Cargo.lock` 已提交）：

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

- Clippy 零警告；测试全部通过、无回归。普通测试中的 ignored 项不计作通过。
- 新增/修改的函数写中文文档注释；移动代码保留原注释。
- `.github/workflows/ci.yml` 在 Ubuntu、Windows 的 stable 上跑构建、测试和严格 Clippy，另以 Rust 1.100 全目标 `cargo check` 验证最低工具链。发布工作流仍是 `.github/workflows/release.yml`，两者独立。

## 数据库与测试

- 默认支持并持续做业务回归的是 SQLite：`sqlite://data/emrs.db?mode=rwc`。
- MySQL / PostgreSQL 的驱动和三方言迁移仍保留，不能擅自删除或放弃。迁移需用专用空测试库显式验收（**不是**默认通过项）：

  ```powershell
  $env:EMRS_TEST_MYSQL_URL='mysql://user:pass@host:3306/专用的空测试库'
  cargo test -p emrs-infra --test db_migrate --locked -- --ignored mysql_migrate_and_smoke
  $env:EMRS_TEST_PG_URL='postgres://user:pass@host:5432/专用的空测试库'
  cargo test -p emrs-infra --test db_migrate --locked -- --ignored postgres_migrate_and_smoke
  ```

  没有隔离测试库时只能报告「未验证」，不能把 ignored 或 DDL 静态一致性当作实库通过。
- SQLx `Any` 不会把 `?` 占位符重写为 PostgreSQL 的 `$n`，也不会把 `TIMESTAMPTZ`/布尔值自动解码成源码常用的字符串或 0/1。新增查询必须按方言显式处理占位符、布尔、日期和 UPSERT/RETURNING。

## 分层约束

依赖单向：`emby-proto ← emrs-core ← emrs-infra ← emrs-service ← emrs-server`，禁止反向引用。infra、service 禁止 axum，不设再导出/转发兼容层；使用方显式引用 `emrs_core` 与 `emrs_infra`。

- **emby-proto**：纯协议层，只放静态 DTO；仅依赖 serde/chrono/serde_json，不引用 `Db`/`ItemRow`。
- **emrs-core**：纯领域 trait、纯逻辑与配置；禁用 sqlx、redis、reqwest、notify、ffmpeg-sidecar、moka；`config` 是唯一 IO 路径。播放的 ticket 与核心路由归 core；缓存实现与文件块 IO 不在 core。
- **emrs-infra**：具体 IO。`stores/` 独占 SQL 与数据库写入；行结构用派生 `sqlx::FromRow` 的具名结构体，store 查询结果 ≥3 字段须用具名结构体，不用裸元组或 `serde_json::Value`。`http_client`（reqwest）、缓存实现、目录监听、探测与 TMDB 客户端归 infra。
- **emrs-service**：仅业务编排；不直接写 SQL（走 infra stores），不持有 reqwest 类型。简单单 store CRUD 可由 server 直调 infra stores，不堆透传封装。
- **emrs-server**：axum 路由、组装与 Emby 序列化，可依赖其余四层；多态/动态 DTO 在 `src/emby/` 手写构造，不迁入 proto。

## 路由与配置

- 路由按鉴权分三区：public、authenticated-json、authenticated-stream；各模块以 `public()`/`authenticated()`/`stream()`/`root()` 暴露，`app.rs` 唯一决定端点归属。
- 仅 Emby API 同时挂载 `/`、`/emby`、`/emby/emby` 三个前缀，根专属路由不挂三处。
- 鉴权流式路由不套 Timeout。
- `playback.signing_key`、`tmdb.api_key` 等敏感字段只从 `emrs.yml` 读取，不读环境变量。
