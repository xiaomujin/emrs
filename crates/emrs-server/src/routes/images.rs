//! 图片域：`/Items/{id}/Images/{*image_path}`（匿名可访问）。
//!
//! 独立成域：注册点在公开组、实现曾寄居 Items 并靠 `pub(crate)` 回露，此处归位消除反向依赖。
//! **查图只认 `?tag=img-{图片行 id}`**：`{id}` 与 `{*image_path}` 仅为匹配 Emby 客户端的
//! URL 形状而注册，不参与查询（契约见 `tests/images_route.rs`）。
//! 默认（`http.image_proxy = false`）308 重定向到图片原始 URL，客户端直连上游省本机带宽；
//! 开启 `http.image_proxy` 后改为本机下载上游并返回（可按 maxWidth/maxHeight 缩放）。
//! 开启代理时的解码、缩放与编码在全局有界的阻塞线程槽内完成，不占用 Tokio 工作线程。

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use tokio::sync::Semaphore;

use emrs_infra::stores::image_store;

use crate::emby::IdKind;
use crate::state::AppState;

/// 公开组：图片端点（客户端 `<img>` 不带 token，匿名可访问）。
pub fn public() -> Router<AppState> {
    Router::new().route("/Items/{id}/Images/{*image_path}", get(item_image))
}

/// GET /Items/{id}/Images/{image_path}：图片端点。
///
/// **只认 `?tag=img-{图片行 id}`**（egress 在 `ImageTags.Primary` / `BackdropImageTags`
/// 里发的就是它）：tag 经 [`crate::emby::parse_id`] 解析出 `IdKind::Image` + 行 id 后
/// 直查 `item_image.path_url`，命中即重定向/代理，否则 404。
///
/// `{id}` 与 `{*image_path}` **仅为匹配 Emby 客户端的 URL 形状而注册，不参与查询**：
/// 无论 `{id}` 是 `i-{n}` / `p-{n}` 还是不存在的前缀，只要 tag 命中就返回同一张图；
/// 反之不带 tag（或 tag 非 `img-` 前缀）一律 404。item 与 people 的图片共用本端点，
/// 靠图片行 id 区分，无需按 `{id}` 前缀分流。
/// query 支持 `maxWidth`/`maxHeight`/`quality`（Emby 客户端缩放请求）。
async fn item_image(
    State(st): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<ResizeQuery>,
) -> Response {
    // tag=img-{id} 直查图片行（精确匹配，无需偏移）
    if let Some(url) = resolve_by_tag(&st, q.tag.as_deref()).await {
        return proxy_image(&st, Some(url), q).await;
    }
    StatusCode::NOT_FOUND.into_response()
}

/// 图片缩放 query 参数（宽松解析，Emby 客户端带 maxWidth/maxHeight/quality/tag）。
#[derive(serde::Deserialize, Default)]
pub(crate) struct ResizeQuery {
    #[serde(
        default,
        deserialize_with = "crate::routes::params::deserialize_lenient_i64"
    )]
    maxwidth: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::routes::params::deserialize_lenient_i64"
    )]
    maxheight: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::routes::params::deserialize_lenient_i64"
    )]
    quality: Option<i64>,
    #[serde(default)]
    tag: Option<String>,
}

impl ResizeQuery {
    /// 提取缩放与编码参数（`tag` 只用于查图，不参与计算）。
    fn resize_params(&self) -> ResizeParams {
        ResizeParams {
            maxwidth: self.maxwidth,
            maxheight: self.maxheight,
            quality: self.quality,
        }
    }
}

/// 图片缩放/编码参数（`Copy`，可整体移入阻塞计算闭包）。
#[derive(Clone, Copy)]
struct ResizeParams {
    maxwidth: Option<i64>,
    maxheight: Option<i64>,
    quality: Option<i64>,
}

/// 从 `tag=img-{id}` 解析图片行 id，经 `image_store` 直查 `item_image.path_url`。
///
/// 查询失败或 URL 为空都按未命中处理（沿用端点 404 语义）。
async fn resolve_by_tag(st: &AppState, tag: Option<&str>) -> Option<String> {
    let tag = tag?;
    let Some((IdKind::Image, img_id)) = crate::emby::parse_id(tag) else {
        return None;
    };
    image_store::get_image_url_by_id(&st.db, img_id)
        .await
        .ok()
        .flatten()
        .filter(|u| !u.is_empty())
}

/// 返回图片：`http.image_proxy = false`（默认）308 重定向到原始 URL；
/// 开启时下载字节流并返回。URL 为空返回 404。
/// `q.maxwidth`/`q.maxheight` 非空时按比例缩放后重新编码（jpg/webp），
/// `q.quality` 控制 JPEG 质量（1-100，默认 90）。
/// 注意：缩放发生在本机，仅代理模式生效；重定向模式下 query 参数被忽略。
/// 解码、缩放与编码在受限阻塞线程上执行，失败仍回退为上游原始字节。
async fn proxy_image(st: &AppState, url: Option<String>, q: ResizeQuery) -> Response {
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !st.cfg.http.image_proxy {
        return Redirect::permanent(&url).into_response();
    }
    match st.http.fetch_image(&url).await {
        Ok((bytes, content_type)) => {
            // 有缩放参数才处理；否则原样转发
            let needs_resize = q.maxwidth.is_some() || q.maxheight.is_some();
            let (final_bytes, final_ct) = if needs_resize {
                // `Arc` 保留原图：解码/编码失败或阻塞任务异常时按原契约原样返回。
                let original = Arc::new(bytes);
                match resize_image_blocking(Arc::clone(&original), q.resize_params()).await {
                    Some(resized) => resized,
                    None => {
                        let bytes =
                            Arc::try_unwrap(original).unwrap_or_else(|shared| (*shared).clone());
                        (bytes, content_type)
                    }
                }
            } else {
                (bytes, content_type)
            };
            let mut resp = Response::new(final_bytes.into());
            let ct = header::HeaderValue::from_str(&final_ct)
                .unwrap_or(header::HeaderValue::from_static("application/octet-stream"));
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("public, max-age=86400"),
            );
            resp
        }
        Err(e) => {
            tracing::warn!(error = %e, url, "image fetch failed");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// 图片缩放/编码共用的阻塞并发槽：解码大图、Lanczos 缩放与重新编码都是 CPU 密集计算。
static IMAGE_RESIZE_SLOTS: Semaphore = Semaphore::const_new(2);

/// 在受限的阻塞线程上运行图片计算。
///
/// 信号量 permit 会移入 `spawn_blocking` 闭包，由实际计算持有到结束：调用方 future
/// 即使超时或被取消，也不会提前归还名额。阻塞任务异常终止时返回 `None`。
async fn run_image_blocking<T: Send + 'static>(
    slots: &'static Semaphore,
    task: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = slots.acquire().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .ok()
}

/// 在受限阻塞线程上完成图片的解码、缩放与编码。
///
/// `bytes` 用 `Arc` 保留原图，返回 `None`（解码/编码错误或阻塞任务异常）时调用方
/// 仍可回退为上游原始字节与原 Content-Type。成功时返回新编码的字节和 MIME。
async fn resize_image_blocking(
    bytes: Arc<Vec<u8>>,
    params: ResizeParams,
) -> Option<(Vec<u8>, String)> {
    run_image_blocking(&IMAGE_RESIZE_SLOTS, move || {
        resize_image(bytes.as_slice(), params).ok()
    })
    .await
    .flatten()
}

/// 按 maxWidth/maxHeight 等比缩放图片（jpg/webp/png 输入）。
/// 带 alpha 通道的图（logo 等）输出 PNG 保透明；无 alpha 输出 JPEG。
/// 仅当上游为这些格式时可解；失败原样返回。
fn resize_image(
    bytes: &[u8],
    params: ResizeParams,
) -> Result<(Vec<u8>, String), image::ImageError> {
    use image::ImageReader;
    let img = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(image::ImageError::IoError)?
        .decode()?;
    let (w, h) = (img.width(), img.height());
    // 计算目标尺寸（等比缩放，同时满足 maxWidth/maxHeight 上限）
    let mw = params.maxwidth.unwrap_or(w as i64).max(1) as u32;
    let mh = params.maxheight.unwrap_or(h as i64).max(1) as u32;
    let scale = ((mw as f64 / w as f64).min(mh as f64 / h as f64)).min(1.0);
    let target_w = ((w as f64 * scale).round() as u32).max(1);
    let target_h = ((h as f64 * scale).round() as u32).max(1);
    let quality = params.quality.unwrap_or(90).clamp(1, 100) as u8;

    // 缩放：Lanczos3 保质量；无缩放时直接用原图，避免二次编码损失。
    let resized = if target_w == w && target_h == h {
        img
    } else {
        img.resize(target_w, target_h, image::imageops::FilterType::Lanczos3)
    };

    // 保透明：logo 等带 alpha 通道的图（PNG/WebP）输出 PNG，避免 JPEG 抹掉透明层
    // 导致客户端渲染成黑底。无 alpha（海报/背景/缩略，JPEG 输入）仍走 JPEG 压缩。
    if resized.color().has_alpha() {
        let mut out = Vec::new();
        resized.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
        return Ok((out, "image/png".to_string()));
    }

    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    resized.write_with_encoder(encoder)?;
    Ok((out, "image/jpeg".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 左列透明、右列不透明白的 PNG（模拟 logo）。
    fn make_alpha_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = image::RgbaImage::new(w, h);
        for (x, _y, p) in img.enumerate_pixels_mut() {
            *p = if x < w / 2 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([255, 255, 255, 255])
            };
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn make_opaque_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::new(w, h);
        let mut out = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        image::DynamicImage::ImageRgb8(img)
            .write_with_encoder(enc)
            .unwrap();
        out
    }

    #[test]
    fn resize_alpha_png_outputs_png_with_alpha() {
        let bytes = make_alpha_png(20, 20);
        let params = ResizeParams {
            maxwidth: Some(10),
            maxheight: None,
            quality: None,
        };
        let (out, ct) = resize_image(&bytes, params).unwrap();
        assert_eq!(ct, "image/png", "带 alpha 的图必须输出 PNG 保透明");
        let decoded = image::ImageReader::new(std::io::Cursor::new(&out))
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap();
        assert!(decoded.color().has_alpha(), "输出应保留 alpha 通道");
    }

    #[test]
    fn resize_opaque_jpeg_outputs_jpeg() {
        let bytes = make_opaque_jpeg(16, 16);
        let params = ResizeParams {
            maxwidth: Some(8),
            maxheight: None,
            quality: None,
        };
        let (_, ct) = resize_image(&bytes, params).unwrap();
        assert_eq!(ct, "image/jpeg", "无 alpha 的图仍走 JPEG 压缩");
    }

    /// 异步阻塞包装完成缩放；非法图片返回 `None` 供调用方回退原图。
    #[tokio::test]
    async fn resize_blocking_resizes_and_reports_failure_as_none() {
        let params = ResizeParams {
            maxwidth: Some(10),
            maxheight: None,
            quality: None,
        };
        let bytes = Arc::new(make_alpha_png(20, 20));
        let (out, ct) = resize_image_blocking(Arc::clone(&bytes), params)
            .await
            .expect("合法 PNG 应完成缩放");
        assert_eq!(ct, "image/png");
        let decoded = image::ImageReader::new(std::io::Cursor::new(&out))
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!((decoded.width(), decoded.height()), (10, 10));
        assert!(decoded.color().has_alpha());

        let invalid = Arc::new(b"not an image".to_vec());
        assert!(
            resize_image_blocking(invalid, params).await.is_none(),
            "解码失败应由调用方回退原图"
        );
    }

    /// 调用方超时/取消后，运行中的图片阻塞计算仍持有 permit，计算结束后才归还。
    #[tokio::test]
    async fn image_blocking_permit_stays_held_after_caller_timeout() {
        static TEST_SLOTS: Semaphore = Semaphore::const_new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(run_image_blocking(&TEST_SLOTS, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        }));
        started_rx.await.expect("首个图片阻塞计算应已开始");
        // 超时会丢弃调用方 future；abort 任务等价模拟该取消。
        first.abort();
        assert!(
            first
                .await
                .expect_err("被中止的调用方任务应取消")
                .is_cancelled(),
            "调用方任务应以取消结束"
        );
        assert_eq!(
            TEST_SLOTS.available_permits(),
            0,
            "调用方超时不得提前归还 permit"
        );
        release_tx
            .send(())
            .expect("首个图片阻塞计算仍在等待释放信号");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while TEST_SLOTS.available_permits() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("计算结束后应归还 permit");
    }
}
