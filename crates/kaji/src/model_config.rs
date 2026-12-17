use crate::config::{Config, ConfigError};
use crate::conversation::message::Message;
use crate::providers::base::Provider;
use anyhow::{anyhow, Result};
use kaji_providers::conversation::token_usage::ProviderUsage;
use kaji_providers::errors::ProviderError;
use kaji_providers::model::ModelConfig;
use kaji_providers::thinking::ThinkingEffort;
use rmcp::model::Tool;
use serde_json::Value;
use std::collections::HashMap;

pub fn model_config_from_user_config(
    provider_name: &str,
    model_name: impl AsRef<str>,
) -> Result<ModelConfig> {
    let model = base_model_config_from_user_config(provider_name, model_name.as_ref())?;
    materialize_model_config(provider_name, model)
}

pub fn model_config_from_user_config_with_session_settings(
    provider_name: &str,
    model_name: impl AsRef<str>,
    previous: Option<&ModelConfig>,
    request_params: Option<HashMap<String, Value>>,
    context_limit: Option<usize>,
) -> Result<ModelConfig> {
    let config = Config::global();
    let model = base_model_config_from_user_config(provider_name, model_name.as_ref())?;
    let model = materialize_model_config_inner(model, provider_name, false)?
        .with_context_limit(context_limit)
        .with_inherited_session_settings_from(previous, request_params)
        .with_default_thinking_effort(config.get_kaji_thinking_effort());

    Ok(apply_canonical_limits(provider_name, model))
}

pub fn materialize_model_config(provider_name: &str, model: ModelConfig) -> Result<ModelConfig> {
    let model = materialize_model_config_inner(model, provider_name, true)?;
    Ok(apply_canonical_limits(provider_name, model))
}

fn apply_canonical_limits(provider_name: &str, model: ModelConfig) -> ModelConfig {
    if provider_name == kaji_providers::azure_foundry::AZURE_FOUNDRY_PROVIDER_NAME {
        model
    } else {
        model.with_canonical_limits(provider_name)
    }
}

fn materialize_model_config_inner(
    mut model: ModelConfig,
    provider_name: &str,
    include_default_thinking_effort: bool,
) -> Result<ModelConfig> {
    let config = Config::global();

    if model.temperature.is_none() {
        model = model.with_temperature(get_kaji_temperature(config)?);
    }

    if model.toolshim && model.toolshim_model.is_none() {
        model = model.with_toolshim_model(get_kaji_toolshim_model(config)?);
    }

    model = model
        .with_default_context_limit(config.get_kaji_context_limit()?)
        .with_default_max_tokens(config.get_kaji_max_tokens()?);

    if include_default_thinking_effort {
        model = model.with_default_thinking_effort(config.get_kaji_thinking_effort());
    }

    if provider_name == kaji_providers::openai::OPEN_AI_PROVIDER_NAME {
        model = apply_openai_request_params(model);
    }

    Ok(model)
}

fn configured_fast_model_name() -> Option<String> {
    Config::global()
        .get_param::<String>("KAJI_FAST_MODEL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolve the model config to use for lightweight "fast" tasks (session
/// naming, compaction, summarization). Resolution order:
///   1. `KAJI_FAST_MODEL` (user override)
///   2. the provider's declared default fast model
///   3. the supplied `model_config` (i.e. the main model)
///
/// The resulting config is materialized against the same provider so it picks
/// up context limits, temperature, and other provider defaults.
pub async fn get_fast_model(
    provider_name: &str,
    model_config: &ModelConfig,
) -> Result<ModelConfig> {
    let lock = crate::config::ModelLock::of(Config::global());
    let wanted = match configured_fast_model_name() {
        Some(name) => Some(name),
        None => provider_default_fast_model(provider_name).await,
    };
    let fast_model_name = fast_model_under_lock(lock.as_ref(), wanted);

    match fast_model_name {
        Some(name) if name != model_config.model_name => {
            model_config_from_user_config(provider_name, name)
                .map(|config| config.with_request_headers(model_config.request_headers.clone()))
        }
        _ => Ok(model_config.clone()),
    }
}

/// The fast model under the team's lock: with the model locked, only a fast
/// model the team file locks too, otherwise the locked model.
pub fn fast_model_under_lock(
    lock: Option<&crate::config::ModelLock>,
    wanted: Option<String>,
) -> Option<String> {
    crate::config::model_lock::role_model(lock, crate::config::ModelRole::Fast, wanted)
}

/// The provider and model a saved session resumes on under the team's lock:
/// `None` when the saved choice is allowed, otherwise the locked provider and
/// model, keeping the session's own settings (thinking effort, budget). A
/// saved model never moves to another provider: when only the provider is
/// locked, the session takes the model a new session would run.
pub fn locked_session_choice(
    lock: Option<&crate::config::ModelLock>,
    provider_name: &str,
    model_config: &ModelConfig,
) -> Result<Option<(String, ModelConfig)>> {
    let Some(lock) = lock else {
        return Ok(None);
    };
    if lock.check(provider_name, &model_config.model_name).is_ok() {
        return Ok(None);
    }
    let provider = lock
        .provider
        .clone()
        .unwrap_or_else(|| provider_name.to_string());
    let model = match &lock.model {
        Some(model) => model.clone(),
        None if provider != provider_name => Config::global().get_kaji_model()?,
        None => model_config.model_name.clone(),
    };
    let locked = model_config_from_user_config_with_session_settings(
        &provider,
        &model,
        Some(model_config),
        None,
        None,
    )?;
    Ok(Some((provider, locked)))
}

/// Run a completion for a lightweight "fast" task (session naming, compaction,
/// summarization) using the provider's fast model, falling back to the supplied
/// main `model_config` if the fast model errors.
pub async fn complete_fast(
    provider: &dyn Provider,
    model_config: &ModelConfig,
    session_id: &str,
    system: &str,
    messages: &[Message],
    tools: &[Tool],
) -> Result<(Message, ProviderUsage), ProviderError> {
    let fast_model_config = get_fast_model(provider.get_name(), model_config)
        .await
        .map_err(|e| ProviderError::ExecutionError(e.to_string()))?;

    complete_with_model(
        provider,
        &fast_model_config,
        model_config,
        session_id,
        system,
        messages,
        tools,
    )
    .await
}

/// Run a completion on an already-resolved `model`, falling back to `fallback`
/// if it errors. Callers that resolve their own model use this instead of
/// [`complete_fast`], which would re-resolve their choice away.
pub async fn complete_with_model(
    provider: &dyn Provider,
    model: &ModelConfig,
    fallback: &ModelConfig,
    session_id: &str,
    system: &str,
    messages: &[Message],
    tools: &[Tool],
) -> Result<(Message, ProviderUsage), ProviderError> {
    let model = model.clone().with_thinking_effort(ThinkingEffort::Off);

    match crate::session_context::with_session_id(
        Some(session_id.to_string()),
        provider.complete(&model, system, messages, tools),
    )
    .await
    {
        Ok(response) => Ok(response),
        Err(e) if model.model_name != fallback.model_name => {
            tracing::warn!(
                "Model {} failed with error: {}. Falling back to main model {}",
                model.model_name,
                e,
                fallback.model_name
            );
            let fallback_config = fallback.clone().with_thinking_effort(ThinkingEffort::Off);
            crate::session_context::with_session_id(
                Some(session_id.to_string()),
                provider.complete(&fallback_config, system, messages, tools),
            )
            .await
        }
        Err(e) => Err(e),
    }
}

/// The provider's own fast model, used when none is configured.
pub async fn provider_default_fast_model(provider_name: &str) -> Option<String> {
    if provider_name == kaji_providers::openai::OPEN_AI_PROVIDER_NAME {
        return crate::providers::openai_def::live_fast_model();
    }

    crate::providers::get_from_registry(provider_name)
        .await
        .ok()
        .and_then(|entry| entry.metadata().fast_model.clone())
}

fn apply_openai_request_params(mut model: ModelConfig) -> ModelConfig {
    let config = Config::global();
    if let Some(store) = config.get_openai_store() {
        model = model.with_merged_request_params(HashMap::from([(
            "store".to_string(),
            serde_json::json!(store),
        )]));
    }
    model
}

fn base_model_config_from_user_config(
    provider_name: &str,
    model_name: &str,
) -> Result<ModelConfig> {
    let config = Config::global();
    let mut model = ModelConfig {
        model_name: model_name.to_string(),
        context_limit: None,
        temperature: get_kaji_temperature(config)?,
        max_tokens: None,
        toolshim: get_kaji_toolshim(config)?.unwrap_or(false),
        toolshim_model: get_kaji_toolshim_model(config)?,
        request_params: None,
        reasoning: None,
        request_headers: None,
    };
    if provider_name != kaji_providers::azure_foundry::AZURE_FOUNDRY_PROVIDER_NAME {
        model.normalize_effort_suffix();
    }
    Ok(model)
}

fn get_kaji_temperature(config: &Config) -> Result<Option<f32>> {
    match config.get_param::<f32>("KAJI_TEMPERATURE") {
        Ok(temp) if temp < 0.0 => Err(anyhow!(
            "Value for 'KAJI_TEMPERATURE' is out of valid range: {temp}"
        )),
        Ok(temp) => Ok(Some(temp)),
        Err(ConfigError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn get_kaji_toolshim(config: &Config) -> Result<Option<bool>> {
    match config.get_param::<serde_yaml::Value>("KAJI_TOOLSHIM") {
        Ok(value) => parse_yaml_bool_config("KAJI_TOOLSHIM", value).map(Some),
        Err(ConfigError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Resolve the global toolshim setting, defaulting to false when unset.
pub fn global_toolshim() -> bool {
    get_kaji_toolshim(Config::global())
        .ok()
        .flatten()
        .unwrap_or(false)
}

fn get_kaji_toolshim_model(config: &Config) -> Result<Option<String>> {
    match config.get_param::<String>("KAJI_TOOLSHIM_OLLAMA_MODEL") {
        Ok(value) if value.trim().is_empty() => Err(anyhow!(
            "Invalid value for 'KAJI_TOOLSHIM_OLLAMA_MODEL': '{value}' - cannot be empty if set"
        )),
        Ok(value) => Ok(Some(value)),
        Err(ConfigError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn parse_bool_config(key: &str, value: &str) -> Result<bool> {
    match value.to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(anyhow!(
            "Invalid value for '{key}': '{value}' - must be one of: 1, true, yes, on, 0, false, no, off"
        )),
    }
}

fn parse_yaml_bool_config(key: &str, value: serde_yaml::Value) -> Result<bool> {
    match value {
        serde_yaml::Value::Bool(value) => Ok(value),
        serde_yaml::Value::Number(value) => parse_bool_config(key, &value.to_string()),
        serde_yaml::Value::String(value) => parse_bool_config(key, &value),
        other => {
            Err(anyhow!(
            "Invalid value for '{key}': '{}' - must be one of: 1, true, yes, on, 0, false, no, off",
            serde_yaml::to_string(&other).unwrap_or_else(|_| "<unprintable>".to_string()).trim()
        ))
        }
    }
}

#[cfg(test)]
mod azure_foundry_tests {
    use super::*;

    #[test]
    fn deployment_name_survives_thinking_effort_changes() {
        let config = base_model_config_from_user_config("azure_foundry", "gpt-5-high")
            .unwrap()
            .with_thinking_effort(ThinkingEffort::Off);

        assert_eq!(config.model_name, "gpt-5-high");
        assert_eq!(config.context_limit, None);
        assert_eq!(config.thinking_effort(), Some(ThinkingEffort::Off));
    }

    #[test]
    fn none_suffixed_deployment_name_is_preserved() {
        let config = base_model_config_from_user_config("azure_foundry", "gpt-5-none").unwrap();

        assert_eq!(config.model_name, "gpt-5-none");
        assert_eq!(config.thinking_effort(), None);
    }
}
