//! watch 触发扫描的端到端集成测试（原 emrs-core watcher.rs 内联测试迁移：
//! 依赖 service 层 `Pipeline` 作为 ScanWaker 实现，随消费方归属本 crate）。

use std::sync::Arc;
use std::time::Duration;

use emrs_core::config::{PipelineConfig, StorageConfig};
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::stores::{library_store, scan_job_store};
use emrs_infra::watcher::LibraryWatcher;
use emrs_service::importer::pipeline::Pipeline;

/// 新建独立临时 SQLite 并完成迁移。
async fn watch_test_db(dir: &std::path::Path) -> Arc<Db> {
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        dir.join("w.db").to_string_lossy().replace('\\', "/")
    );
    let db = Db::connect(&StorageConfig {
        dsn,
        max_connections: 2,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    Arc::new(db)
}

/// 构造不访问网络的流水线（轮询取最小生效值 5s）。
fn watch_test_pipeline(db: Arc<Db>, enabled: bool) -> Arc<Pipeline> {
    Arc::new(Pipeline::new(
        db,
        PipelineConfig {
            enabled,
            poll_interval_secs: 5,
            ..Default::default()
        },
        String::new(),
        Outbound::none(),
    ))
}

#[tokio::test]
async fn watch_scans_new_strm() {
    // 独立 sqlite 临时库
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("w.db");
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        db_path.to_string_lossy().replace('\\', "/")
    );
    let db = Db::connect(&StorageConfig {
        dsn,
        max_connections: 2,
    })
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let db = Arc::new(db);

    // 元数据分离后 watch 只入队 scan_job，扫描消费依赖 Pipeline 循环：
    // poll_interval_secs 取最小生效值 5s（run_scan_loop 内 clamp）
    let pipeline = Arc::new(Pipeline::new(
        db.clone(),
        PipelineConfig {
            enabled: true,
            ..Default::default()
        },
        String::new(),
        Outbound::none(),
    ));
    pipeline.start();

    // 库根目录
    let lib = tempfile::tempdir().unwrap();
    let watcher = Arc::new(LibraryWatcher::with_waker(
        db.clone(),
        pipeline.clone() as Arc<dyn emrs_core::scan::ScanWaker>,
    ));
    let (ok, failed) = watcher.start(vec![lib.path().to_path_buf()]).await.unwrap();
    assert_eq!(ok.len(), 1);
    assert!(failed.is_empty());

    // 写入 STRM → debounce 后入队 → Pipeline scan 消费入库
    let movie_dir = lib.path().join("Watch Movie (2026)");
    tokio::fs::create_dir_all(&movie_dir).await.unwrap();
    tokio::fs::write(
        movie_dir.join("Watch Movie (2026).strm"),
        "http://127.0.0.1:9100/watch-movie.mp4\n",
    )
    .await
    .unwrap();

    // 等 debounce(5s) + scan 轮询(<=5s) + 扫描耗时 + 余量
    tokio::time::sleep(Duration::from_secs(14)).await;

    let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_source")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 1, "watch 触发的 scan_job 应被流水线扫入库");

    let status = watcher.status().await;
    assert_eq!(status["running"], serde_json::json!(true));

    // 停止前记录 watch 触发基线（debounce 窗口外的迟到重复事件也可能合法入队，
    // 断言点应是"stop 后不新增"而非"全程仅一次"）
    let baseline_jobs =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM scan_job WHERE triggered_by = 'watch'")
            .fetch_one(db.pool())
            .await
            .unwrap();

    // 停止后：事件循环已退出，再写文件不应产生新的 watch 触发
    watcher.stop().await;
    let status = watcher.status().await;
    assert_eq!(status["running"], serde_json::json!(false));

    let movie2 = lib.path().join("After Stop (2026)");
    tokio::fs::create_dir_all(&movie2).await.unwrap();
    tokio::fs::write(
        movie2.join("After Stop (2026).strm"),
        "http://127.0.0.1:9100/after-stop.mp4\n",
    )
    .await
    .unwrap();
    // 超过 debounce 窗口仍无新入队 → 事件循环确已失效
    tokio::time::sleep(Duration::from_secs(8)).await;
    let watch_jobs =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM scan_job WHERE triggered_by = 'watch'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(watch_jobs, baseline_jobs, "停止后不应再产生新的 watch 触发");

    // 测试结束时显式关闭：等待在途阶段退出有时间上限，不遗留后台任务。
    tokio::time::timeout(
        Duration::from_secs(2),
        pipeline.shutdown_timeout(Duration::from_millis(500)),
    )
    .await
    .expect("watch 用例结束时流水线应能在限期内关闭");
}

/// 关闭必须先通知再有限等待：无残留 worker 消费关闭后的队列，重复 start/shutdown 均幂等。
#[tokio::test]
async fn pipeline_shutdown_reaps_workers_and_ignores_duplicate_start() {
    let data = tempfile::tempdir().unwrap();
    let media = tempfile::tempdir().unwrap();
    let db = watch_test_db(data.path()).await;
    let root = media.path().join("Movies");
    tokio::fs::create_dir_all(&root).await.unwrap();
    tokio::fs::write(
        root.join("Stop Movie (2026).strm"),
        "http://127.0.0.1:9100/stop.mp4\n",
    )
    .await
    .unwrap();
    let lib =
        library_store::create_with_paths(&db, "停机库", "movies", &[root.display().to_string()])
            .await
            .unwrap();
    let pipeline = watch_test_pipeline(db.clone(), true);
    // 启动前已有 pending：start 后应立即消费（启动恢复/队列消费在同一编排内顺序发生）。
    let first = scan_job_store::create_batch(&db, &[lib], "test")
        .await
        .unwrap();
    pipeline.start();
    pipeline.start();
    let first_job = first.job_ids[0];
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if scan_job_store::status_of(&db, first_job)
                .await
                .unwrap()
                .as_deref()
                == Some("done")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("start 后应尽快消费已排队的扫描任务");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_source")
            .fetch_one(db.pool())
            .await
            .unwrap(),
        1
    );

    tokio::time::timeout(
        Duration::from_secs(2),
        pipeline.shutdown_timeout(Duration::from_millis(500)),
    )
    .await
    .expect("shutdown 必须在有界时间内完成");
    tokio::time::timeout(
        Duration::from_millis(300),
        pipeline.shutdown_timeout(Duration::from_millis(50)),
    )
    .await
    .expect("重复 shutdown 应幂等且立即返回");

    let second = scan_job_store::create_batch(&db, &[lib], "test")
        .await
        .unwrap();
    pipeline.notify_scan();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        scan_job_store::status_of(&db, second.job_ids[0])
            .await
            .unwrap()
            .as_deref(),
        Some("pending"),
        "shutdown 回收后不得有残留 scan worker 继续消费队列"
    );
}

/// 超时回收路径：极短等待上限也必须 abort 并回收所有已登记的阶段任务。
#[tokio::test]
async fn pipeline_shutdown_timeout_reaps_stalled_or_waiting_workers() {
    let data = tempfile::tempdir().unwrap();
    let db = watch_test_db(data.path()).await;
    let pipeline = watch_test_pipeline(db.clone(), true);
    pipeline.start();
    pipeline.start();
    // 给启动恢复/登记 worker 少量时间；即使仍在恢复阶段，关闭也必须有界。
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(
        Duration::from_secs(1),
        pipeline.shutdown_timeout(Duration::ZERO),
    )
    .await
    .expect("超时后必须 abort 并回收，不能无限等待");

    let lib = library_store::create_with_paths(&db, "空库", "movies", &[])
        .await
        .unwrap();
    let job = scan_job_store::create_batch(&db, &[lib], "test")
        .await
        .unwrap();
    pipeline.notify_scan();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        scan_job_store::status_of(&db, job.job_ids[0])
            .await
            .unwrap()
            .as_deref(),
        Some("pending"),
        "强停后不应有 detached worker 遗留"
    );
}

/// 禁用流水线的收口循环也必须响应关闭；关闭后不再处理新入队通知。
#[tokio::test]
async fn disabled_pipeline_shutdown_reclaims_drain_worker() {
    let data = tempfile::tempdir().unwrap();
    let db = watch_test_db(data.path()).await;
    let lib = library_store::create_with_paths(&db, "禁用库", "movies", &[])
        .await
        .unwrap();
    let first = scan_job_store::create_batch(&db, &[lib], "watch")
        .await
        .unwrap();
    let pipeline = watch_test_pipeline(db.clone(), false);
    pipeline.start();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if scan_job_store::status_of(&db, first.job_ids[0])
                .await
                .unwrap()
                .as_deref()
                == Some("failed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("禁用流水线应把遗留 pending 结算为 failed");
    tokio::time::timeout(
        Duration::from_millis(800),
        pipeline.shutdown_timeout(Duration::from_millis(200)),
    )
    .await
    .expect("禁用流水线的收口循环也必须能被关闭");

    let second = scan_job_store::create_batch(&db, &[lib], "watch")
        .await
        .unwrap();
    pipeline.notify_scan();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        scan_job_store::status_of(&db, second.job_ids[0])
            .await
            .unwrap()
            .as_deref(),
        Some("pending"),
        "禁用收口 worker 关闭后不应再处理通知"
    );
}

/// watcher.stop 终止监听并回收事件循环任务；重复 start 会先停旧会话，全程有界。
#[tokio::test]
async fn watcher_stop_is_bounded_and_reclaims_event_loop() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let db = watch_test_db(data.path()).await;
    let watcher = LibraryWatcher::new(db);
    let (ok, failed) = watcher.start(vec![lib.path().to_path_buf()]).await.unwrap();
    assert_eq!(ok.len(), 1);
    assert!(failed.is_empty());
    assert_eq!(watcher.status().await["running"], serde_json::json!(true));
    tokio::time::timeout(Duration::from_secs(3), watcher.stop())
        .await
        .expect("watcher.stop 必须在有界时间内完成");
    assert_eq!(watcher.status().await["running"], serde_json::json!(false));

    // 旧入口重建：start 内部先停止旧会话并等待其退出，然后新会话正常可用。
    let (ok, _) = watcher.start(vec![lib.path().to_path_buf()]).await.unwrap();
    assert_eq!(ok.len(), 1);
    tokio::time::timeout(Duration::from_secs(3), watcher.stop())
        .await
        .expect("重复 stop 也应有界");
}
