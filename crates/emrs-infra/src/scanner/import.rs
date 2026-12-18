//! 扫描文件的入库编排：NFO 标量与关系元数据、电影/剧集来源、外挂字幕与统计。
//!
//! 文件遍历与识别留在 `scanner/mod.rs`；本模块只把已读取的文件事实交给
//! `scan_source_store` / `scrape_store` 的领域方法，扫描器内不直接出现 SQL。

use std::path::{Path, PathBuf};

use anyhow::Result;
use tracing::info;

use crate::filename::{self, ParsedName};
use crate::nfo;
use crate::stores::{scan_source_store, scrape_store};
use crate::strm::StrmPath;

use super::{MediaMeta, ScanStats, Scanner, first_non_empty, normalize_canonical_path};

impl Scanner {
    /// 处理电影（本地视频或 STRM）：来源优先、同库 provider、同目录片名+年份依次复用。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_movie(
        &self,
        strm_path: &Path,
        library_id: i64,
        title: &str,
        pn: &ParsedName,
        origin: &scan_source_store::SourceOrigin,
        parsed: &StrmPath,
        meta: &MediaMeta,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();

        // 查找同 stem NFO
        let stem = strm_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let nfo = nfo_files
            .iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(stem))
            .and_then(|p| nfo::read_nfo(p));

        // 决定标题：NFO 标题 > 文件名（已去 provider 标签）
        let raw_title = nfo
            .as_ref()
            .and_then(|n| n.title.as_deref())
            .unwrap_or(&pn.title);
        let final_title = if raw_title.is_empty() {
            title.to_string()
        } else {
            raw_title.to_string()
        };
        // 识别键：NFO 优先，其次文件名 provider 与年份。
        let identity = scan_source_store::MovieIdentity {
            title: final_title.clone(),
            year: nfo.as_ref().and_then(|n| n.year).or(pn.year),
            tmdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.tmdb_id.as_deref()),
                pn.tmdb_id.as_deref(),
            ),
            imdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.imdb_id.as_deref()),
                pn.imdb_id.as_deref(),
            ),
            tvdb_id: first_non_empty(
                nfo.as_ref().and_then(|n| n.tvdb_id.as_deref()),
                pn.tvdb_id.as_deref(),
            ),
        };

        let name = strm_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let source = scan_source_store::SourceDraft {
            name: name.to_string(),
            target: scan_source_store::PlaybackTarget::from_parsed(
                &parsed.path_type,
                &parsed.path_url,
            ),
            origin: origin.clone(),
            container: meta.container.clone(),
            file_size: meta.file_size,
        };

        // 复用顺序：本库来源 origin_path（含旧目标回退）→ 同库有效 provider → 同目录片名+年份。
        let matched = scan_source_store::find_existing_source(
            &self.db,
            library_id,
            &source.origin,
            &source.target,
        )
        .await?;
        let origin_dir = source
            .origin
            .path
            .rsplit_once('/')
            .map_or(source.origin.path.as_str(), |(dir, _)| dir);
        let existing_id = match matched.as_ref() {
            Some(src) => Some(src.item_id),
            None => {
                match scan_source_store::find_movie_by_provider(&self.db, library_id, &identity)
                    .await?
                {
                    Some(id) => Some(id),
                    None => {
                        scan_source_store::find_movie_by_dir_title_year(
                            &self.db, library_id, origin_dir, pn, &identity,
                        )
                        .await?
                    }
                }
            }
        };

        // 新建电影与首源在同一事务内写入；已有电影只补缺失身份并复用/刷新/追加来源。
        let (item_id, new_import) = match existing_id {
            Some(item_id) => {
                // 只补缺失的 provider/年份；不覆盖已有 NFO/刮削值。
                scan_source_store::fill_movie_identity(&self.db, item_id, &identity).await?;
                (item_id, None)
            }
            None => {
                let imported = scan_source_store::insert_movie_with_source(
                    &self.db, library_id, &identity, &source, &now,
                )
                .await?;
                (imported.item_id, Some(imported))
            }
        };

        // NFO 元数据优先写入（高于 TMDB 刮削结果；NFO 已有的 id 不再覆盖）
        if let Some(ref nfo) = nfo {
            self.save_nfo_metadata(item_id, &final_title, nfo).await;
        }

        // 落 media_source：同源保留或原地刷新，新版本/新来源追加，绝不按 item_id 删除旧源。
        let saved = match new_import {
            Some(imported) => scan_source_store::SavedSource {
                media_source_id: imported.media_source_id,
                reused: false,
            },
            None => {
                scan_source_store::save_source(&self.db, item_id, &source, &now, matched).await?
            }
        };
        let media_source_id = saved.media_source_id;
        let reused = saved.reused;

        // 外挂附件：字幕（内嵌流已存 media_source.metadata，不再写 external_subtitle）。
        // 复用/新插都跑——attach 幂等，补齐新增的外挂字幕文件。
        self.attach_subtitles_by_stem(media_source_id, stem, subtitle_files)
            .await;

        // NFO 富元数据兜底：分类/制片/标签/演员/海报/背景（幂等，重扫不 churn）。
        if let Some(ref nfo) = nfo {
            self.apply_nfo_relations(item_id, nfo).await;
        }

        if reused {
            info!(title = %final_title, "跳过重复电影源（保留既有 media_source）");
            stats.skipped += 1;
        } else {
            info!(title = %final_title, media_source_id, "导入电影");
            stats.movies += 1;
            stats.media += 1;
        }
        self.throttle_scan_write().await;
        Ok(())
    }

    /// 处理剧集类型 STRM（Series → Season → Episode → Media）。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_episode(
        &self,
        strm_path: &Path,
        library_id: i64,
        title: &str,
        pn: &ParsedName,
        origin: &scan_source_store::SourceOrigin,
        parsed: &StrmPath,
        meta: &MediaMeta,
        nfo_files: &[PathBuf],
        subtitle_files: &[PathBuf],
        stats: &mut ScanStats,
    ) -> Result<()> {
        let now = emrs_core::emby::format_time_now();

        // 解析目录结构：../Series Name/Season NN/Episode.strm
        // 或扁平结构：../Series Name/Series Name S2E01.mkv
        let parent = strm_path.parent().unwrap();
        let grandparent = parent.parent();
        let season_dir = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let season_from_dir = filename::parse_season_folder(season_dir);

        // 若父目录是季目录 → series=祖父目录、season=目录名；
        // 否则父目录即剧名目录 → series=父目录、season=文件名解析。
        let (series_dir_path, series_name, mut season_number) = if season_from_dir >= 0 {
            let gp = grandparent.unwrap_or(parent);
            let series = gp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Unknown Series")
                .to_string();
            (gp, series, season_from_dir)
        } else {
            (parent, season_dir.to_string(), pn.season)
        };
        if season_from_dir < 0 && season_number <= 0 {
            // 仅扁平结构回退:此时 season_number 取自文件名 pn.season,0 是「未知」哨兵
            // (无 Option,无法区分真第0季),保守回退第1季。
            // 季目录结构(S00/Season 0)的 0 是合法 Specials 季,保留,不并入第一季。
            season_number = 1;
        }
        // series 磁盘目录锚（归一化绝对路径）：同一剧跨扫描稳定、新增集文件同目录，
        // 供 upsert_series_item 复用，替代会被刮削改写的 title。
        let series_dir = series_dir_path
            .canonicalize()
            .map(|p| normalize_canonical_path(&p))
            .unwrap_or_else(|_| series_dir_path.to_string_lossy().replace('\\', "/"));

        // 集号：优先文件名解析，回退纯数字
        let episode_number: i64 = if pn.episode > 0 {
            pn.episode
        } else {
            title.parse::<i64>().unwrap_or(1)
        };

        // 查找同 stem NFO
        let stem = strm_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let nfo = nfo_files
            .iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(stem))
            .and_then(|p| nfo::read_nfo(p));

        // 1. 创建/获取 Series item。以剧集磁盘目录 source_dir 为稳定身份锚复用，
        //    避免 series.title 被刮削改写后按目录名失配 → 重复建整棵
        //    series/season/episode；新增一集文件也命中同一目录，不再重复建 series。
        let series_item_id =
            scan_source_store::upsert_series_item(&self.db, library_id, &series_name, &series_dir)
                .await?;

        // NFO Series 元数据（从 strm 所在目录逐级向上找 tvshow.nfo）
        let series_nfo = self
            .find_tvshow_nfo(strm_path)
            .and_then(|p| nfo::read_nfo(&p));
        if let Some(ref snfo) = series_nfo {
            self.save_nfo_metadata(series_item_id, &series_name, snfo)
                .await;
            // Series 富元数据兜底：分类/制片/标签/演员/海报/背景。
            self.apply_nfo_relations(series_item_id, snfo).await;
        }

        // TMDB Series 刮削不在扫描期执行（元数据分离）：Scrape 阶段消费
        // series 的 pending 状态时按季集派生回填；NFO tmdb_id 已写入，走按 ID 快路径。

        // 2. 创建/获取 Season item
        let (season_item_id, _) = scan_source_store::upsert_item(
            &self.db,
            library_id,
            "season",
            Some(series_item_id),
            &format!("Season {season_number}"),
            Some(season_number),
            None,
            false,
        )
        .await?;

        // 3. 创建/获取 Episode item
        //    先尝试虚拟条目实体化：若 TMDB 刮削已创建 is_virtual=1 的占位集，
        //    本地文件命中后直接实体化（is_virtual=0），避免重复建条目。
        //    仅明确存在同 stem 本地 NFO 标题时才允许覆盖虚拟行已有 TMDB 标题。
        let nfo_title = nfo
            .as_ref()
            .and_then(|n| n.title.as_deref())
            .filter(|t| !t.is_empty());
        let episode_title = nfo_title.unwrap_or(title).to_string();
        let (episode_item_id, created) = if let Some(virtual_id) =
            scrape_store::materialize_virtual_episode(
                &self.db,
                season_item_id,
                episode_number,
                nfo_title,
            )
            .await?
        {
            (virtual_id, false)
        } else {
            scan_source_store::upsert_item(
                &self.db,
                library_id,
                "episode",
                Some(season_item_id),
                &episode_title,
                Some(season_number),
                Some(episode_number),
                nfo_title.is_some(),
            )
            .await?
        };

        // 新出现的真实集：给已刮削剧集排一次必要刷新（只把剧集置回 pending，保留既有
        // 子项状态与元数据，避免每次重扫/全量重刮）；虚拟集实体化不需要刷新。
        if created
            && let Err(e) = scrape_store::request_series_refresh(&self.db, series_item_id).await
        {
            tracing::warn!(
                series_id = series_item_id,
                error = %e,
                "新增真实集触发剧集刷新失败"
            );
        }

        // 合并集（E03-E04）：为 episode+1..=episode_end 创建虚拟占位集
        if pn.episode_end > pn.episode {
            let now_v = emrs_core::emby::format_time_now();
            for ep_num in (pn.episode + 1)..=pn.episode_end {
                let placeholder = scrape_store::VirtualEpisode {
                    library_id,
                    season_item_id,
                    season_number,
                    episode_number: ep_num,
                    title: &episode_title,
                    date_air: None,
                    description: None,
                    runtime_secs: None,
                    community_rating: None,
                    now: &now_v,
                };
                if let Err(e) = scrape_store::insert_virtual_episode(&self.db, &placeholder).await {
                    tracing::warn!(
                        series_name,
                        season_number,
                        episode_number = ep_num,
                        error = %e,
                        "合并集虚拟占位写入失败"
                    );
                }
            }
        }

        // 单集 NFO 元数据
        if let Some(ref en) = nfo {
            self.save_nfo_metadata(episode_item_id, &episode_title, en)
                .await;
        }

        // 4. 落 media_source：同源保留/原地刷新，同集不同来源追加并存，不删旧源。
        let name = strm_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let source = scan_source_store::SourceDraft {
            name: name.to_string(),
            target: scan_source_store::PlaybackTarget::from_parsed(
                &parsed.path_type,
                &parsed.path_url,
            ),
            origin: origin.clone(),
            container: meta.container.clone(),
            file_size: meta.file_size,
        };
        let matched = scan_source_store::find_existing_source(
            &self.db,
            library_id,
            &source.origin,
            &source.target,
        )
        .await?;
        let saved =
            scan_source_store::save_source(&self.db, episode_item_id, &source, &now, matched)
                .await?;
        let media_source_id = saved.media_source_id;
        let reused = saved.reused;

        // 外挂附件：字幕（内嵌流已存 media_source.metadata，不再写 external_subtitle）。
        // attach 幂等，复用/新插都跑以补齐新增字幕文件。
        self.attach_subtitles_by_stem(media_source_id, stem, subtitle_files)
            .await;

        // 单集 NFO 富元数据兜底：分类/制片/标签/演员/海报（幂等）。
        if let Some(ref en) = nfo {
            self.apply_nfo_relations(episode_item_id, en).await;
        }

        if reused {
            info!(
                series_name,
                season_number, episode_number, "跳过重复剧集源（保留既有 media_source）"
            );
            stats.skipped += 1;
        } else {
            info!(
                series_name,
                season_number, episode_number, media_source_id, "导入剧集"
            );
            if stats.series == 0 {
                stats.series += 1;
            }
            stats.episodes += 1;
            stats.media += 1;
        }
        self.throttle_scan_write().await;
        Ok(())
    }

    /// 把 NFO 标量字段写入条目；失败只记警告，不阻断文件入库（保留既有降级语义）。
    async fn save_nfo_metadata(&self, item_id: i64, title: &str, nfo: &nfo::Nfo) {
        let metadata = scan_source_store::ItemMetadata {
            title,
            description: nfo.description.as_deref(),
            date_air: nfo.air_date.as_deref(),
            year: nfo.year,
            tmdb_id: nfo.tmdb_id.as_deref(),
            imdb_id: nfo.imdb_id.as_deref(),
            tvdb_id: nfo.tvdb_id.as_deref(),
            runtime: nfo.runtime,
            tagline: nfo.tagline.as_deref(),
            status: nfo.status.as_deref(),
            official_rating: nfo.official_rating.as_deref(),
            community_rating: nfo.community_rating,
        };
        if let Err(error) = scan_source_store::update_item_meta(&self.db, item_id, &metadata).await
        {
            tracing::warn!(item_id, error = %error, "更新 NFO 条目元数据失败");
        }
    }

    /// 按文件名前缀匹配并关联同目录字幕文件到 media_source（外部字幕）。
    async fn attach_subtitles_by_stem(
        &self,
        media_source_id: i64,
        stem: &str,
        subtitle_files: &[PathBuf],
    ) {
        let now = emrs_core::emby::format_time_now();

        for sub in subtitle_files {
            let name = sub.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with(stem) {
                continue;
            }
            let codec = sub
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let path_url = sub.to_string_lossy().replace('\\', "/");
            // 文件名强制字幕标记（如 Movie.eng.forced.srt）→ is_forced=1
            let is_forced = super::has_forced_marker(name);

            // 幂等：同 media_source_id + path 的外部字幕已存在则同步标记，否则插入。
            if let Err(error) = scan_source_store::upsert_external_subtitle(
                &self.db,
                media_source_id,
                &codec,
                name,
                is_forced,
                &path_url,
                &now,
            )
            .await
            {
                tracing::warn!(
                    media_source_id,
                    path = %path_url,
                    error = %error,
                    "写入外挂字幕失败"
                );
            }
        }
    }
}
