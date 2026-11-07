use std::env::{self, VarError};
use std::num::{NonZeroU32, ParseIntError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfig {
    pub url: String,
    pub max_connections: NonZeroU32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageConfigError {
    #[error("{0} is not valid Unicode")]
    NotUnicode(&'static str),
    #[error(
        "{} must be a positive integer, got '{value}'",
        StorageConfig::MAX_CONNECTIONS_VAR
    )]
    InvalidMaxConnections {
        value: String,
        #[source]
        source: ParseIntError,
    },
}

impl StorageConfig {
    pub const DEFAULT_URL: &str = "sqlite://autopilot.db";
    pub const DEFAULT_MAX_CONNECTIONS: NonZeroU32 = NonZeroU32::new(5).unwrap();
    pub const URL_VAR: &str = "AUTOPILOT_DB_URL";
    pub const MAX_CONNECTIONS_VAR: &str = "AUTOPILOT_DB_MAX_CONNECTIONS";

    pub fn from_env() -> Result<Self, StorageConfigError> {
        let mut config = StorageConfig::default();
        if let Some(url) = read_var(Self::URL_VAR)? {
            config.url = url;
        }
        if let Some(value) = read_var(Self::MAX_CONNECTIONS_VAR)? {
            let max_connections: NonZeroU32 = value
                .parse()
                .map_err(|source| StorageConfigError::InvalidMaxConnections { value, source })?;
            config.max_connections = max_connections;
        }
        Ok(config)
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            url: Self::DEFAULT_URL.to_owned(),
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
        }
    }
}

fn read_var(name: &'static str) -> Result<Option<String>, StorageConfigError> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(StorageConfigError::NotUnicode(name)),
    }
}
