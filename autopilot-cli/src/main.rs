use std::env::{self, VarError};
use std::num::NonZeroU32;
use std::process::ExitCode;

use anyhow::{Context, bail};
use autopilot_common::StorageConfig;
use autopilot_storage::Storage;

const DB_URL_VAR: &str = "AUTOPILOT_DB_URL";
const DB_MAX_CONNECTIONS_VAR: &str = "AUTOPILOT_DB_MAX_CONNECTIONS";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let config = storage_config_from_env()?;
    let storage = Storage::connect(&config).await?;
    storage.close().await;
    Ok(())
}

fn storage_config_from_env() -> anyhow::Result<StorageConfig> {
    let mut config = StorageConfig::default();
    if let Some(url) = read_var(DB_URL_VAR)? {
        config.url = url;
    }
    if let Some(value) = read_var(DB_MAX_CONNECTIONS_VAR)? {
        config.max_connections = value.parse::<NonZeroU32>().with_context(|| {
            format!("{DB_MAX_CONNECTIONS_VAR} must be a positive integer, got '{value}'")
        })?;
    }
    Ok(config)
}

fn read_var(name: &str) -> anyhow::Result<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => bail!("{name} is not valid Unicode"),
    }
}
