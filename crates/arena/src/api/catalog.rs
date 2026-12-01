//! Provider/model catalog abstraction for the admin API.
//!
//! The API never guesses which models exist. `POST /api/arenas` resolves every
//! requested provider/model through [`CatalogProvider`] and rejects unknown
//! routes with a validation error; reasoning levels and pricing come from the
//! same entry. Production uses the models.dev snapshot (cached locally, stale
//! fallback), tests use a deterministic fake.
//!
//! Pricing follows the project invariant: a missing input/output price yields
//! `None`, never a fabricated zero.

use async_trait::async_trait;
use lmhub_core::pricing::ModelPricing;
use lmhub_core::{ModelInfo, ReasoningLevel};
use std::path::Path;

/// One provider and its available models, as returned by `GET /api/catalog`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub models: Vec<ModelInfo>,
}

/// A provider/model pair resolved against the catalog.
///
/// `reasoning_levels` is the model's declared set as wire names; `None` means
/// "no declaration" (all levels are acceptable). `pricing` is `None` when the
/// catalog has no complete input/output price.
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub model: ModelInfo,
    pub reasoning_levels: Option<Vec<String>>,
    pub pricing: Option<ModelPricing>,
}

/// Source of truth for the API catalog.
#[async_trait]
pub trait CatalogProvider: Send + Sync {
    /// Providers and models exposed by `GET /api/catalog`.
    fn providers(&self) -> Vec<ProviderInfo>;

    /// Resolve one provider/model pair. Exact ids only; no fuzzy matching.
    fn resolve(&self, provider: &str, model: &str) -> Option<ResolvedModel>;

    /// Catalog snapshot version stored on a new arena. `None` when the
    /// implementation has no provenance.
    fn version(&self) -> Option<String> {
        None
    }
}

/// Deterministic in-memory catalog for tests and embedded deployments.
#[derive(Debug, Clone, Default)]
pub struct StaticCatalog {
    providers: Vec<ProviderInfo>,
    pricing: std::collections::BTreeMap<(String, String), ModelPricing>,
    version: Option<String>,
}

impl StaticCatalog {
    pub fn new(providers: Vec<ProviderInfo>) -> Self {
        Self {
            providers,
            pricing: std::collections::BTreeMap::new(),
            version: None,
        }
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Attach a complete price to one route. Callers must not invent values.
    pub fn with_pricing(
        mut self,
        provider: impl Into<String>,
        model: impl Into<String>,
        pricing: ModelPricing,
    ) -> Self {
        self.pricing
            .insert((provider.into(), model.into()), pricing);
        self
    }

    fn model(&self, provider: &str, model: &str) -> Option<(&ProviderInfo, &ModelInfo)> {
        let provider = self.providers.iter().find(|p| p.id == provider)?;
        let model = provider.models.iter().find(|m| m.id == model)?;
        Some((provider, model))
    }
}

impl CatalogProvider for StaticCatalog {
    fn providers(&self) -> Vec<ProviderInfo> {
        self.providers.clone()
    }

    fn resolve(&self, provider: &str, model: &str) -> Option<ResolvedModel> {
        let (_, model_info) = self.model(provider, model)?;
        let reasoning_levels = model_info
            .capabilities
            .reasoning_levels
            .as_ref()
            .map(|levels| levels.iter().map(|l| l.as_str().to_string()).collect());
        let pricing = self
            .pricing
            .get(&(provider.to_string(), model.to_string()))
            .cloned();
        Some(ResolvedModel {
            model: model_info.clone(),
            reasoning_levels,
            pricing,
        })
    }

    fn version(&self) -> Option<String> {
        self.version.clone()
    }
}

/// Production adapter backed by the models.dev catalog snapshot.
///
/// Loading is explicit (not lazily per request): `arena serve` fails startup
/// with a clear error when neither the cache nor the network can provide a
/// catalog, because an API that rejects every model is worse than no API.
pub struct ModelsDevCatalog {
    providers: Vec<ProviderInfo>,
    pricing: std::collections::BTreeMap<(String, String), ModelPricing>,
    version: String,
}

impl ModelsDevCatalog {
    /// Load the cached models.dev snapshot, refreshing it when older than
    /// `ttl`. A stale cache is accepted with a warning (same behavior as the
    /// TUI); a total miss is an error.
    pub async fn load(
        cache_dir: &Path,
        ttl: std::time::Duration,
    ) -> Result<Self, CatalogLoadError> {
        std::fs::create_dir_all(cache_dir).map_err(|source| CatalogLoadError::Io {
            path: cache_dir.to_path_buf(),
            source,
        })?;
        let client = lmhub_modelsdev::ModelsDevClient::new(cache_dir.to_path_buf(), ttl);
        let snapshot = client
            .load()
            .await
            .map_err(|error| CatalogLoadError::Unavailable(error.to_string()))?;
        Ok(Self::from_snapshot(snapshot))
    }

    /// Build from an already-loaded snapshot (used by tests and tools).
    pub fn from_snapshot(snapshot: lmhub_modelsdev::CatalogSnapshot) -> Self {
        if snapshot.stale {
            tracing::warn!(
                fetched_at = %snapshot.fetched_at,
                "models.dev refresh failed; serving the cached catalog"
            );
        }
        let mut providers: Vec<ProviderInfo> = Vec::new();
        let mut pricing = std::collections::BTreeMap::new();
        for (key, entry) in snapshot.catalog.providers {
            let provider_id = if entry.id.is_empty() {
                key
            } else {
                entry.id.clone()
            };
            let name = if entry.name.is_empty() {
                provider_id.clone()
            } else {
                entry.name.clone()
            };
            let mut models: Vec<ModelInfo> = Vec::with_capacity(entry.models.len());
            for (_, model) in entry.models {
                let info = lmhub_providers::registry::entry_to_info(&model);
                if let Some(cost) = model.cost.as_ref() {
                    if let Some(price) = ModelPricing::from_parts(
                        cost.input,
                        cost.output,
                        cost.cache_read,
                        cost.cache_write,
                    ) {
                        pricing.insert((provider_id.clone(), info.id.clone()), price);
                    }
                }
                models.push(info);
            }
            // `BTreeMap` iteration is sorted by model id; sort explicitly so
            // API responses and tests stay deterministic even if models.dev
            // changes its field layout.
            models.sort_by(|a, b| a.id.cmp(&b.id));
            providers.push(ProviderInfo {
                id: provider_id,
                name,
                models,
            });
        }
        providers.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            providers,
            pricing,
            version: snapshot.version,
        }
    }

    fn model(&self, provider: &str, model: &str) -> Option<&ModelInfo> {
        self.providers
            .iter()
            .find(|p| p.id == provider)?
            .models
            .iter()
            .find(|m| m.id == model)
    }
}

impl CatalogProvider for ModelsDevCatalog {
    fn providers(&self) -> Vec<ProviderInfo> {
        self.providers.clone()
    }

    fn resolve(&self, provider: &str, model: &str) -> Option<ResolvedModel> {
        let info = self.model(provider, model)?.clone();
        let reasoning_levels = info.capabilities.reasoning_levels.as_ref().map(|levels| {
            levels
                .iter()
                .map(ReasoningLevel::as_str)
                .map(str::to_string)
                .collect()
        });
        let pricing = self
            .pricing
            .get(&(provider.to_string(), model.to_string()))
            .cloned();
        Some(ResolvedModel {
            model: info,
            reasoning_levels,
            pricing,
        })
    }

    fn version(&self) -> Option<String> {
        Some(self.version.clone())
    }
}

/// Failure to load the production catalog.
#[derive(Debug, thiserror::Error)]
pub enum CatalogLoadError {
    #[error("cannot create the catalog cache directory {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("models.dev catalog is unavailable (no cache and no network): {0}")]
    Unavailable(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmhub_core::Capabilities;
    use lmhub_modelsdev::catalog::{
        Catalog, CostBlock, ModelEntry, ProviderEntry, ReasoningOption,
    };

    fn model(id: &str, levels: Option<Vec<ReasoningLevel>>) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            name: id.into(),
            capabilities: Capabilities {
                reasoning: levels.is_some(),
                reasoning_levels: levels,
                ..Capabilities::default()
            },
            ..ModelInfo::default()
        }
    }

    #[test]
    fn modelsdev_snapshot_maps_models_reasoning_and_complete_pricing() {
        let mut models = std::collections::BTreeMap::new();
        models.insert(
            "gpt-5.5".to_string(),
            ModelEntry {
                id: "gpt-5.5".into(),
                name: "GPT-5.5".into(),
                limit: None,
                cost: Some(CostBlock {
                    input: Some(3.0),
                    output: Some(15.0),
                    cache_read: Some(0.3),
                    cache_write: None,
                }),
                reasoning_options: vec![ReasoningOption::Effort {
                    values: vec![Some("high".into())],
                }],
                ..ModelEntry::default()
            },
        );
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            "openai".to_string(),
            ProviderEntry {
                id: "openai".into(),
                name: "OpenAI".into(),
                env: vec![],
                api: None,
                doc: None,
                npm: None,
                models,
            },
        );
        let catalog = ModelsDevCatalog::from_snapshot(lmhub_modelsdev::CatalogSnapshot {
            catalog: Catalog { providers },
            fetched_at: "2026-12-01T12:00:00.000Z".into(),
            version: "snapshot-1".into(),
            stale: false,
        });
        assert_eq!(catalog.providers().len(), 1);
        let resolved = catalog.resolve("openai", "gpt-5.5").unwrap();
        assert_eq!(resolved.reasoning_levels, Some(vec!["high".to_string()]));
        let pricing = resolved.pricing.unwrap();
        assert_eq!(pricing.input_per_million_usd, 3.0);
        assert_eq!(pricing.output_per_million_usd, 15.0);
        assert_eq!(pricing.cache_read_per_million_usd, Some(0.3));
        assert!(catalog.resolve("openai", "unknown").is_none());
        assert_eq!(catalog.version().as_deref(), Some("snapshot-1"));
    }

    #[test]
    fn static_catalog_resolves_exact_routes_only() {
        let catalog = StaticCatalog::new(vec![ProviderInfo {
            id: "openai".into(),
            name: "OpenAI".into(),
            models: vec![model(
                "gpt-5.5",
                Some(vec![ReasoningLevel::Low, ReasoningLevel::High]),
            )],
        }]);
        let resolved = catalog.resolve("openai", "gpt-5.5").unwrap();
        assert_eq!(
            resolved.reasoning_levels,
            Some(vec!["low".to_string(), "high".to_string()])
        );
        assert!(resolved.pricing.is_none());
        assert!(catalog.resolve("openai", "GPT-5.5").is_none());
        assert!(catalog.resolve("OpenAI", "gpt-5.5").is_none());
    }

    #[test]
    fn static_catalog_returns_configured_pricing() {
        let pricing = ModelPricing {
            input_per_million_usd: 1.0,
            output_per_million_usd: 2.0,
            cache_read_per_million_usd: None,
            cache_write_per_million_usd: None,
        };
        let catalog = StaticCatalog::new(vec![ProviderInfo {
            id: "p".into(),
            name: "P".into(),
            models: vec![model("m", None)],
        }])
        .with_pricing("p", "m", pricing.clone());
        let resolved = catalog.resolve("p", "m").unwrap();
        assert_eq!(
            resolved.pricing.map(|p| p.input_per_million_usd),
            Some(pricing.input_per_million_usd)
        );
        assert!(resolved.reasoning_levels.is_none());
    }
}
