//! 刮削写租约：把条目身份与主字段落库时的令牌绑定成一个值。
//!
//! 主字段落库后的关联、图片、季集与虚拟条目写入都要跨上游长请求，必须在每次
//! 请求边界重新核对。`ScrapeLease` 只封装 scrape_store 的读写协议，不缓存“已通过”
//! 的结论，也不在检查与后续单条写入之间引入事务。

use anyhow::Result;

use crate::db::Db;
use crate::stores::scrape_store;

/// 一次成功主字段落库对应的写租约。
pub(super) struct ScrapeLease {
    /// 被刮削的条目 ID。
    pub(super) item_id: i64,
    /// 本次写入的 TMDB ID 文本。
    pub(super) tmdb_id: String,
    /// 主字段落库时条目的 `updated_at` 令牌。
    token: String,
}

impl ScrapeLease {
    /// 尝试取得本次刮削的写租约；条目已非 `scraped` 或 TMDB ID 不匹配时返回 `None`。
    ///
    /// 数据库查询失败返回错误，调用方必须视为刮削失败而不是“已被取代”。
    ///
    /// # Errors
    ///
    /// 查询当前刮削结果令牌失败时返回错误。
    pub(super) async fn acquire(db: &Db, item_id: i64, tmdb_id: &str) -> Result<Option<Self>> {
        let Some(token) = scrape_store::scrape_result_token(db, item_id, tmdb_id).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            item_id,
            tmdb_id: tmdb_id.to_string(),
            token,
        }))
    }

    /// 复核租约是否仍有效：条目仍为 `scraped` 且 TMDB ID、令牌均未改变才为 true。
    ///
    /// # Errors
    ///
    /// 查询当前租约失败时返回错误。
    pub(super) async fn is_current(&self, db: &Db) -> Result<bool> {
        scrape_store::scrape_token_current(db, self.item_id, &self.tmdb_id, &self.token).await
    }
}
