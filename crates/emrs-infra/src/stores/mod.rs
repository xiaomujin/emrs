//! 媒体库 Store 层：按领域拆分的查询与写入模块。
//!
//! SQL 与数据库写入统一归属本层；使用方直接引用具体领域模块，本模块不设聚合门面
//! 或转发层，仅保留跨领域共享的行类型。

pub mod auth_store;
pub mod cleanup_store;
pub mod image_store;
pub mod insert;
pub mod item_store;
pub mod library_store;
pub mod media_store;
pub mod metadata_store;
pub mod scan_job_store;
pub mod scan_source_store;
pub mod scrape_store;
pub mod settings_store;
pub mod taxonomy_store;
pub mod user_data_store;

/// 媒体库视图（Emby `/Users/{id}/Views` 的 CollectionFolder 数据源）。
///
/// 精简为库本身字段，不再伪造 `ItemRow`；`collection_type` 由管理员
/// 在建库/编辑时设置（默认 `"tvshows"`），合法值参见
/// [`library_store::COLLECTION_TYPES`]。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LibraryView {
    pub id: i64,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
    pub collection_type: String,
}

/// Emby Items 基础行。
///
/// 字段对齐旧 `items.rs`，路由层 `item_to_json` 直接消费；新表查询在 SQL 层
/// 将 `item.type` / `media_source.*` / `user_item_data.*` 映射到这些列。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ItemRow {
    pub id: i64,
    /// 所属媒体库（`item.library_id`）。Movie/Series 的 Emby `ParentId` 用它。
    pub library_id: Option<i64>,
    pub item_type: String,
    pub title: String,
    pub description: Option<String>,
    pub date_air: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub container: Option<String>,
    pub file_second: Option<i64>,
    pub uuid: Option<String>,
    pub name: Option<String>,
    pub path_type: Option<String>,
    pub path_url: Option<String>,
    pub play_ms: i64,
    /// 布尔以 0/1 整数承载：sqlx Any 下 SQLite INTEGER 映射 BIGINT，bool 解码会失败。
    pub is_complete: i64,
    /// 播放次数（`user_item_data.play_count`，开播时递增）。
    pub play_count: i64,
    pub is_favorite: i64,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub series_id: Option<i64>,
    pub series_name: Option<String>,
    pub season_id: Option<i64>,
    /// 所属季标题（仅 episode 行：`season_item.title`）。
    pub season_name: Option<String>,
    /// 虚拟条目标记（1 = 虚拟占位，LocationType=Virtual；0 = 真实文件）。
    pub is_virtual: i64,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<String>,
    /// TMDB 用户评分（`vote_average`），Emby `CommunityRating`。
    pub community_rating: Option<f64>,
    /// 分级（TMDB release_dates/content_ratings），Emby `OfficialRating`。
    pub official_rating: Option<String>,
    /// 短标语（电影 TMDB `tagline`），Emby `Tagline`。
    pub tagline: Option<String>,
    /// 排序标题（刮削时由标题推导），Emby `SortName`。
    pub sort_title: Option<String>,
    /// 结束日期（系列停播日），Emby `EndDate`。
    pub end_date: Option<String>,
    /// 制作状态（released/canceled/in production），Emby `Status`。
    pub status: Option<String>,
    /// 制作年份（刮削时由首播日期推导）。
    pub production_year: Option<i64>,
}

/// Items 查询结果。
#[derive(Debug, Clone)]
pub struct ItemsResult {
    pub items: Vec<ItemRow>,
    pub total: i64,
}

/// Resume（继续观看）精简行：只含 `/Users/{uid}/Items/Resume` 卡片实际消费的字段。
///
/// 由 [`item_store::list_resume_page`] 先定出当页代表集 / 电影 id，再批取组装，
/// 不复用胖 [`ItemRow`]（省掉 description/container/path/taxonomy 等 Resume 用不到的列）。
#[derive(Debug, Clone)]
pub struct ResumeEntry {
    pub id: i64,
    /// Emby 类型（`Movie` / `Episode`）。
    pub item_type: String,
    pub title: String,
    pub created_at: String,
    /// 进度毫秒（`playback_position_ticks / 10000`）。
    pub play_ms: i64,
    /// 布尔以 0/1 承载（sqlx Any 约定）。
    pub is_complete: i64,
    pub play_count: i64,
    pub is_favorite: i64,
    /// 时长秒（来自 `media_source.file_duration`；虚拟/无源 → None）。
    pub file_second: Option<i64>,
    pub production_year: Option<i64>,
    pub date_air: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub series_id: Option<i64>,
    pub series_name: Option<String>,
    pub season_id: Option<i64>,
    pub season_name: Option<String>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<String>,
}

/// Resume 分页结果：`total` 为去重合并后的完整条数（分页前）。
#[derive(Debug, Clone)]
pub struct ResumeResult {
    pub items: Vec<ResumeEntry>,
    pub total: i64,
}

/// PlaybackInfo 媒体源行。
///
/// 对齐旧 `items.rs::MediaSourceRow`；新表 `media_source` + `external_subtitle`
/// 在 SQL 层映射到这些字段，路由层 `media_sources_json` / `media_streams_json`
/// 直接消费（`file_metadata` / `file_chapters` 现读 `media_source.metadata` /
/// `media_source.chapters`）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MediaSourceRow {
    pub uuid: Option<String>,
    pub name: Option<String>,
    pub file_size: Option<i64>,
    pub file_second: Option<i64>,
    pub file_container: Option<String>,
    pub path_type: Option<String>,
    pub path_url: Option<String>,
    pub file_metadata: Option<String>,
    pub file_chapters: Option<String>,
    pub item_id: i64,
    /// media_source 自增 id（查询外部字幕 / external_subtitle 用）。
    pub media_id: Option<i64>,
}

/// user_item_data 行（UserData DTO 成型用）。
///
/// 收藏 / 已看 / 进度端点写操作后回读实际字段，避免返回固定假数据。
/// 布尔以 0/1 整数承载：sqlx Any 下 SQLite INTEGER 映射 BIGINT，bool 解码会失败。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserItemData {
    pub played: i64,
    pub play_count: i64,
    pub playback_position_ticks: Option<i64>,
    pub last_played_date: Option<String>,
    pub is_favorite: i64,
}
