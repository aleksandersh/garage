use std::num::NonZeroU32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfig {
    pub url: String,
    pub max_connections: NonZeroU32,
}

impl StorageConfig {
    pub const DEFAULT_URL: &str = "sqlite://autopilot.db";
    pub const DEFAULT_MAX_CONNECTIONS: NonZeroU32 = NonZeroU32::new(5).unwrap();
    pub const URL_VAR: &str = "GARAGE_DB_URL";
    pub const MAX_CONNECTIONS_VAR: &str = "GARAGE_DB_MAX_CONNECTIONS";
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            url: Self::DEFAULT_URL.to_owned(),
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
        }
    }
}
