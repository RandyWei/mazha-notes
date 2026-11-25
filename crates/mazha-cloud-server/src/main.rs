//! 码札云空间服务端入口：读取环境变量、选择存储后端并启动同步 HTTP 服务。
//!
//! 无 async runtime、无 GUI 依赖；生产默认使用 Postgres 并在启动前执行迁移。
//! `MAZHA_CLOUD_STORE=memory` 仅为无数据库环境提供开发自测后端，启动时会显著警告。

use mazha_cloud_server::config::Config;
use mazha_cloud_server::http::serve;
use mazha_cloud_server::store::{CloudStore, InMemoryCloudStore, PgStore};

/// 进程入口；生产后端数据库不可用时直接失败退出，不静默降级到内存存储。
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env();
    // 后端必须显式匹配：拼错环境变量值时立即失败，避免误以为连上了真实数据库。
    let store: Box<dyn CloudStore> = match config.store_backend.as_str() {
        "postgres" => {
            let store = PgStore::connect(&config.database_url)?;
            store.migrate()?;
            Box::new(store)
        }
        "memory" => {
            eprintln!("警告：MAZHA_CLOUD_STORE=memory 仅用于开发自测，重启即丢数据，禁止生产使用");
            Box::new(InMemoryCloudStore::new())
        }
        other => {
            return Err(format!("未知的 MAZHA_CLOUD_STORE={other}，只支持 postgres/memory").into());
        }
    };
    eprintln!(
        "mazha-cloud-server {} 已启动（{}，store={}，hosted={}）",
        env!("CARGO_PKG_VERSION"),
        config.bind,
        config.store_backend,
        config.hosted
    );
    serve(config, store)?;
    Ok(())
}
