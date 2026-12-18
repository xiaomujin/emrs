//! Items 列表统一查询模型（纯领域逻辑，不依赖存储实现）。
//!
//! HTTP 路由把零散参数规整为一个 [`ItemQuery`]，存储层用同一份过滤条件与绑定参数
//! 同时生成 COUNT 与分页行查询，避免两个分支的条件或参数顺序漂移。

/// 每页默认条数（`Limit` 缺省时）。
pub const DEFAULT_LIMIT: i64 = 100;
/// 单页最多条数（`Limit` 上限）。
pub const MAX_LIMIT: i64 = 200;

/// 归一化 `Limit`：缺省取 [`DEFAULT_LIMIT`]，负数夹为 0，超过 [`MAX_LIMIT`] 截断。
#[must_use]
pub fn normalize_limit(raw: Option<i64>) -> i64 {
    raw.unwrap_or(DEFAULT_LIMIT).clamp(0, MAX_LIMIT)
}

/// 归一化 `StartIndex`：缺省或负数按 0 处理。
#[must_use]
pub fn normalize_start(raw: Option<i64>) -> i64 {
    raw.unwrap_or(0).max(0)
}

/// 归一化搜索词：去首尾空白，并剥掉客户端输入法残余的尾部 `.`（如 `Bunny.`、`我.`）。
///
/// 结果为空或仅由空白/点组成时返回 `None`（不过滤）。
#[must_use]
pub fn normalize_search_term(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .map(|t| t.trim_end_matches('.').trim_end())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// Items 可查询的条目类型（对应 `item.type` 的数据库小写值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemType {
    /// 电影（Emby `Movie`；`Video` 作为别名映射到此）。
    Movie,
    /// 剧集（Emby `Series`）。
    Series,
    /// 季（Emby `Season`）。
    Season,
    /// 集（Emby `Episode`）。
    Episode,
}

impl ItemType {
    /// 解析 Emby 类型名（大小写不敏感；忽略首尾空白）；`Video` 是 `Movie` 的别名。
    ///
    /// 不支持的显式类型（如 `BoxSet`/`Unknown`）返回 `None`，由调用方转为空结果。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "movie" | "video" => Some(Self::Movie),
            "series" => Some(Self::Series),
            "season" => Some(Self::Season),
            "episode" => Some(Self::Episode),
            _ => None,
        }
    }

    /// 数据库 `item.type` 使用的小写字符串。
    #[must_use]
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
        }
    }
}

/// Items 列表排序字段；无法识别的值回退按标题排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ItemSortBy {
    /// 按 `item.title`（默认）。
    #[default]
    Title,
    /// 按 `COALESCE(sort_title, title)`。
    SortName,
    /// 按入库时间 `created_at`。
    DateCreated,
    /// 按首播日期 `date_air`（`ProductionYear` 同义）。
    PremiereDate,
    /// 按社区评分（缺失按 0）。
    CommunityRating,
}

impl ItemSortBy {
    /// 解析 Emby `SortBy` 参数（大小写不敏感）；缺失或未知值回退 [`Self::Title`]。
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("sortname" | "name") => Self::SortName,
            Some("datecreated") => Self::DateCreated,
            Some("premieredate" | "productionyear") => Self::PremiereDate,
            Some("communityrating") => Self::CommunityRating,
            _ => Self::Title,
        }
    }
}

/// 排序方向；仅显式 `Descending`/`Desc` 为降序，其余回退升序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    /// 升序（默认）。
    #[default]
    Ascending,
    /// 降序。
    Descending,
}

impl SortOrder {
    /// 解析 Emby `SortOrder` 参数（大小写不敏感）；缺失或未知值回退升序。
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("descending" | "desc") => Self::Descending,
            _ => Self::Ascending,
        }
    }
}

/// 单次 Items 列表查询的统一条件（筛选、排序与分页）。
///
/// 所有筛选字段同时生效（交集）；同一维度内的多值集合按任一命中处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemQuery {
    /// 发起查询的用户（`user_item_data` 联结与收藏/已看判断）。
    pub user_id: i64,
    /// 限定媒体库（`ParentId=l-{id}`）；`None` 表示全部库。
    pub library_id: Option<i64>,
    /// 数据库小写类型白名单；空表示不限制类型。
    pub item_types: Vec<ItemType>,
    /// 标题搜索词（已按 [`normalize_search_term`] 归一化）；`None` 不过滤。
    pub search_term: Option<String>,
    /// 已看（`Some(true)`）/ 未看（`Some(false)`，含无用户数据行）筛选。
    pub is_played: Option<bool>,
    /// 仅返回已收藏条目（`IsFavorite=true` 或 `Filters` 含 `IsFavorite`）。
    pub is_favorite: bool,
    /// 标签名集合；要求全部命中（AND 语义）。
    pub tags: Vec<String>,
    /// 人员 ID 集合（任一命中）。
    pub person_ids: Vec<i64>,
    /// 工作室 ID 集合（任一命中）。
    pub studio_ids: Vec<i64>,
    /// 类型 ID 集合（任一命中）。
    pub genre_ids: Vec<i64>,
    /// `ListItemIds` 指定的条目 ID 集合；空表示不过滤。
    pub list_item_ids: Vec<i64>,
    /// `Ids` 指定的条目 ID 集合；空表示不过滤。
    pub ids: Vec<i64>,
    /// 排序字段。
    pub sort_by: ItemSortBy,
    /// 排序方向。
    pub sort_order: SortOrder,
    /// 页大小（调用方应已按 [`normalize_limit`] 归一化；存储层仍会夹紧到合法范围）。
    pub limit: i64,
    /// 起始偏移（调用方应已按 [`normalize_start`] 归一化；存储层仍会取非负）。
    pub start: i64,
}

impl Default for ItemQuery {
    fn default() -> Self {
        Self {
            user_id: 0,
            library_id: None,
            item_types: Vec::new(),
            search_term: None,
            is_played: None,
            is_favorite: false,
            tags: Vec::new(),
            person_ids: Vec::new(),
            studio_ids: Vec::new(),
            genre_ids: Vec::new(),
            list_item_ids: Vec::new(),
            ids: Vec::new(),
            sort_by: ItemSortBy::Title,
            sort_order: SortOrder::Ascending,
            limit: DEFAULT_LIMIT,
            start: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_bounds_are_normalized() {
        assert_eq!(normalize_limit(None), DEFAULT_LIMIT);
        assert_eq!(normalize_limit(Some(-5)), 0);
        assert_eq!(normalize_limit(Some(0)), 0);
        assert_eq!(normalize_limit(Some(42)), 42);
        assert_eq!(normalize_limit(Some(999)), MAX_LIMIT);
        assert_eq!(normalize_start(None), 0);
        assert_eq!(normalize_start(Some(-1)), 0);
        assert_eq!(normalize_start(Some(7)), 7);
    }

    #[test]
    fn search_term_drops_trailing_dots_and_blanks() {
        assert_eq!(
            normalize_search_term(Some("  Bunny. ")),
            Some("Bunny".into())
        );
        assert_eq!(normalize_search_term(Some("我.")), Some("我".into()));
        assert_eq!(normalize_search_term(Some(" ... ")), None);
        assert_eq!(normalize_search_term(Some("")), None);
        assert_eq!(normalize_search_term(None), None);
    }

    #[test]
    fn types_and_sort_params_parse_conservatively() {
        assert_eq!(ItemType::parse("Video"), Some(ItemType::Movie));
        assert_eq!(ItemType::parse("movie"), Some(ItemType::Movie));
        assert_eq!(ItemType::parse("Series"), Some(ItemType::Series));
        assert_eq!(ItemType::parse("BoxSet"), None);
        assert_eq!(ItemSortBy::parse(Some("SortName")), ItemSortBy::SortName);
        assert_eq!(ItemSortBy::parse(Some("nonsense")), ItemSortBy::Title);
        assert_eq!(SortOrder::parse(Some("Descending")), SortOrder::Descending);
        assert_eq!(SortOrder::parse(Some("desc")), SortOrder::Descending);
        assert_eq!(SortOrder::parse(Some("ASC")), SortOrder::Ascending);
        assert_eq!(SortOrder::parse(Some("nonsense")), SortOrder::Ascending);
    }
}
