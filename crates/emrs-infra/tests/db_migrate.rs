//! 三方言迁移集成测试。
//!
//! - sqlite：始终运行（临时文件库）
//! - mysql / postgres：标记为 ignored，普通 `cargo test` 不会把它们计作通过；需提供隔离的
//!   空测试库并显式运行（docker 速起：
//!   `docker run -d -p 3306:3306 -e MYSQL_DATABASE=emrs_test -e MYSQL_ROOT_PASSWORD=root mysql:8`
//!   `docker run -d -p 5432:5432 -e POSTGRES_DB=emrs_test -e POSTGRES_PASSWORD=root postgres:16`）
//!   ```text
//!   $env:EMRS_TEST_MYSQL_URL='mysql://root:root@127.0.0.1:3306/emrs_test'
//!   cargo test -p emrs-infra --test db_migrate --locked -- --ignored mysql_migrate_and_smoke
//!   $env:EMRS_TEST_PG_URL='postgres://postgres:root@127.0.0.1:5432/emrs_test'
//!   cargo test -p emrs-infra --test db_migrate --locked -- --ignored postgres_migrate_and_smoke
//!   ```
//!   直接 `--ignored` 运行而环境变量缺失会明确失败；不会擅自连接默认地址或用户的普通数据库。
//!
//! 注意：mysql/pg 测试库必须是专用空库或可重复迁移的测试库；测试会写入并清理一条
//! `app_setting` 冒烟记录。当前自动化环境没有这两种数据库，不能据此声称实库通过。

use std::borrow::Cow;

use sqlx::migrate::{MigrationType, Migrator};

use emrs_core::config::StorageConfig;
use emrs_infra::db::{Db, Dialect};

/// 按功能分类的迁移名（与 `migrations/{dialect}/` 文件名一一对应）。
const MIGRATIONS: &[&str] = &[
    "0001_auth_user",
    "0002_library",
    "0003_item",
    "0004_media",
    "0005_user_data",
    "0006_system",
    "0007_media_identity",
    "0008_scan_batch",
];

/// 普通表总数（20 张业务表 + `_sqlx_migrations` 元数据表；不计分区子表）。
const EXPECTED_TABLES: i64 = 21;

fn tmp_sqlite_dsn(tag: &str) -> String {
    let dir = emrs_infra::test_support::temp_dir(&format!("migrate-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    // Windows 绝对路径用 `sqlite:C:/...` 形式（`sqlite://` 会把盘符解析成 host）
    format!(
        "sqlite:{}?mode=rwc",
        db.to_string_lossy().replace('\\', "/")
    )
}

/// 打开一个独立的临时 SQLite 测试库。
async fn connect_sqlite(tag: &str) -> Db {
    Db::connect(&StorageConfig {
        dsn: tmp_sqlite_dsn(tag),
        max_connections: 4,
    })
    .await
    .unwrap()
}

/// 从内嵌迁移克隆至指定版本（保留原校验和）构造 SQLx 迁移器，模拟旧库升级入口。
fn sqlite_migrator_up_to(version: i64) -> Migrator {
    let migrations = Dialect::Sqlite
        .migrator()
        .iter()
        .filter(|migration| migration.version <= version)
        .cloned()
        .collect::<Vec<_>>();
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

/// 仅含前六版的旧库迁移器。
fn old_sqlite_migrator() -> Migrator {
    sqlite_migrator_up_to(6)
}

/// 插入一个最小媒体库并返回 id。
async fn insert_library(db: &Db, name: &str) -> i64 {
    sqlx::query("INSERT INTO library (name) VALUES (?)")
        .bind(name)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query_scalar("SELECT id FROM library WHERE name = ?")
        .bind(name)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// 插入一个最小 item 并返回 id（标题在单个测试库内唯一）。
async fn insert_item(
    db: &Db,
    item_type: &str,
    library_id: i64,
    tmdb_id: Option<&str>,
    title: &str,
) -> i64 {
    sqlx::query("INSERT INTO item (type, library_id, tmdb_id, title) VALUES (?, ?, ?, ?)")
        .bind(item_type)
        .bind(library_id)
        .bind(tmdb_id)
        .bind(title)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query_scalar("SELECT id FROM item WHERE title = ?")
        .bind(title)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn run_acceptance(dsn: &str, dialect: Dialect) {
    let cfg = StorageConfig {
        dsn: dsn.to_string(),
        max_connections: 4,
    };
    let db = Db::connect(&cfg).await.unwrap();
    assert_eq!(db.dialect(), dialect);

    // 空库迁移
    db.migrate().await.unwrap();
    db.ping().await.unwrap();

    // 表数量：三方言均含 _sqlx_migrations；MySQL 去重分区行，PG 排除分区子表。
    let count = db.tables_count().await.unwrap();
    assert_eq!(count, EXPECTED_TABLES, "{dialect:?} 建表数量不符");

    // 幂等：重复迁移不报错、不重复建表
    db.migrate().await.unwrap();
    assert_eq!(db.tables_count().await.unwrap(), EXPECTED_TABLES);

    // schema 冒烟：关键列存在（scrape_attempts / runtime / path_type）
    let attempts: Option<i64> = sqlx::query_scalar("SELECT scrape_attempts FROM item WHERE 1 = 0")
        .fetch_optional(db.pool())
        .await
        .unwrap();
    assert_eq!(attempts, None);
    sqlx::query("SELECT runtime FROM item WHERE 1 = 0")
        .fetch_optional(db.pool())
        .await
        .unwrap();
    sqlx::query("SELECT path_type FROM item_image WHERE 1 = 0")
        .fetch_optional(db.pool())
        .await
        .unwrap();
    sqlx::query("SELECT origin_path, origin_mtime_ns, origin_size FROM media_source WHERE 1 = 0")
        .fetch_optional(db.pool())
        .await
        .unwrap();
    sqlx::query("SELECT batch_id FROM scan_job WHERE 1 = 0")
        .fetch_optional(db.pool())
        .await
        .unwrap();

    // 冒烟：普通业务写入/读取。占位符按方言显式选取（sqlx Any 不会为 PG 重写 `?`），
    // 避开保留字表名和固定用户名冲突；同一测试库重复运行也保持幂等。
    let placeholder = |ordinal: usize| match dialect {
        Dialect::Postgres => format!("${ordinal}"),
        Dialect::Sqlite | Dialect::Mysql => "?".to_string(),
    };
    let key_col = match dialect {
        Dialect::Mysql => "`key`",
        Dialect::Sqlite | Dialect::Postgres => "\"key\"",
    };
    let marker = "migration-smoke";
    let delete_sql = format!(
        "DELETE FROM app_setting WHERE {key_col} = {}",
        placeholder(1)
    );
    sqlx::query(&delete_sql)
        .bind(marker)
        .execute(db.pool())
        .await
        .unwrap();
    let insert_sql = format!(
        "INSERT INTO app_setting ({key_col}, value) VALUES ({}, {})",
        placeholder(1),
        placeholder(2)
    );
    sqlx::query(&insert_sql)
        .bind(marker)
        .bind("ok")
        .execute(db.pool())
        .await
        .unwrap();
    let count_sql = format!(
        "SELECT COUNT(*) FROM app_setting WHERE {key_col} = {}",
        placeholder(1)
    );
    let (n,): (i64,) = sqlx::query_as(&count_sql)
        .bind(marker)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(n, 1);
    sqlx::query(&delete_sql)
        .bind(marker)
        .execute(db.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn sqlite_migrate_and_smoke() {
    run_acceptance(&tmp_sqlite_dsn("sqlite"), Dialect::Sqlite).await;
}

/// 需要专用隔离 MySQL 测试库与 `EMRS_TEST_MYSQL_URL`；普通运行只记为 ignored。
#[tokio::test]
#[ignore = "需要设置 EMRS_TEST_MYSQL_URL 指向专用空测试库，并使用 --ignored 显式运行"]
async fn mysql_migrate_and_smoke() {
    let dsn = std::env::var("EMRS_TEST_MYSQL_URL")
        .expect("明确选择了 MySQL 验收但未设置 EMRS_TEST_MYSQL_URL（必须是专用空测试库）");
    assert!(!dsn.trim().is_empty(), "EMRS_TEST_MYSQL_URL 不得为空");
    run_acceptance(&dsn, Dialect::Mysql).await;
}

/// 需要专用隔离 PostgreSQL 测试库与 `EMRS_TEST_PG_URL`；普通运行只记为 ignored。
#[tokio::test]
#[ignore = "需要设置 EMRS_TEST_PG_URL 指向专用空测试库，并使用 --ignored 显式运行"]
async fn postgres_migrate_and_smoke() {
    let dsn = std::env::var("EMRS_TEST_PG_URL")
        .expect("明确选择了 PostgreSQL 验收但未设置 EMRS_TEST_PG_URL（必须是专用空测试库）");
    assert!(!dsn.trim().is_empty(), "EMRS_TEST_PG_URL 不得为空");
    run_acceptance(&dsn, Dialect::Postgres).await;
}

/// 三方言 DDL 静态一致性：表名集合必须完全一致，down 必须覆盖全部业务表。
/// （防"改一份漏两份"漂移；真库迁移由上面的 env-gated 测试覆盖）
#[test]
fn dialect_ddl_tables_consistent() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    // Parse all migration up files per dialect and collect CREATE TABLE names.
    let parse_all = |dialect: &str| -> Vec<String> {
        let mut tables = Vec::new();
        for prefix in MIGRATIONS {
            let sql = std::fs::read_to_string(root.join(dialect).join(format!("{prefix}.up.sql")))
                .unwrap();
            for line in sql.lines() {
                let trimmed = line.trim_start();
                if trimmed.to_uppercase().starts_with("CREATE TABLE ")
                    && !trimmed.to_uppercase().contains(" PARTITION OF ")
                {
                    let name = trimmed
                        .trim_start_matches("CREATE TABLE ")
                        .split('(')
                        .next()
                        .unwrap()
                        .trim()
                        .trim_matches(|c| c == '`' || c == '"')
                        .to_string();
                    tables.push(name);
                }
            }
        }
        tables
    };

    let sqlite = parse_all("sqlite");
    let mysql = parse_all("mysql");
    let pg = parse_all("postgres");
    // 20 business tables (excluding _sqlx_migrations)
    assert_eq!(
        sqlite.len(),
        20,
        "sqlite 建表数应 20，实际 {}",
        sqlite.len()
    );
    assert_eq!(mysql, sqlite, "mysql 表名集合与 sqlite 不一致");
    assert_eq!(pg, sqlite, "postgres 表名集合与 sqlite 不一致");

    // down 覆盖所有业务表（collect from all down files）
    let mut all_down = String::new();
    for prefix in MIGRATIONS {
        all_down.push_str(
            &std::fs::read_to_string(root.join("sqlite").join(format!("{prefix}.down.sql")))
                .unwrap(),
        );
    }
    for t in &sqlite {
        let table_name = t.trim_matches('"');
        assert!(all_down.contains(table_name), "down 迁移缺少表 {t}");
    }
}

/// 真走旧 6 版 SQLx 迁移入库再升级到 0007：旧行保留、origin 三列可空且不猜测，
/// TMDB 唯一性变为每库每类型并保留 NULL 语义，重复迁移幂等。
#[tokio::test]
async fn sqlite_upgrade_from_six_preserves_rows_and_scopes_tmdb_to_library() {
    let db = connect_sqlite("0007-upgrade").await;
    old_sqlite_migrator().run(db.pool()).await.unwrap();
    let lib_a = insert_library(&db, "upgrade-lib-a").await;
    let lib_b = insert_library(&db, "upgrade-lib-b").await;
    let movie_a = insert_item(&db, "movie", lib_a, Some("42"), "Old Movie A").await;
    let series_a = insert_item(&db, "series", lib_a, Some("43"), "Old Series A").await;
    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, protocol, path) \
         VALUES ('old-local-source', ?, 'old.mkv', 'file', 'D:/old/library/old.mkv')",
    )
    .bind(movie_a)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, protocol, remote_path) \
         VALUES ('old-strm-source', ?, 'old.strm', 'url', 'https://example.invalid/old.mp4')",
    )
    .bind(series_a)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO user_item_data \
         (user_id, item_id, played, play_count, playback_position_ticks, is_favorite) \
         VALUES (1, ?, 1, 3, 123456789, 1)",
    )
    .bind(movie_a)
    .execute(db.pool())
    .await
    .unwrap();

    assert!(
        sqlx::query("SELECT origin_path FROM media_source WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_err()
    );
    db.migrate().await.unwrap();
    db.migrate().await.unwrap();

    let old_movie: (String, Option<String>) =
        sqlx::query_as("SELECT title, tmdb_id FROM item WHERE id = ?")
            .bind(movie_a)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        old_movie,
        ("Old Movie A".to_string(), Some("42".to_string()))
    );
    type MediaOrigin = (Option<String>, Option<String>, Option<i64>, Option<i64>);
    let media: Vec<MediaOrigin> = sqlx::query_as(
        "SELECT COALESCE(path, remote_path), origin_path, origin_mtime_ns, origin_size \
         FROM media_source ORDER BY id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(media.len(), 2);
    assert!(media.iter().all(|(location, origin_path, mtime, size)| {
        location.is_some() && origin_path.is_none() && mtime.is_none() && size.is_none()
    }));
    let saved: (i64, i64, Option<i64>, i64) = sqlx::query_as(
        "SELECT played, play_count, playback_position_ticks, is_favorite \
         FROM user_item_data WHERE user_id = 1 AND item_id = ?",
    )
    .bind(movie_a)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(saved, (1, 3, Some(123456789), 1));

    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' \
         AND tbl_name IN ('item', 'media_source')",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    for expected in [
        "unx_item_library_movie_tmdb",
        "unx_item_library_series_tmdb",
        "idx_media_source_origin_path",
    ] {
        assert!(
            indexes.iter().any(|name| name == expected),
            "缺少新索引 {expected}"
        );
    }
    assert!(!indexes.iter().any(|name| name == "unx_item_movie_tmdb"));

    // 跨库同 TMDB 允许；同库同类型冲突；电影/剧集按 type 隔离；NULL 可重复。
    insert_item(&db, "movie", lib_b, Some("42"), "Cross Library Same TMDB").await;
    let same_library_dup = sqlx::query(
        "INSERT INTO item (type, library_id, tmdb_id, title) \
         VALUES ('movie', ?, '42', 'Same Library Duplicate')",
    )
    .bind(lib_a)
    .execute(db.pool())
    .await;
    assert!(same_library_dup.is_err(), "同库同类型同 TMDB 应被拒绝");
    insert_item(&db, "series", lib_a, Some("42"), "Series Same TMDB").await;
    insert_item(&db, "movie", lib_b, None, "Null TMDB One").await;
    insert_item(&db, "movie", lib_b, None, "Null TMDB Two").await;
}

/// 无跨库冲突时 0007 down 正常回滚到第 6 版：恢复原全局唯一索引、移除新列、旧数据不丢，
/// 并可再次升级回第 7 版；本用例只加载至第 7 版，不波及后续迁移。
#[tokio::test]
async fn sqlite_down_restores_global_tmdb_uniqueness_and_keeps_rows() {
    let db = connect_sqlite("0007-down-ok").await;
    old_sqlite_migrator().run(db.pool()).await.unwrap();
    let lib_a = insert_library(&db, "down-lib-a").await;
    let lib_b = insert_library(&db, "down-lib-b").await;
    let movie_a = insert_item(&db, "movie", lib_a, Some("55"), "Down Movie A").await;
    let _movie_b = insert_item(&db, "movie", lib_b, Some("66"), "Down Movie B").await;
    sqlx::query(
        "INSERT INTO user_item_data \
         (user_id, item_id, play_count, playback_position_ticks, is_favorite) \
         VALUES (1, ?, 2, 987654321, 1)",
    )
    .bind(movie_a)
    .execute(db.pool())
    .await
    .unwrap();
    sqlite_migrator_up_to(7).run(db.pool()).await.unwrap();

    Dialect::Sqlite.migrator().undo(db.pool(), 6).await.unwrap();

    assert!(
        sqlx::query("SELECT origin_path FROM media_source WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_err(),
        "回滚应移除 0007 新增列"
    );
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(version, 6, "第 7 版迁移应已回滚");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 2, "回滚不得删除既有媒体记录");
    let saved: (i64, Option<i64>, i64) = sqlx::query_as(
        "SELECT play_count, playback_position_ticks, is_favorite \
         FROM user_item_data WHERE user_id = 1 AND item_id = ?",
    )
    .bind(movie_a)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(saved, (2, Some(987654321), 1), "回滚不得丢收藏与进度");
    let conflict = sqlx::query(
        "INSERT INTO item (type, library_id, tmdb_id, title) \
         VALUES ('movie', ?, '55', 'Cross Library After Down')",
    )
    .bind(lib_b)
    .execute(db.pool())
    .await;
    assert!(conflict.is_err(), "回滚后应恢复按类型全局 TMDB 唯一性");
    let new_indexes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
         AND name IN ('unx_item_library_movie_tmdb', 'unx_item_library_series_tmdb')",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(new_indexes, 0, "回滚应移除每库唯一索引");

    sqlite_migrator_up_to(7).run(db.pool()).await.unwrap();
    assert!(
        sqlx::query("SELECT origin_path FROM media_source WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_ok(),
        "回滚后可再次升级回 0007"
    );
}

/// 已存在跨库同 TMDB 时 0007 down 先恢复原全局唯一索引会自然冲突并整体回滚：
/// 重复行、第 7 版状态与每库唯一索引均保留；本用例只加载至第 7 版。
#[tokio::test]
async fn sqlite_down_refuses_cross_library_tmdb_duplicates() {
    let db = connect_sqlite("0007-down-blocked").await;
    old_sqlite_migrator().run(db.pool()).await.unwrap();
    let lib_a = insert_library(&db, "blocked-lib-a").await;
    let lib_b = insert_library(&db, "blocked-lib-b").await;
    let lib_c = insert_library(&db, "blocked-lib-c").await;
    sqlite_migrator_up_to(7).run(db.pool()).await.unwrap();
    let _dup_a = insert_item(&db, "movie", lib_a, Some("dup-7"), "Dup A").await;
    let _dup_b = insert_item(&db, "movie", lib_b, Some("dup-7"), "Dup B").await;

    let error = Dialect::Sqlite
        .migrator()
        .undo(db.pool(), 6)
        .await
        .unwrap_err()
        .to_string()
        .to_lowercase();
    assert!(
        error.contains("unique"),
        "应由恢复原全局唯一索引检测阻止回滚：{error}"
    );

    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(version, 7, "回滚被阻止后第 7 版应仍生效");
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM item WHERE type = 'movie' AND tmdb_id = 'dup-7'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(kept, 2, "跨库重复行必须原样保留");
    assert!(
        sqlx::query("SELECT origin_path FROM media_source WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_ok(),
        "被阻止时不应提前删除 origin 列"
    );
    let same_library_dup = sqlx::query(
        "INSERT INTO item (type, library_id, tmdb_id, title) \
         VALUES ('movie', ?, 'dup-7', 'Dup Again In A')",
    )
    .bind(lib_a)
    .execute(db.pool())
    .await;
    assert!(same_library_dup.is_err(), "失败回滚应保留每库唯一索引");
    let _dup_c = insert_item(&db, "movie", lib_c, Some("dup-7"), "Dup C").await;
}

/// 三方言均已内嵌 0007；MySQL TEXT 索引限定前缀，SQLite/PG 的 64 位列类型正确。
#[test]
fn media_identity_migrations_embedded_for_all_dialects() {
    for dialect in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
        let migrator = dialect.migrator();
        let up = migrator
            .iter()
            .find(|m| m.version == 7 && m.migration_type == MigrationType::ReversibleUp)
            .unwrap_or_else(|| panic!("{dialect:?} 缺少 0007 up 迁移"));
        let down = migrator
            .iter()
            .find(|m| m.version == 7 && m.migration_type == MigrationType::ReversibleDown)
            .unwrap_or_else(|| panic!("{dialect:?} 缺少 0007 down 迁移"));
        assert!(up.sql.contains("origin_path"));
        assert!(up.sql.contains("unx_item_library_movie_tmdb"));
        assert!(down.sql.contains("unx_item_movie_tmdb"));
    }
    let up_sql = |dialect: Dialect| {
        dialect
            .migrator()
            .iter()
            .find(|m| m.version == 7 && m.migration_type == MigrationType::ReversibleUp)
            .unwrap()
            .sql
            .to_string()
    };
    assert!(up_sql(Dialect::Mysql).contains("origin_path(191)"));
    assert!(up_sql(Dialect::Sqlite).contains("origin_mtime_ns INTEGER"));
    assert!(up_sql(Dialect::Postgres).contains("origin_mtime_ns BIGINT"));
}

/// 0008 在第 7 版已有任务行上升级：旧行保留且 batch_id 为 NULL，同批次可关联多行，
/// 重复迁移幂等；回滚到第 7 版移除列与索引但保留行，并可再次升级。
#[tokio::test]
async fn sqlite_scan_batch_preserves_rows_and_rolls_back() {
    let db = connect_sqlite("0008-scan-batch").await;
    sqlite_migrator_up_to(7).run(db.pool()).await.unwrap();
    let library_id = insert_library(&db, "batch-lib").await;
    sqlx::query("INSERT INTO scan_job (library_id, status) VALUES (?, 'done')")
        .bind(library_id)
        .execute(db.pool())
        .await
        .unwrap();
    let old_id: i64 = sqlx::query_scalar("SELECT id FROM scan_job")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(
        sqlx::query("SELECT batch_id FROM scan_job WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_err()
    );

    db.migrate().await.unwrap();
    db.migrate().await.unwrap();
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(version, 8);
    let old_row: (i64, String, Option<String>) =
        sqlx::query_as("SELECT library_id, status, batch_id FROM scan_job WHERE id = ?")
            .bind(old_id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(old_row, (library_id, "done".to_string(), None));

    let batch = "12345678-1234-4234-8234-123456789abc";
    sqlx::query("UPDATE scan_job SET batch_id = ? WHERE id = ?")
        .bind(batch)
        .bind(old_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO scan_job (library_id, batch_id) VALUES (?, ?)")
        .bind(library_id)
        .bind(batch)
        .execute(db.pool())
        .await
        .unwrap();
    let batches: Vec<Option<String>> =
        sqlx::query_scalar("SELECT batch_id FROM scan_job ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        batches,
        vec![Some(batch.to_string()), Some(batch.to_string())],
        "普通批次索引应允许多条任务关联同一批次"
    );
    let indexes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
         AND tbl_name = 'scan_job' AND name = 'idx_scan_job_batch_id'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(indexes, 1);

    Dialect::Sqlite.migrator().undo(db.pool(), 7).await.unwrap();
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(version, 7, "第 8 版迁移应已回滚");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_job")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 2, "回滚不得删除既有扫描任务行");
    assert!(
        sqlx::query("SELECT batch_id FROM scan_job WHERE 1 = 0")
            .fetch_optional(db.pool())
            .await
            .is_err(),
        "回滚应移除 batch_id 列"
    );
    let indexes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' \
         AND tbl_name = 'scan_job' AND name = 'idx_scan_job_batch_id'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(indexes, 0, "回滚应移除批次索引");

    db.migrate().await.unwrap();
    let old_batch: Option<String> =
        sqlx::query_scalar("SELECT batch_id FROM scan_job WHERE id = ?")
            .bind(old_id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(old_batch, None, "再次升级旧行批次仍为 NULL");
}

/// 三方言均已内嵌 0008：batch_id 为可空 36 字符列，建普通索引，down 移除两者。
#[test]
fn scan_batch_migrations_embedded_for_all_dialects() {
    for dialect in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
        let migrator = dialect.migrator();
        let up = migrator
            .iter()
            .find(|m| m.version == 8 && m.migration_type == MigrationType::ReversibleUp)
            .unwrap_or_else(|| panic!("{dialect:?} 缺少 0008 up 迁移"));
        let down = migrator
            .iter()
            .find(|m| m.version == 8 && m.migration_type == MigrationType::ReversibleDown)
            .unwrap_or_else(|| panic!("{dialect:?} 缺少 0008 down 迁移"));
        assert!(up.sql.contains("ALTER TABLE scan_job ADD COLUMN batch_id"));
        assert!(
            up.sql
                .contains("CREATE INDEX idx_scan_job_batch_id ON scan_job (batch_id)")
        );
        assert!(down.sql.contains("DROP INDEX"));
        assert!(down.sql.contains("DROP COLUMN batch_id"));
    }
    let up_sql = |dialect: Dialect| {
        dialect
            .migrator()
            .iter()
            .find(|m| m.version == 8 && m.migration_type == MigrationType::ReversibleUp)
            .unwrap()
            .sql
            .to_string()
    };
    assert!(up_sql(Dialect::Sqlite).contains("batch_id TEXT"));
    assert!(up_sql(Dialect::Mysql).contains("batch_id CHAR(36) NULL"));
    assert!(up_sql(Dialect::Postgres).contains("batch_id CHAR(36)"));
}
