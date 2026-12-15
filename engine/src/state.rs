use std::sync::Arc;

use sqlx::PgPool;

use crate::{
    api::rate_limit::ApiLimits, config::Config, messaging::broker::BrokerHealth,
    services::credentials::PgSecretStore,
};

/// Shared by every request handler.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<Config>,
    /// Present when the Engine runs its broker session (`serve`); absent in API-only tests.
    pub broker: Option<BrokerHealth>,
    /// Present when a master key is configured; needed to store and resolve credentials.
    pub secrets: Option<Arc<PgSecretStore>>,
    /// How often the public API may be called (bug fixes 7b).
    pub limits: Arc<ApiLimits>,
    /// Where results can be delivered besides the API (DAF Phase 15).
    pub deliveries: Arc<crate::services::deliveries::Settings>,
}

impl AppState {
    pub fn new(pool: PgPool, config: Config) -> Self {
        let limits = ApiLimits::new(
            config.api_rate_limit_per_minute,
            config.api_refused_limit_per_minute,
        );
        AppState {
            pool,
            config: Arc::new(config),
            broker: None,
            secrets: None,
            limits: Arc::new(limits),
            deliveries: Arc::default(),
        }
    }

    pub fn with_deliveries(mut self, settings: crate::services::deliveries::Settings) -> Self {
        self.deliveries = Arc::new(settings);
        self
    }

    pub fn with_secrets(mut self, store: PgSecretStore) -> Self {
        self.secrets = Some(Arc::new(store));
        self
    }

    pub fn with_broker(mut self, health: BrokerHealth) -> Self {
        self.broker = Some(health);
        self
    }
}
