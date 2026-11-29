mod keyboard;
mod metadata;
mod pool;
mod server;
mod stop;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garage_common::StorageConfig;
use garage_storage::Storage;
use garage_workflow::Workflow;
use tracing::info;

pub struct RunnerConfig {
    pub workflow: PathBuf,
    pub interval: Duration,
    pub concurrency: NonZeroUsize,
}

pub async fn run(config: RunnerConfig) -> anyhow::Result<()> {
    let workflow = Workflow::load(&config.workflow)?;
    let storage_config = StorageConfig::from_env()?;
    let storage = Storage::connect(&storage_config).await?;
    let server = Arc::new(server::Server::new(workflow, config.workflow, storage));
    let pool = pool::Pool::new(config.concurrency, config.interval);
    let result = match stop::StopRequests::listen() {
        Ok(stop_requests) => {
            info!("server started");
            pool.run(Arc::clone(&server), stop_requests).await;
            Ok(())
        }
        Err(err) => Err(err),
    };
    server.close().await;
    result
}
