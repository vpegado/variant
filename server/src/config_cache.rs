//! Each service's resolve configuration, kept in memory.
//!
//! Loading a service's variations, variants, overrides and context
//! parameters takes several queries plus parsing of targeting rules and
//! payloads, and its cost grows with the number of variations. Resolve needs
//! it on every request, so it is cached per service and tagged with the
//! service's `config_version`, which database triggers bump on every change
//! (migration 0006). A request reads only that number and reloads when it
//! differs, so edits apply at once, whichever process made them.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::db::{self, ContextParam, Db};
use crate::engine::VariationConfig;

/// What resolve needs to know about a service.
#[derive(Debug)]
pub struct ServiceConfig {
    pub variations: Vec<VariationConfig>,
    pub context_params: Vec<ContextParam>,
    /// The declared journey catalog (routes, interactions, outcomes).
    pub catalog: crate::journeys::Catalog,
    pub journey_settings: crate::journeys::JourneySettings,
}

#[derive(Debug, Default)]
pub struct ConfigCache {
    services: RwLock<HashMap<i64, (i64, Arc<ServiceConfig>)>>,
}

impl ConfigCache {
    /// The service's current configuration.
    pub async fn get(&self, db: &Db, service_id: i64) -> sqlx::Result<Arc<ServiceConfig>> {
        let version: i64 = sqlx::query_scalar("SELECT config_version FROM services WHERE id = ?1")
            .bind(service_id)
            .fetch_optional(db)
            .await?
            .unwrap_or(-1);
        if let Some((v, config)) = self.read().get(&service_id)
            && *v == version
        {
            return Ok(config.clone());
        }
        // Read the version before the configuration: if it changes in between,
        // the stored version is older than the data, and the next request reloads.
        let config = Arc::new(ServiceConfig {
            variations: db::load_service_config(db, service_id).await?,
            context_params: db::list_context_params(db, service_id).await?,
            catalog: crate::journeys::Catalog::load(db, service_id).await?,
            journey_settings: crate::journeys::load_settings(db, service_id).await?,
        });
        self.services
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(service_id, (version, config.clone()));
        Ok(config)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<i64, (i64, Arc<ServiceConfig>)>> {
        self.services.read().unwrap_or_else(|e| e.into_inner())
    }
}
