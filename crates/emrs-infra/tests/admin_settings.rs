//! `settings_store` 的真实 SQLite 回归：增量写入、显式 null 删除、空串保留与单事务回滚。

use std::collections::BTreeMap;

use emrs_core::config::StorageConfig;
use emrs_infra::db::Db;
use emrs_infra::stores::settings_store::{self, SettingsApplyCounts};

/// 新建独立单连接内存 SQLite 并跑完全部迁移（多连接会各自看到不同的内存库）。
async fn setup() -> Db {
    let cfg = StorageConfig {
        dsn: "sqlite::memory:".into(),
        max_connections: 1,
    };
    let db = Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    db
}

/// 把 `(key, Some(value) | None)` 列表组装成管理设置补丁。
fn patch(items: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
        .collect()
}

#[tokio::test]
async fn patch_upserts_and_explicit_null_deletes_only_listed_keys() {
    let db = setup().await;
    settings_store::set_setting(&db, "keep", "untouched")
        .await
        .unwrap();
    settings_store::set_setting(&db, "change", "old")
        .await
        .unwrap();
    settings_store::set_setting(&db, "remove", "gone")
        .await
        .unwrap();
    settings_store::set_setting(&db, "empty", "").await.unwrap();

    let counts = settings_store::apply_settings(
        &db,
        &patch(&[
            ("change", Some("new")),
            ("empty", Some("")),
            ("added", Some("")),
            ("remove", None),
            ("missing", None),
        ]),
    )
    .await
    .unwrap();

    assert_eq!(
        counts,
        SettingsApplyCounts {
            updated: 3,
            deleted: 1,
        }
    );
    let rows = settings_store::list_settings(&db).await.unwrap();
    assert_eq!(
        rows,
        vec![
            ("added".to_owned(), String::new()),
            ("change".to_owned(), "new".to_owned()),
            ("empty".to_owned(), String::new()),
            ("keep".to_owned(), "untouched".to_owned()),
        ]
    );
}

#[tokio::test]
async fn failing_statement_rolls_back_whole_patch() {
    let db = setup().await;
    settings_store::set_setting(&db, "doomed", "gone")
        .await
        .unwrap();
    settings_store::set_setting(&db, "keep", "old")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_failing_setting BEFORE INSERT ON app_setting \
         WHEN NEW.key = 'zz-boom' BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .execute(db.pool())
    .await
    .unwrap();

    // BTreeMap 顺序：先写 a-ok、删 doomed、改 keep，最后写入被触发器拒绝的 zz-boom。
    let result = settings_store::apply_settings(
        &db,
        &patch(&[
            ("a-ok", Some("written")),
            ("doomed", None),
            ("keep", Some("changed")),
            ("zz-boom", Some("fail")),
        ]),
    )
    .await;

    assert!(result.is_err(), "触发器拒绝写入时批量补丁必须失败");
    let rows = settings_store::list_settings(&db).await.unwrap();
    assert_eq!(
        rows,
        vec![
            ("doomed".to_owned(), "gone".to_owned()),
            ("keep".to_owned(), "old".to_owned()),
        ],
        "任一语句失败后，同一补丁内的写入与删除都必须回滚"
    );
}
