# EMRS 开发指南

EMRS 是 Rust 编写的自托管 Emby 兼容媒体服务器（edition 2024，≥ 1.85）。

## 构建与检查

构建、测试与 Clippy 一律 `--locked`（`Cargo.lock` 已提交）：

```bash
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

- Clippy 零警告；测试全部通过、无回归且不少于 201 项。
- 新增/修改的函数写中文文档注释；移动代码保留原注释。

## 分层约束

依赖单向：`emby-proto ← emrs-core ← emrs-infra ← emrs-service ← emrs-server`，禁止反向引用。infra、service 禁止 axum，不设再导出/转发兼容层；使用方显式引用 `emrs_core` 与 `emrs_infra`。

- **emby-proto**：纯协议层，只放静态 DTO；仅依赖 serde/chrono/serde_json，不引用 `Db`/`ItemRow`。
- **emrs-core**：纯领域 trait、纯逻辑与配置；禁用 sqlx、redis、reqwest、notify、ffmpeg-sidecar、moka；`config` 是唯一 IO 路径。播放的 ticket/核心路由/block_cache 归 core。
- **emrs-infra**：具体 IO。`stores/` 独占 SQL 与数据库写入；行结构用派生 `sqlx::FromRow` 的具名结构体，store 查询结果 ≥3 字段须用具名结构体，不用裸元组或 `serde_json::Value`。播放的 Proxy 后端与 `http_client`（reqwest）归 infra。
- **emrs-service**：仅业务编排；不直接写 SQL（走 infra stores），不持有 reqwest 类型。简单单 store CRUD 可由 server 直调 infra stores，不堆透传封装。
- **emrs-server**：axum 路由、组装与 Emby 序列化，可依赖其余四层；多态/动态 DTO 在 `src/emby/` 手写构造，不迁入 proto。

## 路由与配置

- 路由按鉴权分三区：public、authenticated-json、authenticated-stream；各模块以 `public()`/`authenticated()`/`stream()`/`root()` 暴露，`app.rs` 唯一决定端点归属。
- 仅 Emby API 同时挂载 `/`、`/emby`、`/emby/emby` 三个前缀，根专属路由不挂三处。
- 鉴权流式路由不套 Timeout。
- `playback.signing_key`、`tmdb.api_key` 等敏感字段只从 `emrs.yml` 读取，不读环境变量。
