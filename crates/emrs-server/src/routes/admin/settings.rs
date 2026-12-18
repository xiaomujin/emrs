//! app_setting 读写端点。

use std::collections::BTreeMap;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::state::AppState;
use emrs_infra::stores::settings_store;

/// 管理设置键最大字符数：与 MySQL / PostgreSQL 迁移的 `VARCHAR(128)` 对齐。
const MAX_SETTING_KEY_CHARS: usize = 128;

/// 校验补丁中的设置键：键不得为空白，且不超过 [`MAX_SETTING_KEY_CHARS`] 个字符。
///
/// 返回首个非法键的面向用户说明；空补丁合法。值是否为空串不影响校验，值类型由
/// 反序列化（字符串或显式 `null`）负责。
fn invalid_setting_key(body: &BTreeMap<String, Option<String>>) -> Option<String> {
    for key in body.keys() {
        if key.trim().is_empty() {
            return Some("设置键不能为空".to_owned());
        }
        if key.chars().count() > MAX_SETTING_KEY_CHARS {
            return Some(format!(
                "设置键过长（最多 {MAX_SETTING_KEY_CHARS} 个字符）：{key}"
            ));
        }
    }
    None
}

/// GET /admin/settings：读取全部 app_setting。
pub(super) async fn get_settings(State(st): State<AppState>) -> Response {
    match settings_store::list_settings(&st.db).await {
        Ok(rows) => {
            let settings: serde_json::Map<String, serde_json::Value> =
                rows.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            axum::Json(json!({ "settings": settings })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "get_settings failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// PUT /admin/settings：按补丁增量写入 app_setting。
///
/// 保留旧协议：字符串值（含空串）写入或覆盖；新增显式 `null` 表示删除该键；请求体中
/// 未出现的键保持不变，不再把补丁当作全量集合。整批操作由 store 单事务提交，任一失败
/// 全部回滚。返回本次写入数 `updated` 与实际删除数 `deleted`。
pub(super) async fn set_setting(
    State(st): State<AppState>,
    body: Result<Json<BTreeMap<String, Option<String>>>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("设置请求体无效：需为键到字符串或 null 的 JSON 对象（{e}）"),
            )
                .into_response();
        }
    };
    if let Some(error) = invalid_setting_key(&body) {
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    match settings_store::apply_settings(&st.db, &body).await {
        Ok(counts) => axum::Json(json!({
            "updated": counts.updated,
            "deleted": counts.deleted,
        }))
        .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "set_setting failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "保存设置失败").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_keys_must_be_non_blank_and_fit_column() {
        let patch = BTreeMap::from([
            (" ".to_owned(), Some(String::new())),
            ("ok".to_owned(), None),
        ]);
        assert_eq!(
            invalid_setting_key(&patch).as_deref(),
            Some("设置键不能为空")
        );

        let max = "键".repeat(MAX_SETTING_KEY_CHARS);
        assert!(invalid_setting_key(&BTreeMap::from([(max.clone(), None)])).is_none());
        let too_long = format!("{max}多");
        assert!(
            invalid_setting_key(&BTreeMap::from([(too_long, None)]))
                .unwrap()
                .starts_with("设置键过长")
        );
    }
}
