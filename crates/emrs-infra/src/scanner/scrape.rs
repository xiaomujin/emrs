//! TMDB 刮削：`Scanner` 的 scrape_movie / scrape_tv / 虚拟条目生成。
//!
//! 从 `scanner/mod.rs` 拆出（scan 与 scrape 分离）。作为 `impl Scanner` 的子模块，
//! 可访问 `Scanner` 的私有字段（`db` / `tmdb_api_key` / `tmdb_proxy_url`）与
//! scan 侧的私有 helper（`attach_image`）。
//!
//! 元数据分离后的消费拓扑：批量整库刮削入口（scrape_library）已移除，
//! Scrape 阶段（stages/scrape.rs）是唯一消费者——pending 逐条走
//! scrape_movie/scrape_tv（搜索）或 *_by_tmdb（按 ID 快路径）。

use anyhow::Result;
use tracing::info;

use crate::nfo::Nfo;
use crate::stores::{item_store, metadata_store, scrape_store, taxonomy_store};
use crate::tmdb::{
    Credits, EpisodeBrief, MovieDetail, SeasonBrief, SeasonDetail, TmdbMovie, TmdbScraper, TmdbTv,
    TvDetail, extract_year,
};

use super::{Scanner, ScrapeOutcome, sort_title};

mod images;
mod lease;

use lease::ScrapeLease;

impl Scanner {
    /// TMDB 刮削电影：查 `item` 行的 tmdb_id，为空（或 `force`）时按标题+年份
    /// 查询并写入文本元数据与海报。返回刮削结果。
    pub async fn scrape_movie(
        &self,
        item_id: i64,
        title: &str,
        year: Option<i32>,
        force: bool,
    ) -> ScrapeOutcome {
        if self.tmdb_api_key.is_empty() {
            return ScrapeOutcome::Skipped;
        }
        // 已有 tmdb_id 且非 force 则跳过（避免重复请求）
        if !force {
            match metadata_store::has_tmdb_id(&self.db, item_id).await {
                Ok(true) => return ScrapeOutcome::Skipped,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(item_id, error = %e, "读取电影已有 TMDB ID 失败");
                    return ScrapeOutcome::Failed;
                }
            }
        }

        let scraper = self.tmdb_scraper();
        let info = match scraper.search_movie(title, year).await {
            Ok(Some(info)) => info,
            Ok(None) => {
                info!(title, "TMDB 未找到电影");
                return ScrapeOutcome::NotFound;
            }
            Err(e) => {
                tracing::warn!(title, error = %e, "TMDB 电影刮削失败");
                return ScrapeOutcome::Failed;
            }
        };

        // 抓取完整详情（tagline/runtime/imdb_id/genres/credits/分级/关键词）。失败不阻断基础元数据写入。
        let detail = scraper.get_movie(info.id).await;
        // 标题搜索路径的守卫期望条目仍没有 TMDB ID（空串）。
        self.apply_movie(scraper, item_id, &info, &detail, title, "")
            .await
    }

    /// 按 TMDB ID 快路径：NFO / 手动识别已提供 tmdb_id 的行直接拉详情回填
    /// （不走标题搜索，对齐设计方案 §刮削"已有 tmdb_id：直接按 ID 拉取详情"）。
    /// 详情抓取失败按 Failed 处理，由 Scrape 阶段计数退避重试。
    pub async fn scrape_movie_by_tmdb(
        &self,
        item_id: i64,
        tmdb_id: i64,
        title_for_sort: &str,
    ) -> ScrapeOutcome {
        if self.tmdb_api_key.is_empty() {
            return ScrapeOutcome::Skipped;
        }
        let scraper = self.tmdb_scraper();
        match scraper.get_movie(tmdb_id).await {
            Err(e) => {
                tracing::warn!(item_id, tmdb_id, error = %e, "TMDB 电影详情拉取失败");
                ScrapeOutcome::Failed
            }
            Ok(detail) => {
                // 以详情合成搜索结果同形的 info，复用同一落库主体
                let info = TmdbMovie {
                    id: detail.id,
                    title: detail.title.clone(),
                    original_title: detail.original_title.clone(),
                    overview: detail.overview.clone().unwrap_or_default(),
                    release_date: detail.release_date.clone().unwrap_or_default(),
                    runtime: detail.runtime,
                    imdb_id: detail.imdb_id.clone(),
                    poster_path: detail.poster_path.clone(),
                    backdrop_path: detail.backdrop_path.clone(),
                };
                let expected = tmdb_id.to_string();
                self.apply_movie(
                    scraper,
                    item_id,
                    &info,
                    &Ok(detail),
                    title_for_sort,
                    &expected,
                )
                .await
            }
        }
    }

    /// 电影元数据落库主体（搜索路径与按 ID 路径共用）。
    /// `title` 为本地/NFO 清洗名，仅用于 SortName 推导与日志；正文以 TMDB 数据为准。
    /// 详情 `Err` 不阻断——沿用搜索结果字段写基础信息。
    /// `expected_tmdb` 是领取时的 TMDB ID（搜索路径为空串）：期间被重新指定则返回
    /// [`ScrapeOutcome::Superseded`]，不覆盖新指定。
    async fn apply_movie(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        info: &TmdbMovie,
        detail: &Result<MovieDetail, anyhow::Error>,
        title: &str,
        expected_tmdb: &str,
    ) -> ScrapeOutcome {
        let (imdb_id, tagline, runtime, genres, credits, status, community_rating, official_rating) =
            match &detail {
                Ok(d) => (
                    d.imdb_id.clone(),
                    d.tagline.clone(),
                    d.runtime,
                    d.genres.clone(),
                    d.credits.clone(),
                    d.status.clone(),
                    d.vote_average,
                    d.release_dates.as_ref().and_then(|r| r.certification()),
                ),
                Err(e) => {
                    tracing::warn!(title, tmdb_id = info.id, error = %e, "TMDB 电影详情抓取失败");
                    (
                        None,
                        None,
                        None,
                        Vec::new(),
                        Credits::default(),
                        None,
                        None,
                        None,
                    )
                }
            };

        let date_air = if info.release_date.is_empty() {
            None
        } else {
            Some(info.release_date.as_str())
        };
        let production_year = info
            .release_date
            .get(..4)
            .and_then(|y| y.parse::<i64>().ok());
        let sort_title = sort_title(title);
        let tmdb_id_text = info.id.to_string();
        let update = scrape_store::MovieScrapeUpdate {
            tmdb_id: &tmdb_id_text,
            title: &info.title,
            overview: &info.overview,
            date_air,
            imdb_id: imdb_id.as_deref(),
            tagline: tagline.as_deref(),
            runtime_secs: runtime.map(|m| m * 60),
            status: status.as_deref(),
            community_rating,
            official_rating: official_rating.as_deref(),
            production_year,
            sort_title: sort_title.as_str(),
        };
        match scrape_store::save_movie_scrape(&self.db, item_id, expected_tmdb, &update).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    item_id,
                    title,
                    expected_tmdb,
                    "条目已被重新指定或改写，丢弃过期的电影刮削结果"
                );
                return ScrapeOutcome::Superseded;
            }
            Err(e) => {
                tracing::warn!(title, error = %e, "TMDB 电影刮削结果写入失败");
                return ScrapeOutcome::Failed;
            }
        }
        // 主字段落库成功后，后续关联/图片/子项写入仍可能夹着上游长请求；用写租约
        // （scraped + 本次 tmdb_id + updated_at）约束：手动识别或新刮削会改写这些字段，
        // 使旧刮削的后续写入立即失效。
        let lease = match ScrapeLease::acquire(&self.db, item_id, &tmdb_id_text).await {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                tracing::warn!(
                    item_id,
                    tmdb_id = %tmdb_id_text,
                    "主字段落库后条目已被重新指定，停止写入过期的电影关联/图片"
                );
                return ScrapeOutcome::Superseded;
            }
            Err(e) => {
                tracing::warn!(item_id, error = %e, "读取电影刮削写租约失败");
                return ScrapeOutcome::Failed;
            }
        };
        info!(title, tmdb_id = info.id, "TMDB 电影刮削成功");

        // 分类 / 演职员（genre / people 规范表 + 关联表）
        if let Some(stop) = self
            .link_genres_and_credits(scraper, item_id, &genres, &credits, &lease)
            .await
        {
            return stop;
        }
        // 制片公司 / 关键词（studio / tag 规范表 + 关联）
        if let Ok(d) = &detail {
            if let Err(e) = self.link_studios(item_id, &d.production_companies).await {
                tracing::warn!(item_id, error = %e, "TMDB 制片公司关联写入失败");
                return ScrapeOutcome::Failed;
            }
            if let Err(e) = self.link_tags(item_id, d.keywords.as_ref()).await {
                tracing::warn!(item_id, error = %e, "TMDB 关键词关联写入失败");
                return ScrapeOutcome::Failed;
            }
        }

        // 图片全集与租约边界由电影/剧集共用 helper 统一处理。
        if let Some(stop) = self
            .attach_scraped_images(
                scraper,
                item_id,
                "movie",
                info.id,
                info.poster_path.as_deref(),
                info.backdrop_path.as_deref(),
                &lease,
            )
            .await
        {
            return stop;
        }
        ScrapeOutcome::Scraped
    }

    /// TMDB 刮削剧集（Series item）：按剧名查询并写入 tmdb_id、元数据与海报。
    pub async fn scrape_tv(&self, item_id: i64, series_name: &str, force: bool) -> ScrapeOutcome {
        if self.tmdb_api_key.is_empty() {
            return ScrapeOutcome::Skipped;
        }
        // 已有 tmdb_id 且非 force 则跳过（剧集按季/集多次 upsert 同一 Series 行，避免重复请求）
        if !force {
            match metadata_store::has_tmdb_id(&self.db, item_id).await {
                Ok(true) => return ScrapeOutcome::Skipped,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(item_id, error = %e, "读取剧集已有 TMDB ID 失败");
                    return ScrapeOutcome::Failed;
                }
            }
        }

        let scraper = self.tmdb_scraper();
        let info = match scraper
            .search_tv(series_name, extract_year(series_name))
            .await
        {
            Ok(Some(info)) => info,
            Ok(None) => {
                info!(series_name, "TMDB 未找到剧集");
                return ScrapeOutcome::NotFound;
            }
            Err(e) => {
                tracing::warn!(series_name, error = %e, "TMDB 剧集刮削失败");
                return ScrapeOutcome::Failed;
            }
        };

        // 抓取剧集完整详情（含外键 + 各季 + 演职员）。失败不阻断基础元数据写入，仅记录。
        let detail = scraper.get_tv(info.id).await;
        self.apply_tv(scraper, item_id, &info, &detail, series_name, "")
            .await
    }

    /// 按 TMDB ID 快路径（剧集）：NFO / 手动识别已提供 tmdb_id 时直接拉详情回填，
    /// 并派生季/集同步与虚拟条目生成。详情抓取失败按 Failed 处理。
    pub async fn scrape_tv_by_tmdb(
        &self,
        item_id: i64,
        tmdb_id: i64,
        series_name: &str,
    ) -> ScrapeOutcome {
        if self.tmdb_api_key.is_empty() {
            return ScrapeOutcome::Skipped;
        }
        let scraper = self.tmdb_scraper();
        match scraper.get_tv(tmdb_id).await {
            Err(e) => {
                tracing::warn!(item_id, tmdb_id, error = %e, "TMDB 剧集详情拉取失败");
                ScrapeOutcome::Failed
            }
            Ok(detail) => {
                // 以详情合成搜索结果同形的 info，复用同一落库主体
                let info = TmdbTv {
                    id: detail.id,
                    name: detail.name.clone(),
                    original_name: detail.original_name.clone(),
                    overview: detail.overview.clone().unwrap_or_default(),
                    first_air_date: detail.first_air_date.clone().unwrap_or_default(),
                    runtime: detail
                        .episode_run_time
                        .as_ref()
                        .and_then(|v| v.first())
                        .copied(),
                    imdb_id: detail.external_ids.imdb_id.clone(),
                    tvdb_id: detail.external_ids.tvdb_id,
                    poster_path: detail.poster_path.clone(),
                    backdrop_path: detail.backdrop_path.clone(),
                };
                let expected = tmdb_id.to_string();
                self.apply_tv(scraper, item_id, &info, &Ok(detail), series_name, &expected)
                    .await
            }
        }
    }

    /// 剧集元数据落库主体：搜索路径与按 ID 路径共用；尾部派生季/集元数据同步、
    /// 图片、虚拟条目生成。详情 `Err` 不阻断——沿用搜索结果字段写基础信息。
    /// `expected_tmdb` 是领取时的 TMDB ID（搜索路径为空串）：期间被重新指定则返回
    /// [`ScrapeOutcome::Superseded`]，不覆盖新指定。
    async fn apply_tv(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        info: &TmdbTv,
        detail: &Result<TvDetail, anyhow::Error>,
        series_name: &str,
        expected_tmdb: &str,
    ) -> ScrapeOutcome {
        let (
            imdb_id,
            tvdb_id,
            genres,
            credits,
            tagline,
            status,
            community_rating,
            end_date,
            runtime,
            official_rating,
        ) = match &detail {
            Ok(d) => (
                d.external_ids.imdb_id.clone(),
                d.external_ids.tvdb_id.map(|v| v.to_string()),
                d.genres.clone(),
                d.credits.clone(),
                d.tagline.clone(),
                d.status.clone(),
                d.vote_average,
                d.last_air_date.clone(),
                d.episode_run_time.as_ref().and_then(|v| v.first()).copied(),
                d.content_ratings.as_ref().and_then(|r| r.rating()),
            ),
            Err(e) => {
                tracing::warn!(series_name, tmdb_id = info.id, error = %e, "TMDB 剧集详情抓取失败");
                (
                    None,
                    None,
                    Vec::new(),
                    Credits::default(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
        };

        let date_air = if info.first_air_date.is_empty() {
            None
        } else {
            Some(info.first_air_date.as_str())
        };
        let production_year = info
            .first_air_date
            .get(..4)
            .and_then(|y| y.parse::<i64>().ok());
        let sort_title = sort_title(series_name);
        let tmdb_id_text = info.id.to_string();
        let update = scrape_store::TvScrapeUpdate {
            tmdb_id: &tmdb_id_text,
            title: &info.name,
            overview: &info.overview,
            date_air,
            imdb_id: imdb_id.as_deref(),
            tvdb_id: tvdb_id.as_deref(),
            tagline: tagline.as_deref(),
            status: status.as_deref(),
            community_rating,
            end_date: end_date.as_deref(),
            runtime_secs: runtime.map(|r| r * 60),
            official_rating: official_rating.as_deref(),
            production_year,
            sort_title: sort_title.as_str(),
        };
        match scrape_store::save_tv_scrape(&self.db, item_id, expected_tmdb, &update).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    item_id,
                    series_name,
                    expected_tmdb,
                    "条目已被重新指定或改写，丢弃过期的剧集刮削结果"
                );
                return ScrapeOutcome::Superseded;
            }
            Err(e) => {
                tracing::warn!(series_name, error = %e, "TMDB 剧集刮削结果写入失败");
                return ScrapeOutcome::Failed;
            }
        }
        // 同电影：主字段落库成功后仍以上游长请求（人物详情、逐季剧集、图片、虚拟条目）
        // 为边界复核写租约；手动识别/新刮削会改写状态、tmdb_id 或 updated_at 使旧写入失效。
        let lease = match ScrapeLease::acquire(&self.db, item_id, &tmdb_id_text).await {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                tracing::warn!(
                    item_id,
                    tmdb_id = %tmdb_id_text,
                    "主字段落库后条目已被重新指定，停止写入过期的剧集关联/图片/子项"
                );
                return ScrapeOutcome::Superseded;
            }
            Err(e) => {
                tracing::warn!(item_id, error = %e, "读取剧集刮削写租约失败");
                return ScrapeOutcome::Failed;
            }
        };
        info!(series_name, tmdb_id = info.id, "TMDB 剧集刮削成功");

        // 分类 / 演职员（genre / people 规范表 + 关联表）
        if let Some(stop) = self
            .link_genres_and_credits(scraper, item_id, &genres, &credits, &lease)
            .await
        {
            return stop;
        }
        // 制片公司 / 关键词（studio / tag 规范表 + 关联）
        if let Ok(d) = &detail {
            if let Err(e) = self.link_studios(item_id, &d.production_companies).await {
                tracing::warn!(item_id, error = %e, "TMDB 制片公司关联写入失败");
                return ScrapeOutcome::Failed;
            }
            if let Err(e) = self.link_tags(item_id, d.keywords.as_ref()).await {
                tracing::warn!(item_id, error = %e, "TMDB 关键词关联写入失败");
                return ScrapeOutcome::Failed;
            }
        }

        // 同步季/集元数据（简介 / 日期）。仅当详情抓取成功且本地已有对应行时更新；
        // 单季上游列表抓取失败只记录并继续（用户可能没扫出对应季/集），本地数据库
        // 写入或租约复核失败则立即返回终态。
        if let Ok(detail) = &detail
            && let Some(seasons) = &detail.seasons
            && let Some(stop) = self
                .sync_tv_seasons(scraper, item_id, info.id, seasons, series_name, &lease)
                .await
        {
            return stop;
        }

        // 图片全集与租约边界由电影/剧集共用 helper 统一处理。
        if let Some(stop) = self
            .attach_scraped_images(
                scraper,
                item_id,
                "tv",
                info.id,
                info.poster_path.as_deref(),
                info.backdrop_path.as_deref(),
                &lease,
            )
            .await
        {
            return stop;
        }

        // 虚拟条目生成：对比 TMDB 季集全集 vs 本地 item 树，缺失集建 is_virtual=true
        if let Some(stop) = self.ensure_lease(&lease).await {
            return stop;
        }
        if let Err(e) = self
            .generate_virtual_entries_guarded(item_id, Some(&lease))
            .await
        {
            tracing::warn!(series_name, series_id = item_id, error = %e, "虚拟条目生成失败");
            return ScrapeOutcome::Failed;
        }

        ScrapeOutcome::Scraped
    }

    /// 把 TMDB 分类与演职员写入规范表与关联表（电影/剧集共用）。
    ///
    /// 每写入一个分类前复核写租约；演职员写入后再次复核。返回 `None` 表示通过，
    /// `Some` 为调用方应立即返回的终态：租约失效为 Superseded，数据库写入或复核
    /// 失败为 Failed（失败原因已记录），不再把数据库错误当作“已被取代”。
    async fn link_genres_and_credits(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        genres: &[crate::tmdb::TmdbGenre],
        credits: &Credits,
        lease: &ScrapeLease,
    ) -> Option<ScrapeOutcome> {
        for g in genres {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            let gid = taxonomy_store::upsert_named(
                &self.db,
                "genre",
                &g.id.to_string(),
                &g.name,
                &emrs_core::emby::format_time_now(),
            )
            .await;
            if gid > 0
                && let Err(e) = item_store::link_genre(&self.db, item_id, gid).await
            {
                tracing::warn!(item_id, genre_id = gid, error = %e, "TMDB 分类关联写入失败");
                return Some(ScrapeOutcome::Failed);
            }
        }
        match self.link_credits(scraper, item_id, credits, lease).await {
            Ok(true) => {}
            Ok(false) => return Some(ScrapeOutcome::Superseded),
            Err(e) => {
                tracing::warn!(item_id, error = %e, "TMDB 演职员写入失败");
                return Some(ScrapeOutcome::Failed);
            }
        }
        self.ensure_lease(lease).await
    }

    /// 按 TMDB 季清单同步本地季/集元数据。
    ///
    /// 每季先复核租约，再写季文本/海报并抓取该季剧集列表；单季列表的上游抓取失败
    /// 只记录后继续下一季。返回 `None` 表示全部处理完，`Some` 是调用方应立即返回的
    /// 终态（租约失效 Superseded，数据库写入失败 Failed）。
    #[allow(clippy::too_many_arguments)]
    async fn sync_tv_seasons(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        tmdb_series_id: i64,
        seasons: &[SeasonBrief],
        series_name: &str,
        lease: &ScrapeLease,
    ) -> Option<ScrapeOutcome> {
        for season in seasons {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            if let Err(e) = self
                .update_season_meta(item_id, season.season_number, season)
                .await
            {
                tracing::warn!(
                    series_name,
                    tmdb_series_id,
                    season_number = season.season_number,
                    error = %e,
                    "TMDB 季元数据写入失败"
                );
                return Some(ScrapeOutcome::Failed);
            }
            let season_detail = match scraper
                .get_season(tmdb_series_id, season.season_number)
                .await
            {
                Ok(season_detail) => season_detail,
                Err(e) => {
                    tracing::warn!(
                        series_name,
                        tmdb_series_id,
                        season_number = season.season_number,
                        error = %e,
                        "TMDB 剧集列表刮削失败"
                    );
                    continue;
                }
            };
            match self
                .sync_scraped_episodes(
                    scraper,
                    item_id,
                    tmdb_series_id,
                    season.season_number,
                    series_name,
                    &season_detail,
                    lease,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(
                        series_name,
                        tmdb_series_id,
                        season_number = season.season_number,
                        "刮削期间条目被重新指定，停止写入过期季集元数据"
                    );
                    return Some(ScrapeOutcome::Superseded);
                }
                Err(e) => {
                    tracing::warn!(
                        series_name,
                        tmdb_series_id,
                        season_number = season.season_number,
                        error = %e,
                        "TMDB 季集元数据写入失败"
                    );
                    return Some(ScrapeOutcome::Failed);
                }
            }
        }
        None
    }

    /// 把 TMDB 季信息写入 `item`(season)（仅当本地已有该季行；title/description/date_air 为空不覆盖），
    /// 并为季写入自身海报（Primary），避免客户端回退到剧海报。
    ///
    /// # Errors
    ///
    /// 季元数据写入或季 ID 查询失败时返回错误；上游详情抓取失败不在此处理。
    async fn update_season_meta(
        &self,
        series_item_id: i64,
        season_number: i64,
        season: &SeasonBrief,
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();
        let season_id = metadata_store::tv::save_season_metadata(
            &self.db,
            series_item_id,
            season_number,
            &metadata_store::tv::SeasonMetadata {
                name: season.name.as_deref().filter(|s| !s.is_empty()),
                overview: season.overview.as_deref(),
                air_date: season.air_date.as_deref(),
                vote_average: season.vote_average,
            },
            &now,
        )
        .await?;

        if let Some(season_id) = season_id
            && let Some(poster) = season.poster_path.as_deref().filter(|s| !s.is_empty())
        {
            let url = format!("https://image.tmdb.org/t/p/w500{poster}");
            self.attach_image(season_id, "primary", &url).await;
        }
        Ok(())
    }

    /// 同步已抓取季详情中的本地单集元数据（标题/简介/日期/评分/时长）。
    ///
    /// 仅更新本地已存在的集（按 `episode_number` 匹配）；无对应集时静默跳过。
    /// `season` 的网络请求已由调用方完成，本函数只做数据库写入与单集演职员/剧照的
    /// 后续请求，不持有事务。返回 `Ok(false)` 表示期间被重新指定，调用方必须立即
    /// 停止后续旧刮削写入；数据库错误返回 `Err`。
    ///
    /// # Errors
    ///
    /// 租约复核、单集定位/更新或单集演职员写入失败时返回错误。
    #[allow(clippy::too_many_arguments)]
    async fn sync_scraped_episodes(
        &self,
        scraper: &TmdbScraper,
        series_item_id: i64,
        tmdb_series_id: i64,
        season_number: i64,
        series_name: &str,
        season: &SeasonDetail,
        lease: &ScrapeLease,
    ) -> Result<bool> {
        if !lease.is_current(&self.db).await? {
            return Ok(false);
        }
        let now = emrs_core::emby::format_time_now();
        let mut updated = 0u64;
        for ep in &season.episodes {
            let Some(title) = ep.name.as_deref() else {
                continue;
            };
            if !lease.is_current(&self.db).await? {
                return Ok(false);
            }
            // 本地集 id（同一集可多源，取 id 最大的一行；仅用于挂图/演职员）
            let episode_id = metadata_store::tv::latest_episode_id(
                &self.db,
                series_item_id,
                season_number,
                ep.episode_number,
            )
            .await?;

            updated += metadata_store::tv::save_episode_metadata(
                &self.db,
                series_item_id,
                season_number,
                ep.episode_number,
                &metadata_store::tv::EpisodeMetadata {
                    title,
                    overview: ep.overview.as_deref(),
                    air_date: ep.air_date.as_deref(),
                    runtime_secs: ep.runtime.map(|r| r * 60),
                    vote_average: ep.vote_average,
                },
                &now,
            )
            .await?;

            if let Some(episode_id) = episode_id {
                if !lease.is_current(&self.db).await? {
                    return Ok(false);
                }
                // 剧照（still）：为集写入自身的 Primary 图片，避免客户端全部回退到季海报。
                if let Some(still) = ep.still_path.as_deref().filter(|s| !s.is_empty()) {
                    let url = format!("https://image.tmdb.org/t/p/w500{still}");
                    self.attach_image(episode_id, "primary", &url).await;
                }
                // 单集演职员（cast + guest_stars）。网络抓取失败只记录，不阻断季刮削；
                // 数据库写入失败则返回 Err，由调用方记为 Failed。
                match self
                    .attach_episode_credits(
                        scraper,
                        episode_id,
                        tmdb_series_id,
                        season_number,
                        ep.episode_number,
                        series_name,
                        lease,
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(e) => {
                        return Err(e.context(format!(
                            "写入单集演职员失败: S{season_number:02}E{:02}",
                            ep.episode_number
                        )));
                    }
                }
            }
        }
        tracing::info!(
            series_name,
            season_number,
            total = season.episodes.len(),
            updated,
            "TMDB 剧集列表刮削完成"
        );
        Ok(true)
    }

    /// 抓取单集演职员（cast + guest_stars）并写入 people / item_people。
    /// 先清空该集旧关联再写（重刮幂等）；`role` 记 `Actor`（与剧集 cast 一致），
    /// 人物 upsert / 头像 / 详情回填复用 `link_credits` 的公共逻辑。
    /// 上游抓取失败只记录并继续；网络请求后复核剧集写租约，返回 Ok(false) 表示旧
    /// 刮削已失效；数据库写入失败返回 Err。
    ///
    /// # Errors
    ///
    /// 租约复核或人物/关联数据库写入失败时返回错误。
    #[allow(clippy::too_many_arguments)]
    async fn attach_episode_credits(
        &self,
        scraper: &TmdbScraper,
        episode_id: i64,
        tmdb_series_id: i64,
        season_number: i64,
        episode_number: i64,
        series_name: &str,
        lease: &ScrapeLease,
    ) -> Result<bool> {
        let credits = match scraper
            .get_episode_credits(tmdb_series_id, season_number, episode_number)
            .await
        {
            Ok(credits) => credits,
            Err(e) => {
                tracing::warn!(
                    series_name,
                    season_number,
                    episode = episode_number,
                    error = %e,
                    "TMDB 单集演职员抓取失败"
                );
                return Ok(true);
            }
        };
        if !lease.is_current(&self.db).await? {
            return Ok(false);
        }
        if credits.cast.is_empty() && credits.guest_stars.is_empty() {
            return Ok(true);
        }

        let now = emrs_core::emby::format_time_now();
        item_store::clear_item_people(&self.db, episode_id).await?;

        let mut sort_order: i64 = 0;
        for c in credits
            .cast
            .iter()
            .chain(credits.guest_stars.iter())
            .filter(|c| !c.name.is_empty())
        {
            if !lease.is_current(&self.db).await? {
                return Ok(false);
            }
            let person = taxonomy_store::upsert_scraped_person(
                &self.db,
                c.id,
                &c.name,
                c.original_name.as_deref(),
                c.gender,
                &now,
            )
            .await?;
            if person.needs_enrich {
                self.enrich_new_person(scraper, c.id, person.id).await?;
            }
            if !lease.is_current(&self.db).await? {
                return Ok(false);
            }
            if let Some(profile) = c.profile_path.as_deref().filter(|s| !s.is_empty()) {
                let url = format!("https://image.tmdb.org/t/p/w500{profile}");
                self.attach_image_for("people", person.id, "primary", &url)
                    .await;
            }
            item_store::link_person(
                &self.db,
                episode_id,
                person.id,
                "Actor",
                c.character.as_deref(),
                sort_order,
            )
            .await?;
            sort_order += 1;
        }
        tracing::info!(
            series_name,
            season_number,
            episode_number,
            total = sort_order,
            "TMDB 单集演职员写入完成"
        );
        Ok(true)
    }

    /// 复核写租约并映射为可返回的刮削终态。
    ///
    /// 手动识别或新刮削会改写状态、`tmdb_id` 或 `updated_at`，使旧刮削失效。
    /// 返回 `None` 表示仍有效；`Some(Superseded)` 表示调用方应停止写入；
    /// `Some(Failed)` 表示复核查询本身失败（已记录错误），不能伪装成被取代。
    ///
    /// 说明：本检查覆盖所有跨上游长请求的边界；检查与紧随的单条纯数据库写入之间
    /// 仍有极小窗口，未引入生成代次列前无法完全线性化（极端并发下最多残留一条旧关联）。
    async fn ensure_lease(&self, lease: &ScrapeLease) -> Option<ScrapeOutcome> {
        match lease.is_current(&self.db).await {
            Ok(true) => None,
            Ok(false) => Some(ScrapeOutcome::Superseded),
            Err(e) => {
                tracing::warn!(item_id = lease.item_id, error = %e, "复核刮削写租约失败");
                Some(ScrapeOutcome::Failed)
            }
        }
    }

    /// 生成虚拟条目：对比 TMDB 季集全集 vs 本地 item 树，缺失集建 is_virtual=true。
    /// 仅在 series 已有 tmdb_id 时触发。返回创建的虚拟条目数。
    pub async fn generate_virtual_entries(&self, series_id: i64) -> Result<usize> {
        self.generate_virtual_entries_guarded(series_id, None).await
    }

    /// 带写租约的虚拟条目生成实现：`lease` 为 `Some` 时在每个上游请求后复核；
    /// 失效立即返回 0，不再写入过期刮削的虚拟季/集。公开入口不带租约。
    ///
    /// TMDB 详情/季请求失败按最佳努力记录并返回已完成的数量；数据库写入或租约
    /// 复核失败通过 `Err` 返回，由调用方决定计入失败。
    ///
    /// # Errors
    ///
    /// 查询剧集/季/集号、插入虚拟季/集或复核租约失败时返回错误。
    async fn generate_virtual_entries_guarded(
        &self,
        series_id: i64,
        lease: Option<&ScrapeLease>,
    ) -> Result<usize> {
        let Some(tmdb_id_str) = metadata_store::tv::series_tmdb_id(&self.db, series_id).await?
        else {
            return Ok(0);
        };
        let tmdb_id: i64 = tmdb_id_str.parse().unwrap_or(0);
        if tmdb_id <= 0 {
            return Ok(0);
        }

        let scraper = self.tmdb_scraper();

        let detail = match scraper.get_tv(tmdb_id).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(series_id, tmdb_id, error = %e, "虚拟条目生成: 获取 TMDB 详情失败");
                return Ok(0);
            }
        };
        if let Some(lease) = lease
            && !lease.is_current(&self.db).await?
        {
            return Ok(0);
        }

        let seasons = detail.seasons.unwrap_or_default();
        let mut virtual_count = 0usize;
        let now = emrs_core::emby::format_time_now();
        // 虚拟季/虚拟集都写 item.library_id（NOT NULL），从 series 一次取真实库 id。
        let library_id = metadata_store::tv::series_library_id(&self.db, series_id).await?;

        for season in &seasons {
            if season.season_number == 0 {
                continue;
            }
            if let Some(lease) = lease
                && !lease.is_current(&self.db).await?
            {
                return Ok(0);
            }

            let (season_item_id, existing_eps) =
                match metadata_store::tv::find_season_id(&self.db, series_id, season.season_number)
                    .await?
                {
                    Some(id) => (
                        id,
                        Some(metadata_store::tv::existing_episode_numbers(&self.db, id).await?),
                    ),
                    None => {
                        let fallback = format!("Season {}", season.season_number);
                        let season_title = season.name.as_deref().unwrap_or(&fallback);
                        let new_season_id = metadata_store::tv::insert_virtual_season(
                            &self.db,
                            series_id,
                            library_id,
                            season.season_number,
                            season_title,
                            &now,
                        )
                        .await?;

                        if let Some(poster) =
                            season.poster_path.as_deref().filter(|s| !s.is_empty())
                        {
                            let url = format!("https://image.tmdb.org/t/p/w500{poster}");
                            self.attach_image(new_season_id, "primary", &url).await;
                        }
                        (new_season_id, None)
                    }
                };

            let season_detail = match scraper.get_season(tmdb_id, season.season_number).await {
                Ok(season_detail) => season_detail,
                Err(e) => {
                    tracing::warn!(
                        series_id,
                        tmdb_id,
                        season = season.season_number,
                        error = %e,
                        "虚拟条目: 获取 TMDB 季详情失败"
                    );
                    continue;
                }
            };
            if let Some(lease) = lease
                && !lease.is_current(&self.db).await?
            {
                return Ok(0);
            }
            for ep in &season_detail.episodes {
                if existing_eps
                    .as_ref()
                    .is_some_and(|numbers| numbers.contains(&ep.episode_number))
                {
                    continue;
                }
                if self
                    .create_virtual_episode(
                        library_id,
                        season_item_id,
                        season.season_number,
                        ep,
                        &now,
                    )
                    .await?
                {
                    virtual_count += 1;
                }
            }
        }

        if virtual_count > 0 {
            info!(
                series_id,
                tmdb_id,
                count = virtual_count,
                "虚拟条目生成完成"
            );
        }
        Ok(virtual_count)
    }

    /// 创建单个虚拟集 item；同季同集号已有行（真实或虚拟）时跳过并返回 false。
    /// 写入统一委托 [`scrape_store::insert_virtual_episode`]（带 library_id、幂等）。
    async fn create_virtual_episode(
        &self,
        library_id: i64,
        season_item_id: i64,
        season_number: i64,
        ep: &EpisodeBrief,
        now: &str,
    ) -> Result<bool> {
        let title = ep.name.as_deref().unwrap_or("Unknown Episode");
        let Some(new_ep_id) = scrape_store::insert_virtual_episode(
            &self.db,
            &scrape_store::VirtualEpisode {
                library_id,
                season_item_id,
                season_number,
                episode_number: ep.episode_number,
                title,
                date_air: ep.air_date.as_deref(),
                description: ep.overview.as_deref(),
                runtime_secs: ep.runtime.map(|r| r * 60),
                community_rating: ep.vote_average,
                now,
            },
        )
        .await?
        else {
            return Ok(false);
        };

        if let Some(still) = ep.still_path.as_deref().filter(|s| !s.is_empty()) {
            let url = format!("https://image.tmdb.org/t/p/w500{still}");
            self.attach_image(new_ep_id, "primary", &url).await;
        }
        Ok(true)
    }

    /// 把 TMDB production_companies 写入 `studio` 规范表 + `item_studio` 关联
    /// （按 tmdb_id 幂等，重复关联跳过）。
    ///
    /// # Errors
    ///
    /// 制片公司关联写入失败时返回错误，由调用方记为落库失败。
    async fn link_studios(
        &self,
        item_id: i64,
        companies: &[crate::tmdb::TmdbCompany],
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();
        let mut sort_order: i64 = 0;
        for c in companies {
            let studio_id =
                taxonomy_store::upsert_named(&self.db, "studio", &c.id.to_string(), &c.name, &now)
                    .await;
            if studio_id <= 0 {
                continue;
            }
            item_store::link_studio(&self.db, item_id, studio_id, sort_order).await?;
            sort_order += 1;
        }
        Ok(())
    }

    /// 把 TMDB keywords 写入 `tag` 规范表 + `item_tag` 关联
    /// （按 tmdb_id 幂等，重复关联跳过）。
    ///
    /// # Errors
    ///
    /// 关键词关联写入失败时返回错误，由调用方记为落库失败。
    async fn link_tags(
        &self,
        item_id: i64,
        keywords: Option<&crate::tmdb::KeywordResp>,
    ) -> Result<()> {
        let Some(kr) = keywords else {
            return Ok(());
        };
        let now = emrs_core::emby::format_time_now();
        let mut sort_order: i64 = 0;
        for k in kr.iter().filter(|k| !k.name.is_empty()) {
            let tag_id =
                taxonomy_store::upsert_named(&self.db, "tag", &k.id.to_string(), &k.name, &now)
                    .await;
            if tag_id <= 0 {
                continue;
            }
            item_store::link_tag(&self.db, item_id, tag_id, sort_order).await?;
            sort_order += 1;
        }
        Ok(())
    }

    /// 把 TMDB credits（cast + crew）写入 people / item_people。
    /// cast → role 'Actor'（character_name 记角色名），crew → 按 job 映射 Emby 角色。
    /// 每次人物详情网络请求后复核写租约；返回 `Ok(false)` 表示条目已被重新指定，
    /// 数据库读写失败返回 `Err`，不能当作已取代或成功。
    ///
    /// # Errors
    ///
    /// 租约复核、人物 upsert 或详情回写失败时返回错误。
    async fn link_credits(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        credits: &Credits,
        lease: &ScrapeLease,
    ) -> Result<bool> {
        let now = emrs_core::emby::format_time_now();
        let mut sort_order: i64 = 0;

        for c in &credits.cast {
            if !lease.is_current(&self.db).await? {
                return Ok(false);
            }
            let person = taxonomy_store::upsert_scraped_person(
                &self.db,
                c.id,
                &c.name,
                c.original_name.as_deref(),
                c.gender,
                &now,
            )
            .await?;
            if person.needs_enrich {
                self.enrich_new_person(scraper, c.id, person.id).await?;
                if !lease.is_current(&self.db).await? {
                    return Ok(false);
                }
            }
            // 人物头像（parent_type='people'，与 video 的 item 图片共用 item_image 表）
            if let Some(profile) = c.profile_path.as_deref().filter(|s| !s.is_empty()) {
                let url = format!("https://image.tmdb.org/t/p/w500{profile}");
                self.attach_image_for("people", person.id, "primary", &url)
                    .await;
            }
            item_store::link_person(
                &self.db,
                item_id,
                person.id,
                "Actor",
                c.character.as_deref(),
                sort_order,
            )
            .await?;
            sort_order += 1;
        }

        for c in &credits.crew {
            let role = emby_crew_role(c.job.as_deref().unwrap_or(""));
            if role.is_empty() {
                continue;
            }
            if !lease.is_current(&self.db).await? {
                return Ok(false);
            }
            let person = taxonomy_store::upsert_scraped_person(
                &self.db,
                c.id,
                &c.name,
                c.original_name.as_deref(),
                c.gender,
                &now,
            )
            .await?;
            if person.needs_enrich {
                self.enrich_new_person(scraper, c.id, person.id).await?;
                if !lease.is_current(&self.db).await? {
                    return Ok(false);
                }
            }
            if let Some(profile) = c.profile_path.as_deref().filter(|s| !s.is_empty()) {
                let url = format!("https://image.tmdb.org/t/p/w500{profile}");
                self.attach_image_for("people", person.id, "primary", &url)
                    .await;
            }
            item_store::link_person(&self.db, item_id, person.id, &role, None, sort_order).await?;
            sort_order += 1;
        }
        Ok(true)
    }

    /// 新人物抓取 `person/{id}` 详情（传记 / 生日 / 忌日）并回填。
    /// 仅新建或详情从未回填时触发，避免对已知人物重复请求。上游抓取失败只记录并
    /// 继续（与旧行为一致），数据库回写失败则返回错误。
    ///
    /// # Errors
    ///
    /// 回写 `people` 失败时返回错误。
    async fn enrich_new_person(
        &self,
        scraper: &TmdbScraper,
        tmdb_person_id: i64,
        people_id: i64,
    ) -> Result<()> {
        match scraper.get_person(tmdb_person_id).await {
            Ok(pd) => {
                let now = emrs_core::emby::format_time_now();
                taxonomy_store::save_person_details(
                    &self.db,
                    people_id,
                    pd.biography.as_deref(),
                    pd.birthday.as_deref(),
                    pd.deathday.as_deref(),
                    &now,
                )
                .await?;
            }
            Err(e) => {
                tracing::warn!(tmdb_person_id, error = %e, "TMDB 人物详情抓取失败");
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // NFO 兜底落库（扫描期调用；无 TMDB 刮削时的唯一元数据来源）
    // -----------------------------------------------------------------------

    /// 把 NFO 的关系型元数据写入规范表 + 关联表 + 图片：分类 / 制片 / 标签 /
    /// 演员（含角色与头像）/ 海报 / 背景。标量字段（tagline/status/评分/分级）由
    /// `update_item_meta` 负责，本方法只处理需要建关联行的部分。
    ///
    /// 全部幂等：genre/studio/tag 按 name upsert（NFO 无 tmdb_id），`item_*` 关联按
    /// 方言显式忽略重复冲突；演员按 profile 解析出的 TMDB 人物 id upsert（与后续 TMDB
    /// 刮削命中同一行，天然去重），无 profile（无 tmdb_id）的演员跳过——people.tmdb_id
    /// NOT NULL UNIQUE 无法用姓名可靠落库。
    /// 关联写入失败记录 warn 后继续其余关系（本方法由扫描导入直接调用，保持无返回值）。
    pub(super) async fn apply_nfo_relations(&self, item_id: i64, nfo: &Nfo) {
        let now = emrs_core::emby::format_time_now();

        for g in &nfo.genres {
            if g.trim().is_empty() {
                continue;
            }
            let gid = taxonomy_store::upsert_by_name(&self.db, "genre", g).await;
            if gid > 0
                && let Err(e) = item_store::link_genre(&self.db, item_id, gid).await
            {
                tracing::warn!(item_id, genre_id = gid, error = %e, "NFO 分类关联写入失败");
            }
        }

        let mut sort_order: i64 = 0;
        for s in &nfo.studios {
            if s.trim().is_empty() {
                continue;
            }
            let sid = taxonomy_store::upsert_by_name(&self.db, "studio", s).await;
            if sid > 0 {
                if let Err(e) = item_store::link_studio(&self.db, item_id, sid, sort_order).await {
                    tracing::warn!(item_id, studio_id = sid, error = %e, "NFO 制片公司关联写入失败");
                }
                sort_order += 1;
            }
        }

        let mut sort_order: i64 = 0;
        for t in &nfo.tags {
            if t.trim().is_empty() {
                continue;
            }
            let tid = taxonomy_store::upsert_by_name(&self.db, "tag", t).await;
            if tid > 0 {
                if let Err(e) = item_store::link_tag(&self.db, item_id, tid, sort_order).await {
                    tracing::warn!(item_id, tag_id = tid, error = %e, "NFO 标签关联写入失败");
                }
                sort_order += 1;
            }
        }

        let mut sort_order: i64 = 0;
        for a in &nfo.actors {
            let Some(id_str) = a.tmdb_id.as_deref() else {
                continue;
            };
            let Ok(tmdb_id) = id_str.parse::<i64>() else {
                continue;
            };
            let person = match taxonomy_store::upsert_scraped_person(
                &self.db, tmdb_id, &a.name, None, None, &now,
            )
            .await
            {
                Ok(person) => person,
                Err(e) => {
                    tracing::warn!(tmdb_id, error = %e, "NFO 演员写入失败");
                    continue;
                }
            };
            if let Err(e) = item_store::link_person(
                &self.db,
                item_id,
                person.id,
                "Actor",
                a.role.as_deref(),
                sort_order,
            )
            .await
            {
                tracing::warn!(item_id, people_id = person.id, error = %e, "NFO 演员关联写入失败");
            }
            sort_order += 1;
            if let Some(thumb) = a.thumb.as_deref() {
                self.attach_image_for("people", person.id, "primary", thumb)
                    .await;
            }
        }

        if let Some(poster) = nfo.poster.as_deref() {
            self.attach_image(item_id, "primary", poster).await;
        }
        for backdrop in &nfo.backdrops {
            self.attach_image(item_id, "backdrop", backdrop).await;
        }
    }
}

/// 把 TMDB crew 的 job 映射到 Emby 人员角色；未知 job 返回空串（跳过不入库）。
fn emby_crew_role(job: &str) -> String {
    match job.to_ascii_lowercase().as_str() {
        "director" => "Director".to_string(),
        "screenplay" | "writer" | "story" | "novel" | "teleplay" | "scenario writer" => {
            "Writer".to_string()
        }
        "producer" | "executive producer" | "co-producer" | "associate producer"
        | "line producer" => "Producer".to_string(),
        "original music composer" | "music" | "music producer" | "songs" => "Composer".to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use emrs_core::config::StorageConfig;

    use super::{Scanner, emby_crew_role};
    use crate::db::Db;
    use crate::tmdb::EpisodeBrief;

    #[test]
    fn crew_role_maps_known_jobs() {
        assert_eq!(emby_crew_role("Director"), "Director");
        assert_eq!(emby_crew_role("Screenplay"), "Writer");
        assert_eq!(emby_crew_role("Writer"), "Writer");
        assert_eq!(emby_crew_role("Executive Producer"), "Producer");
        assert_eq!(emby_crew_role("Original Music Composer"), "Composer");
        assert_eq!(emby_crew_role("Music"), "Composer");
    }

    #[test]
    fn crew_role_case_insensitive() {
        assert_eq!(emby_crew_role("director"), "Director");
        assert_eq!(emby_crew_role("SCREENPLAY"), "Writer");
    }

    #[test]
    fn crew_role_unknown_is_empty() {
        assert_eq!(emby_crew_role("Editor"), "");
        assert_eq!(emby_crew_role("Cinematography"), "");
        assert_eq!(emby_crew_role(""), "");
    }

    /// 虚拟集 INSERT 必须带 `library_id` 且 `is_virtual` 用 TRUE；挂图必须使用
    /// RETURNING 返回的本次真实 id（不被 AFTER INSERT 干扰行带偏）。
    #[tokio::test]
    async fn virtual_episode_inserts_library_and_uses_returned_id() {
        let db = Arc::new(
            Db::connect(&StorageConfig {
                dsn: "sqlite::memory:".into(),
                max_connections: 1,
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();
        for sql in [
            "INSERT INTO library (id, name, collection_type) VALUES (1, 'lib', 'tvshows')",
            "INSERT INTO item (id, type, library_id, title) VALUES (1, 'series', 1, 'Show')",
            "INSERT INTO item (id, type, parent_id, library_id, title, season_number) \
             VALUES (2, 'season', 1, 1, 'Season 1', 1)",
            "CREATE TRIGGER inject_item AFTER INSERT ON item WHEN NEW.title <> 'decoy' \
             BEGIN INSERT INTO item (type, parent_id, library_id, title) \
                   VALUES ('movie', NULL, NEW.library_id, 'decoy'); END",
        ] {
            sqlx::query(sql).execute(db.pool()).await.unwrap();
        }
        let ep = EpisodeBrief {
            id: 99,
            episode_number: 1,
            name: Some("Pilot".to_string()),
            still_path: Some("/still.jpg".to_string()),
            ..Default::default()
        };
        Scanner::new(db.clone(), String::new())
            .create_virtual_episode(1, 2, 1, &ep, "2026-01-01T00:00:00.000Z")
            .await
            .unwrap();

        let (id, lib, virt): (i64, i64, i64) = sqlx::query_as(
            "SELECT id, library_id, is_virtual FROM item \
             WHERE type = 'episode' AND parent_id = 2 AND title = 'Pilot'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            (lib, virt),
            (1, 1),
            "虚拟集必须写入 library_id 与 is_virtual=1"
        );
        let img_parent: i64 = sqlx::query_scalar(
            "SELECT parent_id FROM item_image \
             WHERE parent_type = 'item' AND image_type = 'primary'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            img_parent, id,
            "海报必须挂在 RETURNING 返回的真实虚拟集 id 上"
        );
    }
}
