//! 写入后确定性获取自增 id 的共享小模块。
//!
//! SQLite / PostgreSQL 在 INSERT 末尾写 `RETURNING id`，由同一条语句取回新行 id；
//! MySQL 从执行结果的 [`sqlx::any::AnyQueryResult::last_insert_id`] 读取。sqlx 0.8.6
//! 的 Any 驱动下 SQLite `.last_insert_id()` 恒为 `None`，所以不能统一走该路径。
//! 插入失败、拿不到 id 或 id 非正数一律返回错误，绝不回退到「查全表最大 id」——
//! 那种查询会把触发器或并发插入的其它行误当成本次写入。
//!
//! 同一条 INSERT 的两套 SQL（SQLite/PostgreSQL 的 `$n … RETURNING id` 版与 MySQL 的
//! `?` 版）由调用点完整写出，绑定参数只写一次并经闭包传入；本模块不替换 SQL 文本。

use anyhow::{Context, bail};
use sqlx::any::AnyArguments;
use sqlx::query::Query;
use sqlx::{Any, Executor, Row};

use crate::db::Dialect;

/// 执行一条 INSERT 并返回本次写入的自增 id。
///
/// - `sqlite_pg_sql`：以 `RETURNING id` 结尾、使用 `$1`、`$2`… 占位符的语句。
/// - `mysql_sql`：不带 `RETURNING`、使用 `?` 占位符的同义语句。
/// - `bind`：按两套 SQL 共有的参数顺序绑定，只调用一次。
///
/// SQLite/PostgreSQL 从 `RETURNING id` 行读取 id；MySQL 从执行结果取
/// `last_insert_id()`。任一分支报错或结果不是正数时返回 `Err`，不做任何回查兜底。
///
/// # Errors
///
/// 驱动执行失败、MySQL 未返回 `last_insert_id`、`RETURNING id` 缺列/类型不符或
/// id 非正数时返回错误。
pub async fn insert_returning_id<'a, E, F>(
    executor: E,
    dialect: Dialect,
    sqlite_pg_sql: &'a str,
    mysql_sql: &'a str,
    bind: F,
) -> anyhow::Result<i64>
where
    E: Executor<'a, Database = Any>,
    F: FnOnce(Query<'a, Any, AnyArguments<'a>>) -> Query<'a, Any, AnyArguments<'a>>,
{
    if dialect == Dialect::Mysql {
        let result = bind(sqlx::query(mysql_sql))
            .execute(executor)
            .await
            .context("INSERT 执行失败")?;
        let id = result
            .last_insert_id()
            .filter(|id| *id > 0)
            .context("MySQL INSERT 未返回有效自增 id")?;
        return Ok(id);
    }

    let row = bind(sqlx::query(sqlite_pg_sql))
        .fetch_one(executor)
        .await
        .context("INSERT ... RETURNING id 执行失败")?;
    let id: i64 = row
        .try_get(0usize)
        .context("读取 INSERT RETURNING id 失败")?;
    if id <= 0 {
        bail!("INSERT RETURNING id 返回非正数: {id}");
    }
    Ok(id)
}
