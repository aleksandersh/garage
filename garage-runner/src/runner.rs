use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garage_common::StorageConfig;
use garage_storage::Storage;
use garage_workflow::Workflow;
use tracing::info;

use crate::pool::{EventSource, Pool};
use crate::server;

pub struct RunnerConfig {
    pub workflow: PathBuf,
    pub interval: Duration,
    pub concurrency: NonZeroUsize,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Workflow(#[from] garage_workflow::WorkflowError),
    #[error(transparent)]
    Storage(#[from] garage_storage::StorageError),
    #[error("server stopped: database error")]
    SaveFailed,
}

pub async fn run(
    config: RunnerConfig,
    storage_config: StorageConfig,
    events: impl EventSource,
) -> Result<(), RunError> {
    let workflow = Workflow::load(&config.workflow)?;
    let storage = Storage::connect(&storage_config).await?;
    let server = Arc::new(server::Server::new(workflow, config.workflow, storage));
    let pool = Pool::new(config.concurrency, config.interval);
    info!("server started");
    let save_failed = pool.run(Arc::clone(&server), events).await;
    server.close().await;
    if save_failed {
        return Err(RunError::SaveFailed);
    }
    Ok(())
}
