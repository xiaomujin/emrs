//! `app_setting` 表的唯一属主：运行时键值配置的读写。
//!
//! 全仓仅此模块直接触碰 `app_setting` 表（I1 单一写者），对外提供
//! `get_setting` / `set_setting` / `list_settings` 与事务化批量补丁 `apply_settings`。

use std::collections::BTreeMap;

use anyhow::Context;

use crate::db::{Db, Dialect};

/// 一批管理设置补丁写入后的计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsApplyCounts {
    /// 写入或覆盖的键数（含写入空串）。
    pub updated: u64,
    /// 实际删除的行数（不存在的键不计）。
    pub deleted: u64,
}

/// 读取单个 `app_setting`（不存在或值为 NULL → `None`）。
pub async fn get_setting(db: &Db, key: &str) -> anyhow::Result<Option<String>> {
    let sql = match db.dialect() {
        Dialect::Sqlite | Dialect::Postgres => "SELECT value FROM app_setting WHERE key = $1",
        Dialect::Mysql => "SELECT value FROM app_setting WHERE `key` = ?",
    };
    let row = sqlx::query_scalar::<_, Option<String>>(sql)
        .bind(key)
        .fetch_optional(db.pool())
        .await?;
    Ok(row.flatten())
}

/// 写入单个 `app_setting`（按 `key` UPSERT），等价于只含一个字符串值的补丁。
///
/// # Errors
///
/// 数据库写入或提交失败时返回错误；单键写入自身即一笔事务。
pub async fn set_setting(db: &Db, key: &str, value: &str) -> anyhow::Result<()> {
    let changes = BTreeMap::from([(key.to_owned(), Some(value.to_owned()))]);
    apply_settings(db, &changes).await.map(|_| ())
}

/// 按补丁增量写入 `app_setting`：`Some(value)` 写入或覆盖（空串原样保存，合法），
/// `None` 表示显式删除该键；未出现在 `changes` 中的键保持不变。
///
/// 全部写入与删除在同一数据库事务内执行：任一语句失败即返回错误并回滚，不留下部分
/// 修改。按方言选择占位符与语句：SQLite 使用 `$n`，时间仍绑定应用侧 ISO 字符串；
/// PostgreSQL 使用 `$n` 且由数据库 `CURRENT_TIMESTAMP` 生成时间；MySQL 使用 `?`、
/// 反引号引用 `key`、`NOW(6)` 生成时间与 `ON DUPLICATE KEY UPDATE`。
///
/// # Errors
///
/// 开启事务、写入、删除或提交失败时返回错误；出错时本批修改全部撤销。
pub async fn apply_settings(
    db: &Db,
    changes: &BTreeMap<String, Option<String>>,
) -> anyhow::Result<SettingsApplyCounts> {
    let now = emrs_core::emby::format_time_now();
    let mut tx = db.pool().begin().await.context("开启设置保存事务失败")?;
    let mut counts = SettingsApplyCounts::default();

    for (key, value) in changes {
        match value {
            Some(value) => {
                let query = match db.dialect() {
                    Dialect::Sqlite => sqlx::query(
                        "INSERT INTO app_setting (key, value, updated_at) VALUES ($1, $2, $3) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    )
                    .bind(key)
                    .bind(value)
                    .bind(&now),
                    Dialect::Postgres => sqlx::query(
                        "INSERT INTO app_setting (key, value, updated_at) \
                         VALUES ($1, $2, CURRENT_TIMESTAMP) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                         updated_at = CURRENT_TIMESTAMP",
                    )
                    .bind(key)
                    .bind(value),
                    Dialect::Mysql => sqlx::query(
                        "INSERT INTO app_setting (`key`, value, updated_at) VALUES (?, ?, NOW(6)) \
                         ON DUPLICATE KEY UPDATE value = VALUES(value), updated_at = NOW(6)",
                    )
                    .bind(key)
                    .bind(value),
                };
                query
                    .execute(&mut *tx)
                    .await
                    .with_context(|| format!("写入 app_setting 失败: {key}"))?;
                counts.updated += 1;
            }
            None => {
                let sql = match db.dialect() {
                    Dialect::Sqlite | Dialect::Postgres => "DELETE FROM app_setting WHERE key = $1",
                    Dialect::Mysql => "DELETE FROM app_setting WHERE `key` = ?",
                };
                let result = sqlx::query(sql)
                    .bind(key)
                    .execute(&mut *tx)
                    .await
                    .with_context(|| format!("删除 app_setting 失败: {key}"))?;
                counts.deleted += result.rows_affected();
            }
        }
    }

    tx.commit().await.context("提交设置保存事务失败")?;
    Ok(counts)
}

/// 读取全部 `app_setting`（按 key 升序）。
pub async fn list_settings(db: &Db) -> anyhow::Result<Vec<(String, String)>> {
    let sql = match db.dialect() {
        Dialect::Mysql => "SELECT `key`, value FROM app_setting ORDER BY `key`",
        Dialect::Sqlite | Dialect::Postgres => "SELECT key, value FROM app_setting ORDER BY key",
    };
    let rows = sqlx::query_as::<_, (String, String)>(sql)
        .fetch_all(db.pool())
        .await?;
    Ok(rows)
}
