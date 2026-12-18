//! 扫描清理安全回归。
//!
//! 覆盖：本地相对路径 STRM 目标在库外存在、库根离线后恢复、同挂载点有在线见证
//! 时真实缺失的两次确认与宽限清理、恢复后重新计时、全量缺失保护、多库隔离与
//! 无来源位置的旧 `.strm` 保留。
//!
//! 夹具全部放在 `tempfile::TempDir` 中，不访问外网；只使用公开的
//! `Scanner::scan_path`、`Pipeline::detect_deletions*` 与领域 `item_store`、`media_store`、
//! `user_data_store` 接口。

use std::path::Path;
use std::sync::Arc;

use emrs_core::config::{PipelineConfig, StorageConfig};
use emrs_core::query::{ItemQuery, ItemType};
use emrs_infra::db::Db;
use emrs_infra::http_client::Outbound;
use emrs_infra::scanner::Scanner;
use emrs_infra::stores::{ItemRow, item_store, media_store, user_data_store};
use emrs_service::importer::pipeline::Pipeline;

/// 测试用户 id（`user_item_data` 无用户外键，任意正整数即可）。
const USER_ID: i64 = 1;

/// 写入文件并自动创建父目录。
fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// 在指定路径创建并迁移临时 SQLite 测试库。
async fn open_db(path: &Path) -> Arc<Db> {
    let dsn = format!(
        "sqlite:{}?mode=rwc",
        path.to_string_lossy().replace('\\', "/")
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

/// 扫描指定库根，并断言夹具扫描没有单文件错误。
async fn scan(db: &Arc<Db>, library: &Path) {
    let stats = Scanner::new(db.clone(), String::new())
        .scan_path(library)
        .await
        .unwrap();
    assert_eq!(stats.errors, 0, "夹具扫描不应有错误：{}", library.display());
}

/// 按标题在公开电影列表中定位扫描出的条目。
async fn movie(db: &Db, title: &str) -> ItemRow {
    let query = ItemQuery {
        user_id: USER_ID,
        item_types: vec![ItemType::Movie],
        limit: 50,
        ..Default::default()
    };
    item_store::query_items(db, &query)
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|m| m.title == title)
        .unwrap_or_else(|| panic!("未找到电影条目：{title}"))
}

/// 通过公开用户数据 store 写入收藏、开播次数与播放进度。
async fn mark_favorite_with_progress(db: &Db, item_id: i64, play_ms: i64) {
    user_data_store::toggle_favorite(db, USER_ID, item_id, true)
        .await
        .unwrap();
    user_data_store::mark_started(db, USER_ID, item_id)
        .await
        .unwrap();
    user_data_store::upsert_progress(db, USER_ID, item_id, play_ms, false)
        .await
        .unwrap();
}

/// 通过公开领域 store 断言媒体条目、媒体源、收藏与播放进度均仍保留。
async fn assert_preserved(db: &Db, item_id: i64, play_ms: i64) {
    let item = item_store::get_item(db, item_id, USER_ID)
        .await
        .unwrap()
        .expect("清理后媒体条目不应丢失");
    assert_eq!(item.is_favorite, 1, "收藏标记不应丢失");
    assert_eq!(item.play_ms, play_ms, "播放进度不应丢失");

    let sources = media_store::list_media_sources(db, item_id).await.unwrap();
    assert_eq!(sources.len(), 1, "媒体源不应被清理");

    let data = user_data_store::get_user_data(db, USER_ID, item_id)
        .await
        .unwrap()
        .expect("收藏与进度记录不应丢失");
    assert_eq!(data.is_favorite, 1);
    assert_eq!(data.playback_position_ticks, Some(play_ms * 10_000));
    assert_eq!(data.play_count, 1);

    let favorites = item_store::list_favorites(db, USER_ID, Some("Movie"), 50, 0)
        .await
        .unwrap();
    assert!(
        favorites.items.iter().any(|m| m.id == item_id),
        "收藏列表应仍包含该媒体"
    );
}

/// 构造只用于手动调用 `detect_deletions*` 的流水线协调器（不启动后台循环）。
fn make_pipeline(db: &Arc<Db>, delete_grace_secs: u64) -> Pipeline {
    Pipeline::new(
        db.clone(),
        PipelineConfig {
            delete_grace_secs,
            ..Default::default()
        },
        String::new(),
        Outbound::none(),
    )
}

/// 生成互不相同的纯字母三位标签，避免文件名被解析成剧集集号。
fn filler_label(mut n: usize) -> String {
    let mut label = ['A'; 3];
    for ch in label.iter_mut().rev() {
        *ch = (b'A' + (n % 26) as u8) as char;
        n /= 26;
    }
    label.iter().collect()
}

/// 本地相对路径 STRM 的目标在库外真实存在：两次清理后媒体、收藏和进度必须仍在。
#[tokio::test]
async fn local_relative_strm_target_survives_cleanup() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    let target = workspace.join("outside").join("Safe Movie 2021.mkv");
    write_file(&target, b"STRM target exists outside the library");
    write_file(
        &library.join("Safe Movie 2021.strm"),
        b"../outside/Safe Movie 2021.mkv\n",
    );
    // 正常挂载见证：库内还有一条普通本地视频，避免“库空则跳过”掩盖 STRM 误删。
    write_file(
        &library.join("Mount Keeper 2021.mkv"),
        b"normal local witness",
    );

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    assert!(target.exists(), "STRM 相对目标必须在库外真实存在");

    let item = movie(&db, "Safe Movie").await;
    let witness = movie(&db, "Mount Keeper").await;
    mark_favorite_with_progress(&db, item.id, 42_000).await;
    let pipeline = make_pipeline(&db, 0);
    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();

    assert_preserved(&db, item.id, 42_000).await;
    assert!(
        item_store::item_exists(&db, witness.id).await.unwrap(),
        "库内正常本地媒体见证不应受影响"
    );
}

/// 临时库根重命名离线后连续清理两次，再恢复原路径：记录、收藏与进度必须仍在。
#[tokio::test]
async fn offline_library_root_survives_repeated_cleanup_and_restore() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    let offline = workspace.join("library-offline");
    write_file(&library.join("Offline Movie 2022.mkv"), b"local media");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    let item = movie(&db, "Offline Movie").await;
    mark_favorite_with_progress(&db, item.id, 90_000).await;
    let pipeline = make_pipeline(&db, 0);

    std::fs::rename(&library, &offline).unwrap();
    assert!(!library.exists(), "重命名后原库根应离线");
    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();
    std::fs::rename(&offline, &library).unwrap();

    assert_preserved(&db, item.id, 90_000).await;
}

/// 同挂载点另有在线见证时，真实缺失源先保留一次，第二次确认且宽限为 0 后才清理。
#[tokio::test]
async fn missing_source_with_mount_witness_waits_two_checks_then_cleans() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    write_file(&library.join("Missing Movie 2023.mkv"), b"to be deleted");
    write_file(&library.join("Witness 2023.mkv"), b"still online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    let item = movie(&db, "Missing Movie").await;
    let witness = movie(&db, "Witness").await;
    mark_favorite_with_progress(&db, item.id, 12_000).await;
    std::fs::remove_file(library.join("Missing Movie 2023.mkv")).unwrap();
    let pipeline = make_pipeline(&db, 0);

    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, item.id, 12_000).await;

    pipeline.detect_deletions().await.unwrap();
    assert!(
        item_store::get_item(&db, item.id, USER_ID)
            .await
            .unwrap()
            .is_none(),
        "第二次确认且宽限为 0 后应清理缺失源"
    );
    assert!(
        item_store::item_exists(&db, witness.id).await.unwrap(),
        "同挂载点的在线见证应保留"
    );
}

/// 文件恢复后清除缺失记录；再次离线需要重新完成两次确认，不能沿用首次缺失时间。
#[tokio::test]
async fn recovery_resets_missing_confirmation_window() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    let media = library.join("Recover Movie 2023.mkv");
    write_file(&media, b"will be restored");
    write_file(&library.join("Witness 2023.mkv"), b"still online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    let item = movie(&db, "Recover Movie").await;
    mark_favorite_with_progress(&db, item.id, 5_000).await;
    let pipeline = make_pipeline(&db, 0);

    std::fs::remove_file(&media).unwrap();
    pipeline.detect_deletions().await.unwrap();
    write_file(&media, b"restored");
    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, item.id, 5_000).await;

    std::fs::remove_file(&media).unwrap();
    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, item.id, 5_000).await;

    pipeline.detect_deletions().await.unwrap();
    assert!(
        item_store::get_item(&db, item.id, USER_ID)
            .await
            .unwrap()
            .is_none(),
        "恢复后重新计时，第二次确认才应清理"
    );
}

/// 挂载点内所有源都缺失时，即便另一库有在线文件也不能证明此根健康，整组必须保留。
#[tokio::test]
async fn all_sources_missing_at_one_mount_kept_despite_other_online_library() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let gone_library = workspace.join("gone-lib");
    let online_library = workspace.join("online-lib");
    write_file(&gone_library.join("Gone Alpha 2023.mkv"), b"gone alpha");
    write_file(&gone_library.join("Gone Beta 2023.mkv"), b"gone beta");
    write_file(&online_library.join("Alive Online 2023.mkv"), b"online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &gone_library).await;
    scan(&db, &online_library).await;
    let gone_alpha = movie(&db, "Gone Alpha").await;
    let gone_beta = movie(&db, "Gone Beta").await;
    let alive = movie(&db, "Alive Online").await;
    mark_favorite_with_progress(&db, gone_alpha.id, 20_000).await;
    std::fs::remove_file(gone_library.join("Gone Alpha 2023.mkv")).unwrap();
    std::fs::remove_file(gone_library.join("Gone Beta 2023.mkv")).unwrap();
    let pipeline = make_pipeline(&db, 0);

    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();

    assert_preserved(&db, gone_alpha.id, 20_000).await;
    assert!(
        item_store::item_exists(&db, gone_beta.id).await.unwrap(),
        "同挂载点无在线见证时整组源都应保留"
    );
    assert!(item_store::item_exists(&db, alive.id).await.unwrap());
}

/// 指定库清理只读取该库与自己的挂载点；A 库的检查不得清理 B 库的缺失源。
#[tokio::test]
async fn detect_for_library_leaves_other_library_untouched() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let alpha_root = workspace.join("alpha-lib");
    let beta_root = workspace.join("beta-lib");
    write_file(&alpha_root.join("Alpha Movie 2023.mkv"), b"alpha");
    write_file(&alpha_root.join("Alpha Witness 2023.mkv"), b"alpha witness");
    write_file(&beta_root.join("Beta Movie 2023.mkv"), b"beta");
    write_file(&beta_root.join("Beta Witness 2023.mkv"), b"beta witness");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &alpha_root).await;
    scan(&db, &beta_root).await;
    let alpha = movie(&db, "Alpha Movie").await;
    let beta = movie(&db, "Beta Movie").await;
    let alpha_library = alpha.library_id.expect("电影应归属媒体库");
    let beta_library = beta.library_id.expect("电影应归属媒体库");
    assert_ne!(alpha_library, beta_library, "夹具应产生两个媒体库");
    std::fs::remove_file(beta_root.join("Beta Movie 2023.mkv")).unwrap();
    let pipeline = make_pipeline(&db, 0);

    pipeline
        .detect_deletions_for_library(alpha_library)
        .await
        .unwrap();
    pipeline
        .detect_deletions_for_library(alpha_library)
        .await
        .unwrap();
    assert!(
        item_store::item_exists(&db, beta.id).await.unwrap(),
        "只检查 A 库不得清理 B 库"
    );
    assert!(item_store::item_exists(&db, alpha.id).await.unwrap());

    pipeline
        .detect_deletions_for_library(beta_library)
        .await
        .unwrap();
    pipeline
        .detect_deletions_for_library(beta_library)
        .await
        .unwrap();
    assert!(
        !item_store::item_exists(&db, beta.id).await.unwrap(),
        "B 库两次确认后应清理"
    );
    assert!(item_store::item_exists(&db, alpha.id).await.unwrap());
}

/// 默认宽限期为 24 小时：两次确认但未满宽限期时不得清理。
#[tokio::test]
async fn default_grace_keeps_missing_source_after_two_checks() {
    let config = PipelineConfig::default();
    assert_eq!(config.delete_grace_secs, 86_400, "默认宽限期应为 24 小时");

    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    write_file(&library.join("Grace Movie 2023.mkv"), b"missing soon");
    write_file(&library.join("Witness 2023.mkv"), b"still online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    let item = movie(&db, "Grace Movie").await;
    let witness = movie(&db, "Witness").await;
    mark_favorite_with_progress(&db, item.id, 7_000).await;
    std::fs::remove_file(library.join("Grace Movie 2023.mkv")).unwrap();
    let pipeline = Pipeline::new(db.clone(), config, String::new(), Outbound::none());

    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();

    assert_preserved(&db, item.id, 7_000).await;
    assert!(item_store::item_exists(&db, witness.id).await.unwrap());
}

/// 无来源位置的旧 `.strm`（显式构造 origin 为 NULL）即使目标缺失也保留记录和用户数据。
#[tokio::test]
async fn legacy_strm_without_source_location_is_preserved() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    write_file(
        &library.join("Legacy Movie 2023.strm"),
        b"Legacy Movie 2023.mkv\n",
    );
    write_file(&library.join("Witness 2023.mkv"), b"still online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    sqlx::query(
        "UPDATE media_source SET origin_path = NULL, origin_mtime_ns = NULL, origin_size = NULL \
         WHERE name = 'Legacy Movie 2023.strm'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let item = movie(&db, "Legacy Movie").await;
    mark_favorite_with_progress(&db, item.id, 8_000).await;
    let pipeline = make_pipeline(&db, 0);

    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();

    assert_preserved(&db, item.id, 8_000).await;
}

/// 有来源记录的远端/本地 STRM 只核对来源文件：远端目标不访问、目标失效但来源仍在即保留。
#[tokio::test]
async fn known_origin_strm_is_judged_by_source_file_only() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library = workspace.join("library");
    let remote_source = library.join("Remote Known 2024.strm");
    let local_source = library.join("Dead Target 2024.strm");
    write_file(
        &remote_source,
        b"https://example.invalid/never-requested.mkv\n",
    );
    write_file(&local_source, b"missing-target.mkv\n");
    write_file(&library.join("Witness 2024.mkv"), b"online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library).await;
    let remote = movie(&db, "Remote Known").await;
    let local = movie(&db, "Dead Target").await;
    mark_favorite_with_progress(&db, remote.id, 10_000).await;
    let pipeline = make_pipeline(&db, 0);

    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, remote.id, 10_000).await;
    assert!(item_store::item_exists(&db, local.id).await.unwrap());

    // 改写 STRM 目标并用真实重扫刷新目标：来源文件仍在，不检查新 URL，也不误删。
    let updated_url = "https://example.invalid/updated-target.mkv";
    write_file(&remote_source, format!("{updated_url}\n").as_bytes());
    scan(&db, &library).await;
    let sources = media_store::list_media_sources(&db, remote.id)
        .await
        .unwrap();
    assert_eq!(sources.len(), 1, "重扫应只刷新原来源的目标");
    assert_eq!(sources[0].path_url.as_deref(), Some(updated_url));
    pipeline.detect_deletions().await.unwrap();
    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, remote.id, 10_000).await;
}

/// 已知来源 `.strm` 文件被移除：同挂载点有可读见证且两次确认才清理；无见证的挂载保留。
#[tokio::test]
async fn removed_strm_origin_is_cleaned_only_with_mount_witness() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let witnessed = workspace.join("witnessed-lib");
    let quiet = workspace.join("quiet-lib");
    let witnessed_strm = witnessed.join("Removed Remote 2024.strm");
    let quiet_strm = quiet.join("Quiet Removed 2024.strm");
    write_file(
        &witnessed_strm,
        b"https://example.invalid/never-requested.mkv\n",
    );
    write_file(
        &quiet_strm,
        b"https://example.invalid/also-never-requested.mkv\n",
    );
    write_file(&witnessed.join("Witness 2024.mkv"), b"online");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &witnessed).await;
    scan(&db, &quiet).await;
    let item = movie(&db, "Removed Remote").await;
    let quiet_item = movie(&db, "Quiet Removed").await;
    mark_favorite_with_progress(&db, item.id, 13_000).await;
    std::fs::remove_file(&witnessed_strm).unwrap();
    std::fs::remove_file(&quiet_strm).unwrap();
    let pipeline = make_pipeline(&db, 0);

    pipeline.detect_deletions().await.unwrap();
    assert_preserved(&db, item.id, 13_000).await;
    assert!(item_store::item_exists(&db, quiet_item.id).await.unwrap());
    pipeline.detect_deletions().await.unwrap();

    assert!(
        item_store::get_item(&db, item.id, USER_ID)
            .await
            .unwrap()
            .is_none(),
        "有见证的挂载点第二次确认后应清理缺失来源的 STRM"
    );
    assert!(
        item_store::item_exists(&db, quiet_item.id).await.unwrap(),
        "无在线见证的挂载点必须保留缺失来源的 STRM"
    );
    assert!(witnessed.join("Witness 2024.mkv").exists());
}

/// 同库多挂载点：A 挂载的源全缺失或根离线时，同库 B 的在线文件不能给 A 作证。
#[tokio::test]
async fn same_library_mounts_do_not_vouch_for_each_other() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let mount_a = workspace.join("mount-a");
    let mount_b = workspace.join("mount-b");
    write_file(&mount_a.join("Mount A Movie 2024.mkv"), b"mount a media");
    write_file(&mount_b.join("Mount B Online 2024.mkv"), b"mount b media");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &mount_a).await;
    let item_a = movie(&db, "Mount A Movie").await;
    let library = item_a.library_id.expect("电影应归属媒体库");
    let mount_b_path =
        emrs_infra::scanner::normalize_canonical_path(&std::fs::canonicalize(&mount_b).unwrap());
    // 通过 SQLite 夹具把 B 注册为同一媒体库的第二个挂载点，再走真实扫描。
    sqlx::query("INSERT INTO library_path (library_id, path, path_type) VALUES (?, ?, 'local')")
        .bind(library)
        .bind(&mount_b_path)
        .execute(db.pool())
        .await
        .unwrap();
    scan(&db, &mount_b).await;
    let item_b = movie(&db, "Mount B Online").await;
    assert_eq!(
        item_b.library_id,
        Some(library),
        "两个挂载点应归属同一媒体库"
    );

    mark_favorite_with_progress(&db, item_a.id, 33_000).await;
    let pipeline = make_pipeline(&db, 0);

    // A 挂载点仍存在但全部源缺失；同库 B 在线不能代证。
    std::fs::remove_file(mount_a.join("Mount A Movie 2024.mkv")).unwrap();
    pipeline
        .detect_deletions_for_library(library)
        .await
        .unwrap();
    pipeline
        .detect_deletions_for_library(library)
        .await
        .unwrap();
    assert_preserved(&db, item_a.id, 33_000).await;
    assert!(item_store::item_exists(&db, item_b.id).await.unwrap());

    // A 根整个离线时同样保留，仍不能借 B 的在线文件清理。
    std::fs::rename(&mount_a, workspace.join("mount-a-offline")).unwrap();
    pipeline
        .detect_deletions_for_library(library)
        .await
        .unwrap();
    pipeline
        .detect_deletions_for_library(library)
        .await
        .unwrap();
    assert_preserved(&db, item_a.id, 33_000).await;
    assert!(item_store::item_exists(&db, item_b.id).await.unwrap());
}

/// 页边界：首页 128 个源均不可读、唯一可读见证在第二页时，首次删 0、第二次精确清 129 个。
#[tokio::test]
async fn witness_on_later_page_supports_two_check_cleanup() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path();
    let library_dir = workspace.join("library");
    let missing_file = library_dir.join("First Page Missing 2024.mkv");
    write_file(&missing_file, b"will disappear");

    let db = open_db(&workspace.join("state.db")).await;
    scan(&db, &library_dir).await;
    let item = movie(&db, "First Page Missing").await;
    mark_favorite_with_progress(&db, item.id, 24_000).await;
    std::fs::remove_file(&missing_file).unwrap();

    // 先入 128 个 filler，最后再扫描见证，使见证的自增 id 落在第二页。
    for index in 0..128 {
        write_file(
            &library_dir.join(format!("Filler {} 2024.mkv", filler_label(index))),
            b"filler",
        );
    }
    scan(&db, &library_dir).await;
    write_file(&library_dir.join("Cross Page Witness 2024.mkv"), b"witness");
    scan(&db, &library_dir).await;
    let witness = movie(&db, "Cross Page Witness").await;
    assert!(item_store::item_exists(&db, witness.id).await.unwrap());
    let library_id = item.library_id.expect("电影应归属媒体库");

    // 保留数据库里的 filler 元数据，只移除夹具文件：第一页 128 个源全部不可读。
    for index in 0..128 {
        std::fs::remove_file(library_dir.join(format!("Filler {} 2024.mkv", filler_label(index))))
            .unwrap();
    }

    let readable = |source: &emrs_infra::stores::cleanup_store::CleanupSource| {
        let local = emrs_core::playback::local_file_path(
            source
                .origin_path
                .as_deref()
                .or(source.path.as_deref())
                .unwrap(),
        );
        let path = Path::new(local.as_ref());
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
            && std::fs::File::open(path).is_ok()
    };
    let page1 = emrs_infra::stores::cleanup_store::list_local_sources(&db, library_id, 0, 128)
        .await
        .unwrap();
    assert_eq!(page1.len(), 128, "第一页应恰有 128 个源");
    assert_eq!(
        page1.iter().filter(|s| readable(s)).count(),
        0,
        "第一页不应有可读文件"
    );
    let page2 = emrs_infra::stores::cleanup_store::list_local_sources(
        &db,
        library_id,
        page1.last().unwrap().id,
        128,
    )
    .await
    .unwrap();
    assert_eq!(page2.len(), 2, "第二页应有一个缺失 filler 与唯一见证");
    assert_eq!(
        page2.iter().filter(|s| readable(s)).count(),
        1,
        "只有第二页有唯一可读见证"
    );

    let pipeline = make_pipeline(&db, 0);
    assert_eq!(
        pipeline.detect_deletions().await.unwrap(),
        0,
        "首次检查只登记缺失，不能删除"
    );
    assert_preserved(&db, item.id, 24_000).await;

    assert_eq!(
        pipeline.detect_deletions().await.unwrap(),
        129,
        "第二次应精确清理 129 个缺失源"
    );
    assert!(
        item_store::get_item(&db, item.id, USER_ID)
            .await
            .unwrap()
            .is_none(),
        "后续页见证应让首页缺失候选在第二次确认后完成清理"
    );
    assert!(item_store::item_exists(&db, witness.id).await.unwrap());
}
