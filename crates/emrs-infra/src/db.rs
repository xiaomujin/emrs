//! 数据库层：sqlx `Any` 统一池 + 三方言迁移。
//!
//! 关键约定：
//! - **任何池创建前必须调用 `sqlx::any::install_default_drivers()`**（[`Db::connect`] 内已做）
//! - 迁移按方言分仓：`migrations/{sqlite|mysql|postgres}/`，版本文件成对
//!   `<版本>_<名称>.up.sql` / `.down.sql`（8 个迁移：auth_user / library / item / media /
//!   user_data / system / media_identity / scan_batch，覆盖 20 张业务表；0007 为媒体来源
//!   字段与库内作品标识，0008 为 scan_job 跨重启批次号）。迁移 SQL 由 `sqlx::migrate!`
//!   **编译期内嵌**进二进制，运行时不依赖源码目录（见 [`Dialect::migrator`]）
//! - JSON 类列在 Any 驱动下一律按 TEXT 读写，serde 反序列化在应用层完成
//! - PG/MySQL 分区表迁移后自动创建当月/下月分区（[`Db::ensure_partitions`]）

use anyhow::{Context, Result, bail};
use sqlx::AnyPool;
use sqlx::Executor;
use sqlx::any::AnyPoolOptions;
use sqlx::migrate::Migrator;
use tracing::info;

use emrs_core::config::StorageConfig;

/// 迁移 0001 的初始分区只覆盖到 2026-09。后续从该月起按月补齐到当前月及下一月，
/// 既不会跳过中间月份，也让写入跨月数据不会落入没有分区的空档。
const FIRST_ROLLING_PARTITION_YEAR: i32 = 2026;
const FIRST_ROLLING_PARTITION_MONTH: u32 = 9;

/// 三方言迁移在编译期内嵌进二进制（`sqlx::migrate!` 读取 `migrations/<dialect>/`），
/// 运行时不再依赖源码目录，发布物（Docker / 独立二进制）自包含。
/// 与旧 `Migrator::new(dir)` 读盘校验和算法一致，已应用迁移不会因换方式而失配。
static SQLITE_MIGRATOR: Migrator = sqlx::migrate!("migrations/sqlite");
static MYSQL_MIGRATOR: Migrator = sqlx::migrate!("migrations/mysql");
static POSTGRES_MIGRATOR: Migrator = sqlx::migrate!("migrations/postgres");

impl Dialect {
    /// 返回本方言编译期内嵌的迁移器。
    pub fn migrator(self) -> &'static Migrator {
        match self {
            Dialect::Sqlite => &SQLITE_MIGRATOR,
            Dialect::Mysql => &MYSQL_MIGRATOR,
            Dialect::Postgres => &POSTGRES_MIGRATOR,
        }
    }
}

/// 当前数据库方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Mysql,
    Postgres,
}

impl Dialect {
    /// 从 DSN 前缀识别方言。
    pub fn from_dsn(dsn: &str) -> Result<Self> {
        if dsn.starts_with("sqlite:") {
            Ok(Dialect::Sqlite)
        } else if dsn.starts_with("mysql:") || dsn.starts_with("mariadb:") {
            Ok(Dialect::Mysql)
        } else if dsn.starts_with("postgres:") || dsn.starts_with("postgresql:") {
            Ok(Dialect::Postgres)
        } else {
            bail!("无法识别的存储 DSN（支持 sqlite:/mysql:/postgres:）: {dsn}")
        }
    }

    /// 统计当前库中用户表数量的 SQL（迁移冒烟用）。
    pub fn tables_count_sql(self) -> &'static str {
        match self {
            Dialect::Sqlite => {
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"
            }
            Dialect::Mysql => {
                "SELECT COUNT(DISTINCT table_name) FROM information_schema.tables \
                 WHERE table_schema = DATABASE() AND table_type = 'BASE TABLE'"
            }
            Dialect::Postgres => {
                "SELECT COUNT(*) FROM information_schema.tables t \
                 JOIN pg_namespace n ON n.nspname = t.table_schema \
                 JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = t.table_name \
                 WHERE t.table_schema = 'public' AND t.table_type = 'BASE TABLE' \
                   AND NOT c.relispartition"
            }
        }
    }
}

/// 统一数据库入口：Any 池 + 方言标记。
pub struct Db {
    pool: AnyPool,
    dialect: Dialect,
}

impl Db {
    /// 建池。sqlite 文件库会自动创建父目录。
    pub async fn connect(cfg: &StorageConfig) -> Result<Self> {
        let dialect = Dialect::from_dsn(&cfg.dsn)?;
        if dialect == Dialect::Sqlite {
            ensure_sqlite_parent_dir(&cfg.dsn)?;
        }
        // 必须先于任何 Any 池创建
        sqlx::any::install_default_drivers();
        let mut options = AnyPoolOptions::new().max_connections(cfg.max_connections);
        if dialect == Dialect::Sqlite {
            // sqlite 单写者模型：大扫描期间 scanner 持续写，HTTP 读（认证/登录/管理查询）
            // 在默认 rollback journal 模式下会阻塞在读锁后，触发 `database is locked`。
            // 三个 PRAGMA 对症（WAL 要求 data 卷为本地文件锁可靠的文件系统，容器本地卷满足）：
            // - journal_mode = WAL：读不阻塞写、写不阻塞读（读者读快照，不回滚日志锁）；
            // - synchronous = NORMAL：WAL 下提交不再逐笔 fsync（仅 checkpoint fsync），
            //   把容器盘上单写 1~5s 的 fsync 开销降到亚毫秒——写锁占用窗口骤减，才是根因；
            //   掉电仅可能丢最近几笔已提交事务（媒体库可重扫，可接受）。
            // - busy_timeout：写写争用（扫描/探测/刮削并发写）时等待而不是立刻报错。
            // after_connect 在每个新建连接上执行，覆盖池内全部连接。
            options = options.after_connect(|conn, _meta| {
                Box::pin(async move {
                    conn.execute("PRAGMA journal_mode = WAL").await?;
                    conn.execute("PRAGMA synchronous = NORMAL").await?;
                    conn.execute("PRAGMA busy_timeout = 10000").await?;
                    Ok(())
                })
            });
            info!("sqlite 并发调优已生效: WAL + synchronous=NORMAL + busy_timeout=10000ms");
        }
        let pool = options
            .connect(&cfg.dsn)
            .await
            .with_context(|| format!("连接数据库失败: {}", cfg.dsn))?;
        Ok(Self { pool, dialect })
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// 按方言执行编译期内嵌的迁移；已应用的版本自动跳过（幂等）。
    pub async fn migrate(&self) -> Result<()> {
        self.dialect
            .migrator()
            .run(&self.pool)
            .await
            .context("执行迁移失败")?;
        // PG/MySQL: 自动补齐滚动分区；失败必须留下明确日志，不能静默缺少月份。
        if self.dialect != Dialect::Sqlite
            && let Err(error) = self.ensure_partitions().await
        {
            tracing::warn!(
                dialect = ?self.dialect,
                error = %error,
                "自动补齐时间分区失败，跨月写入可能因缺少分区而失败"
            );
        }
        Ok(())
    }

    /// 连通性检查。
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .context("ping 失败")?;
        Ok(())
    }

    /// 当前普通表数量：SQLite 排除内部表但含 `_sqlx_migrations`；MySQL 对同名分区行
    /// 去重；PostgreSQL 排除分区子表，便于三方言迁移冒烟使用同一断言。
    pub async fn tables_count(&self) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as(self.dialect.tables_count_sql())
            .fetch_one(&self.pool)
            .await
            .context("统计表数量失败")?;
        Ok(n)
    }

    /// 主动 WAL checkpoint（TRUNCATE）：把 WAL 文件内容刷回主库并截断，
    /// 防长扫描/探测/删除期间 WAL 无界增长。best-effort：仅 sqlite 有意义，
    /// 其它方言执行会失败，调用方以 `let _ =` 忽略（与原 importer 内联 `PRAGMA` 语义一致）。
    pub async fn checkpoint_truncate(&self) -> Result<()> {
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
            .context("wal_checkpoint 失败")?;
        Ok(())
    }
}

/// 分区表名列表（PG/MySQL 共用）。
/// （cloud_request_log / playback_activity / security_audit_event 已随迁移 0008 删除）
const PARTITION_TABLES: &[&str] = &["auth_login_event"];

impl Db {
    /// 为 PG/MySQL 分区表从初始覆盖终点补齐到当月和下月，返回失败原因而不吞错。
    ///
    /// 以每月 1 日为边界顺序生成，不再使用「当前时刻 + 31 天」避免月末跨两月。
    /// PostgreSQL 使用 `CREATE TABLE IF NOT EXISTS ... PARTITION OF` 幂等创建；
    /// MySQL 先查 `information_schema.partitions` 跳过已有月份再追加（其
    /// `ADD PARTITION` 不支持幂等开关）。调用方将错误记入警告后继续启动。
    async fn ensure_partitions(&self) -> Result<()> {
        let months = partition_month_starts(chrono::Utc::now().date_naive());
        for table in PARTITION_TABLES {
            let existing = if self.dialect == Dialect::Mysql {
                sqlx::query_scalar::<_, String>(
                    "SELECT partition_name FROM information_schema.partitions \
                     WHERE table_schema = DATABASE() AND table_name = ?",
                )
                .bind(table)
                .fetch_all(&self.pool)
                .await
                .with_context(|| format!("查询 {table} 已有分区失败"))?
                .into_iter()
                .map(|name| name.to_ascii_lowercase())
                .collect::<std::collections::HashSet<_>>()
            } else {
                std::collections::HashSet::new()
            };
            // 旧实现曾只按启动时刻创建单个月份分区（如 p_2026_12 实际覆盖到 2027-01-01）。
            // MySQL 的 RANGE 分区边界必须递增，不能再往它前面插入更早的月份：已经有最大月份
            // 分区时，它与其前面的 p_init 已覆盖中间全部日期，只追加其后的月份。
            let latest_named_month = existing
                .iter()
                .filter_map(|name| {
                    name.strip_prefix(&format!("{table}_p_"))
                        .and_then(|suffix| {
                            chrono::NaiveDate::parse_from_str(&format!("{suffix}-01"), "%Y_%m-%d")
                                .ok()
                        })
                })
                .max();
            for start in &months {
                let part_name = format!("{table}_p_{}", start.format("%Y_%m"));
                if latest_named_month.is_some_and(|latest| *start <= latest)
                    || existing.contains(&part_name.to_ascii_lowercase())
                {
                    continue;
                }
                let end = start
                    .checked_add_months(chrono::Months::new(1))
                    .context("计算下月分区边界溢出")?;
                let start_text = start.format("%Y-%m-%d");
                let end_text = end.format("%Y-%m-%d");
                let sql = match self.dialect {
                    Dialect::Postgres => format!(
                        "CREATE TABLE IF NOT EXISTS {} PARTITION OF {} FOR VALUES FROM ('{}') TO ('{}')",
                        part_name, table, start_text, end_text
                    ),
                    Dialect::Mysql => format!(
                        "ALTER TABLE {} ADD PARTITION (PARTITION {} VALUES LESS THAN (TO_DAYS('{}')))",
                        table, part_name, end_text
                    ),
                    Dialect::Sqlite => unreachable!(),
                };
                sqlx::query(&sql)
                    .execute(&self.pool)
                    .await
                    .with_context(|| format!("创建分区 {part_name} 失败: {sql}"))?;
            }
        }
        Ok(())
    }
}

/// 返回需要补齐的分区月份（每月 1 日）：从迁移初始边界到「当月和下月」。
///
/// 例：当前 2026-01-31 → 从 2026-09 起没有待补月份（初始分区已覆盖到 2026-09-01）；
/// 当前 2026-12-31 → 返回 2026-09 至 2027-01（覆盖随后完整一个月）。
/// 用法以月为步进，不会因 31 天落入再下一个月。
fn partition_month_starts(now: chrono::NaiveDate) -> Vec<chrono::NaiveDate> {
    use chrono::Datelike;

    let Some(mut month) = chrono::NaiveDate::from_ymd_opt(
        FIRST_ROLLING_PARTITION_YEAR,
        FIRST_ROLLING_PARTITION_MONTH,
        1,
    ) else {
        return Vec::new();
    };
    let Some(current) = chrono::NaiveDate::from_ymd_opt(now.year(), now.month(), 1) else {
        return Vec::new();
    };
    let Some(last) = current.checked_add_months(chrono::Months::new(1)) else {
        return Vec::new();
    };
    let mut months = Vec::new();
    while month <= last {
        months.push(month);
        let Some(next) = month.checked_add_months(chrono::Months::new(1)) else {
            break;
        };
        month = next;
    }
    months
}

/// sqlite 文件库自动建父目录；内存库跳过。
fn ensure_sqlite_parent_dir(dsn: &str) -> Result<()> {
    let path = dsn
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:")
        .split('?')
        .next()
        .unwrap_or_default();
    if path.is_empty() || path == ":memory:" {
        return Ok(());
    }
    let p = std::path::Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 sqlite 目录失败: {}", parent.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect_from_dsn() {
        assert_eq!(Dialect::from_dsn("sqlite://a.db").unwrap(), Dialect::Sqlite);
        assert_eq!(
            Dialect::from_dsn("mysql://u:p@h/db").unwrap(),
            Dialect::Mysql
        );
        assert_eq!(
            Dialect::from_dsn("postgres://u:p@h/db").unwrap(),
            Dialect::Postgres
        );
        assert!(Dialect::from_dsn("redis://x").is_err());
    }

    #[test]
    fn migrations_are_embedded() {
        for d in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
            let m = d.migrator();
            assert!(
                m.migrations.len() >= 6,
                "{:?} 内嵌迁移数异常: {}",
                d,
                m.migrations.len()
            );
            assert!(
                m.migrations.iter().any(|mig| mig.version == 1
                    && mig.description.contains("auth")
                    && !mig.sql.is_empty()),
                "{:?} 缺少已内嵌的 0001_auth_user: {:?}",
                d,
                m.migrations
                    .iter()
                    .map(|x| (x.version, &x.description))
                    .collect::<Vec<_>>()
            );
            assert!(
                m.migrations.iter().any(|mig| mig.version == 7
                    && mig.migration_type == sqlx::migrate::MigrationType::ReversibleUp
                    && mig.sql.contains("origin_path")),
                "{:?} 缺少已内嵌的 0007_media_identity",
                d
            );
            assert!(
                m.migrations.iter().any(|mig| mig.version == 8
                    && mig.migration_type == sqlx::migrate::MigrationType::ReversibleUp
                    && mig.sql.contains("batch_id")),
                "{:?} 缺少已内嵌的 0008_scan_batch",
                d
            );
        }
    }

    #[test]
    fn rolling_partition_months_are_month_stepped_not_31_days() {
        use chrono::NaiveDate;

        let months = |y, m, d| {
            partition_month_starts(NaiveDate::from_ymd_opt(y, m, d).unwrap())
                .into_iter()
                .map(|date| date.format("%Y-%m").to_string())
                .collect::<Vec<_>>()
        };
        // 1 月 31 日 + 31 天会落到 3 月；按自然月步进必须包含 2 月。
        assert_eq!(
            months(2027, 1, 31),
            vec![
                "2026-09", "2026-10", "2026-11", "2026-12", "2027-01", "2027-02"
            ]
        );
        // 12 月 31 日补齐初始空档至 2027-01，不落到 2027-02。
        assert_eq!(
            months(2026, 12, 31).last().map(String::as_str),
            Some("2027-01")
        );
        assert_eq!(
            months(2026, 12, 31),
            vec!["2026-09", "2026-10", "2026-11", "2026-12", "2027-01"]
        );
        // 初始分区已覆盖到 2026-09-01 之前；此前无需补齐。
        assert!(months(2026, 1, 31).is_empty());
        assert_eq!(months(2026, 8, 31), vec!["2026-09"]);
    }

    #[test]
    fn table_count_queries_exclude_partition_inflation() {
        assert!(
            Dialect::Mysql
                .tables_count_sql()
                .contains("DISTINCT table_name")
        );
        assert!(
            Dialect::Postgres
                .tables_count_sql()
                .contains("NOT c.relispartition")
        );
        assert!(Dialect::Sqlite.tables_count_sql().contains("sqlite_master"));
    }
}
