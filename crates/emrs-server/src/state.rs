//! 应用状态。

use std::sync::Arc;

use emrs_core::cache::Cache;
use emrs_core::cloud::DriverRegistry;
use emrs_core::config::Config;
use emrs_infra::db::Db;
use emrs_infra::http_client::HttpClient;
use emrs_infra::watcher::LibraryWatcher;
use emrs_service::importer::pipeline::Pipeline;
use emrs_service::job::JobManager;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Db>,
    pub cache: Arc<dyn Cache>,
    pub cfg: Arc<Config>,
    pub drivers: Arc<DriverRegistry>,
    /// 统一出网 HTTP 客户端（reqwest 连接池复用；图片代理等走此客户端）。
    pub http: Arc<HttpClient>,
    /// 后台任务管理（扫描/刮削/探测 job）。
    pub jobs: Arc<JobManager>,
    /// 库目录监听（notify）。
    pub watcher: Arc<LibraryWatcher>,
    /// 四阶段流水线（Scan→Probe→Identify→Scrape 后台轮询）。
    pub pipeline: Arc<Pipeline>,
}
