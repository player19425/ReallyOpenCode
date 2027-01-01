//! Provider and model resolution on top of the Rust SDK crate `opencode-ai`.
//!
//! Config overrides live under `provider.<id>` (`options.baseURL`/`baseURL`, `options.apiKey`,
//! `headers`, `api`, `models.<modelID>`). Unknown providers with a base URL are treated as
//! OpenAI-compatible.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;
use opencode_ai::apis;
use opencode_ai::providers::{Anthropic, Google, OpenAi, OpenAiCompatible};
use opencode_ai::{AuthSource, Client, FreeformFormat, HttpOptions, Model, ModelDefinition, Provider};
use opencode_api_types::{
    IntegrationID, ModelCapabilities, ModelCost, ModelCostCache, ModelCostTier, ModelInfo,
    ModelInfoExperimental, ModelInfoLimit, ModelInfoStatus, ModelInfoTime, ModelSettings,
    ModelVariant, ProviderCompatibility, ProviderID, ProviderInfo, ProviderInfoActivation,
    ProviderInfoExperimental, ProviderSettings, ToolFreeformFormat,
};
use serde_json::{Value, json};

use crate::config::ConfigService;
use crate::credential::CredentialService;

static OPENAI_CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../ai-rs/crates/opencode-ai/catalog/openai.json"
    ))
    .unwrap_or(Value::Null)
});

static ANTHROPIC_CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../ai-rs/crates/opencode-ai/catalog/anthropic.json"
    ))
    .unwrap_or(Value::Null)
});

static OPENCODE_CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../ai-rs/crates/opencode-ai/catalog/opencode.json"
    ))
    .unwrap_or(Value::Null)
});

const BASE_URL_KEYS: &[&str] = &["baseURL", "baseUrl", "base_url"];
const API_KEY_KEYS: &[&str] = &["apiKey", "api_key", "key"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    OpenAi,
    Anthropic,
    Google,
    OpenCode,
    OpenAiCompatible,
}

pub(crate) struct KnownProvider {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    package: &'static str,
    pub(crate) env: &'static [&'static str],
    base_url: &'static str,
    kind: ProviderKind,
    #[allow(dead_code)]
    bundled: bool,
}

pub(crate) fn known_providers() -> &'static [KnownProvider] {
    KNOWN_PROVIDERS
}

const KNOWN_PROVIDERS: &[KnownProvider] = &[
    KnownProvider {
        id: "openai",
        name: "OpenAI",
        package: "openai",
        env: &["OPENAI_API_KEY"],
        base_url: "https://api.openai.com/v1",
        kind: ProviderKind::OpenAi,
        bundled: true,
    },
    KnownProvider {
        id: "anthropic",
        name: "Anthropic",
        package: "anthropic",
        env: &["ANTHROPIC_API_KEY"],
        base_url: "https://api.anthropic.com/v1",
        kind: ProviderKind::Anthropic,
        bundled: true,
    },
    KnownProvider {
        id: "google",
        name: "Google",
        package: "google",
        env: &[
            "GOOGLE_GENERATIVE_AI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
        ],
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        kind: ProviderKind::Google,
        bundled: false,
    },
    KnownProvider {
        id: "opencode",
        name: "OpenCode",
        package: "opencode",
        env: &["OPENCODE_API_KEY"],
        base_url: "https://opencode.ai/inference/openai/v1",
        kind: ProviderKind::OpenCode,
        bundled: true,
    },
    KnownProvider {
        id: "apixx",
        name: "ApiX",
        package: "openai-compatible",
        env: &["APIX_API_KEY", "APIX_KEY"],
        base_url: "https://apixx.playersito.cat/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "openrouter",
        name: "OpenRouter",
        package: "openai-compatible",
        env: &["OPENROUTER_API_KEY"],
        base_url: "https://openrouter.ai/api/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "deepseek",
        name: "DeepSeek",
        package: "openai-compatible",
        env: &["DEEPSEEK_API_KEY"],
        base_url: "https://api.deepseek.com/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "groq",
        name: "Groq",
        package: "openai-compatible",
        env: &["GROQ_API_KEY"],
        base_url: "https://api.groq.com/openai/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "mistral",
        name: "Mistral",
        package: "openai-compatible",
        env: &["MISTRAL_API_KEY"],
        base_url: "https://api.mistral.ai/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "xai",
        name: "xAI",
        package: "openai-compatible",
        env: &["XAI_API_KEY"],
        base_url: "https://api.x.ai/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "together",
        name: "Together AI",
        package: "openai-compatible",
        env: &["TOGETHER_API_KEY"],
        base_url: "https://api.together.xyz/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "togetherai",
        name: "Together AI",
        package: "openai-compatible",
        env: &["TOGETHER_API_KEY"],
        base_url: "https://api.together.xyz/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "fireworks",
        name: "Fireworks",
        package: "openai-compatible",
        env: &["FIREWORKS_API_KEY"],
        base_url: "https://api.fireworks.ai/inference/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "cerebras",
        name: "Cerebras",
        package: "openai-compatible",
        env: &["CEREBRAS_API_KEY"],
        base_url: "https://api.cerebras.ai/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "cohere",
        name: "Cohere",
        package: "openai-compatible",
        env: &["COHERE_API_KEY"],
        base_url: "https://api.cohere.ai/compatibility/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "deepinfra",
        name: "DeepInfra",
        package: "openai-compatible",
        env: &["DEEPINFRA_API_KEY"],
        base_url: "https://api.deepinfra.com/v1/openai",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "baseten",
        name: "Baseten",
        package: "openai-compatible",
        env: &["BASETEN_API_KEY"],
        base_url: "https://inference.baseten.co/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "venice",
        name: "Venice",
        package: "openai-compatible",
        env: &["VENICE_API_KEY"],
        base_url: "https://api.venice.ai/api/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "zai",
        name: "Z.ai",
        package: "openai-compatible",
        env: &["ZAI_API_KEY"],
        base_url: "https://api.z.ai/api/paas/v4",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "moonshot",
        name: "Moonshot",
        package: "openai-compatible",
        env: &["MOONSHOT_API_KEY"],
        base_url: "https://api.moonshot.ai/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "minimax",
        name: "MiniMax",
        package: "openai-compatible",
        env: &["MINIMAX_API_KEY"],
        base_url: "https://api.minimax.io/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
    KnownProvider {
        id: "alibaba",
        name: "Alibaba",
        package: "openai-compatible",
        env: &["DASHSCOPE_API_KEY", "ALIBABA_API_KEY"],
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        kind: ProviderKind::OpenAiCompatible,
        bundled: false,
    },
];

fn known_provider(id: &str) -> Option<&'static KnownProvider> {
    KNOWN_PROVIDERS.iter().find(|provider| provider.id == id)
}

struct Inner {
    config: ConfigService,
    credentials: Option<CredentialService>,
    client: Client,
    cache: Mutex<Option<CachedSnapshot>>,
}

#[derive(Clone)]
struct CachedSnapshot {
    key: (u64, u64),
    providers: Vec<Value>,
    models: Vec<Value>,
}

/// Provider/model resolution and catalog listing service.
#[derive(Clone)]
pub struct Providers {
    inner: Arc<Inner>,
}

impl Providers {
    /// Create the provider service for the current config snapshot (no credential store).
    pub fn new(config: ConfigService) -> Self {
        Self::build(config, None)
    }

    /// Create the provider service backed by the credential store.
    pub fn with_credentials(config: ConfigService, credentials: CredentialService) -> Self {
        Self::build(config, Some(credentials))
    }

    fn build(config: ConfigService, credentials: Option<CredentialService>) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                credentials,
                client: Client::default_http(),
                cache: Mutex::new(None),
            }),
        }
    }

    /// Shared HTTP client for LLM calls.
    pub fn client(&self) -> &opencode_ai::Client {
        &self.inner.client
    }

    /// Resolve provider/model to an executable `opencode_ai::Model`, honoring config overrides.
    pub fn resolve_model(&self, provider_id: &str, model_id: &str) -> Result<Model, String> {
        if provider_id.trim().is_empty() {
            return Err("Provider ID must not be empty".to_string());
        }
        if model_id.trim().is_empty() {
            return Err(format!(
                "Model ID must not be empty for provider `{provider_id}`"
            ));
        }
        let cfg = self.inner.config.provider_config(provider_id);
        let api_override = match config_api_name(cfg.as_ref()) {
            // `api` on a provider config is a protocol override only when recognized; legacy
            // configurations used `api` as a base URL, which is handled by settings migration.
            Some(raw) => Some(
                normalize_api_name(&raw)
                    .ok_or_else(|| {
                        format!("Unsupported api `{raw}` configured for provider `{provider_id}`")
                    })?
                    .to_string(),
            ),
            None => package_protocol(cfg.as_ref()).map(str::to_string),
        };
        let provider = self.build_provider(provider_id, cfg.as_ref(), api_override.as_deref())?;
        let model_cfg = model_config_in(cfg.as_ref(), model_id);
        let mut definition = model_definition(
            provider_id,
            model_id,
            model_cfg.as_ref(),
            api_override.as_deref(),
        );
        if let Some(provider_cfg) = cfg.as_ref() {
            apply_http_config(&mut definition, provider_cfg);
        }
        provider
            .try_model_with(model_id, definition)
            .map_err(|error| {
                format!(
                    "Failed to resolve model `{model_id}` for provider `{provider_id}`: {error}"
                )
            })
    }

    /// Resolve an image-generation model (`providerID/modelID`) to an executable `opencode_ai::Model`.
    /// Works with OpenAI-compatible image APIs, including third-party endpoints configured through
    /// `provider.<id>.options.baseURL` and `models.<id>.type: "image"`.
    pub fn resolve_image_model(&self, provider_id: &str, model_id: &str) -> Result<Model, String> {
        if provider_id.trim().is_empty() {
            return Err("Provider ID must not be empty".to_string());
        }
        if model_id.trim().is_empty() {
            return Err(format!(
                "Model ID must not be empty for provider `{provider_id}`"
            ));
        }
        let cfg = self.inner.config.provider_config(provider_id);
        let api_override = config_api_name(cfg.as_ref())
            .as_deref()
            .and_then(normalize_api_name)
            .map(str::to_string)
            .or_else(|| package_protocol(cfg.as_ref()).map(str::to_string));
        let provider = self.build_provider(provider_id, cfg.as_ref(), api_override.as_deref())?;
        let model_cfg = model_config_in(cfg.as_ref(), model_id);
        let mut definition = model_definition(
            provider_id,
            model_id,
            model_cfg.as_ref(),
            api_override.as_deref(),
        );
        if let Some(provider_cfg) = cfg.as_ref() {
            apply_http_config(&mut definition, provider_cfg);
        }
        definition.api = Some(image_api_for(provider_id, cfg.as_ref(), model_cfg.as_ref()).to_string());
        provider
            .try_image_with(model_id, definition)
            .map_err(|error| {
                format!(
                    "Failed to resolve image model `{model_id}` for provider `{provider_id}`: {error}"
                )
            })
    }

    /// Resolve the configured default image model, or the first configured image model. Prefers
    /// `preferred_provider` (usually the session's chat provider) when more than one is configured.
    pub fn default_image_model(
        &self,
        preferred_provider: Option<&str>,
    ) -> Option<(String, String)> {
        let configured = self.image_generate_config();
        if configured
            .as_ref()
            .and_then(|value| value.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return None;
        }
        let explicit = configured.as_ref().and_then(|value| match value {
            Value::String(model) => Some(model.as_str()),
            Value::Object(_) => value.get("model").and_then(Value::as_str),
            _ => None,
        });
        if let Some(reference) = explicit {
            if let Some((provider_id, model_id)) = parse_model_reference(reference)
                && self.resolve_image_model(&provider_id, &model_id).is_ok()
            {
                return Some((provider_id, model_id));
            }
        }
        let configured_providers = self.inner.config.providers();
        let mut candidates: Vec<(String, String)> = Vec::new();
        for (provider_id, cfg) in &configured_providers {
            let Some(models) = cfg.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (model_id, model_cfg) in models {
                if model_is_image_candidate(model_id, model_cfg) && !model_config_disabled(model_cfg) {
                    candidates.push((provider_id.clone(), model_id.clone()));
                }
            }
        }
        if let Some(preferred) = preferred_provider {
            candidates.sort_by_key(|(provider, _)| provider != preferred);
        }
        for (provider_id, model_id) in candidates {
            if self.resolve_image_model(&provider_id, &model_id).is_ok() {
                return Some((provider_id, model_id));
            }
        }
        // Built-in OpenAI image IDs work without an explicit `models` entry when the provider has a key.
        if self.provider_is_available("openai", configured_providers.get("openai")) {
            for model_id in ["gpt-image-1", "gpt-image-1-mini", "dall-e-3"] {
                if self.resolve_image_model("openai", model_id).is_ok() {
                    return Some(("openai".to_string(), model_id.to_string()));
                }
            }
        }
        None
    }

    pub fn has_image_models(&self) -> bool {
        let configured = self.image_generate_config();
        if configured
            .as_ref()
            .and_then(|value| value.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return false;
        }
        let providers = self.inner.config.providers();
        let configured_image = providers.values().any(|cfg| {
            cfg.get("models").and_then(Value::as_object).is_some_and(|models| {
                models
                    .iter()
                    .any(|(model_id, model_cfg)| {
                        model_is_image_candidate(model_id, model_cfg) && !model_config_disabled(model_cfg)
                    })
            })
        });
        configured_image || self.provider_is_available("openai", providers.get("openai"))
    }

    pub fn image_generate_config(&self) -> Option<Value> {
        self.inner
            .config
            .get("experimental")
            .and_then(|value| value.get("image_generate").cloned())
    }

    /// Default model `(providerID, modelID)`: configured `model`, then an enabled free OpenCode
    /// model, then the first enabled model in the catalog.
    pub fn default_model(&self) -> Option<(String, String)> {
        let snapshot = self.snapshot();
        if let Some(raw) = self.inner.config.model_string() {
            let trimmed = raw.trim();
            if let Some((provider_id, model_id)) = trimmed.split_once('/') {
                let provider_id = provider_id.trim();
                let model_id = model_id.trim();
                if !provider_id.is_empty() && !model_id.is_empty() {
                    let listed = snapshot.models.iter().find(|model| {
                        model.get("providerID").and_then(Value::as_str) == Some(provider_id)
                            && model.get("id").and_then(Value::as_str) == Some(model_id)
                    });
                    let disabled = listed.is_some_and(|model| {
                        model.get("enabled").and_then(Value::as_bool) == Some(false)
                    });
                    if !disabled && self.resolve_model(provider_id, model_id).is_ok() {
                        return Some((provider_id.to_string(), model_id.to_string()));
                    }
                }
            }
        }
        let enabled = |model: &&Value| {
            model
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                && !model_info_paid(model)
        };
        let opencode_free: Vec<&Value> = snapshot
            .models
            .iter()
            .filter(|model| {
                model.get("providerID").and_then(Value::as_str) == Some("opencode")
                    && model.get("enabled").and_then(Value::as_bool) != Some(false)
                    && !model_info_paid(model)
            })
            .collect();
        let preferred = opencode_free
            .iter()
            .find(|model| model.get("id").and_then(Value::as_str) == Some("big-pickle"))
            .copied()
            .or_else(|| opencode_free.first().copied());
        if let Some(model) = preferred {
            if let (Some(provider_id), Some(model_id)) = (
                model.get("providerID").and_then(Value::as_str),
                model.get("id").and_then(Value::as_str),
            ) {
                return Some((provider_id.to_string(), model_id.to_string()));
            }
        }
        snapshot.models.iter().filter(enabled).find_map(|model| {
            let provider_id = model.get("providerID").and_then(Value::as_str)?;
            let model_id = model.get("id").and_then(Value::as_str)?;
            Some((provider_id.to_string(), model_id.to_string()))
        })
    }

    /// Wire `ProviderInfo` JSON objects for `GET /api/provider` (available providers only).
    pub fn list_providers(&self) -> Vec<Value> {
        self.snapshot().providers
    }

    /// Wire `ModelInfo` JSON objects for `GET /api/model`.
    pub fn list_models(&self) -> Vec<Value> {
        self.snapshot().models
    }

    /// Invalidate the provider/model snapshot cache.
    pub fn refresh(&self) {
        if let Ok(mut cache) = self.inner.cache.lock() {
            *cache = None;
        } else if let Err(poisoned) = self.inner.cache.lock() {
            *poisoned.into_inner() = None;
        }
        tracing::debug!("providers cache invalidated");
    }

    fn cache_key(&self) -> (u64, u64) {
        let credential_revision = self
            .inner
            .credentials
            .as_ref()
            .map(CredentialService::revision)
            .unwrap_or(0);
        (self.inner.config.revision(), credential_revision)
    }

    fn snapshot(&self) -> CachedSnapshot {
        let key = self.cache_key();
        if let Ok(cache) = self.inner.cache.lock() {
            if let Some(cached) = cache.as_ref() {
                if cached.key == key {
                    return cached.clone();
                }
            }
        } else if let Err(poisoned) = self.inner.cache.lock() {
            if let Some(cached) = poisoned.into_inner().as_ref() {
                if cached.key == key {
                    return cached.clone();
                }
            }
        }
        let built = self.compute_snapshot(key);
        match self.inner.cache.lock() {
            Ok(mut cache) => *cache = Some(built.clone()),
            Err(poisoned) => *poisoned.into_inner() = Some(built.clone()),
        }
        built
    }

    fn compute_snapshot(&self, key: (u64, u64)) -> CachedSnapshot {
        let mut providers_out = Vec::new();
        let mut models_out = Vec::new();
        for (provider_id, cfg) in self.provider_ids() {
            if !self.provider_is_available(&provider_id, cfg.as_ref()) {
                continue;
            }
            let activation = self.provider_activation(&provider_id, cfg.as_ref());
            providers_out.push(provider_info_value(&provider_id, cfg.as_ref(), activation));
            let public_opencode =
                provider_id == "opencode" && !self.opencode_has_real_key(cfg.as_ref());
            let api_override = config_api_name(cfg.as_ref())
                .as_deref()
                .and_then(normalize_api_name)
                .map(str::to_string)
                .or_else(|| package_protocol(cfg.as_ref()).map(str::to_string));
            let provider = self
                .build_provider(&provider_id, cfg.as_ref(), api_override.as_deref())
                .ok();
            let mut ids: Vec<String> = Vec::new();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            if let Some(models) = cfg
                .as_ref()
                .and_then(|value| value.get("models"))
                .and_then(Value::as_object)
            {
                for model_id in models.keys() {
                    if seen.insert(model_id.clone()) {
                        ids.push(model_id.clone());
                    }
                }
            }
            for model_id in catalog_model_ids(&provider_id) {
                if seen.insert(model_id.clone()) {
                    ids.push(model_id);
                }
            }
            for model_id in ids {
                let model_cfg = model_config_in(cfg.as_ref(), &model_id);
                let resolved = provider.as_ref().and_then(|provider| {
                    let mut definition = model_definition(
                        &provider_id,
                        &model_id,
                        model_cfg.as_ref(),
                        api_override.as_deref(),
                    );
                    if let Some(provider_cfg) = cfg.as_ref() {
                        apply_http_config(&mut definition, provider_cfg);
                    }
                    provider.try_model_with(model_id.clone(), definition).ok()
                });
                let mut info = model_info_value(
                    &provider_id,
                    &model_id,
                    model_cfg.as_ref(),
                    resolved.as_ref(),
                );
                if info.get("package").is_none() || info["package"].is_null() {
                    if let Some(package) = cfg.as_ref().and_then(provider_package_name) {
                        info["package"] = json!(package);
                    }
                }
                if public_opencode && model_info_paid(&info) {
                    continue;
                }
                let enabled = !model_cfg.as_ref().is_some_and(model_config_disabled);
                info["enabled"] = json!(enabled);
                models_out.push(info);
            }
        }
        CachedSnapshot {
            key,
            providers: providers_out,
            models: models_out,
        }
    }

    fn opencode_has_real_key(&self, cfg: Option<&Value>) -> bool {
        if self
            .inner
            .credentials
            .as_ref()
            .is_some_and(|credentials| credentials.has_any("opencode"))
        {
            return true;
        }
        let null = Value::Null;
        let cfg_ref = cfg.unwrap_or(&null);
        if config_string_field(cfg_ref, API_KEY_KEYS)
            .is_some_and(|key| !key.trim().is_empty() && key.trim() != "public")
        {
            return true;
        }
        if auth_json_key("opencode")
            .is_some_and(|key| !key.trim().is_empty() && key.trim() != "public")
        {
            return true;
        }
        let env_vars = config_env_vars(cfg_ref);
        if env_vars.is_empty() {
            env_any(&["OPENCODE_API_KEY"])
        } else {
            env_vars.iter().any(|name| env_nonempty(name).is_some())
        }
    }

    fn integration_connected(&self, id: &str, cfg: Option<&Value>) -> bool {
        if self
            .inner
            .credentials
            .as_ref()
            .is_some_and(|credentials| credentials.has_any(id))
        {
            return true;
        }
        let null = Value::Null;
        let cfg_ref = cfg.unwrap_or(&null);
        let configured_env = config_env_vars(cfg_ref);
        if configured_env
            .iter()
            .any(|name| env_nonempty(name).is_some())
        {
            return true;
        }
        known_provider(id).is_some_and(|known| env_any(known.env))
    }

    fn provider_activation(&self, id: &str, cfg: Option<&Value>) -> ProviderInfoActivation {
        if cfg.is_some_and(config_provider_disabled) {
            return ProviderInfoActivation::Disabled;
        }
        if id == "opencode" && !self.opencode_has_real_key(cfg) {
            return ProviderInfoActivation::Enabled;
        }
        if cfg.is_some() {
            return ProviderInfoActivation::Enabled;
        }
        ProviderInfoActivation::Auto
    }

    fn provider_is_available(&self, id: &str, cfg: Option<&Value>) -> bool {
        let activation = self.provider_activation(id, cfg);
        if activation == ProviderInfoActivation::Disabled {
            return false;
        }
        if id == "opencode" && !self.opencode_has_real_key(cfg) {
            return true;
        }
        if activation == ProviderInfoActivation::Enabled {
            return true;
        }
        self.integration_connected(id, cfg)
    }

    fn provider_ids(&self) -> Vec<(String, Option<Value>)> {
        let configured = self.inner.config.providers();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out: Vec<(String, Option<Value>)> = Vec::new();
        for (id, cfg) in configured {
            if seen.insert(id.clone()) {
                out.push((id, Some(cfg)));
            }
        }
        for known in KNOWN_PROVIDERS {
            if seen.contains(known.id) {
                continue;
            }
            seen.insert(known.id.to_string());
            out.push((known.id.to_string(), None));
        }
        out
    }

    /// Resolve a provider/model pair into a Dubias request target (base URL, API key, protocol and
    /// headers), honoring the same config/credentials/environment sources as chat sessions.
    pub fn dubias_target(
        &self,
        provider_id: &str,
        model_id: &str,
        format: crate::dubias::engine::ApiFormat,
    ) -> Result<crate::dubias::engine::ResolvedTarget, String> {
        use crate::dubias::Api as DubiasApi;
        use crate::dubias::engine::ApiFormat;

        let provider_id = provider_id.trim();
        let model_id = model_id.trim();
        if provider_id.is_empty() || model_id.is_empty() {
            return Err("provider and model IDs must not be empty".to_string());
        }
        let cfg = self.inner.config.provider_config(provider_id);
        let cfg_ref = cfg.as_ref();
        let model_cfg = model_config_in(cfg_ref, model_id);
        let known = known_provider(provider_id);

        let credential_key = self
            .inner
            .credentials
            .as_ref()
            .and_then(|credentials| credentials.active_key(provider_id));
        let configured_key = cfg_ref.and_then(|cfg| config_string_field(cfg, API_KEY_KEYS));
        let env_vars = cfg_ref.map(config_env_vars).unwrap_or_default();
        let enved = env_vars
            .iter()
            .find_map(|name| env_nonempty(name))
            .or_else(|| {
                known.and_then(|known| known.env.iter().find_map(|name| env_nonempty(name)))
            });
        let real_key_present = credential_key.is_some()
            || configured_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty() && !(provider_id == "opencode" && key.trim() == "public"))
            || auth_json_key(provider_id).is_some()
            || env_vars.iter().any(|name| env_nonempty(name).is_some())
            || known.is_some_and(|known| env_any(known.env));
        let mut api_key = credential_key
            .or(configured_key.filter(|key| !key.trim().is_empty()))
            .or_else(|| auth_json_key(provider_id))
            .or(enved);
        if provider_id == "opencode" && !real_key_present {
            api_key = Some("public".to_string());
        }
        let api_key = api_key.ok_or_else(|| {
            format!("Provider `{provider_id}` has no API key configured (add it in config, credentials or environment)")
        })?;

        let configured_protocol = config_api_name(cfg_ref)
            .as_deref()
            .and_then(normalize_api_name)
            .map(str::to_string)
            .or_else(|| package_protocol(cfg_ref).map(str::to_string))
            .unwrap_or_else(|| default_api_for_provider(provider_id).to_string());
        let protocol = match format {
            ApiFormat::Auto => configured_protocol.as_str(),
            ApiFormat::Chat => "chat-completions",
            ApiFormat::Responses => "responses",
            ApiFormat::Anthropic => "messages",
            ApiFormat::Gemini => "generate-content",
        };
        let api = match protocol {
            "responses" => DubiasApi::Responses,
            "messages" => DubiasApi::Messages,
            "generate-content" | "interactions" => DubiasApi::Gemini,
            _ => DubiasApi::ChatCompletions,
        };
        let base_url = if provider_id == "opencode" {
            config_base_url(cfg_ref).unwrap_or_else(|| match api {
                DubiasApi::Messages => "https://opencode.ai/inference/anthropic/v1".to_string(),
                DubiasApi::Gemini => "https://opencode.ai/inference/google/v1beta".to_string(),
                _ => "https://opencode.ai/inference/openai/v1".to_string(),
            })
        } else {
            config_base_url(cfg_ref)
                .or_else(|| known.map(|known| known.base_url.to_string()))
                .ok_or_else(|| {
                    format!(
                        "Provider `{provider_id}` has no base URL configured (set provider.{provider_id}.options.baseURL)"
                    )
                })?
        };
        let mut headers = cfg_ref.map(config_headers).unwrap_or_default();
        if let Some(model_cfg) = model_cfg.as_ref() {
            for (name, value) in config_headers(model_cfg) {
                if let Some(existing) = headers
                    .iter_mut()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&name))
                {
                    existing.1 = value;
                } else {
                    headers.push((name, value));
                }
            }
        }
        let provider_name = cfg_ref
            .and_then(|value| config_string_field(value, &["name"]))
            .or_else(|| known.map(|known| known.name.to_string()))
            .unwrap_or_else(|| pretty_name(provider_id));
        Ok(crate::dubias::engine::ResolvedTarget {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            label: format!("{provider_name} · {model_id}"),
            provider_name,
            provider_icon: crate::dubias::engine::provider_icon(provider_id).map(str::to_string),
            model_icon: crate::dubias::engine::model_icon(model_id, model_cfg.as_ref().and_then(|cfg| cfg.get("family")).and_then(Value::as_str)).map(str::to_string),
            base_url,
            api_key,
            api,
            headers,
        })
    }

    fn build_provider(
        &self,
        id: &str,
        cfg: Option<&Value>,
        api_override: Option<&str>,
    ) -> Result<Provider, String> {
        let null = Value::Null;
        let cfg_ref = cfg.unwrap_or(&null);
        let known = known_provider(id);
        let mut base_url = config_base_url(cfg);
        if base_url.is_none() {
            if let Some(known) = known {
                base_url = Some(known.base_url.to_string());
            }
        }
        let credential_key = self
            .inner
            .credentials
            .as_ref()
            .and_then(|credentials| credentials.active_key(id));
        let configured_key = config_string_field(cfg_ref, API_KEY_KEYS)
            .filter(|key| !(id == "opencode" && key.trim() == "public"));
        let mut api_key = credential_key
            .or(configured_key)
            .or_else(|| auth_json_key(id));
        if id == "opencode" && !self.opencode_has_real_key(cfg) {
            api_key = Some("public".to_string());
        }
        let env_vars = config_env_vars(cfg_ref);
        let headers = config_headers(cfg_ref);

        let mut provider = match id {
            "openai"
                if api_override.is_none()
                    || matches!(api_override, Some("responses") | Some("chat-completions")) =>
            {
                let mut provider = OpenAi::from_env().into_provider();
                if api_key.is_none() && !env_vars.is_empty() {
                    provider = provider.auth(AuthSource::bearer_env(env_vars.clone()));
                }
                provider
            }
            "anthropic" if api_override.is_none() || api_override == Some("messages") => {
                let mut provider = Anthropic::from_env().into_provider();
                if api_key.is_none() && !env_vars.is_empty() {
                    provider = provider.auth(AuthSource::header_env("x-api-key", env_vars.clone()));
                }
                provider
            }
            "google"
                if api_override.is_none()
                    || matches!(
                        api_override,
                        Some("generate-content") | Some("interactions")
                    ) =>
            {
                let mut provider = Google::from_env().into_provider();
                if api_key.is_none() && !env_vars.is_empty() {
                    provider =
                        provider.auth(AuthSource::header_env("x-goog-api-key", env_vars.clone()));
                }
                provider
            }
            "opencode"
                if api_override.is_none()
                    || matches!(
                        api_override,
                        Some("chat-completions")
                            | Some("responses")
                            | Some("messages")
                            | Some("generate-content")
                            | Some("interactions")
                    ) =>
            {
                build_opencode_provider(&env_vars)?
            }
            _ => {
                let url = base_url.clone().ok_or_else(|| {
                    format!(
                        "Provider `{id}` has no base URL configured (set provider.{id}.options.baseURL)"
                    )
                })?;
                build_generic_provider(
                    id,
                    &url,
                    known,
                    api_override,
                    api_key.as_deref(),
                    &env_vars,
                )?
            }
        };

        if let Some(url) = base_url.as_deref() {
            provider = provider.base_url(url);
        }
        if let Some(key) = api_key.as_deref() {
            provider = provider.api_key(key);
        }
        for (name, value) in headers {
            provider = provider.header(name, value);
        }
        Ok(provider)
    }
}

fn build_opencode_provider(env_vars: &[String]) -> Result<Provider, String> {
    let env: Vec<String> = if env_vars.is_empty() {
        vec!["OPENCODE_API_KEY".to_string()]
    } else {
        env_vars.to_vec()
    };
    let builder = Provider::builder("opencode")
        .auth(AuthSource::bearer_env(env.iter().cloned()))
        .api(apis::chat_completions().with(|overrides| {
            overrides.base_url = Some("https://opencode.ai/inference/openai/v1".to_string());
        }))
        .api(apis::responses().with(|overrides| {
            overrides.base_url = Some("https://opencode.ai/inference/openai/v1".to_string());
        }))
        .api(apis::messages().with(|overrides| {
            overrides.base_url = Some("https://opencode.ai/inference/anthropic/v1".to_string());
            overrides.auth = Some(AuthSource::header_env("x-api-key", env.iter().cloned()));
            overrides.metadata_key = Some("anthropic".to_string());
        }))
        .api(apis::gemini().with(|overrides| {
            overrides.base_url = Some("https://opencode.ai/inference/google/v1beta".to_string());
            overrides.auth = Some(AuthSource::header_env(
                "x-goog-api-key",
                env.iter().cloned(),
            ));
            overrides.metadata_key = Some("google".to_string());
        }))
        .api(apis::google_interactions().with(|overrides| {
            overrides.base_url = Some("https://opencode.ai/inference/google/v1beta".to_string());
            overrides.auth = Some(AuthSource::header_env(
                "x-goog-api-key",
                env.iter().cloned(),
            ));
            overrides.metadata_key = Some("google".to_string());
        }));
    builder
        .build()
        .map_err(|error| format!("Failed to build provider `opencode`: {error}"))
}

fn build_generic_provider(
    id: &str,
    base_url: &str,
    known: Option<&KnownProvider>,
    api_override: Option<&str>,
    api_key: Option<&str>,
    env_vars: &[String],
) -> Result<Provider, String> {
    let protocol =
        api_override
            .map(str::to_string)
            .unwrap_or_else(|| match known.map(|known| known.kind) {
                Some(ProviderKind::Anthropic) => "messages".to_string(),
                Some(ProviderKind::Google) => "generate-content".to_string(),
                Some(ProviderKind::OpenAi) => "responses".to_string(),
                _ => "chat-completions".to_string(),
            });
    let env: Vec<String> = if !env_vars.is_empty() {
        env_vars.to_vec()
    } else if let Some(known) = known {
        known.env.iter().map(|name| name.to_string()).collect()
    } else {
        Vec::new()
    };
    let auth = if let Some(key) = api_key {
        protocol_static_auth(&protocol, key)
    } else if !env.is_empty() {
        protocol_env_auth(&protocol, &env)
    } else {
        AuthSource::None
    };
    match protocol.as_str() {
        "messages" => Provider::builder(id)
            .base_url(base_url)
            .auth(auth)
            .api(apis::messages())
            .build()
            .map_err(|error| format!("Failed to build provider `{id}`: {error}")),
        "generate-content" => Provider::builder(id)
            .base_url(base_url)
            .auth(auth)
            .api(apis::gemini())
            .build()
            .map_err(|error| format!("Failed to build provider `{id}`: {error}")),
        "interactions" => Provider::builder(id)
            .base_url(base_url)
            .auth(auth)
            .api(apis::google_interactions())
            .build()
            .map_err(|error| format!("Failed to build provider `{id}`: {error}")),
        _ => {
            let provider = OpenAiCompatible::with_id(id, base_url).into_provider();
            Ok(provider.auth(auth))
        }
    }
}

fn protocol_static_auth(protocol: &str, key: &str) -> AuthSource {
    match protocol {
        "messages" => AuthSource::header("x-api-key", key),
        "generate-content" | "interactions" => AuthSource::header("x-goog-api-key", key),
        _ => AuthSource::bearer(key),
    }
}

fn protocol_env_auth(protocol: &str, env_vars: &[String]) -> AuthSource {
    match protocol {
        "messages" => AuthSource::header_env("x-api-key", env_vars.iter().cloned()),
        "generate-content" | "interactions" => {
            AuthSource::header_env("x-goog-api-key", env_vars.iter().cloned())
        }
        _ => AuthSource::bearer_env(env_vars.iter().cloned()),
    }
}

/// Image protocol to use for a provider/model pair. Third-party OpenAI-compatible endpoints use
/// `openai-images` (`/images/generations`), matching OpenCode's `providers/openai-compatible/images.ts`.
fn image_api_for(provider_id: &str, cfg: Option<&Value>, model_cfg: Option<&Value>) -> &'static str {
    let configured = model_cfg
        .and_then(|cfg| config_api_name(Some(cfg)))
        .or_else(|| config_api_name(cfg));
    if let Some(raw) = configured {
        match raw.trim().to_ascii_lowercase().as_str() {
            "google-images" | "google-image" | "imagen" => return "google-images",
            "xai-images" | "xai-image" => return "xai-images",
            "meta-images" => return "meta-images",
            "minimax-images" => return "minimax-images",
            "zai-images" => return "zai-images",
            "alibaba-images" => return "alibaba-images",
            "interactions-images" => return "interactions-images",
            "openai-images" | "openai-image" | "images" | "image" | "openai-compatible"
            | "chat-completions" => return "openai-images",
            _ => {}
        }
    }
    match provider_id {
        "google" => "google-images",
        _ => "openai-images",
    }
}

fn model_is_image_candidate(model_id: &str, cfg: &Value) -> bool {
    if cfg.get("type").and_then(Value::as_str) == Some("image") {
        return true;
    }
    if cfg
        .get("capabilities")
        .and_then(|capabilities| capabilities.get("output"))
        .and_then(Value::as_array)
        .is_some_and(|output| {
            output
                .iter()
                .filter_map(Value::as_str)
                .any(|item| item.starts_with("image"))
        })
    {
        return true;
    }
    if cfg
        .get("api")
        .and_then(Value::as_str)
        .is_some_and(|api| api.to_ascii_lowercase().contains("image"))
    {
        return true;
    }
    let id = model_id.to_ascii_lowercase();
    id.contains("image")
        || id.starts_with("dall-e")
        || id.starts_with("imagen")
        || id.starts_with("flux")
        || id.starts_with("stable-diffusion")
}

fn parse_model_reference(reference: &str) -> Option<(String, String)> {
    let (provider, model) = reference.trim().split_once('/')?;
    let provider = provider.trim();
    let model = model.split('#').next().unwrap_or(model).trim();
    (!provider.is_empty() && !model.is_empty())
        .then(|| (provider.to_string(), model.to_string()))
}

fn normalize_api_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "openai"
        | "openai-compatible"
        | "openai-chat"
        | "chat-completions"
        | "chat_completions"
        | "openai-chat-completions" => Some("chat-completions"),
        "openai-responses" | "responses" | "openai-response" => Some("responses"),
        "anthropic" | "anthropic-messages" | "messages" => Some("messages"),
        "google" | "google-ai" | "google-generative-ai" | "gemini" | "generate-content" => {
            Some("generate-content")
        }
        "google-interactions" | "interactions" => Some("interactions"),
        "mistral" | "mistral-chat" => Some("chat-completions"),
        _ => None,
    }
}

fn default_api_for_provider(provider_id: &str) -> &'static str {
    match known_provider(provider_id).map(|known| known.kind) {
        Some(ProviderKind::Anthropic) => "messages",
        Some(ProviderKind::Google) => "generate-content",
        Some(ProviderKind::OpenAi) => "responses",
        _ => "chat-completions",
    }
}

fn catalog_value(provider_id: &str) -> Option<&'static Value> {
    match provider_id {
        "openai" => Some(&*OPENAI_CATALOG),
        "anthropic" => Some(&*ANTHROPIC_CATALOG),
        "opencode" => Some(&*OPENCODE_CATALOG),
        _ => None,
    }
}

fn catalog_model_ids(provider_id: &str) -> Vec<String> {
    let Some(catalog) = catalog_value(provider_id) else {
        return Vec::new();
    };
    let Some(apis) = catalog.as_object() else {
        return Vec::new();
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for models in apis.values() {
        if let Some(models) = models.as_object() {
            for model_id in models.keys() {
                if seen.insert(model_id.clone()) {
                    out.push(model_id.clone());
                }
            }
        }
    }
    out
}

fn catalog_entry(provider_id: &str, model_id: &str) -> Option<(String, &'static Value)> {
    let catalog = catalog_value(provider_id)?;
    let apis = catalog.as_object()?;
    for (api_name, models) in apis {
        if let Some(entry) = models.get(model_id) {
            let normalized = normalize_api_name(api_name)
                .unwrap_or("chat-completions")
                .to_string();
            return Some((normalized, entry));
        }
    }
    None
}

fn model_definition(
    provider_id: &str,
    model_id: &str,
    model_cfg: Option<&Value>,
    api_override: Option<&str>,
) -> ModelDefinition {
    let mut definition = match catalog_entry(provider_id, model_id) {
        Some((api_name, entry)) => definition_from_catalog_entry(&api_name, entry),
        None => ModelDefinition::default(),
    };
    let selected_api = api_override
        .map(str::to_string)
        .or_else(|| definition.api.clone())
        .unwrap_or_else(|| default_api_for_provider(provider_id).to_string());
    definition.api = Some(selected_api);
    if let Some(cfg) = model_cfg {
        apply_model_config(&mut definition, cfg);
    }
    definition
}

fn definition_from_catalog_entry(api_name: &str, entry: &Value) -> ModelDefinition {
    let mut definition = ModelDefinition::api(api_name);
    if let Some(value) = entry.get("capabilities") {
        if let Ok(parsed) = serde_json::from_value::<opencode_ai::Capabilities>(value.clone()) {
            definition.capabilities = parsed;
        }
    }
    if let Some(value) = entry.get("compatibility") {
        if let Ok(parsed) = serde_json::from_value::<opencode_ai::Compatibility>(value.clone()) {
            definition.compatibility = parsed;
        }
    }
    if let Some(value) = entry.get("limits") {
        if let Ok(parsed) = serde_json::from_value::<opencode_ai::ModelLimits>(value.clone()) {
            definition.limits = Some(parsed);
        }
    }
    if let Some(value) = entry.get("cost") {
        if let Ok(parsed) = serde_json::from_value::<opencode_ai::ModelCost>(value.clone()) {
            definition.cost = Some(parsed);
        }
    }
    if let Some(value) = entry.get("modalities") {
        if let Ok(parsed) = serde_json::from_value::<opencode_ai::ModelModalities>(value.clone()) {
            definition.modalities = Some(parsed);
        }
    }
    if let Some(value) = entry.get("reasoning") {
        if let Some(supported) = value.as_bool() {
            let mut capabilities = definition
                .capabilities
                .reasoning
                .clone()
                .unwrap_or_default();
            capabilities.supported = Some(supported);
            definition.capabilities.reasoning = Some(capabilities);
        }
    }
    definition
}

fn apply_model_config(definition: &mut ModelDefinition, cfg: &Value) {
    apply_http_config(definition, cfg);
    // Legacy capability fields used by OpenCode configs.
    if let Some(tools) = cfg
        .get("tool_call")
        .or_else(|| cfg.get("toolCall"))
        .and_then(Value::as_bool)
    {
        let mut tool_capabilities = definition.capabilities.tools.clone().unwrap_or_default();
        tool_capabilities.supported = Some(tools);
        definition.capabilities.tools = Some(tool_capabilities);
    }
    if let Some(reasoning) = cfg.get("reasoning") {
        match reasoning {
            Value::Bool(supported) => {
                let mut capabilities = definition
                    .capabilities
                    .reasoning
                    .clone()
                    .unwrap_or_default();
                capabilities.supported = Some(*supported);
                definition.capabilities.reasoning = Some(capabilities);
            }
            Value::Object(_) => {
                if let Ok(parsed) =
                    serde_json::from_value::<opencode_ai::ReasoningCapabilities>(reasoning.clone())
                {
                    definition.capabilities.reasoning = Some(parsed);
                }
            }
            _ => {}
        }
    }
    if let Some(modalities) = cfg.get("modalities") {
        match modalities {
            Value::Object(_) => {
                if let Ok(parsed) =
                    serde_json::from_value::<opencode_ai::ModelModalities>(modalities.clone())
                {
                    definition.modalities = Some(parsed);
                }
            }
            Value::Array(_) => {
                let input = string_array(Some(modalities));
                if !input.is_empty() {
                    let mut current = definition.modalities.clone().unwrap_or_default();
                    current.input = input;
                    definition.modalities = Some(current);
                }
            }
            _ => {}
        }
    }
    if let Some(limit) = cfg.get("limit").or_else(|| cfg.get("limits")) {
        let current = definition.limits.clone().unwrap_or_default();
        let next = opencode_ai::ModelLimits {
            context: limit
                .get("context")
                .and_then(Value::as_u64)
                .or(current.context),
            input: limit.get("input").and_then(Value::as_u64).or(current.input),
            output: limit
                .get("output")
                .and_then(Value::as_u64)
                .or(current.output),
        };
        if next.context.is_some() || next.input.is_some() || next.output.is_some() {
            definition.limits = Some(next);
        }
    }
    if let Some(capabilities) = cfg.get("capabilities") {
        if let Some(tools) = capabilities.get("tools").and_then(Value::as_bool) {
            let mut tool_capabilities = definition.capabilities.tools.clone().unwrap_or_default();
            tool_capabilities.supported = Some(tools);
            definition.capabilities.tools = Some(tool_capabilities);
        }
        if let Some(temperature) = capabilities.get("temperature").and_then(Value::as_bool) {
            definition.capabilities.temperature = Some(temperature);
        }
        let input = string_array(capabilities.get("input"));
        let output = string_array(capabilities.get("output"));
        if !input.is_empty() || !output.is_empty() {
            let mut modalities = definition.modalities.clone().unwrap_or_default();
            if !input.is_empty() {
                modalities.input = input;
            }
            if !output.is_empty() {
                modalities.output = output;
            }
            definition.modalities = Some(modalities);
        }
    }
    if let Some(compatibility) = cfg.get("compatibility") {
        if let Ok(parsed) =
            serde_json::from_value::<opencode_ai::Compatibility>(compatibility.clone())
        {
            definition.compatibility = parsed;
        }
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Credentials from the real OpenCode `auth.json` (legacy provider login store under the data directory), used when
/// neither the config nor the provider environment variables supply a key. Never logs or returns the secret.
fn auth_json_key(provider_id: &str) -> Option<String> {
    let path = crate::service::paths_from_env().data.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let entry = value.get(provider_id)?;
    if let Some(text) = entry.as_str().filter(|text| !text.is_empty()) {
        return Some(text.to_string());
    }
    for key in ["key", "apiKey", "api_key", "access", "access_token"] {
        if let Some(text) = entry
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
    }
    None
}

fn config_api_name(cfg: Option<&Value>) -> Option<String> {
    cfg.and_then(|value| config_string_field(value, &["api"]))
}

fn provider_package_name(cfg: &Value) -> Option<String> {
    config_string_field(cfg, &["package", "npm"])
}

/// Derive the wire protocol from a provider `package`/`npm` value:
/// `openai` -> responses, `anthropic` -> messages, `openai-compatible` -> chat.
fn protocol_from_package(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("openai-compatible") || lower.contains("openai_compatible") {
        return Some("chat-completions");
    }
    if lower.contains("anthropic") {
        return Some("messages");
    }
    if lower == "openai"
        || lower.ends_with("/openai")
        || lower.ends_with("-openai")
        || lower.contains("openai/")
    {
        return Some("responses");
    }
    if lower.contains("google") || lower.contains("gemini") {
        return Some("generate-content");
    }
    normalize_api_name(&lower)
}

fn package_protocol(cfg: Option<&Value>) -> Option<&'static str> {
    cfg.and_then(provider_package_name)
        .as_deref()
        .and_then(protocol_from_package)
}

fn is_transport_or_meta_setting(key: &str) -> bool {
    matches!(
        key,
        "baseurl"
            | "base_url"
            | "apikey"
            | "api_key"
            | "key"
            | "headers"
            | "env"
            | "name"
            | "package"
            | "npm"
            | "api"
            | "disabled"
            | "enabled"
            | "activation"
            | "timeout"
            | "headertimeout"
            | "chunktimeout"
            | "chunk_timeout"
            | "compaction"
            | "cache"
            | "encoding"
            | "tls"
            | "transport"
            | "body"
            | "models"
            | "settings"
            | "options"
            | "canonical"
            | "compatibility"
    )
}

fn settings_body_overlay(cfg: &Value) -> Option<Value> {
    let source = cfg
        .get("settings")
        .or_else(|| cfg.get("options"))
        .and_then(Value::as_object)?;
    let mut out = serde_json::Map::new();
    for (key, value) in source {
        if is_transport_or_meta_setting(&key.to_ascii_lowercase()) {
            continue;
        }
        if key.eq_ignore_ascii_case("chunkTimeout") {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn config_body_value(cfg: &Value) -> Option<Value> {
    let body = cfg
        .get("body")
        .or_else(|| cfg.get("options").and_then(|value| value.get("body")))
        .or_else(|| cfg.get("settings").and_then(|value| value.get("body")))
        .and_then(Value::as_object)?;
    if body.is_empty() {
        return None;
    }
    Some(Value::Object(body.clone()))
}

/// Apply provider/model `body`, `settings` and `headers` as model HTTP overrides.
fn apply_http_config(definition: &mut ModelDefinition, cfg: &Value) {
    let mut http = HttpOptions::default();
    let mut changed = false;
    if let Some(body) = config_body_value(cfg) {
        http = http.body(body);
        changed = true;
    }
    if let Some(settings) = settings_body_overlay(cfg) {
        http = http.body(settings);
        changed = true;
    }
    for (name, value) in config_headers(cfg) {
        http = http.header(name, value);
        changed = true;
    }
    if changed {
        definition.http = definition.http.merge(&http);
    }
}

fn config_base_url(cfg: Option<&Value>) -> Option<String> {
    cfg.and_then(|value| config_string_field(value, BASE_URL_KEYS))
}

fn config_string_field(cfg: &Value, names: &[&str]) -> Option<String> {
    let containers = [cfg.get("options"), cfg.get("settings"), Some(cfg)];
    for container in containers.into_iter().flatten() {
        for name in names {
            if let Some(value) = container.get(*name) {
                if let Some(text) = resolve_scalar_string(value) {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn resolve_scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let expanded = expand_env_refs(text);
            let trimmed = expanded.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Object(map) => match map.get("env")? {
            Value::String(name) => env_nonempty(name),
            Value::Array(names) => names
                .iter()
                .find_map(|name| name.as_str().and_then(|name| env_nonempty(name))),
            _ => None,
        },
        _ => None,
    }
}

fn expand_env_refs(input: &str) -> String {
    if !input.contains("{env:") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some(position) = rest.find("{env:") else {
            out.push_str(rest);
            break;
        };
        let after = &rest[position + 5..];
        let Some(end) = after.find('}') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..position]);
        let name = &after[..end];
        if let Some(value) = env_nonempty(name) {
            out.push_str(&value);
        }
        rest = &after[end + 1..];
    }
    out
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_any(names: &[&str]) -> bool {
    names.iter().any(|name| env_nonempty(name).is_some())
}

fn config_env_vars(cfg: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for container in [cfg.get("settings"), cfg.get("options"), Some(cfg)]
        .into_iter()
        .flatten()
    {
        let Some(env) = container.get("env") else {
            continue;
        };
        let values: Vec<&str> = match env {
            Value::String(name) => vec![name.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for value in values {
            let trimmed = value.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn config_headers(cfg: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let containers = [
        cfg.get("options")
            .and_then(|options| options.get("headers")),
        cfg.get("headers"),
    ];
    for container in containers.into_iter().flatten() {
        let Some(map) = container.as_object() else {
            continue;
        };
        for (name, value) in map {
            let Some(text) = resolve_scalar_string(value) else {
                continue;
            };
            if let Some(existing) = out
                .iter_mut()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
            {
                existing.1 = text;
            } else {
                out.push((name.clone(), text));
            }
        }
    }
    out
}

fn config_body(cfg: &Value) -> Option<IndexMap<String, Value>> {
    let body = cfg
        .get("body")
        .or_else(|| cfg.get("options").and_then(|options| options.get("body")))
        .or_else(|| cfg.get("settings").and_then(|settings| settings.get("body")))
        .and_then(Value::as_object)?;
    if body.is_empty() {
        return None;
    }
    Some(
        body.iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

fn provider_settings_from_cfg(cfg: &Value) -> Option<ProviderSettings> {
    let source = cfg
        .get("settings")
        .or_else(|| cfg.get("options"))
        .and_then(Value::as_object)?;
    let mut extra = IndexMap::new();
    for (key, value) in source {
        let lower = key.to_ascii_lowercase();
        if lower.contains("key") || lower.contains("token") || lower.contains("secret") {
            continue;
        }
        extra.insert(key.clone(), value.clone());
    }
    if extra.is_empty() {
        return None;
    }
    Some(ProviderSettings {
        extra,
        ..ProviderSettings::default()
    })
}

fn config_provider_disabled(cfg: &Value) -> bool {
    cfg.get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || cfg.get("enabled").and_then(Value::as_bool) == Some(false)
        || cfg.get("activation").and_then(Value::as_str) == Some("disabled")
        || ["options", "settings"].iter().any(|key| {
            cfg.get(key)
                .and_then(|container| container.get("disabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
}

fn model_config_disabled(cfg: &Value) -> bool {
    cfg.get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || cfg.get("enabled").and_then(Value::as_bool) == Some(false)
        || cfg.get("activation").and_then(Value::as_str) == Some("disabled")
        || ["options", "settings"].iter().any(|key| {
            cfg.get(key)
                .and_then(|container| container.get("disabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
}

fn model_info_paid(info: &Value) -> bool {
    info.get("cost")
        .and_then(Value::as_array)
        .is_some_and(|costs| {
            costs.iter().any(|cost| {
                let input = cost.get("input").and_then(Value::as_f64).unwrap_or(0.0);
                let output = cost.get("output").and_then(Value::as_f64).unwrap_or(0.0);
                input > 0.0 || output > 0.0
            })
        })
}

fn model_config_in(cfg: Option<&Value>, model_id: &str) -> Option<Value> {
    cfg.and_then(|value| value.get("models"))
        .and_then(|models| models.get(model_id))
        .cloned()
}

fn pretty_name(id: &str) -> String {
    if let Some(known) = known_provider(id) {
        return known.name.to_string();
    }
    id.split(|character| character == '-' || character == '_')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!(
                    "{}{}",
                    first.to_uppercase().collect::<String>(),
                    chars.as_str()
                ),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn provider_info_value(id: &str, cfg: Option<&Value>, activation: ProviderInfoActivation) -> Value {
    let known = known_provider(id);
    let name = cfg
        .and_then(|value| config_string_field(value, &["name"]))
        .or_else(|| known.map(|known| known.name.to_string()))
        .unwrap_or_else(|| pretty_name(id));
    let package = cfg
        .and_then(|value| config_string_field(value, &["package"]))
        .or_else(|| known.map(|known| known.package.to_string()))
        .unwrap_or_else(|| "openai-compatible".to_string());
    let canonical = cfg
        .and_then(|value| config_string_field(value, &["canonical"]))
        .map(ProviderID);
    let compatibility = cfg
        .and_then(|value| value.get("compatibility"))
        .and_then(|value| serde_json::from_value::<ProviderCompatibility>(value.clone()).ok());
    let settings = cfg.and_then(provider_settings_from_cfg);
    let headers = cfg.and_then(|value| {
        let headers = config_headers(value);
        if headers.is_empty() {
            None
        } else {
            Some(headers.into_iter().collect::<IndexMap<String, String>>())
        }
    });
    let body = cfg.and_then(config_body);
    let experimental = cfg
        .and_then(|value| config_string_field(value, &["identity"]))
        .map(|identity| ProviderInfoExperimental {
            identity: Some(identity),
        });
    let info = ProviderInfo {
        id: ProviderID(id.to_string()),
        canonical,
        integration_id: Some(IntegrationID(id.to_string())),
        name: name.clone(),
        activation,
        package: package.clone(),
        compatibility,
        settings,
        headers,
        body,
        experimental,
    };
    serde_json::to_value(&info).unwrap_or_else(|error| {
        tracing::warn!(%error, provider = id, "failed to serialize provider info");
        json!({
            "id": id,
            "name": name,
            "activation": "enabled",
            "package": package
        })
    })
}

fn model_info_value(
    provider_id: &str,
    model_id: &str,
    model_cfg: Option<&Value>,
    resolved: Option<&Model>,
) -> Value {
    let name = model_cfg
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| model_id.to_string());
    let disabled = model_cfg.is_some_and(model_config_disabled);
    let capabilities = match resolved {
        Some(model) => capabilities_from_model(model, model_cfg),
        None => capabilities_from_config(model_cfg),
    };
    let limit = match resolved {
        Some(model) => limit_from_model(model, model_cfg),
        None => limit_from_config(model_cfg),
    };
    let cost = config_cost(model_cfg)
        .or_else(|| resolved.and_then(cost_from_model))
        .unwrap_or_default();
    // Model variants configured for the model (for example ApiX reasoning levels low/medium/high),
    // either in the legacy map form or the canonical array of `{ id, settings, ... }` items.
    let variants: Vec<ModelVariant> = match model_cfg.and_then(|value| value.get("variants")) {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(id, value)| ModelVariant {
                id: id.clone(),
                settings: serde_json::from_value(value.clone()).ok(),
                headers: None,
                body: None,
            })
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| serde_json::from_value::<ModelVariant>(item.clone()).ok())
            .filter(|variant| !variant.id.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let settings = model_cfg
        .and_then(|value| value.get("settings"))
        .and_then(|value| serde_json::from_value::<ModelSettings>(value.clone()).ok());
    let body = model_cfg
        .and_then(|value| value.get("body"))
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(key, value)| (key.clone(), value.clone())).collect());
    let headers = model_cfg
        .and_then(|value| value.get("headers"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_string()))
                })
                .collect::<IndexMap<String, String>>()
        })
        .filter(|map: &IndexMap<String, String>| !map.is_empty());
    let default_variant = model_cfg
        .and_then(|value| {
            value
                .get("defaultVariant")
                .or_else(|| value.get("default_variant"))
                .or_else(|| value.pointer("/experimental/defaultVariant"))
        })
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let experimental = if default_variant.is_some() {
        Some(ModelInfoExperimental {
            default_variant,
            ..Default::default()
        })
    } else {
        None
    };
    let info = ModelInfo {
        id: model_id.to_string(),
        model_id: model_id.to_string(),
        provider_id: ProviderID(provider_id.to_string()),
        canonical: None,
        r#type: None,
        family: model_cfg
            .and_then(|value| value.get("family"))
            .and_then(Value::as_str)
            .map(str::to_string),
        name,
        compatibility: None,
        package: None,
        realtime: None,
        settings,
        headers,
        body,
        capabilities,
        variants,
        experimental,
        time: ModelInfoTime {
            released: release_timestamp(model_cfg),
        },
        cost,
        status: ModelInfoStatus::Active,
        enabled: !disabled,
        limit,
    };
    serde_json::to_value(&info).unwrap_or_else(|error| {
        tracing::warn!(%error, provider = provider_id, model = model_id, "failed to serialize model info");
        json!({
            "id": model_id,
            "modelID": model_id,
            "providerID": provider_id,
            "name": model_id,
            "capabilities": { "tools": true, "input": ["text", "image"], "output": ["text"] },
            "variants": [],
            "time": { "released": 0 },
            "cost": [],
            "status": "active",
            "enabled": !disabled,
            "limit": { "context": 200_000, "output": 32_000 }
        })
    })
}

fn default_capabilities() -> ModelCapabilities {
    ModelCapabilities {
        tools: true,
        freeform: None,
        input: vec!["text".to_string(), "image".to_string()],
        output: vec!["text".to_string()],
        temperature: None,
    }
}

fn default_limit() -> ModelInfoLimit {
    ModelInfoLimit {
        context: 200_000,
        input: None,
        output: 32_000,
    }
}

fn capabilities_from_model(model: &Model, model_cfg: Option<&Value>) -> ModelCapabilities {
    let mut capabilities = default_capabilities();
    let source = model.capabilities();
    capabilities.tools = source
        .tools
        .as_ref()
        .and_then(|tools| tools.supported)
        .unwrap_or(true);
    capabilities.temperature = source.temperature;
    let freeform: Vec<ToolFreeformFormat> = source
        .effective_freeform_tools()
        .iter()
        .map(|format| match format {
            FreeformFormat::Text => ToolFreeformFormat::Text,
            FreeformFormat::Regex => ToolFreeformFormat::Regex,
            FreeformFormat::Lark => ToolFreeformFormat::Lark,
        })
        .collect();
    if !freeform.is_empty() {
        capabilities.freeform = Some(freeform);
    }
    if let Some(modalities) = model.modalities() {
        if !modalities.input.is_empty() {
            capabilities.input = modalities.input.clone();
        }
        if !modalities.output.is_empty() {
            capabilities.output = modalities.output.clone();
        }
    }
    apply_capabilities_config(&mut capabilities, model_cfg);
    capabilities
}

fn capabilities_from_config(model_cfg: Option<&Value>) -> ModelCapabilities {
    let mut capabilities = default_capabilities();
    apply_capabilities_config(&mut capabilities, model_cfg);
    capabilities
}

fn apply_capabilities_config(capabilities: &mut ModelCapabilities, model_cfg: Option<&Value>) {
    let Some(model_cfg) = model_cfg else {
        return;
    };
    // Legacy top-level capability fields.
    if let Some(tools) = model_cfg
        .get("tool_call")
        .or_else(|| model_cfg.get("toolCall"))
        .or_else(|| model_cfg.get("tools"))
        .and_then(Value::as_bool)
    {
        capabilities.tools = tools;
    }
    if let Some(modalities) = model_cfg.get("modalities") {
        match modalities {
            Value::Object(map) => {
                let input = string_array(map.get("input"));
                if !input.is_empty() {
                    capabilities.input = input;
                }
                let output = string_array(map.get("output"));
                if !output.is_empty() {
                    capabilities.output = output;
                }
            }
            Value::Array(items) => {
                let input: Vec<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !input.is_empty() {
                    capabilities.input = input;
                }
            }
            _ => {}
        }
    }
    let Some(config) = model_cfg.get("capabilities") else {
        return;
    };
    if let Some(tools) = config.get("tools").and_then(Value::as_bool) {
        capabilities.tools = tools;
    }
    if let Some(temperature) = config.get("temperature").and_then(Value::as_bool) {
        capabilities.temperature = Some(temperature);
    }
    let input = string_array(config.get("input"));
    if !input.is_empty() {
        capabilities.input = input;
    }
    let output = string_array(config.get("output"));
    if !output.is_empty() {
        capabilities.output = output;
    }
    if let Some(freeform) = config.get("freeform").and_then(Value::as_array) {
        let values: Vec<ToolFreeformFormat> = freeform
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|word| match word {
                "text" => Some(ToolFreeformFormat::Text),
                "regex" => Some(ToolFreeformFormat::Regex),
                "lark" => Some(ToolFreeformFormat::Lark),
                _ => None,
            })
            .collect();
        if !values.is_empty() {
            capabilities.freeform = Some(values);
        }
    }
}

fn limit_from_model(model: &Model, model_cfg: Option<&Value>) -> ModelInfoLimit {
    let mut limit = default_limit();
    if let Some(limits) = model.limits() {
        if let Some(context) = limits.context {
            limit.context = context as i64;
        }
        if let Some(input) = limits.input {
            limit.input = Some(input as i64);
        }
        if let Some(output) = limits.output {
            limit.output = output as i64;
        }
    }
    apply_limit_config(&mut limit, model_cfg);
    limit
}

fn limit_from_config(model_cfg: Option<&Value>) -> ModelInfoLimit {
    let mut limit = default_limit();
    apply_limit_config(&mut limit, model_cfg);
    limit
}

fn apply_limit_config(limit: &mut ModelInfoLimit, model_cfg: Option<&Value>) {
    let Some(config) =
        model_cfg.and_then(|value| value.get("limit").or_else(|| value.get("limits")))
    else {
        return;
    };
    if let Some(context) = config.get("context").and_then(Value::as_u64) {
        limit.context = context as i64;
    }
    if let Some(input) = config.get("input").and_then(Value::as_u64) {
        limit.input = Some(input as i64);
    }
    if let Some(output) = config.get("output").and_then(Value::as_u64) {
        limit.output = output as i64;
    }
}

fn config_cost(model_cfg: Option<&Value>) -> Option<Vec<ModelCost>> {
    let value = model_cfg?.get("cost")?;
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![value],
        _ => return None,
    };
    let costs: Vec<ModelCost> = items
        .into_iter()
        .filter_map(cost_from_config_entry)
        .collect();
    if costs.is_empty() { None } else { Some(costs) }
}

fn cost_from_config_entry(value: &Value) -> Option<ModelCost> {
    let input = value
        .get("input")
        .and_then(Value::as_f64)
        .or_else(|| value.get("input").and_then(Value::as_i64).map(|v| v as f64))?;
    let output = value
        .get("output")
        .and_then(Value::as_f64)
        .or_else(|| {
            value
                .get("output")
                .and_then(Value::as_i64)
                .map(|v| v as f64)
        })
        .unwrap_or(0.0);
    let cache = value.get("cache");
    let read = cache
        .and_then(|cache| cache.get("read"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let write = cache
        .and_then(|cache| cache.get("write"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let tier = value.get("tier").and_then(|tier| {
        Some(ModelCostTier {
            r#type: tier.get("type").and_then(Value::as_str)?.to_string(),
            size: tier.get("size").and_then(Value::as_i64)?,
        })
    });
    Some(ModelCost {
        tier,
        input,
        output,
        cache: ModelCostCache { read, write },
    })
}

fn cost_from_model(model: &Model) -> Option<Vec<ModelCost>> {
    let cost = model.cost()?;
    let text = cost.text.as_ref()?;
    let input = text
        .input
        .as_ref()
        .and_then(|price| price.price)
        .unwrap_or(0.0);
    let output = text
        .output
        .as_ref()
        .and_then(|price| price.price)
        .unwrap_or(0.0);
    let input_cache = text.input.as_ref().and_then(|price| price.cache.as_ref());
    let read = input_cache.and_then(|cache| cache.read).unwrap_or(0.0);
    let write = input_cache
        .and_then(|cache| cache.write.as_ref())
        .map(|price| match price {
            opencode_ai::CacheWritePrice::Flat(value) => *value,
            opencode_ai::CacheWritePrice::ByTtl(map) => map.values().next().copied().unwrap_or(0.0),
            _ => 0.0,
        })
        .unwrap_or(0.0);
    Some(vec![ModelCost {
        tier: None,
        input,
        output,
        cache: ModelCostCache { read, write },
    }])
}

fn release_timestamp(model_cfg: Option<&Value>) -> f64 {
    model_cfg
        .and_then(|value| value.get("releaseDate"))
        .and_then(Value::as_str)
        .and_then(parse_release_ms)
        .unwrap_or(0.0)
}

fn parse_release_ms(raw: &str) -> Option<f64> {
    let mut parts = raw.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 1,
    };
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days as f64 * 86_400_000.0)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn providers_from_config(config: &str) -> Providers {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("opencode.json"), config).expect("write config");
        let config = ConfigService::load(dir.path()).expect("load config");
        Providers::new(config)
    }

    #[test]
    fn default_model_parses_configured_provider_model() {
        let providers = providers_from_config(r#"{"model":"openai/gpt-4.1-mini"}"#);
        assert_eq!(
            providers.default_model(),
            Some(("openai".to_string(), "gpt-4.1-mini".to_string()))
        );
    }

    #[test]
    fn default_model_falls_back_to_first_opencode_catalog_model() {
        let providers = providers_from_config(r#"{"model":""}"#);
        let (provider_id, model_id) = providers.default_model().expect("default model");
        assert_eq!(provider_id, "opencode");
        assert!(providers.resolve_model(&provider_id, &model_id).is_ok());
    }

    #[test]
    fn resolve_model_applies_custom_provider_config_overrides() {
        let providers = providers_from_config(
            r#"{
                "provider": {
                    "myllm": {
                        "name": "My LLM",
                        "options": {
                            "baseURL": "http://localhost:9999/v1",
                            "apiKey": "test-key"
                        },
                        "models": {
                            "custom-1": {
                                "name": "Custom One",
                                "limit": { "context": 8000, "output": 1024 }
                            }
                        }
                    }
                }
            }"#,
        );
        let model = providers
            .resolve_model("myllm", "custom-1")
            .expect("custom model resolves");
        assert_eq!(model.provider().as_str(), "myllm");
        assert_eq!(model.id().as_str(), "custom-1");
        assert_eq!(model.base_url(), Some("http://localhost:9999/v1"));
        let limits = model.limits().expect("limits");
        assert_eq!(limits.context, Some(8000));
        assert_eq!(limits.output, Some(1024));
        assert_eq!(
            model.auth().resolve("myllm", None).expect("auth"),
            Some(("authorization".to_string(), "Bearer test-key".to_string()))
        );
    }

    #[test]
    fn resolve_model_honors_configured_api_override() {
        let providers = providers_from_config(
            r#"{
                "provider": {
                    "myanth": {
                        "api": "anthropic",
                        "options": {
                            "baseURL": "http://localhost:9998/v1",
                            "apiKey": "anthropic-key"
                        },
                        "models": { "claude-x": {} }
                    }
                }
            }"#,
        );
        let model = providers
            .resolve_model("myanth", "claude-x")
            .expect("anthropic-compatible model resolves");
        assert_eq!(model.api().name(), "messages");
        assert_eq!(model.base_url(), Some("http://localhost:9998/v1"));
        assert_eq!(
            model.auth().resolve("myanth", None).expect("auth"),
            Some(("x-api-key".to_string(), "anthropic-key".to_string()))
        );
    }

    #[test]
    fn resolve_model_reports_errors_without_panicking() {
        let providers = providers_from_config(r#"{"provider":{"weird":{"name":"Weird"}}}"#);
        let error = providers
            .resolve_model("weird", "m")
            .err()
            .expect("unknown provider without base URL fails");
        assert!(error.contains("base URL"), "{error}");

        let empty_provider = providers
            .resolve_model("", "m")
            .err()
            .expect("empty provider fails");
        assert!(empty_provider.contains("Provider ID"), "{empty_provider}");

        let empty_model = providers
            .resolve_model("openai", "")
            .err()
            .expect("empty model fails");
        assert!(empty_model.contains("Model ID"), "{empty_model}");

        let bad_api = providers_from_config(
            r#"{"provider":{"bad":{"api":"nope","options":{"baseURL":"http://localhost:1"}}}}"#,
        );
        let error = bad_api
            .resolve_model("bad", "m")
            .err()
            .expect("unsupported api fails");
        assert!(error.contains("Unsupported api"), "{error}");
    }

    #[test]
    fn list_providers_and_models_match_wire_shapes() {
        let providers = providers_from_config(
            r#"{
                "provider": {
                    "myllm": {
                        "name": "My LLM",
                        "options": {
                            "baseURL": "http://localhost:9999/v1",
                            "apiKey": "secret-key"
                        },
                        "models": {
                            "custom-1": {
                                "name": "Custom One",
                                "limit": { "context": 8000, "output": 1024 }
                            }
                        }
                    }
                }
            }"#,
        );
        let providers_list = providers.list_providers();
        let find_provider = |id: &str| {
            providers_list
                .iter()
                .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
        };
        let custom = find_provider("myllm").expect("configured provider listed");
        assert_eq!(custom.get("name").and_then(Value::as_str), Some("My LLM"));
        assert_eq!(
            custom.get("activation").and_then(Value::as_str),
            Some("enabled")
        );
        assert_eq!(
            custom.get("package").and_then(Value::as_str),
            Some("openai-compatible")
        );
        assert!(
            !custom.to_string().contains("secret-key"),
            "provider listing must not leak apiKey: {custom}"
        );
        assert!(find_provider("opencode").is_some());
        // Unconnected auto providers (no config/env/credential) are not listed as available.
        assert!(find_provider("openai").is_none());
        assert!(find_provider("anthropic").is_none());

        let models = providers.list_models();
        let custom_model = models
            .iter()
            .find(|model| {
                model.get("providerID").and_then(Value::as_str) == Some("myllm")
                    && model.get("id").and_then(Value::as_str) == Some("custom-1")
            })
            .expect("configured model listed");
        assert_eq!(
            custom_model.get("name").and_then(Value::as_str),
            Some("Custom One")
        );
        assert_eq!(
            custom_model
                .get("limit")
                .and_then(|limit| limit.get("context"))
                .and_then(Value::as_i64),
            Some(8000)
        );
        assert_eq!(
            custom_model
                .get("limit")
                .and_then(|limit| limit.get("output"))
                .and_then(Value::as_i64),
            Some(1024)
        );
        assert_eq!(
            custom_model.get("status").and_then(Value::as_str),
            Some("active")
        );
        assert_eq!(
            custom_model.get("enabled").and_then(Value::as_bool),
            Some(true)
        );
        let opencode_models = models
            .iter()
            .filter(|model| model.get("providerID").and_then(Value::as_str) == Some("opencode"))
            .count();
        assert!(
            opencode_models > 0,
            "opencode catalog models should be listed"
        );
    }

    #[test]
    fn config_base_url_helper_reads_legacy_and_nested_locations() {
        let legacy = json!({ "options": { "baseURL": "http://legacy" } });
        assert_eq!(
            config_base_url(Some(&legacy)).as_deref(),
            Some("http://legacy")
        );
        let nested = json!({ "settings": { "baseURL": "http://nested" } });
        assert_eq!(
            config_base_url(Some(&nested)).as_deref(),
            Some("http://nested")
        );
        let flat = json!({ "baseURL": "http://flat" });
        assert_eq!(config_base_url(Some(&flat)).as_deref(), Some("http://flat"));
    }

    fn isolated_config(config: &str) -> (tempfile::TempDir, tempfile::TempDir, ConfigService) {
        let dir = tempfile::tempdir().expect("project tempdir");
        let global = tempfile::tempdir().expect("global tempdir");
        std::fs::write(dir.path().join("opencode.json"), config).expect("write config");
        let service =
            ConfigService::load_with_global(dir.path(), global.path()).expect("load config");
        (dir, global, service)
    }

    fn opencode_models(providers: &Providers) -> Vec<Value> {
        providers
            .list_models()
            .into_iter()
            .filter(|model| model.get("providerID").and_then(Value::as_str) == Some("opencode"))
            .collect()
    }

    #[test]
    fn canonical_providers_config_lists_custom_provider_and_models() {
        let (_dir, _global, config) = isolated_config(
            r#"{
                "providers": {
                    "canonical": {
                        "name": "Canonical LLM",
                        "env": ["CANONICAL_API_KEY"],
                        "settings": { "baseURL": "http://localhost:9997/v1", "apiKey": "cfg-key" },
                        "models": {
                            "m-1": { "name": "Model One", "limit": { "context": 4096, "output": 512 } }
                        }
                    }
                }
            }"#,
        );
        let providers = Providers::new(config);
        let listed = providers.list_providers();
        let custom = listed
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some("canonical"))
            .expect("canonical provider listed");
        assert_eq!(custom["name"], "Canonical LLM");
        assert_eq!(custom["activation"], "enabled");
        assert_eq!(custom["integrationID"], "canonical");
        let model = providers
            .list_models()
            .into_iter()
            .find(|item| item["providerID"] == "canonical" && item["id"] == "m-1")
            .expect("canonical model listed");
        assert_eq!(model["name"], "Model One");
        assert_eq!(model["limit"]["context"], 4096);
        assert_eq!(model["enabled"], true);
        let resolved = providers
            .resolve_model("canonical", "m-1")
            .expect("resolve");
        assert_eq!(resolved.base_url(), Some("http://localhost:9997/v1"));
    }

    #[test]
    fn public_opencode_exposes_only_free_models_and_defaults_to_a_free_model() {
        let (_dir, _global, config) = isolated_config(r#"{"model":""}"#);
        let providers = Providers::new(config);
        let opencode = opencode_models(&providers);
        assert!(!opencode.is_empty());
        assert!(
            opencode.iter().all(|model| !model_info_paid(model)),
            "paid models must be excluded: {opencode:?}"
        );
        assert!(
            opencode
                .iter()
                .all(|model| model["id"] != "amazon-ergo-1.0")
        );
        assert!(
            opencode.iter().any(|model| model["id"] == "big-pickle"),
            "free catalog models should be present"
        );
        let provider = providers
            .list_providers()
            .into_iter()
            .find(|item| item["id"] == "opencode")
            .expect("opencode provider listed");
        assert_eq!(provider["activation"], "enabled");
        let (provider_id, model_id) = providers.default_model().expect("default model");
        assert_eq!(provider_id, "opencode");
        assert_ne!(model_id, "amazon-ergo-1.0");
        let default_model = opencode
            .iter()
            .find(|model| model["id"] == model_id.as_str())
            .expect("default is listed");
        assert!(!model_info_paid(default_model));
        assert_eq!(default_model["enabled"], true);
        let resolved = providers
            .resolve_model("opencode", &model_id)
            .expect("resolve");
        assert_eq!(
            resolved.auth().resolve("opencode", None).expect("auth"),
            Some(("authorization".to_string(), "Bearer public".to_string()))
        );
    }

    #[test]
    fn keyed_opencode_exposes_paid_models_and_credential_takes_precedence() {
        let (_dir, _global, config) = isolated_config(
            r#"{
                "providers": {
                    "opencode": { "settings": { "apiKey": "config-key" } }
                }
            }"#,
        );
        let keyed = Providers::new(config.clone());
        let models = opencode_models(&keyed);
        assert!(
            models.iter().any(|model| model["id"] == "amazon-ergo-1.0"),
            "paid models should be available with a real key"
        );

        let store = crate::store::Store::open_memory().expect("store");
        let events = crate::events::EventBus::new();
        let credentials = CredentialService::new(store, events);
        credentials
            .create(crate::credential::CreateCredentialInput {
                id: Some("cred_opencode".to_string()),
                integration_id: "opencode".to_string(),
                label: None,
                value: json!({ "type": "key", "key": "credential-key" }),
                activate: None,
            })
            .expect("create credential");
        let with_credentials = Providers::with_credentials(config, credentials);
        // Credential revision invalidates the snapshot cache even without explicit refresh.
        let keyed_models = opencode_models(&with_credentials);
        assert!(
            keyed_models
                .iter()
                .any(|model| model["id"] == "amazon-ergo-1.0")
        );
        let resolved = with_credentials
            .resolve_model("opencode", "amazon-ergo-1.0")
            .expect("resolve");
        assert_eq!(
            resolved.auth().resolve("opencode", None).expect("auth"),
            Some((
                "authorization".to_string(),
                "Bearer credential-key".to_string()
            ))
        );
    }

    #[test]
    fn active_credential_key_preferred_over_config_key() {
        let (_dir, _global, config) = isolated_config(
            r#"{
                "providers": {
                    "myllm": {
                        "settings": { "baseURL": "http://localhost:9999/v1", "apiKey": "config-key" },
                        "models": { "m": {} }
                    }
                }
            }"#,
        );
        let store = crate::store::Store::open_memory().expect("store");
        let credentials = CredentialService::new(store, crate::events::EventBus::new());
        credentials
            .create(crate::credential::CreateCredentialInput {
                id: None,
                integration_id: "myllm".to_string(),
                label: None,
                value: json!({ "type": "key", "key": "stored-key" }),
                activate: None,
            })
            .expect("credential");
        let providers = Providers::with_credentials(config.clone(), credentials);
        let resolved = providers.resolve_model("myllm", "m").expect("resolve");
        assert_eq!(
            resolved.auth().resolve("myllm", None).expect("auth"),
            Some(("authorization".to_string(), "Bearer stored-key".to_string()))
        );
        let config_only = Providers::new(config);
        let resolved = config_only.resolve_model("myllm", "m").expect("resolve");
        assert_eq!(
            resolved.auth().resolve("myllm", None).expect("auth"),
            Some(("authorization".to_string(), "Bearer config-key".to_string()))
        );
    }

    #[test]
    fn cache_invalidates_on_config_reload_and_refresh() {
        let dir = tempfile::tempdir().expect("project");
        let global = tempfile::tempdir().expect("global");
        let file = dir.path().join("opencode.json");
        std::fs::write(
            &file,
            r#"{"providers":{"first":{"settings":{"baseURL":"http://localhost:1/v1"},"models":{"m":{}}}}}"#,
        )
        .unwrap();
        let config = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        let providers = Providers::new(config.clone());
        let ids = |providers: &Providers| -> Vec<String> {
            providers
                .list_providers()
                .into_iter()
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect()
        };
        assert!(ids(&providers).contains(&"first".to_string()));
        std::fs::write(
            &file,
            r#"{"providers":{"second":{"settings":{"baseURL":"http://localhost:2/v1"},"models":{"m":{}}}}}"#,
        )
        .unwrap();
        assert!(config.reload_if_changed());
        let after = ids(&providers);
        assert!(after.contains(&"second".to_string()), "{after:?}");
        assert!(!after.contains(&"first".to_string()), "{after:?}");
        providers.refresh();
        assert!(ids(&providers).contains(&"second".to_string()));
    }

    #[test]
    fn dubias_target_resolves_config_credentials_and_format_override() {
        use crate::dubias::Api as DubiasApi;
        use crate::dubias::engine::ApiFormat;

        let providers = providers_from_config(
            r#"{
                "provider": {
                    "myllm": {
                        "name": "My LLM",
                        "api": "chat",
                        "options": { "baseURL": "http://localhost:9999/v1", "apiKey": "test-key" },
                        "headers": { "X-Test": "yes" },
                        "models": { "custom-1": { "family": "gpt" } }
                    }
                }
            }"#,
        );
        let target = providers
            .dubias_target("myllm", "custom-1", ApiFormat::Auto)
            .expect("target");
        assert_eq!(target.provider_id, "myllm");
        assert_eq!(target.model_id, "custom-1");
        assert_eq!(target.base_url, "http://localhost:9999/v1");
        assert_eq!(target.api_key, "test-key");
        assert_eq!(target.api, DubiasApi::ChatCompletions);
        assert!(target.headers.iter().any(|(k, v)| k == "X-Test" && v == "yes"));
        assert_eq!(target.model_icon.as_deref(), Some("✦"));
        assert!(target.label.contains("My LLM"));

        let forced = providers
            .dubias_target("myllm", "custom-1", ApiFormat::Responses)
            .expect("forced");
        assert_eq!(forced.api, DubiasApi::Responses);
        let anthropic = providers
            .dubias_target("myllm", "custom-1", ApiFormat::Anthropic)
            .expect("anthropic");
        assert_eq!(anthropic.api, DubiasApi::Messages);
    }
}
