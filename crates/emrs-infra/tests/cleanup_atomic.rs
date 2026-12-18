//! `cleanup_store` 的真实 SQLite 集成测试：每场景一份单连接内存库、固定 id 夹具。
//! 覆盖 13 个行为场景：分页列举、多源保留、最后一源清理、过期/替换快照零副作用、
//! 子节点/虚拟/类型保护、触发器报错整笔回滚。

use emrs_core::config::StorageConfig;
use emrs_infra::db::Db;
use emrs_infra::stores::cleanup_store::{CleanupSource, list_local_sources, remove_if_unchanged};

const SRC: &str = "SELECT COUNT(*) FROM media_source WHERE id = ?";
const SUB: &str = "SELECT COUNT(*) FROM external_subtitle WHERE media_source_id = ?";
const ITEM: &str = "SELECT COUNT(*) FROM item WHERE id = ?";
const USER: &str = "SELECT COUNT(*) FROM user_item_data WHERE item_id = ?";

const SIDE: [&str; 6] = [
    "SELECT COUNT(*) FROM item_image WHERE parent_type='item' AND parent_id=?",
    "SELECT COUNT(*) FROM item_genre WHERE item_id=?",
    "SELECT COUNT(*) FROM item_people WHERE item_id=?",
    "SELECT COUNT(*) FROM item_studio WHERE item_id=?",
    "SELECT COUNT(*) FROM item_tag WHERE item_id=?",
    "SELECT COUNT(*) FROM user_item_data WHERE item_id=?",
];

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

/// 执行无需绑定参数的测试 SQL（固定值直接写在语句里）。
async fn exec(db: &Db, sql: &str) {
    sqlx::query(sql).execute(db.pool()).await.unwrap();
}

/// 插入固定 id 的条目；`is_virtual` 以 0/1 写入 SQLite 的 INTEGER 列。
async fn item(db: &Db, id: i64, ty: &str, lib: i64, parent: Option<i64>, virt: bool) {
    let parent = parent.map_or("NULL".to_string(), |p| p.to_string());
    let v = virt as i64;
    exec(db, &format!("INSERT INTO item (id,type,library_id,parent_id,is_virtual,title) VALUES ({id},'{ty}',{lib},{parent},{v},'i{id}')")).await;
}

/// 直接插入一条源：name 固定为 `f{id}.mkv`，uuid/protocol/path 由调用点给出。
async fn raw_source(db: &Db, id: i64, item: i64, uuid: &str, protocol: &str, path: Option<&str>) {
    let path = path.map_or("NULL".to_string(), |p| format!("'{p}'"));
    exec(db, &format!("INSERT INTO media_source (id,uuid,item_id,name,protocol,path) VALUES ({id},'{uuid}',{item},'f{id}.mkv','{protocol}',{path})")).await;
}

/// 标准本地源（uuid=`u{id}`、path=`/media/f{id}.mkv`）的快照。
fn snap(id: i64, item: i64, lib: i64) -> CleanupSource {
    CleanupSource {
        id,
        item_id: item,
        library_id: lib,
        uuid: format!("u{id}"),
        path: Some(format!("/media/f{id}.mkv")),
        remote_path: None,
        name: format!("f{id}.mkv"),
        protocol: "file".to_string(),
        origin_path: None,
        origin_mtime_ns: None,
        origin_size: None,
    }
}

/// 给条目插入一条标准本地源并返回匹配快照。
async fn file_source(db: &Db, id: i64, item: i64, lib: i64) -> CleanupSource {
    let path = format!("/media/f{id}.mkv");
    exec(db, &format!("INSERT INTO media_source (id,uuid,item_id,name,protocol,path) VALUES ({id},'u{id}',{item},'f{id}.mkv','file','{path}')")).await;
    snap(id, item, lib)
}

/// 给源插入一条外挂字幕（无唯一约束，可重复调用造多条）。
async fn sub(db: &Db, src: i64) {
    let sql = format!(
        "INSERT INTO external_subtitle (media_source_id,path) VALUES ({src},'/s{src}.srt')"
    );
    exec(db, &sql).await;
}

/// 写入一条带收藏、已看与进度的用户数据。
async fn user_data(db: &Db, item: i64) {
    exec(db, &format!("INSERT INTO user_item_data (user_id,item_id,played,play_count,playback_position_ticks,is_favorite) VALUES (7,{item},1,3,1200000000,1)")).await;
}

/// 给条目写图片、四类关联、用户数据及同数字 id 的 people 图片（关联表不建规范行）。
async fn related(db: &Db, item: i64) {
    for sql in [
        format!(
            "INSERT INTO item_image (parent_type,parent_id,image_type,path_url) VALUES ('item',{item},'primary','x')"
        ),
        format!("INSERT INTO item_genre (item_id,genre_id) VALUES ({item},1)"),
        format!("INSERT INTO item_people (item_id,people_id) VALUES ({item},1)"),
        format!("INSERT INTO item_studio (item_id,studio_id) VALUES ({item},1)"),
        format!("INSERT INTO item_tag (item_id,tag_id) VALUES ({item},1)"),
        format!(
            "INSERT INTO item_image (parent_type,parent_id,image_type,path_url) VALUES ('people',{item},'primary','p')"
        ),
    ] {
        exec(db, &sql).await;
    }
    user_data(db, item).await;
}

/// 单参数 `COUNT(*)` 查询。
async fn count(db: &Db, sql: &str, id: i64) -> i64 {
    let q = sqlx::query_scalar::<_, i64>(sql).bind(id);
    q.fetch_one(db.pool()).await.unwrap()
}

/// 读取单个文本列（只用于核对固定夹具中的非空字符串）。
async fn text(db: &Db, sql: &str) -> String {
    sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
}

/// 断言源行数。
async fn src_is(db: &Db, id: i64, want: i64, label: &str) {
    assert_eq!(count(db, SRC, id).await, want, "{label}: source {id}");
}

/// 断言源的字幕行数。
async fn sub_is(db: &Db, id: i64, want: i64, label: &str) {
    assert_eq!(count(db, SUB, id).await, want, "{label}: subtitle {id}");
}

/// 断言条目是否仍存在（`want` 取 0/1）。
async fn assert_item(db: &Db, id: i64, want: i64, label: &str) {
    assert_eq!(count(db, ITEM, id).await, want, "{label}: item {id}");
}

/// 断言条目的图片、四类分类关联、用户数据各有 `want` 行（1=保留，0=清理）。
async fn assert_side(db: &Db, id: i64, want: i64, label: &str) {
    for sql in SIDE {
        assert_eq!(count(db, sql, id).await, want, "{label}: {sql}");
    }
}

/// 同时断言源行数与其字幕行数。
async fn src_sub_is(db: &Db, id: i64, want: i64, label: &str) {
    src_is(db, id, want, label).await;
    sub_is(db, id, want, label).await;
}

/// 断言条目及其源、字幕、图片/关联/用户数据全部原样保留。
async fn assert_kept(db: &Db, item: i64, src: i64, label: &str) {
    src_sub_is(db, src, 1, label).await;
    assert_item(db, item, 1, label).await;
    assert_side(db, item, 1, label).await;
}

/// 断言最后一源已清理：源、字幕、条目、图片/关联/用户数据均为 0。
async fn assert_cleaned(db: &Db, item: i64, src: i64, label: &str) {
    src_sub_is(db, src, 0, label).await;
    assert_item(db, item, 0, label).await;
    assert_side(db, item, 0, label).await;
}

/// 断言回滚/拒绝后条目、图片关联、用户数据和给定源的源行/字幕全部原样保留。
async fn assert_intact(db: &Db, item: i64, sources: &[i64], label: &str) {
    assert_item(db, item, 1, label).await;
    assert_side(db, item, 1, label).await;
    for &s in sources {
        src_sub_is(db, s, 1, label).await;
    }
}

/// 通用单源夹具：item 1、源 10、1 条字幕、图片/关联/用户数据各 1 行。
async fn single_as(db: &Db, ty: &str, virt: bool) -> CleanupSource {
    item(db, 1, ty, 1, None, virt).await;
    let s = file_source(db, 10, 1, 1).await;
    sub(db, 10).await;
    related(db, 1).await;
    s
}

/// 默认单源真实电影夹具（`single_as` 的 movie 非虚拟版）。
async fn single(db: &Db) -> CleanupSource {
    single_as(db, "movie", false).await
}

/// 安装命中目标行就 `RAISE(ABORT)` 的 SQLite 触发器（每库一个），模拟写入错误。
async fn fail_trigger(db: &Db, when: &str) {
    let sql = format!("CREATE TRIGGER fail {when} BEGIN SELECT RAISE(ABORT, 'boom'); END");
    sqlx::query(&sql).execute(db.pool()).await.unwrap();
}

/// 断言错误链同时保留调用点上下文与触发器底层原因。
fn assert_err(err: impl std::fmt::Display, label: &str) {
    let text = format!("{err:#}");
    let hit = text.contains("清理媒体源") && text.contains("boom");
    assert!(hit, "{label}: {text}");
}

/// 抽出快照列表的 id，便于断言分页顺序。
fn ids(rows: &[CleanupSource]) -> Vec<i64> {
    rows.iter().map(|s| s.id).collect()
}
/// 1. 游标分页只返回本库、已知协议且有来源/旧本地路径的源，字段与快照一致。
#[tokio::test]
async fn list_local_sources_paginates_by_id_within_library_file_sources() {
    let db = setup().await;
    for (id, lib) in [(101, 1), (102, 1), (103, 1), (104, 2)] {
        item(&db, id, "movie", lib, None, false).await;
    }
    for (id, i, lib) in [(11, 101, 1), (12, 102, 1), (17, 103, 1)] {
        let _ = file_source(&db, id, i, lib).await;
    }
    raw_source(&db, 13, 104, "u13", "file", Some("/media/f13.mkv")).await; // 其它库
    raw_source(&db, 14, 101, "u14", "http", None).await; // 非 file
    raw_source(&db, 15, 102, "u15", "file", None).await; // path NULL 的脏行
    raw_source(&db, 16, 999_999, "u16", "file", Some("/media/orphan.mkv")).await; // 孤儿
    let p1 = list_local_sources(&db, 1, 0, 2).await.unwrap();
    assert_eq!(ids(&p1), vec![11, 12]);
    assert_eq!((p1[0].item_id, p1[0].library_id), (101, 1));
    assert_eq!(p1[0].uuid, "u11");
    assert_eq!(p1[0].path.as_deref(), Some("/media/f11.mkv"));
    assert_eq!(p1[0].name, "f11.mkv");
    let got = ids(&list_local_sources(&db, 1, 12, 2).await.unwrap());
    assert_eq!(got, vec![17]);
    assert!(list_local_sources(&db, 1, 17, 2).await.unwrap().is_empty());
    let b = ids(&list_local_sources(&db, 2, 0, 10).await.unwrap());
    assert_eq!(b, vec![13]);
    let all = ids(&list_local_sources(&db, 1, 0, 10).await.unwrap());
    assert_eq!(all, vec![11, 12, 17]);
    assert!(list_local_sources(&db, 1, 0, 0).await.unwrap().is_empty());
}
/// 2. 多源条目：删首源只删该源与字幕；最后一源才清空条目及全部关联数据。
#[tokio::test]
async fn removing_first_source_keeps_item_and_last_source_finishes_cleanup() {
    let db = setup().await;
    item(&db, 1, "movie", 1, None, false).await;
    let s1 = file_source(&db, 10, 1, 1).await;
    let s2 = file_source(&db, 11, 1, 1).await;
    for sid in [10, 10, 11] {
        sub(&db, sid).await;
    }
    related(&db, 1).await;

    assert!(remove_if_unchanged(&db, &s1).await.unwrap());
    src_sub_is(&db, 10, 0, "首源").await;
    assert_kept(&db, 1, 11, "仍有第二源").await;
    let fav = "SELECT COUNT(*) FROM user_item_data WHERE item_id = ? AND is_favorite = 1 AND playback_position_ticks = 1200000000";
    assert_eq!(count(&db, fav, 1).await, 1, "收藏与进度应保留");

    assert!(!remove_if_unchanged(&db, &s1).await.unwrap());
    assert_kept(&db, 1, 11, "重放首源快照").await;

    assert!(remove_if_unchanged(&db, &s2).await.unwrap());
    assert_cleaned(&db, 1, 11, "最后一源").await;
    let people = "SELECT COUNT(*) FROM item_image WHERE parent_type = 'people' AND parent_id = ?";
    assert_eq!(count(&db, people, 1).await, 1, "people 图片不得误删");
    assert!(!remove_if_unchanged(&db, &s2).await.unwrap());
}
/// 3. 快照后目标/来源/指纹/名称/身份/协议/归属/条目类型任一变化都拒绝且零副作用。
#[tokio::test]
async fn stale_snapshot_never_deletes_changed_or_moved_source() {
    for case in [
        "path",
        "remote_path",
        "origin_path",
        "origin_mtime_ns",
        "origin_size",
        "name",
        "uuid",
        "item",
        "protocol",
        "library",
        "virtual",
        "type",
    ] {
        let db = setup().await;
        let s = single(&db).await;
        item(&db, 2, "movie", 1, None, false).await; // "item" 用例把源挪到别的条目
        let sql = match case {
            "path" => "UPDATE media_source SET path = '/media/moved.mkv' WHERE id = 10",
            "remote_path" => {
                "UPDATE media_source SET remote_path = 'https://example.invalid/moved.mkv' WHERE id = 10"
            }
            "origin_path" => {
                "UPDATE media_source SET origin_path = '/media/new.strm' WHERE id = 10"
            }
            "origin_mtime_ns" => "UPDATE media_source SET origin_mtime_ns = 123 WHERE id = 10",
            "origin_size" => "UPDATE media_source SET origin_size = 456 WHERE id = 10",
            "name" => "UPDATE media_source SET name = 'renamed.mkv' WHERE id = 10",
            "uuid" => "UPDATE media_source SET uuid = 'u-replaced' WHERE id = 10",
            "item" => "UPDATE media_source SET item_id = 2 WHERE id = 10",
            "protocol" => "UPDATE media_source SET protocol = 'url' WHERE id = 10",
            "library" => "UPDATE item SET library_id = 2 WHERE id = 1",
            "virtual" => "UPDATE item SET is_virtual = 1 WHERE id = 1",
            "type" => "UPDATE item SET type = 'series' WHERE id = 1",
            _ => unreachable!(),
        };
        exec(&db, sql).await;
        assert!(!remove_if_unchanged(&db, &s).await.unwrap(), "case={case}");
        assert_intact(&db, 1, &[10], case).await;
    }
}
/// 4. 主键被新扫描结果复用（uuid/path/字幕都变了）时旧快照不得按 id 误删新源或新字幕。
#[tokio::test]
async fn reused_source_id_with_new_identity_is_not_deleted() {
    let db = setup().await;
    let old = single(&db).await;
    let del_sub = "DELETE FROM external_subtitle WHERE media_source_id = 10";
    exec(&db, del_sub).await;
    exec(&db, "DELETE FROM media_source WHERE id = 10").await;
    raw_source(&db, 10, 1, "u-new", "file", Some("/media/new.mkv")).await;
    sub(&db, 10).await;

    assert!(!remove_if_unchanged(&db, &old).await.unwrap(), "旧快照");
    let sql = "SELECT uuid FROM media_source WHERE id=10";
    assert_eq!(text(&db, sql).await, "u-new");
    let sql = "SELECT path FROM media_source WHERE id=10";
    assert_eq!(text(&db, sql).await, "/media/new.mkv");
    assert_kept(&db, 1, 10, "旧快照").await;
}
/// 5. 源已被外部删除（只剩条目与数据）：快照重放返回 false 且不触碰条目或残留字幕。
#[tokio::test]
async fn snapshot_of_already_deleted_source_leaves_item_untouched() {
    let db = setup().await;
    let s = single(&db).await;
    exec(&db, "DELETE FROM media_source WHERE id = 10").await;
    assert!(!remove_if_unchanged(&db, &s).await.unwrap());
    assert_item(&db, 1, 1, "源已被外部删除").await;
    assert_side(&db, 1, 1, "源已被外部删除").await;
    sub_is(&db, 10, 1, "残留字幕不归本次删除").await;
}
/// 6. 快照后新增第二源：删旧源不得沿用旧「最后一源」判断清掉条目和用户数据。
#[tokio::test]
async fn source_added_after_snapshot_keeps_item_even_if_snapshot_was_last() {
    let db = setup().await;
    item(&db, 1, "movie", 1, None, false).await;
    let s1 = file_source(&db, 10, 1, 1).await;
    sub(&db, 10).await;
    related(&db, 1).await;
    // 采集快照时 s1 是唯一源；清理前同一电影又扫描到第二个版本。
    let s2 = file_source(&db, 11, 1, 1).await;
    sub(&db, 11).await;

    assert!(remove_if_unchanged(&db, &s1).await.unwrap());
    src_sub_is(&db, 10, 0, "旧源").await;
    assert_kept(&db, 1, 11, "快照后新增第二源").await;

    assert!(remove_if_unchanged(&db, &s2).await.unwrap());
    assert_cleaned(&db, 1, 11, "真正最后一源").await;
}
/// 7. 快照后另一源已被外部删掉：本次删除即成为最后一源，事务内应完成条目清理。
#[tokio::test]
async fn other_source_removed_after_snapshot_makes_this_removal_the_last() {
    let db = setup().await;
    item(&db, 1, "movie", 1, None, false).await;
    let s1 = file_source(&db, 10, 1, 1).await;
    let _ = file_source(&db, 11, 1, 1).await;
    sub(&db, 10).await;
    sub(&db, 11).await;
    related(&db, 1).await;
    // 快照采于两源俱在时；清理前另一源已被外部流程删掉。
    let del_sub = "DELETE FROM external_subtitle WHERE media_source_id = 11";
    exec(&db, del_sub).await;
    exec(&db, "DELETE FROM media_source WHERE id = 11").await;

    assert!(remove_if_unchanged(&db, &s1).await.unwrap());
    assert_cleaned(&db, 1, 10, "另一源先被删除").await;
    src_is(&db, 11, 0, "外部已删源").await;
}
/// 8. 虚拟条目、series、season 挂源时一律拒绝，源/字幕/条目/关联都不得被删。
#[tokio::test]
async fn virtual_and_non_movie_episode_owners_are_refused_without_side_effects() {
    for (case, ty, virt) in [
        ("virtual-movie", "movie", true),
        ("virtual-episode", "episode", true),
        ("series", "series", false),
        ("season", "season", false),
    ] {
        let db = setup().await;
        let s = single_as(&db, ty, virt).await;
        assert!(!remove_if_unchanged(&db, &s).await.unwrap(), "case={case}");
        assert_intact(&db, 1, &[10], case).await;
    }
}
/// 9. 条目仍有子节点：只删匹配的源与字幕，不递归删父子，也不半截清理条目关联数据。
#[tokio::test]
async fn item_with_children_is_kept_when_its_last_source_is_removed() {
    let db = setup().await;
    item(&db, 1, "series", 1, None, false).await;
    item(&db, 2, "season", 1, Some(1), false).await;
    item(&db, 3, "episode", 1, Some(2), false).await;
    item(&db, 4, "episode", 1, Some(3), false).await; // 挂在单集下的子节点
    let s = file_source(&db, 10, 3, 1).await;
    sub(&db, 10).await;
    related(&db, 3).await;
    related(&db, 4).await;

    assert!(remove_if_unchanged(&db, &s).await.unwrap(), "源已删");
    src_sub_is(&db, 10, 0, "源与字幕已删").await;
    assert_item(&db, 1, 1, "series 保留").await;
    assert_item(&db, 2, 1, "season 保留").await;
    assert_intact(&db, 3, &[], "有子节点的条目保留").await;
    assert_intact(&db, 4, &[], "子节点数据保留").await;
}
/// 10. 普通单集最后一源清理只删该单集及其数据，不递归 series/season 和兄弟单集。
#[tokio::test]
async fn last_source_of_episode_keeps_series_season_and_siblings() {
    let db = setup().await;
    item(&db, 1, "series", 1, None, false).await;
    item(&db, 2, "season", 1, Some(1), false).await;
    item(&db, 3, "episode", 1, Some(2), false).await;
    item(&db, 4, "episode", 1, Some(2), false).await;
    let s1 = file_source(&db, 10, 3, 1).await;
    let _ = file_source(&db, 11, 4, 1).await;
    sub(&db, 10).await;
    sub(&db, 11).await;
    related(&db, 3).await;
    related(&db, 4).await;
    user_data(&db, 1).await;
    user_data(&db, 2).await;

    assert!(remove_if_unchanged(&db, &s1).await.unwrap());
    assert_cleaned(&db, 3, 10, "单集最后一源").await;
    assert_item(&db, 1, 1, "series 保留").await;
    assert_item(&db, 2, 1, "season 保留").await;
    assert_intact(&db, 4, &[11], "兄弟单集").await;
    assert_eq!(count(&db, USER, 1).await, 1, "series 用户数据保留");
    assert_eq!(count(&db, USER, 2).await, 1, "season 用户数据保留");
}
/// 11. 删除条目时触发器报错：返回 Err，回滚已执行的源/字幕/条目删除，错误链完整。
#[tokio::test]
async fn item_delete_trigger_error_rolls_back_source_and_subtitle_removal() {
    let db = setup().await;
    let s = single(&db).await;
    fail_trigger(&db, "BEFORE DELETE ON item WHEN OLD.id = 1").await;
    let err = remove_if_unchanged(&db, &s).await.unwrap_err();
    assert_err(err, "item 触发器");
    assert_intact(&db, 1, &[10], "item 触发器回滚后").await;
}
/// 12. 最后一步删用户数据时才由触发器报错：此前删掉的源、字幕、条目、图片、关联全部回滚。
#[tokio::test]
async fn user_data_delete_trigger_error_rolls_back_all_earlier_deletes() {
    let db = setup().await;
    let s = single(&db).await;
    fail_trigger(&db, "BEFORE DELETE ON user_item_data WHEN OLD.item_id = 1").await;
    let err = remove_if_unchanged(&db, &s).await.unwrap_err();
    assert_err(err, "user_item_data 触发器");
    assert_intact(&db, 1, &[10], "user_item_data 触发器回滚后").await;
}
/// 13. 多源条目首源删除时字幕触发器报错：源与字幕均回滚，另一源、条目、用户数据不动。
#[tokio::test]
async fn subtitle_delete_trigger_error_keeps_non_last_source_and_item() {
    let db = setup().await;
    item(&db, 1, "movie", 1, None, false).await;
    let s1 = file_source(&db, 10, 1, 1).await;
    let _ = file_source(&db, 11, 1, 1).await;
    sub(&db, 10).await;
    sub(&db, 11).await;
    related(&db, 1).await;
    let when = "BEFORE DELETE ON external_subtitle WHEN OLD.media_source_id = 10";
    fail_trigger(&db, when).await;

    let err = remove_if_unchanged(&db, &s1).await.unwrap_err();
    assert_err(err, "字幕触发器");
    assert_intact(&db, 1, &[10, 11], "字幕触发器回滚后").await;
}
