use std::path::PathBuf;

use crate::config::Config;

pub const PROVIDER_KEY: &str = "KAJI_PROVIDER";
pub const MODEL_KEY: &str = "KAJI_MODEL";

/// A model a session uses besides its own: each has a key a team file can
/// lock on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRole {
    /// Side tasks: compaction, summaries, session names, tool-call labels.
    Fast,
    Subagent,
    MemoryCurator,
    Planner,
    CascadeFast,
}

impl ModelRole {
    pub const ALL: [ModelRole; 5] = [
        ModelRole::Fast,
        ModelRole::Subagent,
        ModelRole::MemoryCurator,
        ModelRole::Planner,
        ModelRole::CascadeFast,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ModelRole::Fast => "KAJI_FAST_MODEL",
            ModelRole::Subagent => "KAJI_SUBAGENT_MODEL",
            ModelRole::MemoryCurator => "KAJI_MEMORY_CURATOR_MODEL",
            ModelRole::Planner => "KAJI_PLANNER_MODEL",
            ModelRole::CascadeFast => "KAJI_CASCADE_FAST_MODEL",
        }
    }
}

/// The provider and model the team file locks. No session runs on another
/// provider, and no session's model differs from the locked one, except a
/// model the team file itself locks for the role the session plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLock {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub path: PathBuf,
    roles: Vec<(ModelRole, String)>,
    /// Models besides `model` a session under this lock may run: the role
    /// model of a delegated session.
    also_allowed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelLocked {
    #[error("Model is locked to {model} by your team settings ({}).", .path.display())]
    Model { model: String, path: PathBuf },
    #[error("Provider is locked to {provider} by your team settings ({}).", .path.display())]
    Provider { provider: String, path: PathBuf },
}

fn locked_text(config: &Config, key: &str) -> Option<String> {
    config
        .locked_string(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl ModelLock {
    /// The lock of `config`'s team file, if it locks the provider or the
    /// model.
    pub fn of(config: &Config) -> Option<ModelLock> {
        let team = config.team()?;
        let provider = locked_text(config, PROVIDER_KEY);
        let model = locked_text(config, MODEL_KEY);
        if provider.is_none() && model.is_none() {
            return None;
        }
        let roles = ModelRole::ALL
            .iter()
            .filter_map(|role| locked_text(config, role.key()).map(|value| (*role, value)))
            .collect();
        Some(ModelLock {
            provider,
            model,
            path: team.path.clone(),
            roles,
            also_allowed: Vec::new(),
        })
    }

    pub fn new(provider: Option<&str>, model: Option<&str>, path: impl Into<PathBuf>) -> Self {
        ModelLock {
            provider: provider.map(str::to_string),
            model: model.map(str::to_string),
            path: path.into(),
            roles: Vec::new(),
            also_allowed: Vec::new(),
        }
    }

    pub fn with_locked_role(mut self, role: ModelRole, model: &str) -> Self {
        self.roles.push((role, model.to_string()));
        self
    }

    /// The lock a delegated session runs under: its parent's, plus the
    /// subagent model the team file locks.
    pub fn for_delegate(mut self) -> Self {
        if let Some(model) = self.locked_role(ModelRole::Subagent) {
            let model = model.to_string();
            self.also_allowed.push(model);
        }
        self
    }

    /// The value the team file itself locks for `role`.
    pub fn locked_role(&self, role: ModelRole) -> Option<&str> {
        self.roles
            .iter()
            .find(|(locked, _)| *locked == role)
            .map(|(_, model)| model.as_str())
    }

    pub fn check(&self, provider: &str, model: &str) -> Result<(), ModelLocked> {
        if let Some(locked) = &self.provider {
            if locked != provider {
                return Err(ModelLocked::Provider {
                    provider: locked.clone(),
                    path: self.path.clone(),
                });
            }
        }
        if let Some(locked) = &self.model {
            if locked != model && !self.also_allowed.iter().any(|allowed| allowed == model) {
                return Err(ModelLocked::Model {
                    model: locked.clone(),
                    path: self.path.clone(),
                });
            }
        }
        Ok(())
    }

    /// The model `role` runs under this lock when `wanted` was asked for:
    /// with the model locked, only the value the team file locks for the
    /// role, otherwise the locked model. An environment variable or a user
    /// setting never gets past the lock.
    pub fn role_model(&self, role: ModelRole, wanted: Option<String>) -> Option<String> {
        match &self.model {
            None => wanted,
            Some(locked) => Some(
                self.locked_role(role)
                    .map(str::to_string)
                    .unwrap_or_else(|| locked.clone()),
            ),
        }
    }

    /// The provider a role runs on: the locked one, whatever was asked for.
    pub fn role_provider(&self, wanted: Option<String>) -> Option<String> {
        self.provider.clone().or(wanted)
    }
}

/// The provider and model `/plan` runs on: `KAJI_PLANNER_PROVIDER` and
/// `KAJI_PLANNER_MODEL` under the team's lock. A locked model belongs to the
/// session's provider, so the planner stays on that provider unless the team
/// file locks a planner model of its own.
pub fn planner_choice(config: &Config) -> (Option<String>, Option<String>) {
    let lock = ModelLock::of(config);
    let model = role_model(
        lock.as_ref(),
        ModelRole::Planner,
        config.get_param::<String>("KAJI_PLANNER_MODEL").ok(),
    );
    let provider = match &lock {
        Some(lock)
            if lock.provider.is_none()
                && lock.model.is_some()
                && lock.locked_role(ModelRole::Planner).is_none() =>
        {
            config.get_kaji_provider().ok()
        }
        _ => role_provider(
            lock.as_ref(),
            config.get_param::<String>("KAJI_PLANNER_PROVIDER").ok(),
        ),
    };
    (provider, model)
}

/// Switching a session to `provider` / `model` under `lock`.
pub fn check_switch(
    lock: Option<&ModelLock>,
    provider: &str,
    model: &str,
) -> Result<(), ModelLocked> {
    match lock {
        Some(lock) => lock.check(provider, model),
        None => Ok(()),
    }
}

/// [`ModelLock::role_model`], or `wanted` without a lock.
pub fn role_model(
    lock: Option<&ModelLock>,
    role: ModelRole,
    wanted: Option<String>,
) -> Option<String> {
    match lock {
        Some(lock) => lock.role_model(role, wanted),
        None => wanted,
    }
}

/// [`ModelLock::role_provider`], or `wanted` without a lock.
pub fn role_provider(lock: Option<&ModelLock>, wanted: Option<String>) -> Option<String> {
    match lock {
        Some(lock) => lock.role_provider(wanted),
        None => wanted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::team::TeamConfig;
    use std::path::Path;

    fn config_with_team(content: &str) -> Config {
        let data = tempfile::tempdir().unwrap();
        Config::new_with_config_paths(
            vec![data.path().join("config.yaml")],
            data.path().join("secrets.yaml"),
        )
        .unwrap()
        .with_team(TeamConfig::parse(Path::new("/etc/kaji/team.yaml"), content).unwrap())
    }

    #[test]
    fn a_locked_model_is_read_from_the_team_file() {
        let lock = ModelLock::of(&config_with_team(
            "locked:\n  KAJI_PROVIDER: anthropic\n  KAJI_MODEL: claude-sonnet-4-5\n  KAJI_FAST_MODEL: claude-haiku-4-5\ndefaults:\n  KAJI_SUBAGENT_MODEL: claude-opus-4-5\n",
        ))
        .unwrap();
        assert_eq!(lock.provider.as_deref(), Some("anthropic"));
        assert_eq!(lock.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(lock.locked_role(ModelRole::Fast), Some("claude-haiku-4-5"));
        assert_eq!(
            lock.locked_role(ModelRole::Subagent),
            None,
            "a team default is not a lock"
        );
        assert_eq!(
            ModelLock::of(&config_with_team(
                "defaults:\n  KAJI_MODEL: claude-sonnet-4-5\n"
            )),
            None
        );
    }

    #[test]
    fn the_planner_stays_on_the_provider_of_a_locked_model() {
        let config = config_with_team("locked:\n  KAJI_MODEL: claude-sonnet-4-5\n");
        config.set_param("KAJI_PROVIDER", "anthropic").unwrap();
        config.set_param("KAJI_PLANNER_PROVIDER", "openai").unwrap();
        config.set_param("KAJI_PLANNER_MODEL", "gpt-4o").unwrap();
        assert_eq!(
            planner_choice(&config),
            (
                Some("anthropic".to_string()),
                Some("claude-sonnet-4-5".to_string())
            ),
            "the locked model, on the provider it belongs to"
        );

        let config = config_with_team(
            "locked:\n  KAJI_MODEL: claude-sonnet-4-5\n  KAJI_PLANNER_MODEL: gpt-4o\n",
        );
        config.set_param("KAJI_PROVIDER", "anthropic").unwrap();
        config.set_param("KAJI_PLANNER_PROVIDER", "openai").unwrap();
        assert_eq!(
            planner_choice(&config),
            (Some("openai".to_string()), Some("gpt-4o".to_string())),
            "a planner model the team locks runs where the developer asks"
        );
    }

    #[test]
    fn only_the_locked_provider_and_model_pass() {
        let lock = ModelLock::new(Some("anthropic"), Some("sonnet"), "/etc/kaji/team.yaml");
        assert_eq!(lock.check("anthropic", "sonnet"), Ok(()));
        assert_eq!(
            lock.check("anthropic", "opus").unwrap_err().to_string(),
            "Model is locked to sonnet by your team settings (/etc/kaji/team.yaml)."
        );
        assert_eq!(
            lock.check("openai", "sonnet").unwrap_err().to_string(),
            "Provider is locked to anthropic by your team settings (/etc/kaji/team.yaml)."
        );
        assert_eq!(check_switch(None, "openai", "gpt"), Ok(()));
        let provider_only = ModelLock::new(Some("anthropic"), None, "/etc/kaji/team.yaml");
        assert_eq!(provider_only.check("anthropic", "anything"), Ok(()));
    }

    #[test]
    fn a_role_runs_its_locked_value_or_falls_back_to_the_locked_model() {
        let lock = ModelLock::new(None, Some("sonnet"), "/etc/kaji/team.yaml")
            .with_locked_role(ModelRole::Fast, "haiku");
        assert_eq!(
            lock.role_model(ModelRole::Fast, Some("mini".into())),
            Some("haiku".into())
        );
        assert_eq!(lock.role_model(ModelRole::Fast, None), Some("haiku".into()));
        assert_eq!(
            lock.role_model(ModelRole::Subagent, Some("opus".into())),
            Some("sonnet".into())
        );
        assert_eq!(
            role_model(None, ModelRole::Subagent, Some("opus".into())),
            Some("opus".into())
        );
        let provider_only = ModelLock::new(Some("anthropic"), None, "/etc/kaji/team.yaml");
        assert_eq!(
            provider_only.role_model(ModelRole::Fast, Some("haiku".into())),
            Some("haiku".into())
        );
        assert_eq!(
            provider_only.role_provider(Some("openai".into())),
            Some("anthropic".into())
        );
    }

    #[test]
    fn a_delegated_session_may_run_the_locked_subagent_model_and_no_other() {
        let lock = ModelLock::new(None, Some("sonnet"), "/etc/kaji/team.yaml")
            .with_locked_role(ModelRole::Subagent, "haiku")
            .with_locked_role(ModelRole::Fast, "mini");
        assert!(lock.check("p", "haiku").is_err());
        let delegate = lock.for_delegate();
        assert_eq!(delegate.check("p", "haiku"), Ok(()));
        assert_eq!(delegate.check("p", "sonnet"), Ok(()));
        assert!(delegate.check("p", "mini").is_err());
    }
}
