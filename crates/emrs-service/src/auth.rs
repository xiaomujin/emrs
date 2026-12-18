//! 认证编排（Phase 3）：登录验密 → 签发 token → 写登录事件的流程收拢。
//!
//! 自 server `routes/admin/login.rs` 平移；HTTP 状态码与文案的映射留在 server。

use tokio::sync::Semaphore;
use tracing::error;

use emrs_core::auth::{DeviceInfo, LoginEvent, random_token, verify_password};
use emrs_infra::db::Db;
use emrs_infra::stores::auth_store::AuthStore;

/// 登录 bcrypt 校验同时占用的阻塞线程上限（普通登录与管理登录共用）。
static PASSWORD_VERIFY_SLOTS: Semaphore = Semaphore::const_new(2);

/// 在受限的阻塞线程上运行同步计算。
///
/// 信号量 permit 会移入 `spawn_blocking` 闭包，由实际计算持有到结束：调用方 future
/// 即使超时或被取消，也不会提前归还名额。阻塞任务 panic、被运行时取消或信号量关闭时
/// 返回 `None`。
async fn run_blocking<T: Send + 'static>(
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

/// 在受限阻塞线程上校验登录密码（普通登录与管理登录共用）。
///
/// 与 [`emrs_core::auth::verify_password`] 同语义：空（或仅空白）hash 视为未设密码而
/// 通过，密码不匹配或 hash 非法返回 `false`。bcrypt 是 CPU 密集计算，放到 Tokio 阻塞
/// 线程池并在全局信号量下执行，避免占用异步工作线程；阻塞任务异常终止时按校验失败处理。
pub async fn verify_login_password(hash: &str, password: &str) -> bool {
    if hash.trim().is_empty() {
        return true;
    }
    let hash = hash.to_owned();
    let password = password.to_owned();
    run_blocking(&PASSWORD_VERIFY_SLOTS, move || {
        verify_password(&hash, &password)
    })
    .await
    .unwrap_or(false)
}

/// 管理员登录成功结果（token 为明文，仅此一次返回）。
#[derive(Debug, Clone)]
pub struct AdminLoginSuccess {
    pub token: String,
    pub username: String,
}

/// 管理员登录失败（server 按变体映射 HTTP 状态与文案）。
#[derive(Debug, thiserror::Error)]
pub enum AdminLoginError {
    #[error("用户名和密码不能为空")]
    EmptyInput,
    /// 用户不存在或密码错误（同一文案，防用户名枚举；密码错时已写 failed 登录事件）。
    #[error("用户名或密码错误")]
    InvalidCredentials,
    /// 非 admin 用户试图登录管理面板。
    #[error("无管理员权限")]
    NotAdmin,
    /// DB / 写 token 失败（server 统一 500）。
    #[error(transparent)]
    Db(#[from] anyhow::Error),
}

/// 管理员登录编排：验空 → 查 user（role=admin）→ 验密（受限阻塞线程）→ 签发
/// `auth_token(kind=admin)` → touch_last_login → 写登录事件。
///
/// 成功/失败的登录事件均落库（best-effort，与迁移前逐字一致）。
pub async fn admin_login(
    db: &Db,
    username: &str,
    password: &str,
) -> Result<AdminLoginSuccess, AdminLoginError> {
    if username.is_empty() || password.is_empty() {
        return Err(AdminLoginError::EmptyInput);
    }

    // 查 user 表（role=admin）
    let user = match AuthStore::find_user(db, username).await {
        Ok(Some(user)) if user.is_admin => user,
        Ok(Some(_)) => return Err(AdminLoginError::NotAdmin),
        Ok(None) => return Err(AdminLoginError::InvalidCredentials),
        Err(e) => return Err(AdminLoginError::Db(e)),
    };

    if !verify_login_password(&user.password_hash, password).await {
        let _ = AuthStore::log_login_event(
            db,
            &LoginEvent {
                user_id: Some(user.id),
                username: username.to_string(),
                login_type: "admin".to_string(),
                success: false,
                reason: "password mismatch".to_string(),
                ..Default::default()
            },
        )
        .await;
        return Err(AdminLoginError::InvalidCredentials);
    }

    // 签发 admin auth_token
    let token = random_token(16);
    let device = DeviceInfo::default();
    if let Err(e) = AuthStore::insert_token(db, &token, user.id, "admin", &device).await {
        error!(error = %e, "admin login: insert token failed");
        return Err(AdminLoginError::Db(e));
    }
    let _ = AuthStore::touch_last_login(db, user.id).await;
    let _ = AuthStore::log_login_event(
        db,
        &LoginEvent {
            user_id: Some(user.id),
            username: username.to_string(),
            login_type: "admin".to_string(),
            success: true,
            ..Default::default()
        },
    )
    .await;

    Ok(AdminLoginSuccess {
        token,
        username: username.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    /// 异步校验助手与原同步函数语义一致：正确、错误、空 hash 与非法 hash。
    #[tokio::test]
    async fn verify_login_password_matches_sync_contract() {
        let hash = emrs_core::auth::hash_password("s3cret").unwrap();
        assert!(verify_login_password(&hash, "s3cret").await);
        assert!(!verify_login_password(&hash, "wrong").await);
        assert!(
            verify_login_password("", "anything").await,
            "空 hash 视为未设密码"
        );
        assert!(!verify_login_password("not-a-bcrypt-hash", "anything").await);
    }

    /// 调用方超时/取消后，已开始的阻塞计算仍持有 permit，后续任务必须等它真正结束。
    #[tokio::test]
    async fn blocking_permit_stays_held_after_caller_timeout() {
        static TEST_SLOTS: Semaphore = Semaphore::const_new(1);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(run_blocking(&TEST_SLOTS, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        }));
        started_rx.await.expect("首个阻塞计算应已开始");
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

        let second_started = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&second_started);
        let second = tokio::spawn(run_blocking(&TEST_SLOTS, move || {
            flag.store(true, Ordering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !second_started.load(Ordering::SeqCst),
            "首个计算未结束前第二个任务不应开始"
        );
        assert!(
            !second.is_finished(),
            "首个计算未结束前第二个任务应等待 permit"
        );
        release_tx.send(()).expect("首个阻塞计算仍在等待释放信号");
        tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("释放后第二个任务应能完成")
            .expect("第二个阻塞任务不应 panic");
        assert!(second_started.load(Ordering::SeqCst));
        assert_eq!(TEST_SLOTS.available_permits(), 1, "计算结束后应归还 permit");
    }
}
