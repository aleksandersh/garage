mod metadata;
mod pool;
mod server;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garage_common::StorageConfig;
use garage_storage::Storage;
use garage_workflow::Workflow;
use tracing::info;

pub use garage_executor::CancelSignal;
pub use pool::{Event, EventSource, Stop};

pub struct RunnerConfig {
    pub workflow: PathBuf,
    pub interval: Duration,
    pub concurrency: NonZeroUsize,
}

pub async fn run(
    config: RunnerConfig,
    storage_config: StorageConfig,
    events: impl EventSource,
) -> anyhow::Result<()> {
    let workflow = Workflow::load(&config.workflow)?;
    let storage = Storage::connect(&storage_config).await?;
    let server = Arc::new(server::Server::new(workflow, config.workflow, storage));
    let pool = pool::Pool::new(config.concurrency, config.interval);
    info!("server started");
    let save_failed = pool.run(Arc::clone(&server), events).await;
    server.close().await;
    if save_failed {
        anyhow::bail!("server stopped: database error");
    }
    Ok(())
}
