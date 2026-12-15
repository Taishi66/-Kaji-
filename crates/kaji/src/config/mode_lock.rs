use std::path::PathBuf;
use std::str::FromStr;

use crate::config::{Config, KajiMode};

const KEY: &str = "KAJI_MODE";

/// The mode the team file locks: no session runs under a more permissive
/// one, and no one switches a session to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeLock {
    pub mode: KajiMode,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Mode is locked to {} by your team settings ({}).", .0.mode, .0.path.display())]
pub struct ModeLocked(pub ModeLock);

impl ModeLock {
    /// The lock of `config`'s team file, if it locks the mode. A locked value
    /// that names no mode locks approve, the safest mode that still runs
    /// tools.
    pub fn of(config: &Config) -> Option<ModeLock> {
        let team = config.team()?;
        if !team.is_locked(&[KEY]) {
            return None;
        }
        let mode = config
            .locked_string(KEY)
            .and_then(|value| KajiMode::from_str(&value.to_lowercase()).ok())
            .unwrap_or(KajiMode::Approve);
        Some(ModeLock {
            mode,
            path: team.path.clone(),
        })
    }

    /// A session under this lock runs under the locked mode, or a stricter
    /// one it already had.
    pub fn allowed(&self, mode: KajiMode) -> KajiMode {
        crate::agents::subagent_approval::stricter(mode, self.mode)
    }
}

/// Switching from `current` to `mode` under `lock`: only the locked mode, or
/// keeping the current one, is allowed.
pub fn check_switch(
    lock: Option<&ModeLock>,
    current: KajiMode,
    mode: KajiMode,
) -> Result<(), ModeLocked> {
    match lock {
        Some(lock) if mode != lock.mode && mode != current => Err(ModeLocked(lock.clone())),
        _ => Ok(()),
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
    fn a_locked_mode_is_read_from_the_team_file() {
        let lock = ModeLock::of(&config_with_team("locked:\n  KAJI_MODE: approve\n")).unwrap();
        assert_eq!(lock.mode, KajiMode::Approve);
        assert_eq!(
            ModeLocked(lock).to_string(),
            "Mode is locked to approve by your team settings (/etc/kaji/team.yaml)."
        );
        assert_eq!(
            ModeLock::of(&config_with_team("defaults:\n  KAJI_MODE: approve\n")),
            None
        );
    }

    #[test]
    fn a_team_file_that_locks_no_mode_is_refused_as_a_whole() {
        assert!(TeamConfig::parse(
            Path::new("/etc/kaji/team.yaml"),
            "locked:\n  KAJI_MODE: aprove\n"
        )
        .is_err());
    }

    #[test]
    fn under_a_lock_only_the_locked_mode_or_the_current_one_is_allowed() {
        let lock = ModeLock {
            mode: KajiMode::Approve,
            path: PathBuf::from("/etc/kaji/team.yaml"),
        };
        assert!(check_switch(Some(&lock), KajiMode::Approve, KajiMode::Auto).is_err());
        assert!(check_switch(Some(&lock), KajiMode::Approve, KajiMode::SmartApprove).is_err());
        assert!(check_switch(Some(&lock), KajiMode::Chat, KajiMode::Approve).is_ok());
        assert!(check_switch(Some(&lock), KajiMode::Chat, KajiMode::Chat).is_ok());
        assert!(check_switch(None, KajiMode::Approve, KajiMode::Auto).is_ok());
        assert_eq!(lock.allowed(KajiMode::Auto), KajiMode::Approve);
        assert_eq!(lock.allowed(KajiMode::Chat), KajiMode::Chat);
    }
}
