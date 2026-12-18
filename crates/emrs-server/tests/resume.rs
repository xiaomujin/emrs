//! Resume（继续观看）「同剧只一条 · 时间 anchor 往后取首个未看可播集」的集成测试。
//!
//! 回归验证 `item_store::list_resume_page` 的新语义：
//! - 每剧代表集 = 该剧「时间最近播放集（anchor，`play_count>0` 中 `updated_at` 最大）」往后、
//!   集序 `(season_number, episode_number) >=` anchor 的第一个「未看且非虚拟」集；
//! - anchor 未看完 → 续 anchor（带进度）；anchor 看完 → 顺延下一未开播集（位置 0）；
//! - 全剧看完 / 其后无可播集 → 该剧不出现；从未开播的剧 → 不出现；
//! - 虚拟缺失集（`is_virtual=1`）跳过；
//! - 分页作用在「去重合并」之后；图片各取自身、无回退。
//!
//! 所有时间用显式 ISO 字符串（字典序==时间序），保证 anchor 确定。

use emrs_core::config::StorageConfig;
use emrs_infra::stores::{ResumeEntry, image_store, item_store};
use emrs_server::emby::ResumeCardJson;

fn tmp_sqlite_dsn(tag: &str) -> String {
    let dir = emrs_infra::test_support::temp_dir(&format!("resume-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.db");
    format!(
        "sqlite:{}?mode=rwc",
        db.to_string_lossy().replace('\\', "/")
    )
}

async fn setup_db(dsn: &str) -> emrs_infra::db::Db {
    let cfg = StorageConfig {
        dsn: dsn.to_string(),
        max_connections: 4,
    };
    let db = emrs_infra::db::Db::connect(&cfg).await.unwrap();
    db.migrate().await.unwrap();
    db
}

const USER: i64 = 1;
/// 固定历史时间：早播、晚播、收藏把 `updated_at` 推后。
const PLAY_EARLY: &str = "2026-01-01T00:00:01.000Z";
const PLAY_LATE: &str = "2026-01-01T00:00:09.000Z";
const FAVORITE_LATER: &str = "2026-01-01T00:00:20.000Z";

/// 插入一个 item（type/library/parent/title + 季号/集号 + 是否虚拟），返回 id。
#[allow(clippy::too_many_arguments)]
async fn ins(
    db: &emrs_infra::db::Db,
    ty: &str,
    library_id: i64,
    parent_id: Option<i64>,
    title: &str,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    is_virtual: bool,
) -> i64 {
    sqlx::query(
        "INSERT INTO item (type, library_id, parent_id, title, season_number, episode_number, is_virtual) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(ty)
    .bind(library_id)
    .bind(parent_id)
    .bind(title)
    .bind(season_number)
    .bind(episode_number)
    .bind(is_virtual as i64)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query_scalar("SELECT id FROM item WHERE title = ? AND type = ?")
        .bind(title)
        .bind(ty)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn new_library(db: &emrs_infra::db::Db, name: &str) -> i64 {
    sqlx::query("INSERT INTO library (name, collection_type) VALUES (?, 'tvshows')")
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

async fn ins_media(db: &emrs_infra::db::Db, item_id: i64, uuid: &str, dur: i64) {
    sqlx::query(
        "INSERT INTO media_source (uuid, item_id, name, protocol, container, file_duration, path) \
         VALUES (?, ?, ?, 'file', 'mkv', ?, ?)",
    )
    .bind(uuid)
    .bind(item_id)
    .bind(format!("f-{uuid}.mkv"))
    .bind(dur)
    .bind(format!("/media/{uuid}.mkv"))
    .execute(db.pool())
    .await
    .unwrap();
}

/// 用户进度行：显式 `updated_at` 控制 recency（anchor 依据）。
#[allow(clippy::too_many_arguments)]
async fn uid(
    db: &emrs_infra::db::Db,
    item_id: i64,
    played: i64,
    play_count: i64,
    ticks: i64,
    updated_at: &str,
) {
    sqlx::query(
        "INSERT INTO user_item_data (user_id, item_id, played, play_count, playback_position_ticks, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(USER)
    .bind(item_id)
    .bind(played)
    .bind(play_count)
    .bind(ticks)
    .bind(updated_at)
    .execute(db.pool())
    .await
    .unwrap();
}

/// 看到一半（played=0, play_count=1）。
async fn in_progress(db: &emrs_infra::db::Db, item_id: i64, ticks: i64, ts: &str) {
    uid(db, item_id, 0, 1, ticks, ts).await;
}
/// 已看完（played=1, play_count=1）。
async fn done(db: &emrs_infra::db::Db, item_id: i64, ts: &str) {
    uid(db, item_id, 1, 1, 999_000_000, ts).await;
}

/// 历史旧数据：`played_at` 为真实最后播放时间，`updated_at` 可被后续收藏推后。
async fn historical_play(
    db: &emrs_infra::db::Db,
    item_id: i64,
    played_at: &str,
    updated_at: &str,
    favorite: bool,
) {
    uid(db, item_id, 0, 1, 500_000_000, updated_at).await;
    sqlx::query(
        "UPDATE user_item_data SET last_played_date = ?, is_favorite = ? \
         WHERE user_id = ? AND item_id = ?",
    )
    .bind(played_at)
    .bind(favorite as i64)
    .bind(USER)
    .bind(item_id)
    .execute(db.pool())
    .await
    .unwrap();
}

async fn ins_image(db: &emrs_infra::db::Db, parent_id: i64, image_type: &str) -> i64 {
    sqlx::query(
        "INSERT INTO item_image (parent_type, parent_id, image_type, path_url) \
         VALUES ('item', ?, ?, ?)",
    )
    .bind(parent_id)
    .bind(image_type)
    .bind(format!("https://img/{parent_id}-{image_type}.jpg"))
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query_scalar(
        "SELECT id FROM item_image WHERE parent_type='item' AND parent_id=? AND image_type=?",
    )
    .bind(parent_id)
    .bind(image_type)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// 造 series→season 链，返回 (series_id, season_id)。`series` 用唯一前缀避免标题冲突。
async fn mk_show(db: &emrs_infra::db::Db, library_id: i64, name: &str) -> (i64, i64) {
    let series = ins(
        db,
        "series",
        library_id,
        None,
        &format!("{name}·剧"),
        None,
        None,
        false,
    )
    .await;
    let season = ins(
        db,
        "season",
        library_id,
        Some(series),
        &format!("{name}·季"),
        Some(1),
        None,
        false,
    )
    .await;
    (series, season)
}

/// 在某季下造一集（真实/虚拟，带季号集号）。
async fn mk_ep(
    db: &emrs_infra::db::Db,
    library_id: i64,
    season_id: i64,
    name: &str,
    snum: i64,
    enum_: i64,
    virtual_: bool,
) -> i64 {
    ins(
        db,
        "episode",
        library_id,
        Some(season_id),
        name,
        Some(snum),
        Some(enum_),
        virtual_,
    )
    .await
}

fn ids(rows: &[ResumeEntry]) -> Vec<i64> {
    rows.iter().map(|r| r.id).collect()
}

/// anchor 由「时间」决定（非集号）：E01、E03 各看到一半且 E03 时间更近 → 只出 E03；E01 在 anchor 之前不补。
#[tokio::test]
async fn anchor_by_time_not_episode_number() {
    let db = setup_db(&tmp_sqlite_dsn("anchor_time")).await;
    let lib = new_library(&db, "L1").await;
    let (_, season) = mk_show(&db, lib, "剧A").await;
    let e1 = mk_ep(&db, lib, season, "A01", 1, 1, false).await;
    let _e2 = mk_ep(&db, lib, season, "A02", 1, 2, false).await;
    let e3 = mk_ep(&db, lib, season, "A03", 1, 3, false).await;

    in_progress(&db, e1, 500_000_000, "2026-01-01T00:00:01.000Z").await; // 更早
    in_progress(&db, e3, 300_000_000, "2026-01-01T00:00:09.000Z").await; // 时间最近 = anchor

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(
        ids(&rows),
        vec![e3],
        "应只出 anchor(E03) 续播；E01/E02 不在"
    );
    let r = &rows[0];
    assert_eq!(r.item_type, "Episode");
    assert_eq!(r.play_ms, 30_000, "play_ms = ticks/10000");
    assert_eq!(r.episode_number, Some(3));
}

/// anchor 已看完 → 顺延其后第一个未开播真实集（位置 0）。
#[tokio::test]
async fn finished_anchor_advances_to_next_unwatched() {
    let db = setup_db(&tmp_sqlite_dsn("advance")).await;
    let lib = new_library(&db, "L2").await;
    let (_, season) = mk_show(&db, lib, "剧B").await;
    let e1 = mk_ep(&db, lib, season, "B01", 1, 1, false).await;
    let e2 = mk_ep(&db, lib, season, "B02", 1, 2, false).await;
    ins_media(&db, e2, "ub02", 1400).await;

    done(&db, e1, "2026-01-01T00:00:05.000Z").await; // anchor 看完

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&rows), vec![e2]);
    let r = &rows[0];
    assert_eq!(r.play_ms, 0, "从未开播 → 从头");
    assert_eq!(r.file_second, Some(1400), "时长来自 media_source");
}

/// 全剧看完 → 该剧不出现。
#[tokio::test]
async fn all_watched_series_excluded() {
    let db = setup_db(&tmp_sqlite_dsn("done_all")).await;
    let lib = new_library(&db, "L3").await;
    let (_, season) = mk_show(&db, lib, "剧C").await;
    let e1 = mk_ep(&db, lib, season, "C01", 1, 1, false).await;
    let e2 = mk_ep(&db, lib, season, "C02", 1, 2, false).await;
    done(&db, e1, "2026-01-01T00:00:01.000Z").await;
    done(&db, e2, "2026-01-01T00:00:02.000Z").await; // anchor=E02，其后无未看集

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert!(rows.is_empty(), "全看完的剧不应出现");
}

/// 虚拟缺失集跳过：anchor 后是虚拟集 + 真实未看集 → 取真实集。
#[tokio::test]
async fn skips_virtual_episode() {
    let db = setup_db(&tmp_sqlite_dsn("virtual")).await;
    let lib = new_library(&db, "L4").await;
    let (_, season) = mk_show(&db, lib, "剧D").await;
    let e1 = mk_ep(&db, lib, season, "D01", 1, 1, false).await;
    let e2v = mk_ep(&db, lib, season, "D02", 1, 2, true).await; // 虚拟，不可播
    let e3 = mk_ep(&db, lib, season, "D03", 1, 3, false).await;
    done(&db, e1, "2026-01-01T00:00:05.000Z").await; // anchor 看完

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&rows), vec![e3], "应跳过虚拟 D02 取 D03");
    assert!(!ids(&rows).contains(&e2v));
}

/// 从未开播的剧（无任何 user_item_data）→ Resume 不出现。
#[tokio::test]
async fn never_started_series_excluded() {
    let db = setup_db(&tmp_sqlite_dsn("never")).await;
    let lib = new_library(&db, "L5").await;
    let (_, season) = mk_show(&db, lib, "剧E").await;
    let _e1 = mk_ep(&db, lib, season, "E01", 1, 1, false).await; // 只有文件，无播放记录
    ins_media(&db, _e1, "ue01", 1000).await;

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert!(rows.is_empty(), "没开播过的剧不应进继续观看");
}

/// 电影：看到一半出现、看完不出现。
#[tokio::test]
async fn movie_in_progress_only() {
    let db = setup_db(&tmp_sqlite_dsn("movie")).await;
    let lib = new_library(&db, "L6").await;
    let m_open = ins(&db, "movie", lib, None, "电影·看一半", None, None, false).await;
    let m_done = ins(&db, "movie", lib, None, "电影·已看完", None, None, false).await;
    ins_media(&db, m_open, "mo", 5400).await;
    in_progress(&db, m_open, 30_000_000, "2026-01-01T00:00:01.000Z").await;
    done(&db, m_done, "2026-01-01T00:00:02.000Z").await;

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&rows), vec![m_open]);
    let r = &rows[0];
    assert_eq!(r.item_type, "Movie");
    assert_eq!(r.series_id, None);
    assert_eq!(r.file_second, Some(5400));
    assert_eq!(r.play_ms, 3_000);
}

/// 去重 + 按时间排序 + 去重后分页：三剧各两条在播，anchor 时间 D>C>B>A，limit 分页落在去重结果上。
#[tokio::test]
async fn dedup_then_sort_then_paginate() {
    let db = setup_db(&tmp_sqlite_dsn("paginate")).await;
    let lib = new_library(&db, "L7").await;
    // 每剧 E01 早、E02 晚（anchor=E02），anchor 时间 B/C/D 递增。
    let mut rep = Vec::new();
    for (name, ts) in [
        ("剧A", "2026-01-01T00:00:01.000Z"),
        ("剧B", "2026-01-01T00:00:02.000Z"),
        ("剧C", "2026-01-01T00:00:03.000Z"),
    ] {
        let (_, season) = mk_show(&db, lib, name).await;
        let e1 = mk_ep(&db, lib, season, &format!("{name}01"), 1, 1, false).await;
        let e2 = mk_ep(&db, lib, season, &format!("{name}02"), 1, 2, false).await;
        in_progress(&db, e1, 100_000_000, "2025-01-01T00:00:00.000Z").await; // 旧，非 anchor
        in_progress(&db, e2, 200_000_000, ts).await; // anchor
        rep.push(e2); // 每剧代表集 = E02
    }

    // 全量：三条，按 anchor 时间倒序 = [C, B, A]。
    let all = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&all), vec![rep[2], rep[1], rep[0]], "去重后按时间倒序");

    // 第 1 页 2 条 = [C, B]；第 2 页 = [A]。
    let p1 = item_store::list_resume_page(&db, USER, None, None, 2, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&p1), vec![rep[2], rep[1]]);
    let p2 = item_store::list_resume_page(&db, USER, None, None, 2, 2)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&p2), vec![rep[0]]);
}

/// 图片规则：代表集只返回自身 Primary，无回退；`BackdropImageTags` 恒空；不含上级剧集图片字段。
#[tokio::test]
async fn resume_card_images_own_only_no_fallback() {
    let db = setup_db(&tmp_sqlite_dsn("image")).await;
    let lib = new_library(&db, "L8").await;
    let (series, season) = mk_show(&db, lib, "剧F").await;
    let e1 = mk_ep(&db, lib, season, "F01", 1, 1, false).await;
    in_progress(&db, e1, 100_000_000, "2026-01-01T00:00:01.000Z").await;
    ins_media(&db, e1, "uf01", 1430).await;
    ins_image(&db, series, "primary").await;
    ins_image(&db, series, "backdrop").await;
    ins_image(&db, series, "logo").await;
    let own = ins_image(&db, e1, "primary").await;

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    let primary = image_store::image_primary_batch(&db, &ids(&rows))
        .await
        .unwrap();
    let card = serde_json::to_value(ResumeCardJson::from_row(
        "srv",
        &rows[0],
        primary.get(&e1).copied(),
    ))
    .unwrap();

    assert_eq!(card["ImageTags"]["Primary"], format!("img-{own}"));
    assert_eq!(card["BackdropImageTags"], serde_json::json!([]));
    assert_eq!(card["RunTimeTicks"], 1430_i64 * 10_000_000);
    assert!(card["ImageTags"].get("Logo").is_none());
    for f in [
        "SeriesPrimaryImageTag",
        "ParentBackdropImageTags",
        "ParentLogoImageTag",
        "ParentThumbImageTag",
    ] {
        assert!(
            !card.as_object().unwrap().contains_key(f),
            "不应含上级剧集图片字段 {f}"
        );
    }
}

/// ParentId 过滤：`library_id` 按所属库；`parent_item`（命中 series_id 或 season_id）按剧集/季下钻。
/// 电影无 series/season → 带 `parent_item` 时被排除，但受库过滤约束。
#[tokio::test]
async fn parent_id_filter() {
    let db = setup_db(&tmp_sqlite_dsn("parentid")).await;
    let l1 = new_library(&db, "PA").await;
    let l2 = new_library(&db, "PB").await;

    // L1：剧 A（E01 看到一半 = 代表集）+ 一部电影（看到一半）。
    let (series_a, season_a) = mk_show(&db, l1, "剧A").await;
    let ep_a = mk_ep(&db, l1, season_a, "A01", 1, 1, false).await;
    in_progress(&db, ep_a, 100_000_000, "2026-01-01T00:00:01.000Z").await;
    let movie = ins(&db, "movie", l1, None, "电影X", None, None, false).await;
    in_progress(&db, movie, 100_000_000, "2026-01-01T00:00:02.000Z").await;

    // L2：剧 B（E01 看到一半 = 代表集）。
    let (series_b, _season_b) = mk_show(&db, l2, "剧B").await;
    let ep_b = mk_ep(&db, l2, _season_b, "B01", 1, 1, false).await;
    in_progress(&db, ep_b, 100_000_000, "2026-01-01T00:00:03.000Z").await;

    let sorted = |rows: Vec<ResumeEntry>| {
        let mut v = ids(&rows);
        v.sort_unstable();
        v
    };

    // 全量：3 条（ep_a, movie, ep_b）。
    let all = sorted(
        item_store::list_resume_page(&db, USER, None, None, 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(all, {
        let mut v = vec![ep_a, ep_b, movie];
        v.sort_unstable();
        v
    });

    // 按库 L1：只 ep_a + movie。
    let by_l1 = sorted(
        item_store::list_resume_page(&db, USER, Some(l1), None, 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(by_l1, {
        let mut v = vec![ep_a, movie];
        v.sort_unstable();
        v
    });

    // 按库 L2：只 ep_b。
    let by_l2 = sorted(
        item_store::list_resume_page(&db, USER, Some(l2), None, 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(by_l2, vec![ep_b]);

    // 按剧集下钻（ParentId=series_a）：只 ep_a，电影排除。
    let by_series = sorted(
        item_store::list_resume_page(&db, USER, None, Some(series_a), 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(by_series, vec![ep_a]);

    // 按季下钻（ParentId=season_a）：命中 ep_a 的 season_id。
    let by_season = sorted(
        item_store::list_resume_page(&db, USER, None, Some(season_a), 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(by_season, vec![ep_a]);

    // 无匹配剧集（series_b 下只有 ep_b，在 L2）：验证隔离。
    let by_series_b = sorted(
        item_store::list_resume_page(&db, USER, None, Some(series_b), 50, 0)
            .await
            .unwrap()
            .items,
    );
    assert_eq!(by_series_b, vec![ep_b]);
}

/// top-K 惰性展开：小 `limit` 须跳过 recency 高但「全看完无代表集」的剧，继续往后取有代表集的剧。
/// 若把 LIMIT 直接压进选集 SQL（不展开），前 K 名无代表 → 会错误返回空。
#[tokio::test]
async fn frontier_top_k_skips_no_rep_series() {
    let db = setup_db(&tmp_sqlite_dsn("topk")).await;
    let lib = new_library(&db, "多剧topk").await;
    // 5 剧，recency 由 E01 的 done 时间定：T0>T1>T2>T3>T4。
    // T0/T1（recency 最高）两集全看完 → 无代表集；T2/T3/T4 有未看 E02 → 有代表集。
    let ts = |i: i64| format!("2026-01-01T00:00:0{i}.000Z");
    let mut reps = Vec::new();
    for i in 0..5 {
        let (_, season) = mk_show(&db, lib, &format!("剧T{i}")).await;
        let e1 = mk_ep(&db, lib, season, &format!("T{i}01"), 1, 1, false).await;
        let e2 = mk_ep(&db, lib, season, &format!("T{i}02"), 1, 2, false).await;
        let anchor_ts = ts(5 - i);
        done(&db, e1, &anchor_ts).await;
        if i < 2 {
            done(&db, e2, &anchor_ts).await; // 全看完 → 该剧不出代表
        } else {
            reps.push(e2); // E02 未看 → 代表集
        }
    }
    // limit=2：跳过 T0/T1（无代表），返回 [T2 代表, T3 代表]（recency 降序的前两个有代表集者）。
    let rows = item_store::list_resume_page(&db, USER, None, None, 2, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(
        ids(&rows),
        vec![reps[0], reps[1]],
        "top-K 须跳过无代表集的剧"
    );

    // start=2：第三有代表集者 T4。
    let p2 = item_store::list_resume_page(&db, USER, None, None, 2, 2)
        .await
        .unwrap()
        .items;
    assert_eq!(ids(&p2), vec![reps[2]], "跨页仍从有代表集的剧续");
}

/// 收藏推后 `updated_at` 不应改变剧集代表集：Resume 与 NextUp 都应续最后播放的 E03。
#[tokio::test]
async fn favorite_after_play_does_not_move_series_anchor() {
    let db = setup_db(&tmp_sqlite_dsn("favorite_anchor")).await;
    let lib = new_library(&db, "L9").await;
    let (series, season) = mk_show(&db, lib, "剧G").await;
    let e1 = mk_ep(&db, lib, season, "G01", 1, 1, false).await;
    let e3 = mk_ep(&db, lib, season, "G03", 1, 3, false).await;
    historical_play(&db, e1, PLAY_EARLY, FAVORITE_LATER, true).await;
    historical_play(&db, e3, PLAY_LATE, PLAY_LATE, false).await;

    let resume = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    let next = item_store::list_next_up_page(&db, USER, None, 50, 0)
        .await
        .unwrap()
        .items;
    let series_next = item_store::list_next_up_page(&db, USER, Some(series), 50, 0)
        .await
        .unwrap()
        .items;
    let next_ids: Vec<i64> = next.iter().map(|r| r.id).collect();
    let series_next_ids: Vec<i64> = series_next.iter().map(|r| r.id).collect();
    assert_eq!(
        (ids(&resume), next_ids, series_next_ids),
        (vec![e3], vec![e3], vec![e3]),
        "Resume、NextUp 全量及按剧下钻都应按最后播放时间续 E03"
    );
}

/// 电影续播顺序按最后播放时间倒序，收藏推后的 `updated_at` 不能把旧片排到前面。
#[tokio::test]
async fn favorite_after_play_does_not_reorder_resume_movies() {
    let db = setup_db(&tmp_sqlite_dsn("favorite_movies")).await;
    let lib = new_library(&db, "L10").await;
    let old = ins(&db, "movie", lib, None, "电影·先播", None, None, false).await;
    let recent = ins(&db, "movie", lib, None, "电影·后播", None, None, false).await;
    historical_play(&db, old, PLAY_EARLY, FAVORITE_LATER, true).await;
    historical_play(&db, recent, PLAY_LATE, PLAY_LATE, false).await;

    let rows = item_store::list_resume_page(&db, USER, None, None, 50, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(
        ids(&rows),
        vec![recent, old],
        "电影应按最后播放时间倒序，收藏后的 updated_at 不参与排序"
    );
    assert!(rows.iter().all(|r| r.item_type == "Movie"));
}

/// 分页总数在去重后统计：空页、负起点与极大偏移仍返回准确 total，同时间跨页稳定。
#[tokio::test]
async fn page_totals_and_bounds_after_dedup() {
    let db = setup_db(&tmp_sqlite_dsn("totals")).await;
    let lib = new_library(&db, "L11").await;
    let mut reps = Vec::new();
    let mut series_ids = Vec::new();
    for (name, ts) in [
        ("总数A", "2026-01-01T00:00:02.000Z"),
        ("总数B", "2026-01-01T00:00:02.000Z"),
    ] {
        let (series, season) = mk_show(&db, lib, name).await;
        series_ids.push(series);
        let e1 = mk_ep(&db, lib, season, &format!("{name}01"), 1, 1, false).await;
        let e2 = mk_ep(&db, lib, season, &format!("{name}02"), 1, 2, false).await;
        done(&db, e1, ts).await;
        reps.push(e2);
    }
    let (_, done_season) = mk_show(&db, lib, "总数C").await;
    let c1 = mk_ep(&db, lib, done_season, "总数C01", 1, 1, false).await;
    done(&db, c1, "2026-01-01T00:00:03.000Z").await;
    let movie = ins(&db, "movie", lib, None, "总数电影", None, None, false).await;
    in_progress(&db, movie, 100_000_000, "2026-01-01T00:00:01.000Z").await;

    let p1 = item_store::list_resume_page(&db, USER, None, None, 1, 0)
        .await
        .unwrap();
    let p2 = item_store::list_resume_page(&db, USER, None, None, 1, 1)
        .await
        .unwrap();
    let p3 = item_store::list_resume_page(&db, USER, None, None, 1, 2)
        .await
        .unwrap();
    assert_eq!(
        (p1.total, p2.total, p3.total),
        (3, 3, 3),
        "去重后总数应为两剧代表 + 一部电影"
    );
    assert_eq!(
        ids(&p1.items),
        vec![reps[1]],
        "同时间按 id 倒序，第一页取较大 id"
    );
    assert_eq!(
        ids(&p2.items),
        vec![reps[0]],
        "同时间第二页稳定续取另一条，不重不漏"
    );
    assert_eq!(ids(&p3.items), vec![movie]);
    let empty = item_store::list_resume_page(&db, USER, None, None, 10, 99)
        .await
        .unwrap();
    assert!(empty.items.is_empty());
    assert_eq!(empty.total, 3, "空页仍返回去重后的准确总数");
    let neg = item_store::list_resume_page(&db, USER, None, None, 1, -5)
        .await
        .unwrap();
    assert_eq!(ids(&neg.items), vec![reps[1]], "负起点按 0 处理");
    let huge = item_store::list_resume_page(&db, USER, None, None, 10, i64::MAX)
        .await
        .unwrap();
    assert!(huge.items.is_empty());
    assert_eq!(huge.total, 3, "极大偏移不溢出且保留总数");

    let n1 = item_store::list_next_up_page(&db, USER, None, 1, 0)
        .await
        .unwrap();
    let n2 = item_store::list_next_up_page(&db, USER, None, 1, 1)
        .await
        .unwrap();
    let n3 = item_store::list_next_up_page(&db, USER, None, 10, 99)
        .await
        .unwrap();
    assert_eq!(
        (n1.total, n2.total, n3.total),
        (2, 2, 2),
        "NextUp total 为去重后的剧数"
    );
    assert_eq!(
        n1.items.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![reps[1]]
    );
    assert_eq!(
        n2.items.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![reps[0]]
    );
    assert!(n3.items.is_empty(), "NextUp 空页仍保留 total");
    let nhuge = item_store::list_next_up_page(&db, USER, None, 10, i64::MAX)
        .await
        .unwrap();
    assert!(nhuge.items.is_empty());
    assert_eq!(nhuge.total, 2);
    let scoped = item_store::list_next_up_page(&db, USER, Some(series_ids[0]), 10, 99)
        .await
        .unwrap();
    assert!(scoped.items.is_empty());
    assert_eq!(scoped.total, 1, "NextUp 按剧下钻空页仍返回该剧候选总数");
    let scoped_first = item_store::list_next_up_page(&db, USER, Some(series_ids[0]), 1, 0)
        .await
        .unwrap();
    assert_eq!((scoped_first.total, scoped_first.items[0].id), (1, reps[0]));
}
