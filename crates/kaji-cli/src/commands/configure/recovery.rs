//! What happens when a provider check fails: a plain-English reason, the
//! choices offered next, and the secrets written during the attempt, which
//! are put back as they were unless the user keeps them.

use kaji::config::{Config, ConfigError};
use serde_json::Value;
use std::path::PathBuf;

use super::rows::{Row, Screen};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretLocation {
    Keyring,
    /// The keyring is unavailable and the secret went to the plain secrets file.
    File,
}

/// Secrets and settings written while setting up. Dropping the transaction
/// without [`SecretTransaction::commit`] restores every touched secret to its
/// value before the attempt, except keys the provider rejected: those are
/// removed, so a bad key never becomes the saved default. The config file is
/// put back as it was too, or removed if it did not exist.
pub struct SecretTransaction<'a> {
    config: &'a Config,
    previous: Vec<(String, Option<Value>)>,
    config_file: PathBuf,
    config_before: Option<Vec<u8>>,
    created_files: Vec<PathBuf>,
    created_secrets: Vec<String>,
    committed: bool,
}

impl<'a> SecretTransaction<'a> {
    pub fn new(config: &'a Config) -> SecretTransaction<'a> {
        let config_file = PathBuf::from(config.path());
        let config_before = std::fs::read(&config_file).ok();
        SecretTransaction {
            config,
            previous: Vec::new(),
            config_file,
            config_before,
            created_files: Vec::new(),
            created_secrets: Vec::new(),
            committed: false,
        }
    }

    pub fn config(&self) -> &'a Config {
        self.config
    }

    fn remember(&mut self, key: &str) {
        if self.previous.iter().any(|(name, _)| name == key) {
            return;
        }
        let before = self
            .config
            .all_secrets()
            .ok()
            .and_then(|secrets| secrets.get(key).cloned());
        self.previous.push((key.to_string(), before));
    }

    pub fn store(&mut self, key: &str, value: &str) -> Result<SecretLocation, ConfigError> {
        self.remember(key);
        match self.config.set_secret(key, &value) {
            Ok(()) => Ok(SecretLocation::Keyring),
            Err(ConfigError::FallbackToFileStorage) => Ok(SecretLocation::File),
            Err(error) => Err(error),
        }
    }

    /// The provider refused this stored key: unless the user keeps it, it is
    /// deleted rather than restored.
    pub fn mark_rejected(&mut self, key: &str) {
        self.remember(key);
        if let Some(entry) = self.previous.iter_mut().find(|(name, _)| name == key) {
            entry.1 = None;
        }
    }

    /// A custom provider was just created: its definition file and its key
    /// go away on rollback.
    pub fn created_provider(&mut self, definition: PathBuf, secret: &str) {
        self.created_files.push(definition);
        self.created_secrets.push(secret.to_string());
        if !self.previous.iter().any(|(name, _)| name == secret) {
            self.previous.push((secret.to_string(), None));
        }
    }

    /// The secret was typed while creating a provider in this setup.
    pub fn created_secret(&self, secret: &str) -> bool {
        self.created_secrets.iter().any(|name| name == secret)
    }

    pub fn touched_keys(&self) -> Vec<&str> {
        self.previous
            .iter()
            .map(|(name, _)| name.as_str())
            .collect()
    }

    pub fn commit(mut self) {
        self.committed = true;
    }

    /// Undoes everything written so far; the transaction stays open.
    pub fn rollback(&mut self) {
        self.restore_config_file();
        for file in self.created_files.drain(..) {
            if let Err(error) = std::fs::remove_file(&file) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, file = %file.display(), "could not remove a created file");
                }
            }
        }
        for (key, before) in self.previous.drain(..).rev() {
            let result = match before {
                Some(value) => self.config.set_secret(&key, &value),
                None => self.config.delete_secret(&key),
            };
            match result {
                Ok(()) | Err(ConfigError::FallbackToFileStorage) => {}
                Err(error) => tracing::warn!(%key, %error, "could not restore secret"),
            }
        }
    }
}

impl SecretTransaction<'_> {
    fn restore_config_file(&self) {
        let now = std::fs::read(&self.config_file).ok();
        if now == self.config_before {
            return;
        }
        let result = match &self.config_before {
            Some(content) => std::fs::write(&self.config_file, content),
            None => std::fs::remove_file(&self.config_file),
        };
        if let Err(error) = result {
            tracing::warn!(%error, "could not restore the config file");
        }
    }
}

impl Drop for SecretTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.rollback();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupErrorKind {
    Authentication,
    Unreachable,
    ToolsUnsupported,
    ModelNotFound,
    RateLimited,
    Other,
}

pub fn classify_setup_error(message: &str) -> SetupErrorKind {
    let lower = message.to_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if any(&[
        "401",
        "403",
        "unauthorized",
        "forbidden",
        "authentication",
        "invalid api key",
        "invalid_api_key",
        "incorrect api key",
        "permission denied",
    ]) {
        SetupErrorKind::Authentication
    } else if any(&["429", "rate limit", "rate_limit", "quota"]) {
        SetupErrorKind::RateLimited
    } else if any(&[
        "does not support tools",
        "tool use",
        "tools are not supported",
        "tool_use",
        "function calling",
    ]) {
        SetupErrorKind::ToolsUnsupported
    } else if any(&[
        "model not found",
        "404",
        "not_found",
        "no such model",
        "does not exist",
    ]) {
        SetupErrorKind::ModelNotFound
    } else if any(&[
        "connection refused",
        "error sending request",
        "dns",
        "timed out",
        "timeout",
        "connect",
        "unreachable",
        "no route to host",
    ]) {
        SetupErrorKind::Unreachable
    } else {
        SetupErrorKind::Other
    }
}

/// One English sentence saying what went wrong and what to look at.
pub fn describe_setup_error(kind: SetupErrorKind, provider: &str) -> String {
    match kind {
        SetupErrorKind::Authentication => {
            format!("{provider} rejected the credentials: the key is wrong, expired or lacks access.")
        }
        SetupErrorKind::Unreachable => format!(
            "kaji could not reach {provider}: check the address, your network or proxy, and that the service is running."
        ),
        SetupErrorKind::ToolsUnsupported => {
            "This model does not accept tool calls, which kaji needs. Pick another model.".to_string()
        }
        SetupErrorKind::ModelNotFound => {
            format!("{provider} does not serve this model id. Pick another model.")
        }
        SetupErrorKind::RateLimited => format!(
            "{provider} refused the request because of a rate limit or an exhausted quota."
        ),
        SetupErrorKind::Other => format!("The check against {provider} failed."),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStage {
    ModelList,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recovery {
    ReEnterKey,
    TryAgain,
    PickAnotherModel,
    EnterModelManually,
    ChooseAnotherProvider,
    SaveAnyway,
}

/// The choices after a failed check. `can_reenter_key` is false when the
/// provider has no key kaji stores (local servers, keys set in the
/// environment); `can_edit_settings` offers to change its address instead.
pub fn recovery_screen(
    stage: FailureStage,
    kind: SetupErrorKind,
    can_reenter_key: bool,
    can_edit_settings: bool,
) -> Screen<Recovery> {
    let mut rows = Vec::new();
    let mut push = |value: Recovery, label: &str| {
        rows.push(Row {
            value,
            label: label.to_string(),
            hint: String::new(),
        })
    };
    if can_reenter_key {
        push(Recovery::ReEnterKey, "Re-enter the key");
    } else if can_edit_settings {
        push(Recovery::ReEnterKey, "Edit the provider settings");
    }
    push(Recovery::TryAgain, "Try again");
    match stage {
        FailureStage::ModelList => {
            push(Recovery::EnterModelManually, "Enter a model id and test it")
        }
        FailureStage::Test => push(Recovery::PickAnotherModel, "Pick another model"),
    }
    push(Recovery::ChooseAnotherProvider, "Choose another provider");
    if stage == FailureStage::Test {
        push(Recovery::SaveAnyway, "Save anyway and continue");
    }

    let default = match kind {
        SetupErrorKind::Authentication if can_reenter_key => Recovery::ReEnterKey,
        SetupErrorKind::Authentication => Recovery::ChooseAnotherProvider,
        SetupErrorKind::ToolsUnsupported | SetupErrorKind::ModelNotFound
            if stage == FailureStage::Test =>
        {
            Recovery::PickAnotherModel
        }
        _ => Recovery::TryAgain,
    };
    Screen {
        prompt: "What would you like to do?".to_string(),
        rows,
        default,
        max_rows: None,
    }
}

/// The recovery screen when the team file sets the provider: changing it is
/// not offered.
pub fn fixed_provider(mut screen: Screen<Recovery>) -> Screen<Recovery> {
    screen
        .rows
        .retain(|row| row.value != Recovery::ChooseAnotherProvider);
    if screen.default == Recovery::ChooseAnotherProvider {
        screen.default = Recovery::TryAgain;
    }
    screen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_words_map_to_kinds() {
        assert_eq!(
            classify_setup_error("Authentication failed: 401 Unauthorized"),
            SetupErrorKind::Authentication
        );
        assert_eq!(
            classify_setup_error("error sending request for url (http://localhost:11434/api/tags)"),
            SetupErrorKind::Unreachable
        );
        assert_eq!(classify_setup_error("boom"), SetupErrorKind::Other);
    }
}
