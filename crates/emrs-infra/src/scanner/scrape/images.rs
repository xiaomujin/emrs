//! 电影与剧集共用的刮削影像写入。
//!
//! 图片选择与 URL 优先级仍由 TMDB 字段决定，落库委托既有 `image_store` 写路径；
//! 每个上游请求与每组写入之间都通过 [`ScrapeLease`] 复核，避免旧刮削覆盖
//! 已被重新指定的新结果。

use super::{Scanner, ScrapeLease, ScrapeOutcome};
use crate::tmdb::{TmdbScraper, best_logo};

impl Scanner {
    /// 写入电影/剧集的图片：海报、背景、列表缩略图与 Logo。
    ///
    /// `kind` 必须是 TMDB 的 `"movie"` 或 `"tv"`。图片全集请求失败保持旧行为：
    /// 不阻断流程，继续使用搜索结果里的单张背景；但租约查询失败会返回
    /// [`ScrapeOutcome::Failed`]，失效则返回 [`ScrapeOutcome::Superseded`]。
    /// 返回 `None` 表示影像步骤正常完成；`Some` 是调用方应立即返回的终态。
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn attach_scraped_images(
        &self,
        scraper: &TmdbScraper,
        item_id: i64,
        kind: &str,
        tmdb_id: i64,
        poster_path: Option<&str>,
        backdrop_path: Option<&str>,
        lease: &ScrapeLease,
    ) -> Option<ScrapeOutcome> {
        // 图片全集（logo 语言挑选从这里拿）；失败不阻断主流程。
        let imgs = scraper.get_images(kind, tmdb_id).await.ok();
        if let Some(stop) = self.ensure_lease(lease).await {
            return Some(stop);
        }

        // 海报（搜索结果的 poster 指向 image.tmdb.org）
        if let Some(poster) = poster_path {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            let url = format!("https://image.tmdb.org/t/p/w500{poster}");
            self.attach_image(item_id, "primary", &url).await;
        }
        // 顶部大图 Backdrop（多张取 vote 最高的前 10）+ Thumb（列表缩略，复用主 backdrop）。
        if let Some(ref imgs) = imgs {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            self.attach_backdrops(item_id, &imgs.backdrops, 10).await;
        } else if let Some(backdrop) = backdrop_path {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            self.attach_image(
                item_id,
                "backdrop",
                &format!("https://image.tmdb.org/t/p/w1280{backdrop}"),
            )
            .await;
        }
        if let Some(backdrop) = backdrop_path {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            self.attach_image(
                item_id,
                "thumb",
                &format!("https://image.tmdb.org/t/p/w780{backdrop}"),
            )
            .await;
        }
        // Logo（清晰标题字标，Emby ImageType.Logo）：按 zh → en → 任意挑最佳。
        if let Some(l) = imgs.as_ref().and_then(|i| best_logo(&i.logos, "zh")) {
            if let Some(stop) = self.ensure_lease(lease).await {
                return Some(stop);
            }
            self.attach_image(
                item_id,
                "logo",
                &format!("https://image.tmdb.org/t/p/original{}", l.file_path),
            )
            .await;
        }
        None
    }
}
