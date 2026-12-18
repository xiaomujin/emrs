//! emrs-core：纯领域层（配置 / trait 契约 / 纯逻辑类型），原则不含 IO 实现。
//! 唯一例外是 [`config`] 的配置加载（读 `emrs.yml`、缺失时从内嵌默认生成）——
//! 配置属边界对象，是「无 IO」纪律的务实折衷；其余模块一律不碰文件 / 网络 / DB。
//!
//! 模块：
//! - [`config`]：emrs.yml（缺失自动生成）+ 内嵌默认配置加载
//! - [`cache`]：`Cache` trait + 错误类型（实现在 emrs-infra）
//! - [`auth`]：bcrypt 密码 / token 签发校验 / 认证上下文类型（DB 查询在 emrs-infra）
//! - [`emby`]：[`emby_proto`] 门面 re-export
//! - [`cloud`]：CloudDriver trait + DriverRegistry（内置驱动实现在 emrs-infra）
//! - [`playback`]：PlaybackRouter（直链解析 + 缓存）/ ticket / block_cache
//! - [`query`]：Items 列表统一查询模型（类型/过滤/排序/分页归一化）

pub mod auth;
pub mod cache;
pub mod cloud;
pub mod config;
pub mod emby;
pub mod playback;
pub mod query;
pub mod scan;
